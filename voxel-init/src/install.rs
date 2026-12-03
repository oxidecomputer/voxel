// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Image-BUILD-time install, run inside the builder guest.
//!
//! `voxel image bake` runs `voxel-init install --role <role>` in the builder
//! node. Each role installs baked software and applies NO topology-specific
//! configuration: per-topology config is generated on the host and pushed at
//! LAUNCH by the `gimlet` / `router` roles.
//!
//! Same source builds for both guest OSes; the role picks the implementation at
//! runtime, matching how `gimlet` / `router` already work.

use crate::sys::{
    bring_up_network, builder_net, capture, note, replace_in_file, run,
    run_quiet, sleep2, wait_for_dns, warn,
};
use anyhow::{Context, Result, bail};
use camino::Utf8Path;
use indoc::indoc;
use std::fs;

const READY_MARKER: &str = "/var/voxel-image-ready";
const CARGO_BAY: &str = "/opt/cargo-bay";
const AGENT_DST: &str = "/opt/oxide/voxel-init";

/// Source-build bake: prerequisites, `omicron-package unpack`, and the whole
/// omicron CLI dir baked for launch-time activate + virtual-hardware.
fn install_cp_omicron() -> Result<()> {
    // The builder runs us from /opt/cargo-bay; the staged omicron dir is here.
    let omicron = format!("{CARGO_BAY}/omicron");
    std::env::set_current_dir(&omicron)
        .map_err(|e| anyhow::anyhow!("cd {omicron}: {e}"))?;
    for f in ["omicron-package", "xtask", "xtask-downloader"] {
        run_quiet("chmod", &["+x", f]);
    }
    run_quiet("sh", &["-c", "chmod +x tools/*.sh tools/ci* 2>/dev/null"]);

    let xtask = format!("{omicron}/xtask");
    let xtask_dl = format!("{omicron}/xtask-downloader");
    let envs = [
        ("XTASK_BIN", xtask.as_str()),
        ("XTASK_DOWNLOADER_BIN", xtask_dl.as_str()),
    ];
    run_retrying(
        "./tools/install_runner_prerequisites.sh",
        &["-y"],
        &envs,
        5,
        20,
    )?;

    note("unpacking control-plane zone artifacts into /opt/oxide ...");
    if !crate::sys::run_env("./omicron-package", &["--force", "unpack"], &envs)
    {
        bail!("omicron-package unpack failed");
    }
    let artifacts = capture("find", &["/opt/oxide", "-name", "*.tar.gz"])
        .map(|o| o.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);
    if artifacts == 0 {
        bail!("omicron-package unpack produced no artifacts in /opt/oxide");
    }
    note(format!("unpacked {artifacts} zone artifacts into /opt/oxide"));

    // Strip the default config-rss.toml that omicron v20+ ships in the sled-agent
    // non-gimlet package. sled-agent's SMF auto-starts at boot and would RSS-init
    // from that default (rack_subnet fd00:1122:3344) BEFORE voxel injects its
    // per-launch config - then RSS retries with voxel's and sled-agent refuses
    // ("Sled Agent already running" with a different request).
    fs::remove_file("/opt/oxide/sled-agent/pkg/config-rss.toml").ok();
    note(
        "removed baked default config-rss (RSS will use voxel's injected one)",
    );

    // --- bake launch-time bits ---
    // Bake the WHOLE staged omicron dir: `omicron-package activate` reads
    // out/target/active and `xtask virtual-hardware` needs out/npuzone/, so we
    // can't cherry-pick. The out/*.tar.gz zones duplicate the unpacked
    // /opt/oxide, which is the price of a self-contained activate.
    const BAKE: &str = "/opt/oxide/omicron";
    note(format!("baking omicron CLI dir into {BAKE}"));
    fs::create_dir_all(BAKE).ok();
    if !run("cp", &["-r", ".", BAKE]) {
        bail!("baking omicron dir into {BAKE} failed");
    }
    for f in ["omicron-package", "xtask", "xtask-downloader"] {
        run_quiet("chmod", &["+x", &format!("{BAKE}/{f}")]);
    }
    run_quiet(
        "sh",
        &["-c", &format!("chmod +x {BAKE}/tools/*.sh 2>/dev/null")],
    );
    Ok(())
}

/// Stage global-zone software lifted from a host phase 2 payload (`gz`: its
/// /opt/oxide entries plus sled-agent.xml) into /opt/oxide. Called by the bake
/// and by `gimlet::boot`.
pub fn stage_gz(gz: &str) -> Result<()> {
    for e in Utf8Path::new(gz)
        .read_dir_utf8()
        .map_err(|e| anyhow::anyhow!("read {gz}: {e}"))?
    {
        let e = e.map_err(|e| anyhow::anyhow!("read {gz}: {e}"))?;
        let name = e.file_name();
        if name == "sled-agent.xml" {
            continue;
        }
        if !run("cp", &["-r", e.path().as_str(), "/opt/oxide/"]) {
            bail!("stage {name} into /opt/oxide failed");
        }
    }
    // The 9p mount drops exec bits; these directories hold binaries.
    for d in [
        "sled-agent",
        "mg-ddm",
        "opte",
        "oxlog",
        "pumpkind",
        "crucible_utils",
        "bin",
    ] {
        run_quiet(
            "sh",
            &[
                "-c",
                &format!(
                    "find /opt/oxide/{d} -type f -exec chmod +x {{}} + \
                     2>/dev/null"
                ),
            ],
        );
    }
    // The SMF manifest is imported at LAUNCH, after config injection.
    // Importing here would autostart sled-agent at first boot unconfigured.
    fs::copy(
        format!("{gz}/sled-agent.xml"),
        "/opt/oxide/sled-agent/pkg/manifest.xml",
    )
    .map_err(|e| anyhow::anyhow!("stage sled-agent manifest: {e}"))?;
    fs::remove_file("/opt/oxide/sled-agent/pkg/config-rss.toml").ok();
    Ok(())
}

/// TUF image bake: zones and GZ software are prestaged repo files (cargo-bay
/// zones/ + gz/); no omicron tooling exists or is baked. Launch detects
/// /opt/oxide/.voxel-tuf and replaces `xtask virtual-hardware` and
/// `omicron-package activate` natively.
fn install_cp_tuf() -> Result<()> {
    // The prerequisites script resolves sibling tools relative to itself;
    // stage the whole staged tools dir.
    let src_tools = format!("{CARGO_BAY}/tools");
    fs::create_dir_all("/tmp/tools").ok();
    for e in Utf8Path::new(&src_tools)
        .read_dir_utf8()
        .map_err(|e| anyhow::anyhow!("read {src_tools}: {e}"))?
    {
        let e = e.map_err(|e| anyhow::anyhow!("read {src_tools}: {e}"))?;
        let name = e.file_name();
        fs::copy(e.path(), format!("/tmp/tools/{name}"))
            .map_err(|e| anyhow::anyhow!("stage tools/{name}: {e}"))?;
    }
    run_quiet("sh", &["-c", "chmod +x /tmp/tools/*.sh"]);
    // The script's one xtask use is `download softnpu`, which only matters in
    // softnpu zone mode; voxel runs propolis mode. Satisfy the hook with true.
    let envs = [("XTASK_BIN", "/usr/bin/true")];
    run_retrying(
        "/tmp/tools/install_runner_prerequisites.sh",
        &["-y"],
        &envs,
        5,
        20,
    )?;

    note("staging TUF control-plane zones into /opt/oxide ...");
    let zones = format!("{CARGO_BAY}/zones");
    let mut n = 0;
    for e in Utf8Path::new(&zones)
        .read_dir_utf8()
        .map_err(|e| anyhow::anyhow!("read {zones}: {e}"))?
    {
        let e = e.map_err(|e| anyhow::anyhow!("read {zones}: {e}"))?;
        let name = e.file_name();
        fs::copy(e.path(), format!("/opt/oxide/{name}"))
            .map_err(|e| anyhow::anyhow!("stage zone {name}: {e}"))?;
        n += 1;
    }
    if n == 0 {
        bail!("no zones staged in {zones}");
    }
    note(format!("staged {n} zone artifacts into /opt/oxide"));

    note("staging global-zone software from the host phase 2 payload ...");
    stage_gz(&format!("{CARGO_BAY}/gz"))?;

    note("staging host boot image + phase 1 rom ...");
    let host = format!("{CARGO_BAY}/host");
    fs::create_dir_all("/opt/voxel/host")
        .map_err(|e| anyhow::anyhow!("mkdir /opt/voxel/host: {e}"))?;
    let mut n = 0;
    for e in Utf8Path::new(&host)
        .read_dir_utf8()
        .map_err(|e| anyhow::anyhow!("read {host}: {e}"))?
    {
        let e = e.map_err(|e| anyhow::anyhow!("read {host}: {e}"))?;
        let name = e.file_name();
        fs::copy(e.path(), format!("/opt/voxel/host/{name}"))
            .map_err(|e| anyhow::anyhow!("stage host/{name}: {e}"))?;
        n += 1;
    }
    if n == 0 {
        bail!("no host artifacts staged in {host}");
    }
    fs::write("/opt/oxide/.voxel-tuf", "")
        .map_err(|e| anyhow::anyhow!("write /opt/oxide/.voxel-tuf: {e}"))?;
    Ok(())
}

/// Copy the staged agent onto local disk and make it executable. The cargo-bay
/// 9p mount drops the exec bit, so this cannot be a symlink or a direct run.
/// Fatal: an image without the agent boots into nothing at launch.
fn bake_agent() -> Result<()> {
    let src = format!("{CARGO_BAY}/voxel-init");
    if !Utf8Path::new(&src).exists() {
        bail!("voxel-init not staged at {src}");
    }
    note("baking voxel-init agent");
    fs::create_dir_all("/opt/oxide").ok();
    fs::copy(&src, AGENT_DST)
        .map_err(|e| anyhow::anyhow!("copy {src} -> {AGENT_DST}: {e}"))?;
    run("chmod", &["+x", AGENT_DST]);
    Ok(())
}

/// Write the marker `image bake` greps to confirm the install ran to
/// completion before it captures the disk.
fn mark_ready(body: &str) -> Result<()> {
    run_quiet("sync", &[]);
    let built = capture("date", &["+%Y-%m-%dT%H:%M:%S"]).unwrap_or_default();
    let line = format!("{body} built={built}\n");
    fs::write(READY_MARKER, &line)
        .map_err(|e| anyhow::anyhow!("write {READY_MARKER}: {e}"))?;
    note(format!("image ready: {}", line.trim()));
    Ok(())
}

/// The switch-slot enforcer, baked as an SMF service. The 2nd scrimlet of each
/// rack must present as switch1, but one image bakes switch0 for everyone and
/// voxel-init swaps the live config at bring-up. Doing that from a one-shot
/// detached process is fragile: if the sled restarts or the process dies under
/// load before the swap, the scrimlet silently reverts to switch0 and its rack's
/// Nexus handoff wedges ("switch-port qsfp0 not found"). As an SMF service,
/// startd re-runs it at EVERY boot and restarts it if it dies.
const SWITCH_ENFORCER_MANIFEST: &str = r#"<?xml version="1.0"?>
<!DOCTYPE service_bundle SYSTEM "/usr/share/lib/xml/dtd/service_bundle.dtd.1">
<service_bundle type='manifest' name='voxel-switch-enforcer'>
  <service name='oxide/voxel-switch-enforcer' type='service' version='1'>
    <create_default_instance enabled='true'/>
    <single_instance/>
    <dependency name='fs-local' grouping='require_all' restart_on='none' type='service'>
      <service_fmri value='svc:/system/filesystem/local:default'/>
    </dependency>
    <exec_method type='method' name='start'
      exec='/opt/oxide/voxel-init switch-enforcer-svc'
      timeout_seconds='0'/>
    <exec_method type='method' name='stop' exec=':kill' timeout_seconds='60'/>
    <!-- Wait model: the enforcer stays resident (emu fleet monitor), so the
         process IS the service; the transient model times its start method
         out into maintenance. -->
    <property_group name='startd' type='framework'>
      <propval name='duration' type='astring' value='child'/>
    </property_group>
    <stability value='Unstable'/>
    <template>
      <common_name><loctext xml:lang='C'>voxel switch-slot enforcer</loctext></common_name>
    </template>
  </service>
</service_bundle>
"#;

/// SMF manifest for `gimlet::boot`. sled-agent's dependency on it is added at
/// launch.
const BOOT_MANIFEST: &str = r#"<?xml version="1.0"?>
<!DOCTYPE service_bundle SYSTEM "/usr/share/lib/xml/dtd/service_bundle.dtd.1">
<service_bundle type='manifest' name='voxel-boot'>
  <service name='oxide/voxel-boot' type='service' version='1'>
    <create_default_instance enabled='true'/>
    <single_instance/>
    <dependency name='fs-local' grouping='require_all' restart_on='none' type='service'>
      <service_fmri value='svc:/system/filesystem/local:default'/>
    </dependency>
    <dependency name='network' grouping='require_all' restart_on='none' type='service'>
      <service_fmri value='svc:/milestone/network:default'/>
    </dependency>
    <exec_method type='method' name='start'
      exec='/opt/oxide/voxel-init gimlet-boot'
      timeout_seconds='900'/>
    <exec_method type='method' name='stop' exec=':true' timeout_seconds='60'/>
    <property_group name='startd' type='framework'>
      <propval name='duration' type='astring' value='transient'/>
    </property_group>
    <stability value='Unstable'/>
    <template>
      <common_name><loctext xml:lang='C'>voxel boot-time bring-up</loctext></common_name>
    </template>
  </service>
</service_bundle>
"#;

/// Run a command, retrying `attempts` times `delay_secs` apart. The
/// prerequisites scripts fail transiently on the pkg lock and on fetches.
fn run_retrying(
    cmd: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    attempts: u32,
    delay_secs: u64,
) -> Result<()> {
    let mut attempt = 0;
    while !crate::sys::run_env(cmd, args, envs) {
        attempt += 1;
        if attempt >= attempts {
            bail!("{cmd} failed after {attempt} attempts");
        }
        note(format!(
            "{cmd} attempt {attempt} failed; retrying in {delay_secs}s"
        ));
        std::thread::sleep(std::time::Duration::from_secs(delay_secs));
    }
    Ok(())
}

/// pkg install, retried past the lock pkg holds after boot. Exit 4 means the
/// packages were already current.
fn pkg_install(pkgs: &[&str]) -> Result<()> {
    let mut attempt = 0;
    loop {
        let status = std::process::Command::new("pkg")
            .arg("install")
            .args(pkgs)
            .status()
            .map_err(|e| anyhow::anyhow!("run pkg install: {e}"))?;
        if matches!(status.code(), Some(0) | Some(4)) {
            return Ok(());
        }
        attempt += 1;
        if attempt >= 25 {
            bail!("pkg install failed after {attempt} attempts");
        }
        note(format!("pkg install attempt {attempt} failed; retrying"));
        sleep2();
    }
}

/// Helios control-plane image: install pinned deps, unpack the control-plane
/// zone artifacts, bake what launch needs. Topology configuration (config-rss,
/// sprockets keys, SMBIOS identity, RSS) is applied at launch, not here.
///
/// Per-launch, never baked: the emulated U.2/M.2 disks (xtask
/// virtual-hardware), the sidecar P4 program (scadm propolis load-program),
/// the rpool/dump zvol, and the emulated SP/RoT fleet, which `voxel launch
/// --emu` stages on the host from the image's firmware or `--sp-firmware`.
pub fn build_control_plane_image() -> Result<()> {
    let version =
        std::env::var("VOXEL_CP_VERSION").unwrap_or_else(|_| "unknown".into());

    bring_up_network()?;
    // system/bhyve provides the vmm and viona drivers
    pkg_install(&["tofino", "looker", "htop", "jq", "system/bhyve"])?;

    // Replaces files the packages installed
    let overlay = format!("{CARGO_BAY}/sled-overlay.tar");
    if Utf8Path::new(&overlay).exists() {
        let status = std::process::Command::new("tar")
            .args(["xf", &overlay])
            .current_dir("/")
            .status()
            .context("run tar for the sled overlay")?;
        if !status.success() {
            bail!("unpacking {overlay} failed: {status}");
        }
        // /platform modules are also in the boot archive
        if !run("bootadm", &["update-archive"]) {
            bail!("bootadm update-archive failed after the sled overlay");
        }
        println!("[voxel-init] unpacked sled overlay");
    }

    // TUF images stage prebuilt zones + GZ software; source builds stage the
    // whole omicron dir and unpack through omicron-package.
    if Utf8Path::new(&format!("{CARGO_BAY}/zones")).exists() {
        install_cp_tuf()?;
    } else {
        install_cp_omicron()?;
    }

    // SoftNPU sidecar_lite; scrimlets load it into propolis at launch. Staged
    // into the cargo-bay by `image create` because the builder VM may not reach
    // buildomat.eng - only the host does.
    let sc_dir = format!("{CARGO_BAY}/sidecar");
    if Utf8Path::new(&format!("{sc_dir}/scadm")).exists()
        && Utf8Path::new(&format!("{sc_dir}/libsidecar_lite.so")).exists()
    {
        note("baking sidecar_lite from cargo-bay");
        fs::create_dir_all("/opt/oxide/sidecar").ok();
        for f in ["scadm", "libsidecar_lite.so"] {
            fs::copy(
                format!("{sc_dir}/{f}"),
                format!("/opt/oxide/sidecar/{f}"),
            )
            .map_err(|e| anyhow::anyhow!("bake sidecar {f}: {e}"))?;
        }
        run("chmod", &["+x", "/opt/oxide/sidecar/scadm"]);
    } else {
        bail!("sidecar not staged at {sc_dir}");
    }

    // Measurement corpus staged by `image create --from-tuf`; the preseed
    // serves these instead of the embedded fake corpus when present.
    let meas_dir = format!("{CARGO_BAY}/measurements");
    if let Ok(entries) = Utf8Path::new(&meas_dir).read_dir_utf8() {
        fs::create_dir_all("/opt/oxide/measurements").ok();
        let mut n = 0;
        for e in entries.flatten() {
            let name = e.file_name();
            fs::copy(e.path(), format!("/opt/oxide/measurements/{name}"))
                .map_err(|e| anyhow::anyhow!("bake corpus {name}: {e}"))?;
            n += 1;
        }
        note(format!("baked {n} measurement corpus artifacts"));
    }

    bake_agent()?;

    note("baking voxel-switch-enforcer SMF service");
    fs::create_dir_all("/lib/svc/manifest/site").ok();
    let manifest = "/lib/svc/manifest/site/voxel-switch-enforcer.xml";
    fs::write(manifest, SWITCH_ENFORCER_MANIFEST)
        .map_err(|e| anyhow::anyhow!("write {manifest}: {e}"))?;
    if run("svccfg", &["import", manifest]) {
        note("imported voxel-switch-enforcer");
    } else {
        warn(
            "svccfg import voxel-switch-enforcer failed (manifest staged for boot-time import)",
        );
    }

    note("baking voxel-boot SMF service");
    let manifest = "/lib/svc/manifest/site/voxel-boot.xml";
    fs::write(manifest, BOOT_MANIFEST)
        .map_err(|e| anyhow::anyhow!("write {manifest}: {e}"))?;
    if !run("svccfg", &["import", manifest]) {
        warn(
            "svccfg import voxel-boot failed (manifest staged for boot-time import)",
        );
    }

    let artifacts = capture("find", &["/opt/oxide", "-name", "*.tar.gz"])
        .map(|o| o.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);
    // Clearing /etc/path_to_inst is the bake's LAST exec before capture;
    // doing it here doesn't stick (later steps regenerate it for this VM).
    mark_ready(&format!(
        "voxel-cp version={version} unpacked_artifacts={artifacts}"
    ))
}

/// Omicron checkout, cargo home and rustup home, one tree on the instance's
/// own disk.
const WORK: &str = "/work";
const OMICRON_REPO: &str = "https://github.com/oxidecomputer/omicron";

/// Helios builder image: git, rustup, omicron's builder prerequisites and the
/// staged omicron rev checked out under /work. No compile: the target dir
/// belongs to the builder instance. No baked agent: voxel-init is staged per
/// run to match the driving voxel binary.
pub fn build_builder_image() -> Result<()> {
    let version = std::env::var("VOXEL_BUILDER_VERSION")
        .unwrap_or_else(|_| "unknown".into());
    let rev_file = format!("{CARGO_BAY}/omicron-rev");
    let rev = fs::read_to_string(&rev_file)
        .map_err(|e| anyhow::anyhow!("read {rev_file}: {e}"))?
        .trim()
        .to_string();
    if rev.is_empty() {
        bail!("{rev_file} is empty");
    }

    bring_up_network()?;
    pkg_install(&["git", "rsync"])?;

    fs::create_dir_all(WORK)
        .map_err(|e| anyhow::anyhow!("mkdir {WORK}: {e}"))?;
    // Toolchains and the cargo registry live under /work. PATH carries the
    // out/ dirs the prerequisites script fills and then checks.
    let omicron = format!("{WORK}/omicron");
    let path = format!(
        "{omicron}/out/cockroachdb/bin:{omicron}/out/clickhouse:\
         {omicron}/out/dendrite-stub/bin:/work/cargo/bin:/opt/ooce/bin:{}",
        std::env::var("PATH").unwrap_or_default()
    );
    let envs = [
        ("RUSTUP_HOME", "/work/rustup"),
        ("CARGO_HOME", "/work/cargo"),
        ("PATH", path.as_str()),
    ];
    fs::write(
        format!("{WORK}/env.sh"),
        "export RUSTUP_HOME=/work/rustup CARGO_HOME=/work/cargo\n\
         export PATH=/work/omicron/out/cockroachdb/bin:/work/omicron/out/clickhouse:\
         /work/omicron/out/dendrite-stub/bin:/work/cargo/bin:/opt/ooce/bin:$PATH\n",
    )
    .map_err(|e| anyhow::anyhow!("write {WORK}/env.sh: {e}"))?;
    let profile = "/root/.profile";
    let mut text = fs::read_to_string(profile).unwrap_or_default();
    if !text.contains("/work/env.sh") {
        text.push_str(". /work/env.sh\n");
        fs::write(profile, text)
            .map_err(|e| anyhow::anyhow!("write {profile}: {e}"))?;
    }

    note("installing rustup");
    if !run(
        "curl",
        &[
            "--proto",
            "=https",
            "--tlsv1.2",
            "-sSfL",
            "https://sh.rustup.rs",
            "-o",
            "/tmp/rustup-init.sh",
        ],
    ) {
        bail!("download the rustup installer");
    }
    if !crate::sys::run_env(
        "sh",
        &[
            "/tmp/rustup-init.sh",
            "-y",
            "--profile",
            "minimal",
            "--no-modify-path",
        ],
        &envs,
    ) {
        bail!("install rustup");
    }

    note(format!("cloning omicron {rev} -> {omicron}"));
    if !run("git", &["clone", OMICRON_REPO, &omicron]) {
        bail!("clone omicron");
    }
    if !run("git", &["-C", &omicron, "checkout", "--quiet", &rev]) {
        bail!("checkout omicron {rev}");
    }
    std::env::set_current_dir(&omicron)
        .map_err(|e| anyhow::anyhow!("cd {omicron}: {e}"))?;

    run_retrying(
        "./tools/install_builder_prerequisites.sh",
        &["-y"],
        &envs,
        8,
        15,
    )?;

    // The bake's cargo-bay copy stays on the disk. The rev request is
    // removed from it.
    let _ = fs::remove_file(&rev_file);
    let rustc = capture("sh", &["-c", ". /work/env.sh && rustc --version"])
        .unwrap_or_else(|| "?".into());
    mark_ready(&format!(
        "voxel-builder version={version} omicron={rev} rustc={}",
        rustc.trim()
    ))
}

/// Debian router image: install + enable FRR, bake the agent, scrub the
/// builder's DHCP identity. No topology config - `frr.conf` is generated per
/// topology and pushed at launch.
pub fn build_frr_image() -> Result<()> {
    let version =
        std::env::var("VOXEL_FRR_VERSION").unwrap_or_else(|_| "unknown".into());

    // --- reach apt ---
    // falcon's default ext link normally gives the node a DHCP NIC. Isolated
    // mode runs no DHCP server on the segment, so apply the staged static
    // address to the first non-loopback NIC instead.
    if let Some(net) = builder_net() {
        let links = capture("ip", &["-o", "link"]).unwrap_or_default();
        let iface = links
            .lines()
            .filter_map(|l| l.split(": ").nth(1))
            .find(|n| *n != "lo")
            .map(str::to_string);
        match iface {
            Some(ifc) => {
                note(format!(
                    "static builder net: {} via {} on {ifc}",
                    net.cidr, net.gateway
                ));
                run("ip", &["link", "set", &ifc, "up"]);
                run("ip", &["addr", "add", &net.cidr, "dev", &ifc]);
                run("ip", &["route", "add", "default", "via", &net.gateway]);
            }
            None => warn("builder-net staged but no ethernet NIC found"),
        }
    }
    // /etc/resolv.conf is a symlink to systemd-resolved's placeholder in
    // isolated mode (no DHCP populated systemd-networkd), so the target file
    // stays empty. Replace the symlink so the nameserver line sticks for apt.
    fs::remove_file("/etc/resolv.conf").ok();
    fs::write("/etc/resolv.conf", "nameserver 1.1.1.1\n")
        .map_err(|e| anyhow::anyhow!("write /etc/resolv.conf: {e}"))?;
    wait_for_dns("deb.debian.org");

    // apt-daily timers race the apt lock and can wipe FRR state.
    run_quiet(
        "systemctl",
        &["disable", "--now", "apt-daily-upgrade.timer", "apt-daily.timer"],
    );

    // --- install FRR (baked) ---
    let mut attempt = 0;
    loop {
        let ok = apt_get_noninteractive(&["update", "-y"])
            && apt_get_noninteractive(&[
                "install",
                "-y",
                "frr",
                "frr-pythontools",
                "jq",
                "openssh-server",
            ]);
        if ok {
            break;
        }
        attempt += 1;
        if attempt >= 25 {
            bail!("apt install failed after {attempt} attempts");
        }
        note(format!("apt attempt {attempt} failed; retrying"));
        std::thread::sleep(std::time::Duration::from_secs(2));
    }

    // bgpd + bfdd on (static mode uses BFD-tracked routes); frr.conf itself is
    // generated per topology at launch.
    replace_in_file(
        "/etc/frr/daemons",
        &[("bgpd=no", "bgpd=yes"), ("bfdd=no", "bfdd=yes")],
    );

    // Persistent forwarding; per-interface knobs are set at launch.
    fs::write(
        "/etc/sysctl.d/99-voxel-frr.conf",
        indoc! {"
            net.ipv4.ip_forward=1
            net.ipv6.conf.all.forwarding=1
        "},
    )
    .map_err(|e| anyhow::anyhow!("write sysctl conf: {e}"))?;
    run("sysctl", &["-p", "/etc/sysctl.d/99-voxel-frr.conf"]);

    run_quiet("systemctl", &["enable", "frr"]);
    run_quiet("systemctl", &["enable", "ssh"]);

    bake_agent()?;

    // --- scrub the builder's DHCP identity ---
    // The builder may have leased its address over DHCP during this build (LAN
    // mode). A lease DB carried into the image makes every router clone
    // re-request the builder's old address at boot. Wipe the leases and reset
    // machine-id (an empty file regenerates on first boot) so each clone builds
    // a fresh identity. Harmless in isolated mode, which never DHCPs.
    for path in glob_dhclient_leases() {
        fs::remove_file(&path).ok();
    }
    fs::write("/etc/machine-id", "").ok();
    fs::remove_file("/var/lib/dbus/machine-id").ok();

    let frr_ver = capture("dpkg-query", &["-W", "-f=${Version}", "frr"])
        .unwrap_or_else(|| "?".into());
    mark_ready(&format!("voxel-frr version={version} frr={frr_ver}"))
}

/// `apt-get` with the noninteractive frontend the baked install needs.
fn apt_get_noninteractive(args: &[&str]) -> bool {
    crate::sys::run_env(
        "apt-get",
        args,
        &[("DEBIAN_FRONTEND", "noninteractive")],
    )
}

/// `/var/lib/dhcp/dhclient*.leases` - the shell used a glob; enumerate instead.
fn glob_dhclient_leases() -> Vec<String> {
    let dir = "/var/lib/dhcp";
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("dhclient") && n.ends_with(".leases"))
        .map(|n| format!("{dir}/{n}"))
        .collect()
}
