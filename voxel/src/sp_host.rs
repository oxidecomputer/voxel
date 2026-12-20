// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The emulated SP fleet, run on the falcon host.
//!
//! `--emu` runs one sp-emu process per board for the whole rack here, rather
//! than a private copy inside each switch zone. Both switch zones reach the same
//! flash over the rack's SP network, so a stateful update cannot start against
//! one copy and then be polled against another, and the SPs outlive the sled
//! reboots they cause.
//!
//! Everything is scoped by rack: the SMF instance names, the fleet address, and
//! the staged state all carry the rack index, so tearing one rack down leaves a
//! co-resident rack running.

use anyhow::{Context, anyhow, bail};
use camino::Utf8Path;
use indicatif::{ProgressBar, ProgressStyle};
use std::future::Future;
use std::net::Ipv6Addr;
use std::process::{Command, Stdio};
use std::time::Duration;

/// SMF service backing the fleet; one instance per SP per rack.
const SVC: &str = "svc:/oxide/voxel-sp-emu";
/// Where each rack's manifest is written for import.
const MANIFEST_DIR: &str = "/var/svc/manifest/site";
/// How long to keep retrying a losing import before giving up.
const IMPORT_WAIT_S: u32 = 60;

/// The sp-emu board an SP runs, which selects its staged hubris archive.
fn board_of(sp: &voxel_config::sp::Sp) -> &'static str {
    match sp.role {
        voxel_config::sp::SpRole::Sidecar => "sidecar",
        voxel_config::sp::SpRole::Gimlet(_) => "gimlet",
    }
}

/// A rack's SMF instance name for an SP. It carries the rack so a second rack's
/// fleet cannot collide with the first on the shared host.
fn instance(rack: usize, port: u16) -> String {
    format!("r{rack}sp{port}")
}

/// The addrobj holding a rack's fleet address.
fn addrobj(rack: usize) -> String {
    format!("spr{rack}")
}

/// A rack's manifest path.
fn manifest_path(rack: usize) -> String {
    format!("{MANIFEST_DIR}/voxel-sp-emu-r{rack}.xml")
}

/// Run a read-only probe (true when it exits 0).
pub(crate) fn probe(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Capture a read-only probe's stdout (`None` on spawn failure or non-zero exit).
fn probe_out(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run a mutating host command as root.
pub(crate) fn run(args: &[&str]) -> anyhow::Result<()> {
    let cmd = format!("{} {}", crate::util::AS_ROOT, args.join(" "));
    let st = Command::new(crate::util::AS_ROOT)
        .args(args)
        .status()
        .with_context(|| format!("spawn {cmd}"))?;
    if !st.success() {
        bail!("{cmd} failed ({st})");
    }
    Ok(())
}

/// The files in an SP's state directory that hold the emulated RoT's flash.
/// sp-emu writes the flash contents, a map of the erased pages, and a record
/// of the hubris archive that each flash region was written from.
const ROT_FLASH_FILES: [&str; 3] =
    ["sp-rot-flash.bin", "sp-rot-flash.bin.erased", "sp-rot-flash.bin.nv"];

/// The file name of the RoT slot B image in a fleet directory. Launch stages
/// the file when the firmware directory has a slot B image.
pub(crate) const ROT_B_IMAGE: &str = "rot-b.image";

/// Returns the environment variables that one SP's sp-emu is started with.
///
/// sp-emu serves the SP to switch0's MGS on the `SP_EMU_BRIDGE` port, and to
/// switch1's MGS on the next port. `mgs::switch_config` writes the same two
/// ports into the configs for the two switch slots. The host power bridge
/// listens on the port after those two. `SP_EMU_WALL_TICK` paces the SP's
/// clock by the wall clock. `SP_EMU_IDLE_MS` is the idle throttle period.
fn sp_env(
    dir: &Utf8Path,
    addr: &str,
    rot: bool,
    sp: &voxel_config::sp::Sp,
    ignition: &str,
) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("SP_EMU_STATE_DIR", format!("{dir}/state/{}", sp.base_port)),
        ("SP_EMU_BOARD", board_of(sp).to_string()),
        ("SP_EMU_BRIDGE", format!("[{addr}]:{}", sp.base_port)),
        ("SP_EMU_VPD_SERIAL", sp.serial.to_string()),
        ("SP_EMU_NO_DEBUG", "1".to_string()),
        ("SP_EMU_HOST_POWER", format!("[{addr}]:{}", sp.power_port())),
        ("SP_EMU_IDLE_MS", "1".to_string()),
        ("SP_EMU_WALL_TICK", "400000".to_string()),
    ];
    if sp.role == voxel_config::sp::SpRole::Sidecar {
        env.push(("SP_EMU_IGNITION", ignition.to_string()));
    }
    if let Some(part) = &sp.part_number {
        env.push(("SP_EMU_VPD_PART", part.to_string()));
    }
    if rot {
        env.push(("SP_EMU_ROT_FLASH", format!("{dir}/rot.image")));
        if dir.join(ROT_B_IMAGE).exists() {
            env.push(("SP_EMU_ROT_IMAGE_B", format!("{dir}/{ROT_B_IMAGE}")));
        }
        if dir.join("bootleby.zip").exists() {
            env.push(("SP_EMU_ROT_BOOTLEBY", format!("{dir}/bootleby.zip")));
        } else {
            env.push(("SP_EMU_ROT_NO_BOOTLEBY", "1".to_string()));
        }
    }
    env
}

/// The ignition table every sidecar SP is given.
fn ignition_table(fleet: &[&voxel_config::sp::Sp]) -> String {
    let entries: Vec<String> =
        fleet.iter().map(|sp| sp.ignition_entry()).collect();
    entries.join(",")
}

/// The SMF manifest for one rack's fleet. Each SP runs `sp-emu run a 0` in the
/// foreground so startd's contract owns it (restart on crash, reboot safe).
fn manifest(
    rack: usize,
    dir: &Utf8Path,
    addr: &str,
    rot: bool,
    fleet: &[&voxel_config::sp::Sp],
) -> String {
    let mut s = format!(
        "<?xml version=\"1.0\"?>\n\
         <!DOCTYPE service_bundle SYSTEM \"/usr/share/lib/xml/dtd/service_bundle.dtd.1\">\n\
         <service_bundle type=\"manifest\" name=\"voxel-sp-emu-r{rack}\">\n\
         <service name=\"oxide/voxel-sp-emu\" type=\"service\" version=\"1\">\n\
         \x20 <dependency name=\"multi_user\" grouping=\"require_all\" restart_on=\"none\" type=\"service\">\n\
         \x20   <service_fmri value=\"svc:/milestone/multi-user:default\"/>\n\
         \x20 </dependency>\n"
    );
    let ignition = ignition_table(fleet);
    for sp in fleet {
        let inst = instance(rack, sp.base_port);
        let state = format!("{dir}/state/{}", sp.base_port);
        // working_directory keeps sp-emu's cwd-relative RoT archive extraction
        // inside this instance's state dir instead of scattering it at /.
        s.push_str(&format!(
            "  <instance name=\"{inst}\" enabled=\"true\">\n\
             \x20   <exec_method type=\"method\" name=\"start\" exec=\"{dir}/sp-emu run a 0\" timeout_seconds=\"0\">\n\
             \x20     <method_context working_directory=\"{state}\">\n\
             \x20       <method_environment>\n"
        ));
        for (k, v) in sp_env(dir, addr, rot, sp, &ignition) {
            s.push_str(&format!(
                "            <envvar name=\"{k}\" value=\"{v}\"/>\n"
            ));
        }
        s.push_str(
            "          </method_environment>\n\
             \x20     </method_context>\n\
             \x20   </exec_method>\n\
             \x20   <exec_method type=\"method\" name=\"stop\" exec=\":kill\" timeout_seconds=\"30\"/>\n\
             \x20   <property_group name=\"startd\" type=\"framework\">\n\
             \x20     <propval name=\"duration\" type=\"astring\" value=\"child\"/>\n\
             \x20   </property_group>\n\
             \x20 </instance>\n",
        );
    }
    s.push_str("</service>\n</service_bundle>\n");
    s
}

// --- systemd, the Linux host's counterpart to SMF ----------------------------

/// Where transient units are written. They do not outlive a host reboot.
const UNIT_DIR: &str = "/run/systemd/system";

/// One SP's systemd unit.
fn unit(rack: usize, port: u16) -> String {
    format!("voxel-sp-emu-{}.service", instance(rack, port))
}

/// The file holding one SP's environment, one NAME=value per line.
fn env_file(rack: usize, port: u16) -> camino::Utf8PathBuf {
    fleet_dir(rack).join("state").join(format!("{port}.env"))
}

/// Write a root-owned file by way of a temp file.
fn install_file(dest: &str, body: &str) -> anyhow::Result<()> {
    let name = dest.rsplit('/').next().unwrap_or(dest);
    // The pid keeps two deployments from writing the one temp file.
    let pid = std::process::id();
    let tmp = crate::util::temp_dir().join(format!("voxel-{pid}-{name}"));
    std::fs::write(&tmp, body).with_context(|| format!("write {tmp}"))?;
    let copied = run(&["cp", tmp.as_str(), dest]);
    let _ = std::fs::remove_file(&tmp);
    copied
}

/// Install a systemd unit and start it. A unit already running is restarted.
pub(crate) fn install_unit(name: &str, body: &str) -> anyhow::Result<()> {
    install_file(&format!("{UNIT_DIR}/{name}"), body)?;
    run(&["systemctl", "daemon-reload"])?;
    run(&["systemctl", "restart", name])
}

/// Stop and delete the systemd units whose names start with a prefix.
pub(crate) fn remove_units(prefix: &str) {
    for name in units(prefix) {
        probe(crate::util::AS_ROOT, &["systemctl", "stop", &name]);
        probe(
            crate::util::AS_ROOT,
            &["rm", "-f", &format!("{UNIT_DIR}/{name}")],
        );
    }
    probe(crate::util::AS_ROOT, &["systemctl", "daemon-reload"]);
}

/// The installed systemd units whose names start with a prefix.
fn units(prefix: &str) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(UNIT_DIR) else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with(prefix) && n.ends_with(".service"))
        .collect()
}

/// A unit named with the prefix which another deployment installed, if
/// there is one. Unit names say which rack and not which deployment, so each
/// unit has `ours`, a line naming its deployment's workdir, to tell by.
pub(crate) fn foreign_unit(prefix: &str, ours: &str) -> Option<String> {
    units(prefix).into_iter().find(|name| {
        std::fs::read_to_string(format!("{UNIT_DIR}/{name}"))
            .is_ok_and(|body| !body.contains(ours))
    })
}

/// A value fit to write into a unit file as it is. systemd would split or
/// expand one which has whitespace or a character it gives a meaning to.
pub(crate) fn unit_value<'a>(
    what: &str,
    value: &'a str,
) -> anyhow::Result<&'a str> {
    let special = |c: char| c.is_whitespace() || "%$\"'\\".contains(c);
    if value.contains(special) {
        bail!(
            "{what} {value:?} cannot go in a systemd unit: it has whitespace \
             or one of % $ \" ' \\"
        );
    }
    Ok(value)
}

/// The line of an SP's unit which names its deployment's fleet directory.
fn unit_exec(dir: &Utf8Path) -> String {
    format!("ExecStart={dir}/sp-emu run a 0\n")
}

/// The systemd unit for one SP. The operator commands rewrite its
/// environment file.
fn unit_body(rack: usize, dir: &Utf8Path, port: u16) -> anyhow::Result<String> {
    unit_value("the SP fleet directory", dir.as_str())?;
    Ok(format!(
        "[Unit]\n\
         Description=voxel sp-emu {inst}\n\
         [Service]\n\
         {exec}\
         WorkingDirectory={dir}/state/{port}\n\
         EnvironmentFile={env}\n\
         Restart=always\n\
         RestartSec=1\n",
        inst = instance(rack, port),
        exec = unit_exec(dir),
        env = env_file(rack, port),
    ))
}

/// Whether `link` already carries an IPv6 link-local. Without one, ipadm
/// rejects a global v6 address on that link.
fn has_link_local(link: &str) -> bool {
    let Some(out) =
        probe_out("ipadm", &["show-addr", "-p", "-o", "addrobj,addr"])
    else {
        return false;
    };
    let prefix = format!("{link}/");
    out.lines().any(|l| l.starts_with(&prefix) && l.contains("fe80"))
}

/// Import a manifest until every instance it declares exists. svccfg can fail
/// with "changed unexpectedly" after importing the service but no instances.
pub(crate) fn import_manifest(
    path: &str,
    fmris: &[String],
) -> anyhow::Result<()> {
    let mut waited = 0;
    loop {
        let imported = run(&["svccfg", "import", path]).is_ok()
            && fmris.iter().all(|f| probe("svcs", &["-H", f]));
        if imported {
            return Ok(());
        }
        if waited >= IMPORT_WAIT_S {
            bail!("svccfg import {path}: instances missing after {waited}s");
        }
        std::thread::sleep(Duration::from_secs(2));
        waited += 2;
    }
}

// --- the running fleet, for the operator commands ---------------------------

/// A rack's staged fleet directory: the sp-emu binary, the hubris archives, the
/// RoT image and each SP's flashed state. ABSOLUTE, because these paths are
/// handed to sp-emu through its SMF environment and it resolves a relative one
/// against its own working directory, not voxel's.
pub(crate) fn fleet_dir(rack: usize) -> camino::Utf8PathBuf {
    let rel = crate::topo::sp_fleet_dir(rack).join("sp-emu");
    if let Ok(abs) = rel.canonicalize_utf8() {
        return abs;
    }
    // Not staged yet (pre-launch): absolutize against the workdir voxel
    // anchored to, so the answer is still one sp-emu could use.
    match std::env::current_dir()
        .ok()
        .and_then(|d| camino::Utf8PathBuf::from_path_buf(d).ok())
    {
        Some(cwd) => cwd.join(rel.strip_prefix("./").unwrap_or(&rel)),
        None => rel,
    }
}

/// The repo's pins.toml, embedded so a shipped voxel binary carries its own
/// pins. Each entry names a buildomat-published binary and the rev to fetch.
const PINS: &str = include_str!("../../pins.toml");

/// One pins.toml entry.
struct Pin {
    repo: String,
    /// The series which has the build for this host, if one is published.
    series: Option<String>,
    rev: String,
    artifact: String,
}

/// Look up one entry of the embedded pins.toml.
fn pin(name: &str) -> anyhow::Result<Pin> {
    let doc: toml::Table = PINS.parse().context("parse embedded pins.toml")?;
    let entry = doc
        .get(name)
        .and_then(|v| v.as_table())
        .with_context(|| format!("pins.toml has no [{name}]"))?;
    let field = |key: &str| -> anyhow::Result<String> {
        entry
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .with_context(|| format!("pins.toml [{name}] missing {key}"))
    };
    let series = entry
        .get("series")
        .and_then(|v| v.as_table())
        .with_context(|| format!("pins.toml [{name}] missing series"))?;
    let host = if cfg!(target_os = "linux") { "linux" } else { "illumos" };
    let p = Pin {
        repo: field("repo")?,
        series: series.get(host).and_then(|v| v.as_str()).map(str::to_string),
        rev: field("rev")?,
        artifact: field("artifact")?,
    };
    if p.rev.len() != 40 || !p.rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("pins.toml [{name}] rev is not a full git sha: {}", p.rev);
    }
    Ok(p)
}

/// The sp-emu to run the fleet with: [sp].emu_bin, else the sp-emu next to
/// the voxel binary, else sp-emu on PATH, else the pinned buildomat build,
/// fetched once into ~/.cache/voxel.
pub(crate) fn ensure_emu_bin(
    cfg: &voxel_config::VoxelConfig,
) -> anyhow::Result<camino::Utf8PathBuf> {
    resolve_bin(cfg.sp.emu_bin.as_deref(), "emu_bin", "sp-emu")
}

/// The faux-mgs for the operator sp commands: [sp].faux_mgs, else the
/// faux-mgs next to the voxel binary, else faux-mgs on PATH, else the pinned
/// buildomat build (published gzipped).
pub(crate) fn ensure_faux_mgs(
    cfg: &voxel_config::VoxelConfig,
) -> anyhow::Result<camino::Utf8PathBuf> {
    resolve_bin(cfg.sp.faux_mgs.as_deref(), "faux_mgs", "faux-mgs")
}

/// One fleet binary by precedence: the `[sp].<key>` override, `name` next to
/// the voxel binary, `name` on PATH, then the pinned buildomat build (`name`
/// is also its pins.toml key).
///
/// A release bundle has the fleet binaries that its voxel was built with, in
/// the same directory as voxel. That copy is preferred to one on PATH, which
/// may be any version.
fn resolve_bin(
    override_path: Option<&str>,
    key: &str,
    name: &str,
) -> anyhow::Result<camino::Utf8PathBuf> {
    if let Some(p) = override_path {
        let p = camino::Utf8PathBuf::from(p);
        if !p.is_file() {
            bail!("[sp].{key} does not exist: {p}");
        }
        return Ok(p);
    }
    if let Some(p) = find_beside_voxel(name).or_else(|| find_in_path(name)) {
        return Ok(p);
    }
    let pin = pin(name)?;
    let Some(series) = pin.series.as_deref() else {
        bail!(
            "no {name}: set [sp].{key}, or put {name} next to the voxel \
             binary or on PATH (no pinned build is published for this host)"
        );
    };
    fetch_buildomat_bin(&pin, series, key).with_context(|| {
        format!(
            "no {name}: [sp].{key} is unset, none is next to the voxel \
             binary or on PATH, and the pinned build could not be fetched"
        )
    })
}

/// `name` as an executable file in the directory of the voxel binary.
fn find_beside_voxel(name: &str) -> Option<camino::Utf8PathBuf> {
    let exe = std::env::current_exe().ok()?;
    executable_in(exe.parent()?, name)
}

/// `name` as an executable file on PATH, the way a shell would find it.
fn find_in_path(name: &str) -> Option<camino::Utf8PathBuf> {
    find_in_path_list(&std::env::var_os("PATH")?, name)
}

fn find_in_path_list(
    path: &std::ffi::OsStr,
    name: &str,
) -> Option<camino::Utf8PathBuf> {
    std::env::split_paths(path)
        .filter(|d| !d.as_os_str().is_empty())
        .find_map(|d| executable_in(&d, name))
}

/// `dir/name`, if it is a file with an execute bit and a UTF-8 path.
fn executable_in(
    dir: &std::path::Path,
    name: &str,
) -> Option<camino::Utf8PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    let executable = path
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if !executable {
        return None;
    }
    camino::Utf8PathBuf::from_path_buf(path).ok()
}

/// Fetch one published buildomat binary into a rev-keyed cache under
/// ~/.cache/voxel and verify it against its .sha256.txt sibling. A .gz
/// artifact is hash-checked as published, then decompressed. The final name
/// appears only once the file is verified and executable, so an interrupted
/// fetch is never taken for a cached binary.
fn fetch_buildomat_bin(
    p: &Pin,
    series: &str,
    key: &str,
) -> anyhow::Result<camino::Utf8PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let Pin { repo, series: _, rev, artifact } = p;
    let home = std::env::var("HOME").context("HOME not set")?;
    let bin_name = artifact.strip_suffix(".gz").unwrap_or(artifact);
    let dir = camino::Utf8PathBuf::from(home)
        .join(".cache/voxel/bins")
        .join(format!("{repo}-{}", &rev[..12]));
    let bin = dir.join(bin_name);
    if bin.exists() {
        return Ok(bin);
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("mkdir {dir}"))?;
    let url = format!(
        "{}/{repo}/{series}/{rev}/{artifact}",
        crate::cpbuild::BUILDOMAT_URL
    );
    eprintln!(
        "[voxel] fetching {bin_name} @ {} ([sp].{key} or PATH overrides)",
        &rev[..12]
    );
    let want = fetch_text(&format!("{url}.sha256.txt"), FETCH)?;
    let want = want.split_whitespace().next().unwrap_or("").to_string();
    let fetched = dir.join(format!("{artifact}.part"));
    let got = download(&url, &fetched, FETCH)?;
    if got != want {
        let _ = std::fs::remove_file(&fetched);
        bail!("{artifact} sha256 {got} != published {want}");
    }
    let staged = if artifact.ends_with(".gz") {
        let unpacked = dir.join(format!("{bin_name}.part"));
        let gz = std::fs::File::open(&fetched)
            .with_context(|| format!("open {fetched}"))?;
        let mut out = std::fs::File::create(&unpacked)
            .with_context(|| format!("create {unpacked}"))?;
        std::io::copy(&mut flate2::read::GzDecoder::new(gz), &mut out)
            .with_context(|| format!("gunzip {fetched}"))?;
        let _ = std::fs::remove_file(&fetched);
        unpacked
    } else {
        fetched
    };
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod {staged}"))?;
    std::fs::rename(&staged, &bin)
        .with_context(|| format!("move {staged} to {bin}"))?;
    Ok(bin)
}

/// Retry and connect bounds for a fetch.
#[derive(Clone, Copy)]
pub(crate) struct Fetch {
    attempts: u32,
    connect_timeout: Duration,
}

/// Buildomat fetch bounds: an unreachable host fails in under a minute
/// rather than holding a launch in TCP retries.
pub(crate) const FETCH: Fetch =
    Fetch { attempts: 3, connect_timeout: Duration::from_secs(15) };

fn http_client(f: Fetch) -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(f.connect_timeout)
        .timeout(Duration::from_secs(3600))
        .build()
        .context("http client")
}

/// Run an async fetch to completion from sync code. The callers already sit
/// on the tokio runtime, so this gets its own thread and runtime instead of
/// blocking the outer one.
fn run_fetch<T: Send>(
    fut: impl Future<Output = anyhow::Result<T>> + Send,
) -> anyhow::Result<T> {
    std::thread::scope(|s| {
        s.spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("fetch runtime")?
                .block_on(fut)
        })
        .join()
        .map_err(|_| anyhow!("fetch thread panicked"))?
    })
}

/// GET a small text body, retried.
pub(crate) fn fetch_text(url: &str, f: Fetch) -> anyhow::Result<String> {
    run_fetch(async {
        let client = http_client(f)?;
        let mut last = None;
        for attempt in 1..=f.attempts {
            let sent = client.get(url).send().await;
            match sent.and_then(|r| r.error_for_status()) {
                Ok(r) => {
                    return r
                        .text()
                        .await
                        .with_context(|| format!("read {url}"));
                }
                Err(e) => last = Some(e),
            }
            if attempt < f.attempts {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        Err(anyhow!(
            "GET {url} failed after {} attempts: {}",
            f.attempts,
            last.expect("at least one attempt")
        ))
    })
}

/// Stream `url` into `dest` behind a progress bar, returning the body's
/// sha256 hex. Retried whole; a partial `dest` is overwritten next attempt.
pub(crate) fn download(
    url: &str,
    dest: &Utf8Path,
    f: Fetch,
) -> anyhow::Result<String> {
    run_fetch(async {
        let client = http_client(f)?;
        let mut last = None;
        for attempt in 1..=f.attempts {
            match stream_to_file(&client, url, dest).await {
                Ok(sha) => return Ok(sha),
                Err(e) => {
                    eprintln!(
                        "[voxel] fetch attempt {attempt}/{} failed: {e:#}",
                        f.attempts
                    );
                    last = Some(e);
                }
            }
            if attempt < f.attempts {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        Err(last.expect("at least one attempt")).with_context(|| {
            format!("GET {url} failed after {} attempts", f.attempts)
        })
    })
}

async fn stream_to_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Utf8Path,
) -> anyhow::Result<String> {
    use sha2::Digest;
    use std::io::Write;
    let mut resp = client
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .with_context(|| format!("GET {url}"))?;
    let pb = match resp.content_length() {
        Some(len) => {
            let pb = ProgressBar::new(len);
            pb.set_style(
                ProgressStyle::with_template(
                    "[{elapsed_precise}] {bar:40.cyan/blue} \
                     {bytes}/{total_bytes} {bytes_per_sec}",
                )
                .context("progress template")?
                .progress_chars("##-"),
            );
            pb
        }
        None => {
            let pb = ProgressBar::new_spinner();
            pb.set_style(
                ProgressStyle::with_template(
                    "[{elapsed_precise}] {spinner} {bytes} {bytes_per_sec}",
                )
                .context("progress template")?,
            );
            pb
        }
    };
    let mut file = std::fs::File::create(dest)
        .with_context(|| format!("create {dest}"))?;
    let mut hash = sha2::Sha256::new();
    let mut total = 0u64;
    while let Some(chunk) =
        resp.chunk().await.with_context(|| format!("read {url}"))?
    {
        file.write_all(&chunk).with_context(|| format!("write {dest}"))?;
        hash.update(&chunk);
        total += chunk.len() as u64;
        pb.inc(chunk.len() as u64);
    }
    // The bar is transient; leave one durable line behind it.
    let secs = pb.elapsed().as_secs_f64();
    pb.finish_and_clear();
    eprintln!(
        "[voxel] fetched {} ({} MiB in {secs:.1}s)",
        dest.file_name().unwrap_or(dest.as_str()).trim_end_matches(".part"),
        total >> 20
    );
    Ok(format!("{:x}", hash.finalize()))
}

/// The sp-emu binary driving a rack's fleet.
pub(crate) fn emu_bin(rack: usize) -> anyhow::Result<camino::Utf8PathBuf> {
    let bin = fleet_dir(rack).join("sp-emu");
    if !bin.exists() {
        bail!("no sp-emu at {bin}; is this a running --emu rack?");
    }
    Ok(bin)
}

/// One SP's flashed state directory.
pub(crate) fn state_dir(rack: usize, port: u16) -> camino::Utf8PathBuf {
    fleet_dir(rack).join("state").join(port.to_string())
}

/// One SP's SMF instance.
pub(crate) fn fmri(rack: usize, port: u16) -> String {
    format!("{SVC}:{}", instance(rack, port))
}

/// Restart one SP, so it picks up new flash or a changed environment.
pub(crate) fn restart(rack: usize, port: u16) -> bool {
    if cfg!(target_os = "linux") {
        return probe(
            crate::util::AS_ROOT,
            &["systemctl", "restart", &unit(rack, port)],
        );
    }
    probe(crate::util::AS_ROOT, &["svcadm", "restart", &fmri(rack, port)])
}

/// Start or stop one SP's service.
pub(crate) fn set_enabled(rack: usize, port: u16, on: bool) -> bool {
    if cfg!(target_os = "linux") {
        let verb = if on { "start" } else { "stop" };
        return probe(
            crate::util::AS_ROOT,
            &["systemctl", verb, &unit(rack, port)],
        );
    }
    let verb = if on { "enable" } else { "disable" };
    probe(crate::util::AS_ROOT, &["svcadm", verb, "-s", &fmri(rack, port)])
}

/// Restart every SP in a rack's fleet, returning how many were restarted.
pub(crate) fn restart_rack(rack: usize) -> usize {
    if cfg!(target_os = "linux") {
        return units(&format!("voxel-sp-emu-r{rack}sp"))
            .iter()
            .filter(|u| {
                probe(crate::util::AS_ROOT, &["systemctl", "restart", u])
            })
            .count();
    }
    let prefix = format!("{SVC}:r{rack}sp");
    let Some(out) = probe_out("svcs", &["-H", "-o", "fmri", SVC]) else {
        return 0;
    };
    out.split_whitespace()
        .filter(|f| f.starts_with(&prefix))
        .filter(|f| probe(crate::util::AS_ROOT, &["svcadm", "restart", f]))
        .count()
}

/// Re-flash one SP's slot A from `image` and bring it back. The instance is
/// stopped first so sp-emu is not holding the flash file, and the state dir
/// survives, so the SP keeps its identity and the RoT its NVM. The instance is
/// re-enabled even when the flash fails, rather than leaving the SP down.
pub(crate) fn flash_sp(
    rack: usize,
    port: u16,
    image: &Utf8Path,
) -> anyhow::Result<()> {
    let bin = emu_bin(rack)?;
    let unit = unit(rack, port);
    let fmri = fmri(rack, port);
    let (stop, start): (&[&str], &[&str]) = if cfg!(target_os = "linux") {
        (&["systemctl", "stop", &unit], &["systemctl", "start", &unit])
    } else {
        (&["svcadm", "disable", "-s", &fmri], &["svcadm", "enable", &fmri])
    };
    run(stop)?;
    let flashed = Command::new(bin.as_str())
        .args(["flash", "a", image.as_str()])
        .env("SP_EMU_STATE_DIR", state_dir(rack, port).as_str())
        .status()
        .with_context(|| format!("spawn sp-emu flash for port {port}"))?;
    let enabled = run(start);
    if !flashed.success() {
        bail!("sp-emu flash failed for port {port} ({flashed})");
    }
    enabled
}

/// One SP's SMF start/environment, as the whitespace-separated tokens svcprop
/// prints. `None` when the instance is absent.
pub(crate) fn read_env(rack: usize, port: u16) -> Option<String> {
    if cfg!(target_os = "linux") {
        return std::fs::read_to_string(env_file(rack, port))
            .ok()
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty());
    }
    probe_out("svcprop", &["-p", "start/environment", &fmri(rack, port)])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Replace one SP's SMF start/environment and restart it. The tokens are quoted
/// individually so values like `[fdb0:a840:25ff:0::1]:33310` survive svccfg.
pub(crate) fn set_env(
    rack: usize,
    port: u16,
    tokens: &[String],
) -> anyhow::Result<()> {
    if cfg!(target_os = "linux") {
        let unit = unit(rack, port);
        return install_file(
            env_file(rack, port).as_str(),
            &(tokens.join("\n") + "\n"),
        )
        .and_then(|_| run(&["systemctl", "restart", &unit]))
        .with_context(|| format!("apply the new environment to {unit}"));
    }
    let fmri = fmri(rack, port);
    let quoted: Vec<String> =
        tokens.iter().map(|t| format!("\"{t}\"")).collect();
    let body = format!(
        "select {fmri}\nsetprop start/environment = astring: ({})\n",
        quoted.join(" ")
    );
    let file =
        crate::util::temp_dir().join(format!("voxel-sp-env-{port}.scfg"));
    std::fs::write(&file, body).with_context(|| format!("write {file}"))?;
    let applied = run(&["svccfg", "-f", file.as_str()])
        .and_then(|_| run(&["svcadm", "refresh", &fmri]))
        .and_then(|_| run(&["svcadm", "restart", &fmri]));
    let _ = std::fs::remove_file(&file);
    applied.with_context(|| format!("apply the new environment to {fmri}"))
}

/// Bring up one rack's fleet: the fleet address on `link`, a flashed state
/// directory per SP, then the SMF instances. A rack with no emulated SPs (plain
/// sp-sim) stages no `ports` manifest, so this is a no-op there.
pub(crate) fn up(
    cfg: &voxel_config::VoxelConfig,
    rack: usize,
    fleet: &voxel_config::sp::SpFleet,
    rot: bool,
    dir: &Utf8Path,
    link: &str,
) -> anyhow::Result<()> {
    let addr = voxel_config::config::sp_host_addr(rack);
    let prefix_len = voxel_config::config::SP_NET_PREFIX_LEN;
    let fleet = fleet.emu_sps();
    // Only ever called for --emu, so an empty fleet means the caller built one
    // for the wrong rack. Never shrug it off: nothing would answer MGS and the
    // rack would wedge at the nexus handoff.
    if fleet.is_empty() {
        bail!("--emu but rack {rack} has no emulated SPs");
    }
    let dir = dir
        .canonicalize_utf8()
        .with_context(|| format!("resolve fleet dir {dir}"))?;
    let bin = dir.join("sp-emu");
    if !bin.exists() {
        bail!(
            "--emu needs an sp-emu binary staged at {bin}: launch stages \
             [sp].emu_bin, the sp-emu next to the voxel binary or on PATH, \
             or the pinned buildomat build"
        );
    }
    if cfg!(target_os = "linux") {
        let units = format!("voxel-sp-emu-r{rack}sp");
        if let Some(unit) = foreign_unit(&units, &unit_exec(&dir)) {
            bail!(
                "rack {rack}'s SP fleet on this host belongs to another \
                 deployment ({unit} runs from another workdir); destroy that \
                 deployment first"
            );
        }
        // nodad skips duplicate address detection, which delays the first bind.
        run(&[
            "ip",
            "-6",
            "addr",
            "replace",
            &format!("{addr}/{prefix_len}"),
            "dev",
            link,
            "nodad",
        ])
        .with_context(|| format!("add rack {rack} SP fleet address {addr}"))?;
    } else {
        // IPv6 refuses a global address on a link with no link-local ("Can't
        // assign requested address"). Link-local only, so we never adopt a
        // prefix the site LAN advertises. Every rack on this link shares it,
        // so down() leaves it.
        if !has_link_local(link) {
            run(&[
                "ipadm",
                "create-addr",
                "-t",
                "-T",
                "addrconf",
                "-p",
                "stateless=no,stateful=no",
                &format!("{link}/voxelll"),
            ])
            .with_context(|| format!("add an IPv6 link-local on {link}"))?;
        }
        // Idempotent: a relaunch re-adds the same address, and ipadm refuses to
        // create over an existing addrobj.
        let obj = format!("{link}/{}", addrobj(rack));
        probe(crate::util::AS_ROOT, &["ipadm", "delete-addr", &obj]);
        run(&[
            "ipadm",
            "create-addr",
            "-t",
            "-T",
            "static",
            "-a",
            &format!("{addr}/{prefix_len}"),
            &obj,
        ])
        .with_context(|| format!("add rack {rack} SP fleet address {addr}"))?;
    }

    // A switch zone answers from its bootstrap address, not from the SP
    // network, so the host needs a route back to each scrimlet's bootstrap /64.
    // The scrimlet's own SP address is the next hop; the SP network is on-link
    // here, so these install before the sleds have booted to claim them.
    for s in cfg.sleds().iter().filter(|s| s.rack == rack && s.scrimlet) {
        let dest = s.bootstrap_subnet();
        let via = voxel_config::config::sp_scrimlet_addr(rack, s.index);
        let routed = if cfg!(target_os = "linux") {
            run(&["ip", "-6", "route", "replace", &dest, "via", &via])
        } else {
            probe(
                crate::util::AS_ROOT,
                &["route", "delete", "-inet6", &dest, &via],
            );
            run(&["route", "add", "-inet6", &dest, &via])
        };
        routed.with_context(|| {
            format!("route {dest} back to scrimlet {} via {via}", s.name)
        })?;
    }

    for sp in &fleet {
        let state = dir.join("state").join(sp.base_port.to_string());
        std::fs::create_dir_all(&state)
            .with_context(|| format!("mkdir {state}"))?;
        let archive = dir.join(format!("{}.archive", board_of(sp)));
        let st = Command::new(bin.as_str())
            .args(["flash", "a", archive.as_str()])
            .env("SP_EMU_STATE_DIR", state.as_str())
            .status()
            .with_context(|| {
                format!("spawn sp-emu flash for port {}", sp.base_port)
            })?;
        if !st.success() {
            bail!("sp-emu flash failed for port {} ({st})", sp.base_port);
        }
        // `voxel destroy` leaves the state directory in place, so it can
        // hold the RoT flash of an earlier rack. sp-emu loads an existing
        // RoT flash file and ignores the staged RoT images. Remove the
        // files, so that sp-emu builds a new flash from the staged images.
        for file in ROT_FLASH_FILES {
            let _ = std::fs::remove_file(state.join(file));
        }
        // Remove the host flash of an earlier rack for the same reason.
        // Chip 0 is host flash slot A. A gimlet's chip 0 is seeded below
        // with the release's phase 1 image, and sp-emu creates chip 1 as a
        // copy of chip 0.
        let chip0 = state.join("qspi-flash.bin");
        let _ = std::fs::remove_file(&chip0);
        let _ = std::fs::remove_file(state.join("qspi-flash-1.bin"));
        let rom = dir.join("host-phase1.rom");
        if board_of(sp) == "gimlet" && rom.exists() {
            std::fs::copy(&rom, &chip0).with_context(|| {
                format!("seed host phase 1 for port {}", sp.base_port)
            })?;
        }
    }

    if cfg!(target_os = "linux") {
        let ignition = ignition_table(&fleet);
        for sp in &fleet {
            let env: String = sp_env(&dir, &addr, rot, sp, &ignition)
                .iter()
                .map(|(k, v)| format!("{k}={v}\n"))
                .collect();
            install_file(env_file(rack, sp.base_port).as_str(), &env)?;
            install_unit(
                &unit(rack, sp.base_port),
                &unit_body(rack, &dir, sp.base_port)?,
            )
            .with_context(|| {
                format!("start the SP on port {}", sp.base_port)
            })?;
        }
    } else {
        let path = manifest_path(rack);
        let body = manifest(rack, &dir, &addr, rot, &fleet);
        let tmp = dir.join("voxel-sp-emu.xml");
        std::fs::write(&tmp, body).with_context(|| format!("write {tmp}"))?;
        run(&["cp", tmp.as_str(), &path])?;
        let fmris: Vec<String> =
            fleet.iter().map(|sp| fmri(rack, sp.base_port)).collect();
        import_manifest(&path, &fmris).with_context(|| {
            format!(
                "sp-emu fleet NOT started for rack {rack}; MGS would find no SPs"
            )
        })?;
    }
    let ports: Vec<u16> = fleet.iter().map(|sp| sp.base_port).collect();
    println!(
        "[voxel] rack {rack} SP fleet up on {addr} ({} SP(s): {ports:?})",
        ports.len()
    );
    Ok(())
}

/// Remove the host's route to `dest`, using whatever gateway the kernel
/// recorded. A route added with a global next hop is stored against the
/// resolved link-local neighbour, so deleting by the address we created it with
/// misses. route(8) will not delete by destination alone.
fn delete_route(dest: &str) {
    if cfg!(target_os = "linux") {
        probe(crate::util::AS_ROOT, &["ip", "-6", "route", "del", dest]);
        return;
    }
    let Some(out) = probe_out("netstat", &["-rn", "-f", "inet6"]) else {
        return;
    };
    for line in out.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.first() == Some(&dest) && f.len() >= 2 {
            probe(
                crate::util::AS_ROOT,
                &["route", "delete", "-inet6", dest, f[1]],
            );
        }
    }
}

/// The link and the address with its prefix length, as `ip -6 -o addr show`
/// printed them on one line, if the address is the one given. The kernel
/// prints an address in its shortest form, so the comparison is of values.
fn link_addr(line: &str, want: Ipv6Addr) -> Option<(&str, &str)> {
    // 19: voxel_ext0    inet6 fdb0:a840:25ff::1/64 scope global ...
    let mut fields = line.split_whitespace();
    let link = fields.nth(1)?;
    let addr = fields.nth(1)?;
    let (ip, _) = addr.split_once('/')?;
    (ip.parse() == Ok(want)).then_some((link, addr))
}

/// Tear down one rack's fleet, leaving any other rack's alone. Best effort: a
/// destroy must not fail because a piece was already gone.
pub(crate) fn down(cfg: &voxel_config::VoxelConfig, rack: usize) {
    let units = format!("voxel-sp-emu-r{rack}sp");
    if cfg!(target_os = "linux")
        && let Some(unit) = foreign_unit(&units, &unit_exec(&fleet_dir(rack)))
    {
        // Its address and routes are that deployment's as well.
        eprintln!(
            "[voxel] rack {rack}'s SP fleet left alone: {unit} belongs to \
             another deployment"
        );
        return;
    }
    for s in cfg.sleds().iter().filter(|s| s.rack == rack && s.scrimlet) {
        delete_route(&s.bootstrap_subnet());
    }
    if cfg!(target_os = "linux") {
        remove_units(&units);
        let host = voxel_config::config::sp_host_addr(rack);
        let Ok(host) = host.parse::<Ipv6Addr>() else {
            eprintln!("[voxel] {host} is not an address; it was not removed");
            return;
        };
        if let Some(out) = probe_out("ip", &["-6", "-o", "addr", "show"]) {
            for (link, addr) in out.lines().filter_map(|l| link_addr(l, host)) {
                probe(
                    crate::util::AS_ROOT,
                    &["ip", "-6", "addr", "del", addr, "dev", link],
                );
            }
        }
        return;
    }
    let prefix = format!("{SVC}:r{rack}sp");
    if let Some(out) = probe_out("svcs", &["-H", "-o", "fmri", SVC]) {
        for fmri in out.split_whitespace().filter(|f| f.starts_with(&prefix)) {
            probe(crate::util::AS_ROOT, &["svcadm", "disable", "-s", fmri]);
            probe(crate::util::AS_ROOT, &["svccfg", "delete", "-f", fmri]);
        }
    }
    // The addrobj name is unique per rack, so find whichever link carries it.
    let obj = addrobj(rack);
    if let Some(out) = probe_out("ipadm", &["show-addr", "-p", "-o", "addrobj"])
    {
        for a in out.split_whitespace().filter(|a| a.ends_with(&obj)) {
            probe(crate::util::AS_ROOT, &["ipadm", "delete-addr", a]);
        }
    }
    probe(crate::util::AS_ROOT, &["rm", "-f", &manifest_path(rack)]);
}

/// The host link a rack's fleet address goes on: the voxel-managed segment in
/// isolated mode, else whatever carries the host's default route, which is the
/// LAN the sleds take their own addresses on.
fn host_link(cfg: &voxel_config::VoxelConfig) -> anyhow::Result<String> {
    if cfg.external.isolated() {
        return Ok(crate::isolated_external::VNIC.to_string());
    }
    if cfg!(target_os = "linux") {
        return crate::rack::default_route_iface().context(
            "no default route: cannot tell which host link reaches the sleds' LAN",
        );
    }
    let out = probe_out("netstat", &["-rn", "-f", "inet"])
        .context("read the host routing table")?;
    for line in out.lines() {
        // Destination Gateway Flags Ref Use Interface; rows without an
        // interface (a gateway route to another subnet) are shorter.
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.first() == Some(&"default") && f.len() >= 6 {
            return Ok(f[f.len() - 1].to_string());
        }
    }
    bail!(
        "no default route: cannot tell which host link reaches the sleds' LAN"
    )
}

/// Bring up every rack's fleet.
pub(crate) fn up_all(
    cfg: &voxel_config::VoxelConfig,
    rot: bool,
) -> anyhow::Result<()> {
    let link = host_link(cfg)?;
    for rack in 0..cfg.topology.racks() {
        up(
            cfg,
            rack,
            &crate::topo::emu_fleet(cfg, rack),
            rot,
            // `stage_sp_emu` writes the fleet into an `sp-emu` subdirectory.
            &crate::topo::sp_fleet_dir(rack).join("sp-emu"),
            &link,
        )?;
    }
    Ok(())
}

/// Tear down every rack's fleet. Best effort, so a destroy still proceeds when
/// a piece is already gone.
pub(crate) fn down_all(cfg: &voxel_config::VoxelConfig) {
    for rack in 0..cfg.topology.racks() {
        down(cfg, rack);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unit_value_refuses_what_systemd_would_alter() {
        assert!(super::unit_value("path", "/home/a-b_c/vox.1").is_ok());
        for bad in ["/my dir", "/100%", "/$HOME", "/a\"b", "/a'b", "/a\\b"] {
            assert!(super::unit_value("path", bad).is_err(), "{bad}");
        }
    }

    /// The kernel prints the fleet address shorter than voxel formats it.
    #[test]
    fn link_addr_compares_values() {
        let host = voxel_config::config::sp_host_addr(0).parse().unwrap();
        let line = "19: voxel_ext0    inet6 fdb0:a840:25ff::1/64 scope \
                    global \\       valid_lft forever preferred_lft forever";
        assert_eq!(
            super::link_addr(line, host),
            Some(("voxel_ext0", "fdb0:a840:25ff::1/64"))
        );
        let other =
            "19: voxel_ext0    inet6 fdb0:a840:25ff:1::1/64 scope global";
        assert_eq!(super::link_addr(other, host), None);
        assert_eq!(super::link_addr("", host), None);
    }

    // Every pins.toml entry must parse and carry a full git sha, so a bad
    // pin fails in CI rather than at fetch time on a user's box.
    #[test]
    fn pins_parse() {
        super::pin("sp-emu").unwrap();
        super::pin("faux-mgs").unwrap();
    }

    /// PATH lookup takes the first executable regular file, skipping dirs
    /// that lack the name or hold a non-executable one.
    #[test]
    fn path_lookup_wants_an_executable() {
        use std::os::unix::fs::PermissionsExt;
        let base = crate::util::temp_dir()
            .join(format!("voxel-pathlookup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (a, b, c) = (base.join("a"), base.join("b"), base.join("c"));
        for d in [&a, &b, &c] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(b.join("sp-emu"), "#!/bin/sh\n").unwrap();
        std::fs::write(c.join("sp-emu"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(
            c.join("sp-emu"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let path = std::env::join_paths([&a, &b, &c]).unwrap();
        assert_eq!(
            super::find_in_path_list(&path, "sp-emu"),
            Some(c.join("sp-emu"))
        );
        assert_eq!(super::find_in_path_list(&path, "faux-mgs"), None);
        std::fs::remove_dir_all(&base).ok();
    }

    /// A download from an unreachable host fails within the configured
    /// bounds instead of hanging in TCP retries.
    #[test]
    fn download_fails_fast_when_unreachable() {
        let dest = crate::util::temp_dir()
            .join(format!("voxel-dl-{}.part", std::process::id()));
        let f = super::Fetch {
            attempts: 2,
            connect_timeout: std::time::Duration::from_secs(1),
        };
        let t0 = std::time::Instant::now();
        let r = super::download("https://10.255.255.1/nothing", &dest, f);
        let _ = std::fs::remove_file(&dest);
        assert!(r.is_err());
        assert!(t0.elapsed() < std::time::Duration::from_secs(10));
    }
}
