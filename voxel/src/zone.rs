// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Topology zones: one omicron1 zone per topology, so several racks share a
//! falcon host without sharing its network stack.
//!
//! voxel and falcon run inside the zone, each node's links are created there,
//! and the rack's external segment is isolated mode's etherstub NAT'd out the
//! zone's one LAN VNIC. Every zone therefore runs the same default topology
//! (names, subnets, SP network) without colliding with another.
//!
//! The zone root is disposable: an omicron1 zone can only be installed and
//! uninstalled, and the host's zone configuration does not survive a reboot
//! of a ramdisk host. Everything that persists lives in the zone's datasets
//! under `<pool>/voxel-zones/<name>`:
//!
//! - `work/`, lofs-mounted at `/voxel`: voxel's install, config and workdir,
//!   plus the zone's ssh host keys and authorized keys in `.zone/`.
//! - `falcon`, delegated to the zone: falcon's dataset (images and disks).
//! - `zone`, the zonepath, recreated by every `up` after an `uninstall`.
//!
//! `voxel zone up` is idempotent and is also how a zone comes back after the
//! host reboots.

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use std::fs;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use voxel_config::VoxelConfig;
use voxel_config::config::ExternalMode;

use crate::zfs::{self, Dataset};

const BRAND: &str = "omicron1";
/// Zone names are `voxel-<name>`, so `zoneadm list` tells them apart.
const ZONE_PREFIX: &str = "voxel-";
/// Parent of every topology zone's datasets, under the chosen pool.
const ZONES_DATASET: &str = "voxel-zones";
/// Where the workdir appears inside the zone.
const ZONE_WORKDIR: &str = "/voxel";
/// How long a fresh zone gets to reach multi-user.
const BOOT_WAIT: Duration = Duration::from_secs(120);

/// Global-zone tools the brand leaves out of a zone's /usr. falcon destroys
/// VMs with bhyvectl; isolated mode NATs with ipf/ipnat.
const GZ_TOOLS: &[&str] = &[
    "/usr/sbin/bhyvectl",
    "/usr/sbin/ipf",
    "/usr/sbin/ipnat",
    "/usr/sbin/ipfstat",
];

/// Host files a zone needs to resolve names the way the host does.
const GZ_FILES: &[&str] = &["/etc/resolv.conf", "/etc/nsswitch.conf"];

/// The voxel bundle staged into a zone, by its file name in `.voxel/bin`.
const BUNDLE: &[&str] = &["voxel", "voxel-init", "voxel-init-linux", "sp-emu"];

pub(crate) struct Zone {
    name: String,
    pool: String,
}

impl Zone {
    /// `name` names the topology; the zone, VNIC and datasets derive from it.
    pub(crate) fn new(name: &str, pool: &str) -> Result<Self> {
        let ok = name.len() <= 16
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        if !ok {
            bail!(
                "zone name {name:?} must be 1-16 lowercase letters and digits, \
                 starting with a letter"
            );
        }
        if pool.is_empty() || pool.contains('/') {
            bail!("{pool:?} is not a zfs pool name");
        }
        Ok(Self { name: name.to_string(), pool: pool.to_string() })
    }

    fn zonename(&self) -> String {
        format!("{ZONE_PREFIX}{}", self.name)
    }

    /// The zone's LAN VNIC, created in the global zone and handed over.
    fn vnic(&self) -> String {
        format!("voxel_{}0", self.name)
    }

    fn base(&self) -> Result<Dataset> {
        Dataset::new(format!("{}/{ZONES_DATASET}/{}", self.pool, self.name))
    }

    /// The zonepath's dataset, which zoneadm creates on install. It holds
    /// only the disposable zone root.
    fn zonepath_dataset(&self) -> Result<Dataset> {
        Dataset::new(format!("{}/zone", self.base()?.as_str()))
    }

    fn falcon_dataset(&self) -> String {
        format!("{}/{ZONES_DATASET}/{}/falcon", self.pool, self.name)
    }

    /// The base dataset's mountpoint, where zone/, work/ and the VNIC
    /// identity live.
    fn base_dir(&self) -> Result<Utf8PathBuf> {
        let base = self.base()?;
        let mp = out(
            "zfs",
            &["get", "-H", "-o", "value", "mountpoint", base.as_str()],
        )
        .with_context(|| format!("mountpoint of {}", base.as_str()))?;
        let mp = mp.trim();
        if !mp.starts_with('/') {
            bail!("{} is not mounted (mountpoint {mp})", base.as_str());
        }
        Ok(Utf8PathBuf::from(mp))
    }

    fn state(&self) -> Option<String> {
        let line =
            out("zoneadm", &["-z", &self.zonename(), "list", "-p"]).ok()?;
        line.trim().split(':').nth(2).map(str::to_string)
    }

    fn zonecfg(&self, base: &Utf8Path) -> String {
        let ds = self.falcon_dataset();
        format!(
            "create -b\n\
             set brand={BRAND}\n\
             set zonepath={base}/zone\n\
             set ip-type=exclusive\n\
             set autoboot=false\n\
             set limitpriv=default,sys_dl_config\n\
             add net\nset physical={vnic}\nend\n\
             add fs\nset dir={ZONE_WORKDIR}\nset special={base}/work\nset type=lofs\nend\n\
             add dataset\nset name={ds}\nend\n\
             add device\nset match=/dev/vmmctl\nend\n\
             add device\nset match=/dev/vmm/*\nend\n\
             add device\nset match=/dev/viona\nend\n\
             add device\nset match=/dev/zvol/dsk/{ds}/*\nend\n\
             add device\nset match=/dev/zvol/rdsk/{ds}/*\nend\n\
             commit\n",
            vnic = self.vnic(),
        )
    }

    /// Bring the zone up from whatever is left of it: datasets, VNIC, zone
    /// configuration, install, boot, then the per-boot setup.
    pub(crate) fn up(
        &self,
        link: Option<&str>,
        keys: Option<&Utf8Path>,
    ) -> Result<()> {
        require_global_root()?;
        if !Utf8Path::new("/usr/lib/brand").join(BRAND).is_dir() {
            bail!(
                "this host has no {BRAND} zone brand (pkg system/zones/brand/{BRAND})"
            );
        }
        check_vmm_zone_limit();
        let zone = self.zonename();

        let base = self.base()?;
        if !zfs::exists(&base) {
            run("zfs", &["create", "-p", base.as_str()])?;
        }
        let ds = self.falcon_dataset();
        if !zfs::zfs_exists(&ds) {
            run("zfs", &["create", "-o", "mountpoint=none", &ds])?;
        }
        let dir = self.base_dir()?;
        fs::create_dir_all(dir.join("work/.zone"))?;
        run("chmod", &["700", dir.as_str()])?;
        self.stage_keys(&dir, keys)?;

        self.ensure_vnic(&dir, link)?;

        if self.state().is_none() {
            let cfg = dir.join("zonecfg");
            fs::write(&cfg, self.zonecfg(&dir))?;
            run("zonecfg", &["-z", &zone, "-f", cfg.as_str()])?;
        }
        if self.state().as_deref() == Some("incomplete") {
            run("zoneadm", &["-z", &zone, "uninstall", "-F"])?;
        }
        if self.state().as_deref() == Some("configured") {
            // A zone running when the host went down leaves its old root
            // behind, and the brand will not install over it.
            zfs::destroy_dataset_if_present(&self.zonepath_dataset()?)?;
            eprintln!("[voxel] installing zone {zone}");
            run("zoneadm", &["-z", &zone, "install"])?;
        }
        if self.state().as_deref() == Some("installed") {
            eprintln!("[voxel] booting zone {zone}");
            run("zoneadm", &["-z", &zone, "boot"])?;
        }
        self.wait_multi_user()?;

        let root = dir.join("zone/root");
        for f in GZ_TOOLS {
            let dst = root.join(f.trim_start_matches('/'));
            if Utf8Path::new(f).exists() && !dst.exists() {
                fs::copy(f, &dst)
                    .with_context(|| format!("copy {f} into {zone}"))?;
            }
        }
        // The zone's baseline has its own nsswitch.conf, files only.
        for f in GZ_FILES {
            if Utf8Path::new(f).exists() {
                let dst = root.join(f.trim_start_matches('/'));
                fs::copy(f, &dst)
                    .with_context(|| format!("copy {f} into {zone}"))?;
            }
        }
        self.install_voxel(&dir)?;
        self.zlogin_script(&self.boot_script())?;

        let addr = self.address().unwrap_or_else(|| "no address".into());
        println!("[voxel] zone {zone} is up at {addr}");
        if let Some(ip) = addr.split('/').next().filter(|_| addr.contains('/'))
        {
            println!("  ssh root@{ip}      (or: zlogin {zone})");
        }
        println!(
            "  then, in the zone: voxel heading <omicron sha> engage\n\
             The rack's external network is private to the zone; reach it \
             from there."
        );
        Ok(())
    }

    /// The authorized keys the zone's root accepts, kept in the workdir.
    /// `--authorized-keys` replaces them; otherwise the first `up` takes the
    /// invoking user's, then root's.
    fn stage_keys(
        &self,
        dir: &Utf8Path,
        keys: Option<&Utf8Path>,
    ) -> Result<()> {
        let dst = dir.join("work/.zone/authorized_keys");
        let src = match keys {
            Some(k) => Some(k.to_path_buf()),
            None if dst.exists() => None,
            None => [std::env::var("HOME").ok(), Some("/root".into())]
                .into_iter()
                .flatten()
                .map(|h| Utf8PathBuf::from(h).join(".ssh/authorized_keys"))
                .find(|p| p.is_file()),
        };
        match src {
            Some(src) => {
                fs::copy(&src, &dst).with_context(|| format!("copy {src}"))?;
            }
            None if !dst.exists() => eprintln!(
                "[voxel] no authorized_keys to give the zone (pass \
                 --authorized-keys); zlogin {} still works",
                self.zonename()
            ),
            None => {}
        }
        Ok(())
    }

    /// Create the LAN VNIC, reusing the MAC it had before so the zone's DHCP
    /// lease, and so its address, survive a host reboot.
    fn ensure_vnic(&self, dir: &Utf8Path, link: Option<&str>) -> Result<()> {
        let vnic = self.vnic();
        if !ok("dladm", &["show-vnic", &vnic]) {
            let link = match link {
                Some(l) => l.to_string(),
                None => default_uplink()?,
            };
            let mac_file = dir.join("mac");
            let mut args = vec!["create-vnic", "-t", "-l", &link];
            let mac = fs::read_to_string(&mac_file).ok();
            if let Some(m) = mac.as_deref().map(str::trim) {
                args.extend(["-m", m]);
            }
            args.push(&vnic);
            run("dladm", &args)?;
        }
        let mac_file = dir.join("mac");
        if !mac_file.exists() {
            let mac =
                out("dladm", &["show-vnic", "-p", "-o", "macaddress", &vnic])?;
            fs::write(&mac_file, mac.trim())?;
        }
        Ok(())
    }

    fn wait_multi_user(&self) -> Result<()> {
        let zone = self.zonename();
        let start = Instant::now();
        loop {
            let st = out(
                "zlogin",
                &[&zone, "svcs", "-Ho", "state", "milestone/multi-user"],
            )
            .unwrap_or_default();
            if st.trim() == "online" {
                return Ok(());
            }
            if start.elapsed() > BOOT_WAIT {
                bail!("zone {zone} did not reach multi-user in {BOOT_WAIT:?}");
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    /// Stage this voxel into the zone's workdir with a config for running in
    /// the zone. An existing install or config is left as it is.
    fn install_voxel(&self, dir: &Utf8Path) -> Result<()> {
        let root = dir.join("work/.voxel");
        let bin = root.join("bin");
        fs::create_dir_all(&bin)?;
        let exe = Utf8PathBuf::try_from(std::env::current_exe()?)
            .context("non-utf8 voxel path")?;
        let here = exe.parent().context("the voxel binary has a parent dir")?;
        for f in BUNDLE {
            let dst = bin.join(f);
            if dst.exists() {
                continue;
            }
            let src = match *f {
                "voxel" => Some(exe.clone()),
                "voxel-init" => crate::imagebuild::find_voxel_init(
                    &crate::imagebuild::SLED_INIT,
                )
                .ok(),
                "voxel-init-linux" => crate::imagebuild::find_voxel_init(
                    &crate::imagebuild::ROUTER_INIT,
                )
                .ok(),
                _ => Some(here.join(f)).filter(|p| p.exists()),
            };
            match src {
                Some(src) => {
                    fs::copy(&src, &dst)
                        .with_context(|| format!("stage {src}"))?;
                }
                None => eprintln!(
                    "[voxel] no {f} next to {exe} to stage into the zone"
                ),
            }
        }

        let in_zone = Utf8Path::new(ZONE_WORKDIR).join(".voxel");
        let config = root.join("voxel.toml");
        if !config.exists() {
            let mut cfg = VoxelConfig::default();
            cfg.falcon.dataset = Some(self.falcon_dataset());
            cfg.falcon.workdir = Some(in_zone.to_string());
            cfg.falcon.build_root = Some(in_zone.join("builds").to_string());
            if bin.join("sp-emu").exists() {
                cfg.sp.emu_bin = Some(in_zone.join("bin/sp-emu").to_string());
            }
            cfg.external.mode = ExternalMode::Isolated;
            cfg.external.uplink = Some(self.vnic());
            fs::write(&config, cfg.to_toml())?;
        }
        fs::write(
            root.join("env"),
            format!(
                "# Source this file to use the voxel in {in_zone}.\n\
                 export PATH=\"{in_zone}/bin:$PATH\"\n\
                 export VOXEL_CONFIG=\"{in_zone}/voxel.toml\"\n"
            ),
        )?;
        Ok(())
    }

    /// Per-boot setup inside the zone. The zone root is fresh after every
    /// install, so this runs on every `up`.
    fn boot_script(&self) -> String {
        format!(
            r#"set -eu
z={ZONE_WORKDIR}/.zone
mkdir -p -m 700 $z/ssh
# Keep the first host keys generated, so the zone's ssh identity persists.
if [ -f $z/ssh/ssh_host_ed25519_key ]; then
    cp -p $z/ssh/ssh_host_*_key $z/ssh/ssh_host_*_key.pub /etc/ssh/
else
    cp -p /etc/ssh/ssh_host_*_key /etc/ssh/ssh_host_*_key.pub $z/ssh/
fi
if [ -f $z/authorized_keys ]; then
    mkdir -p -m 700 /root/.ssh
    cp $z/authorized_keys /root/.ssh/authorized_keys
    chmod 600 /root/.ssh/authorized_keys
fi
sed -i 's/^PermitRootLogin no/PermitRootLogin prohibit-password/' /etc/ssh/sshd_config
# Synchronously, so ssh answers once up returns.
svcadm disable -s ssh
svcadm enable -s ssh
grep -q '{ZONE_WORKDIR}/.voxel/env' /root/.profile 2>/dev/null ||
    printf '%s\n' '[ -f {ZONE_WORKDIR}/.voxel/env ] && . {ZONE_WORKDIR}/.voxel/env' \
        'cd {ZONE_WORKDIR}' >> /root/.profile
ipadm show-addr {vnic}/dhcp >/dev/null 2>&1 ||
    ipadm create-addr -t -T dhcp -w 60 {vnic}/dhcp
"#,
            vnic = self.vnic()
        )
    }

    /// voxel's build root in the zone, as a path in the global zone.
    pub(crate) fn build_root(&self) -> Result<Utf8PathBuf> {
        Ok(self.base_dir()?.join("work/.voxel/image-build"))
    }

    pub(crate) fn has_image(&self, image: &str) -> bool {
        zfs::zfs_exists(&format!("{}/img/{image}", self.falcon_dataset()))
    }

    /// Copy `src` to `name` in the zone's workdir, unless it is there already.
    /// Returns its path in the zone.
    pub(crate) fn add_file(
        &self,
        src: &Utf8Path,
        name: &str,
    ) -> Result<Utf8PathBuf> {
        let dst = self.base_dir()?.join("work").join(name);
        if !dst.exists() {
            let partial = Utf8PathBuf::from(format!("{dst}.partial"));
            fs::copy(src, &partial)
                .with_context(|| format!("copy {src} to {partial}"))?;
            fs::rename(&partial, &dst)
                .with_context(|| format!("rename {partial} to {dst}"))?;
        }
        Ok(Utf8Path::new(ZONE_WORKDIR).join(name))
    }

    /// Run the zone's voxel. `args` hold no shell metacharacters.
    pub(crate) fn voxel(&self, args: &[&str]) -> Result<()> {
        let dir = self.base_dir()?.join("work/.voxel/bin/voxel");
        let exe = std::env::current_exe()?;
        if fs::read(&dir).ok() != fs::read(&exe).ok() {
            eprintln!(
                "[voxel] note: {self} has a different voxel than this one; \
                 to update it, remove {ZONE_WORKDIR}/.voxel/bin in the zone \
                 and run this again"
            );
        }
        self.zlogin_script(&format!(
            "set -eu\n. {ZONE_WORKDIR}/.voxel/env\n\
             exec voxel {} < /dev/null\n",
            args.join(" ")
        ))
    }

    fn zlogin_script(&self, script: &str) -> Result<()> {
        let zone = self.zonename();
        let mut child = Command::new("zlogin")
            .args([zone.as_str(), "bash", "-s"])
            .stdin(Stdio::piped())
            .spawn()
            .context("spawn zlogin")?;
        child
            .stdin
            .take()
            .expect("stdin piped")
            .write_all(script.as_bytes())?;
        let st = child.wait()?;
        if !st.success() {
            bail!("a command in zone {zone} failed ({st})");
        }
        Ok(())
    }

    /// Stop the zone's VMs and delete the links made in it, all but its
    /// LAN VNIC. A halt deletes the zone's transient links itself, but
    /// zoneadmd does not know how to delete a simnet, and falcon puts one
    /// under every VNIC. Any left would leave the zone stuck in the down
    /// state.
    fn clear_links(&self) -> Result<()> {
        self.zlogin_script(&format!(
            r#"set -u
pkill propolis-server
i=0
while pgrep propolis-server >/dev/null && [ $i -lt 60 ]; do sleep 1; i=$((i + 1)); done
for ifn in $(ipadm show-if -p -o ifname); do
    case "$ifn" in lo0|{vnic}) ;; *) ipadm delete-if "$ifn" ;; esac
done
# A VM's VNIC stays busy for a moment after its propolis exits.
for class in vnic simnet etherstub; do
    for l in $(dladm show-link -p -o link,class | awk -F: -v c=$class '$2 == c {{ print $1 }}'); do
        [ "$l" = {vnic} ] && continue
        i=0
        # Deleting one of two connected simnets works but reports failure, so
        # check for the link itself.
        until dladm delete-$class "$l" 2>/dev/null ||
            ! dladm show-link "$l" >/dev/null 2>&1; do
            i=$((i + 1))
            [ $i -lt 10 ] || {{ echo "cannot delete $class $l" >&2; break; }}
            sleep 1
        done
    done
done
exit 0
"#,
            vnic = self.vnic()
        ))
    }

    /// The zone's LAN address, while it is running.
    fn address(&self) -> Option<String> {
        let obj = format!("{}/dhcp", self.vnic());
        out(
            "zlogin",
            &[&self.zonename(), "ipadm", "show-addr", "-p", "-o", "addr", &obj],
        )
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    }

    /// Halt and remove the zone and its VNIC, keeping its datasets. A rack
    /// running in it dies with it, so that takes `force`.
    pub(crate) fn down(&self, force: bool) -> Result<()> {
        require_global_root()?;
        let zone = self.zonename();
        if self.state().as_deref() == Some("running") {
            let vms = out("pgrep", &["-z", &zone, "propolis-server"])
                .unwrap_or_default();
            if !vms.trim().is_empty() && !force {
                bail!(
                    "zone {zone} is running VMs; destroy its rack first \
                     (voxel destroy, in the zone) or pass --force"
                );
            }
            self.clear_links()?;
            run("zoneadm", &["-z", &zone, "halt"])?;
        }
        if matches!(self.state().as_deref(), Some("installed" | "incomplete")) {
            run("zoneadm", &["-z", &zone, "uninstall", "-F"])?;
        }
        if self.state().is_some() {
            run("zonecfg", &["-z", &zone, "delete", "-F"])?;
        }
        let vnic = self.vnic();
        if ok("dladm", &["show-vnic", &vnic]) {
            run("dladm", &["delete-vnic", &vnic])?;
        }
        println!("[voxel] zone {zone} is down; its datasets remain");
        Ok(())
    }

    /// `down`, then destroy the zone's datasets: its images, disks and
    /// workdir.
    pub(crate) fn destroy(&self, force: bool, yes: bool) -> Result<()> {
        let base = self.base()?;
        if !yes
            && !crate::util::confirm(&format!(
                "destroy zone {} and everything in {}?",
                self.zonename(),
                base.as_str()
            ))
        {
            bail!("aborted");
        }
        self.down(force)?;
        zfs::destroy_dataset_if_present(&base)?;
        println!("[voxel] destroyed {}", base.as_str());
        Ok(())
    }

    pub(crate) fn login(&self) -> Result<()> {
        let st = Command::new("zlogin").arg(self.zonename()).status()?;
        if !st.success() {
            bail!("zlogin {} failed ({st})", self.zonename());
        }
        Ok(())
    }
}

impl std::fmt::Display for Zone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "zone {}", self.zonename())
    }
}

/// Every topology zone on the host: its configured zones, plus the ones whose
/// datasets remain with no zone (after a reboot or `down`).
pub(crate) fn list(pool: &str) -> Result<()> {
    let mut names: Vec<String> = out("zoneadm", &["list", "-cp"])?
        .lines()
        .filter_map(|l| l.split(':').nth(1))
        .filter_map(|z| z.strip_prefix(ZONE_PREFIX))
        .map(str::to_string)
        .collect();
    let parent = format!("{pool}/{ZONES_DATASET}");
    if zfs::zfs_exists(&parent) {
        let children =
            out("zfs", &["list", "-H", "-d", "1", "-o", "name", &parent])?;
        for n in children
            .lines()
            .filter_map(|l| l.strip_prefix(&format!("{parent}/")))
        {
            if !names.iter().any(|x| x == n) {
                names.push(n.to_string());
            }
        }
    }
    names.sort();
    println!("{:<18} {:<12} ADDRESS", "NAME", "STATE");
    for n in names {
        let Ok(z) = Zone::new(&n, pool) else { continue };
        let state = z.state().unwrap_or_else(|| "down".into());
        let addr = (state == "running")
            .then(|| z.address())
            .flatten()
            .unwrap_or_default();
        println!("{n:<18} {state:<12} {addr}");
    }
    Ok(())
}

/// The pool topology zones go in: the host's own falcon dataset's.
pub(crate) fn default_pool() -> String {
    let ds = crate::image::falcon_dataset();
    ds.split('/').next().unwrap_or("rpool").to_string()
}

fn require_global_root() -> Result<()> {
    if out("zonename", &[]).map(|z| z.trim() != "global").unwrap_or(true) {
        bail!("voxel zone runs in the global zone");
    }
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        bail!(
            "voxel zone manages zones and datasets; run it as root (pfexec voxel zone ...)"
        );
    }
    Ok(())
}

/// The link carrying the host's default route, or the link under it when
/// that is itself a VNIC (a VNIC cannot sit on another).
fn default_uplink() -> Result<String> {
    let route = out(crate::net::ROUTE, &["-n", "get", "default"])
        .context("read the host's default route")?;
    let iface = route
        .lines()
        .find_map(|l| l.trim().strip_prefix("interface:"))
        .map(|s| s.trim().to_string())
        .context("no default route: pass --link")?;
    match out("dladm", &["show-vnic", "-p", "-o", "over", &iface]) {
        Ok(over) if !over.trim().is_empty() => Ok(over.trim().to_string()),
        _ => Ok(iface),
    }
}

/// The vmm driver allows one VM per non-global zone unless the host lifts
/// that with `vmm_zone_single_vm`. A rack needs many, so say so up front.
fn check_vmm_zone_limit() {
    let v = mdb_k("vmm`vmm_zone_single_vm/D");
    let value = v
        .as_deref()
        .and_then(|s| s.lines().last())
        .and_then(|l| l.split_whitespace().last());
    match value {
        Some("0") => {}
        Some(_) => eprintln!(
            "[voxel] warning: vmm_zone_single_vm is set, so the zone can run \
             only one VM; add `set vmm:vmm_zone_single_vm = 0` to /etc/system \
             and reboot"
        ),
        None => eprintln!(
            "[voxel] warning: this kernel's vmm allows one VM per zone (it has \
             no vmm_zone_single_vm tunable); a rack will not boot in the zone"
        ),
    }
}

fn mdb_k(cmd: &str) -> Option<String> {
    let mut child = Command::new("mdb")
        .arg("-k")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(format!("{cmd}\n").as_bytes()).ok()?;
    let o = child.wait_with_output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn ok(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn out(cmd: &str, args: &[&str]) -> Result<String> {
    let o = Command::new(cmd)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("run {cmd}"))?;
    if !o.status.success() {
        bail!("{cmd} {} failed ({})", args.join(" "), o.status);
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let st = Command::new(cmd)
        .args(args)
        .status()
        .with_context(|| format!("run {cmd}"))?;
    if !st.success() {
        bail!("{cmd} {} failed ({st})", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let z = Zone::new("rack2", "fpool").unwrap();
        assert_eq!(z.zonename(), "voxel-rack2");
        assert_eq!(z.vnic(), "voxel_rack20");
        assert_eq!(z.falcon_dataset(), "fpool/voxel-zones/rack2/falcon");
        assert_eq!(z.base().unwrap().as_str(), "fpool/voxel-zones/rack2");
        assert_eq!(
            z.zonepath_dataset().unwrap().as_str(),
            "fpool/voxel-zones/rack2/zone"
        );
        for bad in ["", "Rack", "2rack", "a-b", "a/b", "abcdefghijklmnopq"] {
            assert!(Zone::new(bad, "fpool").is_err(), "{bad:?}");
        }
        assert!(Zone::new("a", "fpool/x").is_err());
    }

    #[test]
    fn zonecfg_delegates_the_falcon_dataset() {
        let z = Zone::new("t", "fpool").unwrap();
        let c = z.zonecfg(Utf8Path::new("/fpool/voxel-zones/t"));
        assert!(c.contains("set zonepath=/fpool/voxel-zones/t/zone\n"));
        assert!(c.contains("set special=/fpool/voxel-zones/t/work\n"));
        assert!(c.contains(
            "add dataset\nset name=fpool/voxel-zones/t/falcon\nend\n"
        ));
        assert!(c.contains(
            "set match=/dev/zvol/rdsk/fpool/voxel-zones/t/falcon/*\n"
        ));
        assert!(c.contains("set physical=voxel_t0\n"));
    }
}
