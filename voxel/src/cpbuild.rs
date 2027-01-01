// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `voxel image create` - the per-commit control-plane build.
//!
//! Two source modes. From source: clone and build omicron, package, bake.
//! `--from-tuf <repo.zip>`: no omicron build at all. Zones and measurement
//! corpus come from the repo's artifacts (byte exact, so the reconfigurator
//! can noop-convert against the repo), and the global-zone software
//! (sled-agent, switch zone, propolis, maghemite) is lifted from the repo's
//! host OS phase 2 payload, whose /opt/oxide is the installed form of it all.
//! The repo's switch zone carries the tofino build of dendrite, so the softnpu
//! build that releng ships beside the artifacts replaces it. For a repo without
//! one, the prebuilt softnpu dendrite its omicron commit pins stands in, but
//! only if the repo's own dendrite is the one that commit pins. OPTE comes from
//! the host OS too. Omicron's prerequisites script and sled config sources also
//! come from the repo, or for a repo without them from GitHub at its commit.
//! Only voxel's own agent is never
//! the repo's.
//!
//! In every mode sidecar-lite comes with the softnpu dendrite, see
//! `stage_sidecar`.

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use std::process::Command;

use crate::imagebuild::{
    BakeOpts, SLED_INIT, bake, build_root, builder_network, fresh_cargo_bay,
    stage_agent,
};
use crate::zfs;

/// The sidecar-lite rev for a softnpu dendrite that comes without one. TODO
/// repin to main once zl/multicast merges.
const SIDECAR_LITE_REV: &str = "6f3311e8acd7e7e95c167aab61188355a93afe72";
const SIDECAR_URL: &str = "https://buildomat.eng.oxide.computer/public/file/oxidecomputer/sidecar-lite/release";

/// Build flags matching the validated recipe for building omicron on Helios.
/// pg_config (libpq) comes from /opt/ooce/bin, added to PATH below.
pub(crate) const OMICRON_RUSTFLAGS: &str = "--cfg svcadm_autoclear \
     -C link-arg=-R/usr/platform/oxide/lib/amd64 \
     -C link-arg=-Wl,-znocompstrtab --cfg tokio_unstable";

pub(crate) struct CpBuild<'a> {
    /// Image label; the image is named `voxel-cp-<label>`.
    pub label: &'a str,
    /// The omicron checkout to build.
    pub omicron_src: Utf8PathBuf,
    /// `--src`: build the checkout in place, no clone or checkout, so a dev's
    /// working-tree edits are what gets built.
    pub as_is: bool,
    /// Commit/tag to check out when not `as_is`.
    pub commit: Option<&'a str>,
    /// Gimlet SP count baked into the build-time smf configs.
    pub num_gimlets: usize,
    pub dataset: &'a str,
    pub external: Option<&'a voxel_config::External>,
    pub propolis_binary: Option<&'a str>,
}

/// The omicron sha voxel's own rack-init-config dependency is pinned to. Empty while
/// the dependency is a path dep. Set by build.rs from Cargo.lock.
pub(crate) const PINNED_OMICRON_REV: &str =
    env!("RACK_INIT_CONFIG_OMICRON_REV");

/// `voxel image create`: resolve the omicron source and the image name, then
/// build. With `--src` the checkout is built as-is and `commit` is the label.
pub(crate) async fn create(
    commit: Option<&str>,
    src: Option<&Utf8Path>,
    from_tuf: Option<&Utf8Path>,
    sled_agent: Option<&Utf8Path>,
    dataset: &str,
    external: Option<&voxel_config::External>,
    propolis_binary: Option<&str>,
) -> Result<()> {
    if let Some(repo) = from_tuf {
        if src.is_some() {
            bail!("--from-tuf and --src are mutually exclusive");
        }
        let t = crate::tufrepo::TufRepoSource::load(repo)?;
        return create_from_tuf(
            t,
            commit,
            sled_agent,
            dataset,
            external,
            propolis_binary,
        )
        .await;
    }
    let (label, omicron_src, as_is) = match src {
        Some(s) => {
            let s = s
                .canonicalize_utf8()
                .with_context(|| format!("resolve --src {s}"))?;
            if !s.join("package-manifest.toml").exists() {
                bail!(
                    "{s} doesn't look like an omicron checkout (no package-manifest.toml)"
                );
            }
            let label = match commit {
                Some(l) => l.to_string(),
                None => crate::image::head_short_sha(&s)?,
            };
            (label, s, true)
        }
        None => {
            let commit = match commit {
                Some(c) => c.to_string(),
                None if !PINNED_OMICRON_REV.is_empty() => {
                    eprintln!(
                        "[voxel] no commit given; using voxel's pinned omicron {PINNED_OMICRON_REV}"
                    );
                    PINNED_OMICRON_REV.to_string()
                }
                None => bail!("a <COMMIT> is required (or pass --src <path>)"),
            };
            if !PINNED_OMICRON_REV.is_empty()
                && !PINNED_OMICRON_REV.starts_with(&commit)
            {
                eprintln!(
                    "[voxel] WARN: {commit} is not the omicron rev voxel is pinned to \
                     ({PINNED_OMICRON_REV}); the generated config-rss may not match this image"
                );
            }
            let build_root = std::env::var("BUILD_ROOT").unwrap_or_else(|_| {
                format!(
                    "{}/voxel-builds",
                    std::env::var("HOME").unwrap_or_else(|_| "/root".into())
                )
            });
            let src =
                Utf8PathBuf::from(build_root).join(format!("omicron-{commit}"));
            (commit, src, false)
        }
    };
    let num_gimlets = num_gimlets();
    create_cp(CpBuild {
        label: &label,
        omicron_src,
        as_is,
        commit: if as_is { None } else { Some(&label) },
        num_gimlets,
        dataset,
        external,
        propolis_binary,
    })
    .await
}

/// The image a TUF repo bakes to. Named by the repo's contents as well as its
/// commit, since rebuilds of one commit differ. `image.cp_commit` reads the
/// commit back.
pub(crate) fn tuf_image(t: &crate::tufrepo::TufRepoSource) -> String {
    format!("voxel-cp-{}-tuf-{}", t.commit, t.content_id())
}

/// Whether the image build for `t` can get at the repo's host OS. Lifting it
/// out of the repo takes lofi and a pool import, which only the global zone can
/// do. In a topology zone it has to be there already, which
/// `heading engage --zone` sees to.
pub(crate) fn tuf_preflight(t: &crate::tufrepo::TufRepoSource) -> Result<()> {
    if HostOs::new(t, &build_root()?).phase2.exists() {
        return Ok(());
    }
    let out = Command::new("zonename").output().context("run zonename")?.stdout;
    let zone = String::from_utf8_lossy(&out).trim().to_string();
    if zone != "global" {
        let name = zone.strip_prefix("voxel-").unwrap_or("<name>");
        bail!(
            "building an image from a TUF repo imports the repo's host OS \
             pool, which only the global zone can do; from there, run \
             `pfexec voxel heading <repo.zip> engage --zone {name}`"
        );
    }
    Ok(())
}

/// Build `tuf_image(&t)` from the repo. `commit` optionally spells out the
/// repo's omicron rev; `sled_agent` replaces the repo's sled-agent.
pub(crate) async fn create_from_tuf(
    t: crate::tufrepo::TufRepoSource,
    commit: Option<&str>,
    sled_agent: Option<&Utf8Path>,
    dataset: &str,
    external: Option<&voxel_config::External>,
    propolis_binary: Option<&str>,
) -> Result<()> {
    tuf_preflight(&t)?;
    eprintln!(
        "[voxel] TUF source {}: system version {}, omicron {}",
        t.path, t.system_version, t.commit
    );
    if let Some(c) = commit
        && !c.starts_with(&t.commit)
    {
        bail!("commit {c} is not the repo's omicron rev {}", t.commit);
    }
    if !PINNED_OMICRON_REV.starts_with(&t.commit) {
        eprintln!(
            "[voxel] the repo is omicron {}; voxel's generated config-rss \
             tracks {PINNED_OMICRON_REV}, so a schema change between them \
             shows up at commissioning",
            t.commit
        );
    }
    // GitHub serves raw files by abbreviated sha too.
    let rev = commit.unwrap_or(&t.commit).to_string();
    create_cp_tuf(
        t,
        &rev,
        sled_agent,
        num_gimlets(),
        dataset,
        external,
        propolis_binary,
    )
    .await
}

pub(crate) async fn create_cp(b: CpBuild<'_>) -> Result<()> {
    if std::env::consts::OS != "solaris" && !cfg!(target_os = "illumos") {
        // Belt and braces: the omicron build and falcon are Helios-only.
        eprintln!("[voxel] warning: control-plane builds are Helios-only");
    }
    let root = build_root()?;
    let cargo_bay = fresh_cargo_bay("vbuild")?;
    let src = &b.omicron_src;
    let image_name = format!("voxel-cp-{}", b.label);

    // --- 1. clone + checkout --------------------------------------------------
    if b.as_is {
        if !src.exists() {
            bail!("--src {src} not found");
        }
        eprintln!("[voxel] building --src checkout {src}");
    } else {
        let commit = b.commit.context("a commit is required without --src")?;
        if !src.join(".git").exists() {
            if let Some(parent) = src.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            eprintln!("[voxel] cloning omicron -> {src}");
            let repo = std::env::var("OMICRON_REPO").unwrap_or_else(|_| {
                "https://github.com/oxidecomputer/omicron".into()
            });
            run(
                Command::new("git").arg("clone").arg(&repo).arg(src),
                "git clone omicron",
            )?;
        }
        eprintln!("[voxel] checking out {commit}");
        // A fetch failure is tolerable: the commit may already be local.
        let _ = Command::new("git")
            .arg("-C")
            .arg(src)
            .args(["fetch", "--all", "--tags", "-q"])
            .status();
        run(
            Command::new("git")
                .arg("-C")
                .arg(src)
                .args(["checkout", "-q", commit]),
            "git checkout",
        )?;
        // Drop leftover local edits so the pinned commit builds pristine.
        run(
            Command::new("git")
                .arg("-C")
                .arg(src)
                .args(["checkout", "-q", "--", "."]),
            "git restore tracked files",
        )?;
    }

    // Read before the build renders into the checkout.
    let stamp = git_stamp(src)?;

    // --- 2. prerequisites + softnpu machinery --------------------------------
    eprintln!("[voxel] install_builder_prerequisites.sh -y");
    run(
        omicron_cmd(src, "./tools/install_builder_prerequisites.sh").arg("-y"),
        "install_builder_prerequisites",
    )?;
    eprintln!("[voxel] ci_download_softnpu_machinery (out/npuzone)");
    run(
        &mut omicron_cmd(src, "./tools/ci_download_softnpu_machinery"),
        "ci_download_softnpu_machinery",
    )?;

    // --- 3. build the package tools ------------------------------------------
    eprintln!(
        "[voxel] cargo build --release omicron-package xtask xtask-downloader"
    );
    run(
        omicron_cmd(src, toolchain_bin("cargo").as_str()).args([
            "build",
            "--release",
            "-p",
            "omicron-package",
            "-p",
            "xtask",
            "-p",
            "xtask-downloader",
        ]),
        "cargo build omicron package tools",
    )?;

    // --- 4. render build-time smf configs ------------------------------------
    eprintln!(
        "[voxel] rendering build-time smf configs from voxel-config (gimlets={})",
        b.num_gimlets
    );
    crate::image::render_smf(src, b.num_gimlets)?;

    // --- 5. package the control plane ----------------------------------------
    // `-p a4x2` is omicron's own package preset, not the retired testbed crate.
    eprintln!("[voxel] omicron-package target create -p a4x2");
    run(
        omicron_cmd(src, "./target/release/omicron-package")
            .args(["-t", "default", "target", "create", "-p", "a4x2"]),
        "omicron-package target create",
    )?;
    eprintln!("[voxel] omicron-package package (~11 min)");
    run(
        omicron_cmd(src, "./target/release/omicron-package").arg("package"),
        "omicron-package package",
    )?;

    // --- 6. stage the curated omicron dir into the builder cargo-bay ---------
    let stage = cargo_bay.join("omicron");
    eprintln!("[voxel] staging omicron build -> {stage}");
    std::fs::create_dir_all(&stage)
        .with_context(|| format!("mkdir {stage}"))?;
    let mut rsync = omicron_cmd(src, "rsync");
    stage_rsync_args(&mut rsync);
    rsync.args(STAGE_PATHS).arg(format!("{stage}/"));
    run(&mut rsync, "rsync omicron -> cargo-bay")?;

    bake_cp(CpBake {
        root: &root,
        cargo_bay: &cargo_bay,
        image_name: &image_name,
        dataset: b.dataset,
        external: b.external,
        checkout: src,
        stamp: &stamp,
        propolis_binary: b.propolis_binary,
    })
    .await
}

/// The sled-agent SP count baked into the build-time smf configs.
pub(crate) fn num_gimlets() -> usize {
    std::env::var("NUM_GIMLETS").ok().and_then(|g| g.parse().ok()).unwrap_or(4)
}

/// What a built omicron tree contributes to the image: the package tools,
/// the packaged zones under out/, the smf configs and the tools scripts.
pub(crate) const STAGE_PATHS: &[&str] = &[
    "tools",
    "out",
    "smf",
    "package-manifest.toml",
    "target/release/omicron-package",
    "target/release/xtask",
    "target/release/xtask-downloader",
];

/// out/ entries the image does not need: host-side downloads and
/// release-build residue. The zones unpack in-guest from the tarballs kept.
pub(crate) const STAGE_EXCLUDES: &[&str] = &[
    "out/downloads",
    "out/clickhouse",
    "out/cockroachdb",
    "out/dendrite-stub",
    "out/mgd",
    "out/transceiver-control",
    "out/console-assets",
    "out/releng",
    "out/versioned",
];

/// The rsync flags for staging. Content only, because chgrp fails for
/// non-root. Symlinks resolved, because a link whose target falls outside
/// the staged subset would dangle and abort the guest's p9kp pull. Plus the
/// out/ excludes.
pub(crate) fn stage_rsync_args(rsync: &mut Command) {
    rsync.args(["-a", "--no-owner", "--no-group", "-L"]);
    for ex in STAGE_EXCLUDES {
        rsync.arg("--exclude").arg(ex);
    }
}

/// The omicron commit an image was built from, and whether the tree had
/// uncommitted changes. Stamped on the image as zfs properties.
pub(crate) struct CpStamp {
    pub commit: String,
    pub dirty: bool,
}

/// Read the stamp from a local checkout.
pub(crate) fn git_stamp(src: &Utf8Path) -> Result<CpStamp> {
    let git = |args: &[&str]| -> Result<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(src)
            // Under pfexec the checkout is usually owned by the invoking
            // user, which git rejects as dubious ownership.
            .arg("-c")
            .arg(format!("safe.directory={src}"))
            .args(args)
            .output()
            .with_context(|| format!("run git {} in {src}", args.join(" ")))?;
        if !out.status.success() {
            bail!(
                "git {} in {src} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let mut status = vec!["status", "--porcelain", "--"];
    let excludes = dirty_excludes();
    status.extend(excludes.iter().map(String::as_str));
    Ok(CpStamp {
        commit: git(&["rev-parse", "HEAD"])?,
        dirty: !git(&status)?.is_empty(),
    })
}

/// git pathspecs that leave the files voxel renders out of the dirty check.
pub(crate) fn dirty_excludes() -> Vec<String> {
    crate::image::RENDERED_SMF.iter().map(|f| format!(":!{f}")).collect()
}

/// The tail every source-built cp image shares once its omicron tree is
/// staged in the cargo-bay: sidecar, agent, bake, stamps.
pub(crate) struct CpBake<'a> {
    pub root: &'a Utf8Path,
    pub cargo_bay: &'a Utf8Path,
    pub image_name: &'a str,
    pub dataset: &'a str,
    pub external: Option<&'a voxel_config::External>,
    /// A checkout, or a stub shaped like one: the sled schema sources and
    /// tools/permslip_staging.
    pub checkout: &'a Utf8Path,
    pub stamp: &'a CpStamp,
    pub propolis_binary: Option<&'a str>,
}

pub(crate) async fn bake_cp(b: CpBake<'_>) -> Result<()> {
    stage_sidecar(
        b.root,
        &b.cargo_bay.join("omicron/out/dendrite-softnpu.tar.gz"),
        &b.cargo_bay.join("sidecar"),
    )?;
    stage_agent(&SLED_INIT, b.cargo_bay)?;
    // The firmware omicron pins, for `launch --emu`. Without it the image
    // still launches; an emulated fleet then needs --sp-firmware.
    let firmware = match crate::permslip::fetch_firmware(
        b.checkout,
        &b.root.join(".permslip-fw"),
    ) {
        Ok(dir) => Some(dir),
        Err(e) => {
            eprintln!(
                "[voxel] WARN: no emulated-fleet firmware for this image \
                     ({e:#}); `launch --emu` will need --sp-firmware"
            );
            None
        }
    };

    let network = builder_network(b.external)?;
    bake(BakeOpts {
        base_image: crate::imagebuild::HELIOS_BASE,
        role: "cp",
        cargo_bay: b.cargo_bay,
        image_name: b.image_name,
        dataset: b.dataset,
        disk_gb: 100,
        mem_gb: 16,
        cores: 8,
        network: &network,
        propolis_binary: b.propolis_binary,
    })
    .await?;

    // Launch reads the sled schema and provenance from the image itself
    // instead of re-deriving them from a checkout.
    let (data_links, disks) = crate::topo::schema_from_checkout(b.checkout)
        .with_context(|| {
            format!("read sled-agent config schema from {}", b.checkout)
        })?;
    let dirty = b.stamp.dirty.to_string();
    let mut props = vec![
        (crate::topo::PROP_DATA_LINKS, data_links.as_str()),
        (crate::topo::PROP_DISKS, disks.as_str()),
        (crate::topo::PROP_OMICRON_COMMIT, b.stamp.commit.as_str()),
        (crate::topo::PROP_OMICRON_DIRTY, dirty.as_str()),
    ];
    if let Some(dir) = &firmware {
        props.push((crate::topo::PROP_TUF_FW, dir.as_str()));
    }
    zfs::set(
        &zfs::Dataset::new(format!("{}/img/{}", b.dataset, b.image_name))?,
        &props,
    )?;

    println!("built image {}", b.image_name);
    Ok(())
}

const SIDECAR_FILES: [&str; 2] = ["scadm", "libsidecar_lite.so"];

/// Where a softnpu dendrite zone carries the sidecar-lite its dpd works with,
/// in the order of `SIDECAR_FILES`.
const DENDRITE_SIDECAR: [&str; 2] = [
    "root/opt/oxide/dendrite/bin/scadm",
    "root/opt/oxide/dendrite/sidecar-lite/libsidecar_lite.so",
];

/// Stage sidecar-lite's scadm + libsidecar_lite.so for the image. dpd writes
/// table entries in the layout sidecar-lite defines, so the ones packaged with
/// `dendrite` are used. A dendrite from before it packaged them gets
/// `SIDECAR_LITE_REV`. The environment overrides both: `SIDECAR_LITE_DIR` names
/// a local build's directory, `SIDECAR_LITE_REV` a rev CI built.
fn stage_sidecar(
    build_root: &Utf8Path,
    dendrite: &Utf8Path,
    dest: &Utf8Path,
) -> Result<()> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let from = stage_sidecar_from(
        var("SIDECAR_LITE_DIR"),
        var("SIDECAR_LITE_REV"),
        build_root,
        dendrite,
        dest,
    )?;
    eprintln!("[voxel] staged sidecar-lite: {from}");
    Ok(())
}

/// `stage_sidecar` with the overrides given, returning where it came from.
fn stage_sidecar_from(
    dir: Option<String>,
    rev: Option<String>,
    build_root: &Utf8Path,
    dendrite: &Utf8Path,
    dest: &Utf8Path,
) -> Result<String> {
    std::fs::create_dir_all(dest).with_context(|| format!("mkdir {dest}"))?;
    Ok(match (dir, rev) {
        (Some(_), Some(_)) => {
            bail!("set only one of SIDECAR_LITE_DIR and SIDECAR_LITE_REV")
        }
        (Some(dir), None) => {
            for f in SIDECAR_FILES {
                let src = Utf8Path::new(&dir).join(f);
                std::fs::copy(&src, dest.join(f))
                    .with_context(|| format!("stage {src}"))?;
            }
            format!("{dir} (SIDECAR_LITE_DIR)")
        }
        (None, Some(rev)) => {
            fetch_sidecar(build_root, &rev, dest)?;
            format!("rev {rev} (SIDECAR_LITE_REV)")
        }
        (None, None) if extract_sidecar(dendrite, dest)? => {
            "the softnpu dendrite's own".to_string()
        }
        (None, None) => {
            fetch_sidecar(build_root, SIDECAR_LITE_REV, dest)?;
            format!(
                "rev {SIDECAR_LITE_REV}, voxel's pin, since the softnpu \
                 dendrite has none"
            )
        }
    })
}

/// Extract the sidecar-lite in a softnpu dendrite zone to `dest`. False if the
/// zone has none.
fn extract_sidecar(dendrite: &Utf8Path, dest: &Utf8Path) -> Result<bool> {
    let f = std::fs::File::open(dendrite)
        .with_context(|| format!("open {dendrite}"))?;
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(f));
    let mut found = Vec::new();
    for entry in ar.entries().with_context(|| format!("read {dendrite}"))? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let Some((name, _)) = SIDECAR_FILES
            .into_iter()
            .zip(DENDRITE_SIDECAR)
            .find(|(_, src)| path == Utf8Path::new(src))
        else {
            continue;
        };
        entry
            .unpack(dest.join(name))
            .with_context(|| format!("extract {name} from {dendrite}"))?;
        found.push(name);
    }
    if !found.is_empty() && found.len() != SIDECAR_FILES.len() {
        bail!("{dendrite} has only {} of sidecar-lite", found.join(", "));
    }
    Ok(!found.is_empty())
}

/// Fetch sidecar-lite via a rev-keyed cache. Only the host reaches buildomat.
fn fetch_sidecar(
    build_root: &Utf8Path,
    rev: &str,
    dest: &Utf8Path,
) -> Result<()> {
    let cache = build_root.join(format!(".sidecar-lite/{rev}"));
    std::fs::create_dir_all(&cache)
        .with_context(|| format!("mkdir {cache}"))?;
    for artifact in SIDECAR_FILES {
        let cached = cache.join(artifact);
        if std::fs::metadata(&cached).map(|m| m.len() == 0).unwrap_or(true) {
            eprintln!("[voxel] fetching {artifact} @ {rev}");
            run(
                Command::new("curl")
                    .args(["-sSfL", "--retry", "10", "-o"])
                    .arg(&cached)
                    .arg(format!("{SIDECAR_URL}/{rev}/{artifact}")),
                "fetch sidecar artifact",
            )?;
        }
        let _ = Command::new("chmod").arg("+x").arg(&cached).status();
        std::fs::copy(&cached, dest.join(artifact))
            .with_context(|| format!("stage {artifact}"))?;
    }
    Ok(())
}

/// `--from-tuf`: build the image from the repo's own artifacts with no
/// omicron compile. See the module doc for the sourcing.
async fn create_cp_tuf(
    t: crate::tufrepo::TufRepoSource,
    rev: &str,
    sled_agent: Option<&Utf8Path>,
    num_gimlets: usize,
    dataset: &str,
    external: Option<&voxel_config::External>,
    propolis_binary: Option<&str>,
) -> Result<()> {
    let root = build_root()?;
    let cargo_bay = fresh_cargo_bay("vbuild")?;
    std::fs::create_dir_all(&cargo_bay)
        .with_context(|| format!("mkdir {cargo_bay}"))?;
    // An override makes it a different image from the repo's own.
    let image_name = match sled_agent {
        Some(_) => format!("{}-sa", tuf_image(&t)),
        None => tuf_image(&t),
    };

    // --- 1. zones + measurement corpus, byte exact from the repo -------------
    let zones = t.extract_zones_into(&cargo_bay.join("zones"))?;
    eprintln!("[voxel] extracted {} zones from {}", zones.len(), t.path);
    let n = t.extract_corpus_into(&cargo_bay.join("measurements"))?;
    eprintln!("[voxel] extracted {n} measurement corpus artifacts");

    // --- 2. global-zone software from the host phase 2 payload ---------------
    let host = lift_host_os(&t, &root)?;
    // A copy, since the switch zone and maybe the sled-agent get replaced.
    run(
        Command::new("cp").args([
            "-rp",
            host.gz.as_str(),
            cargo_bay.join("gz").as_str(),
        ]),
        "stage the host OS's /opt/oxide",
    )?;
    run(
        Command::new("cp").args([
            "-rp",
            host.opte.as_str(),
            cargo_bay.join("opte").as_str(),
        ]),
        "stage the host OS's OPTE",
    )?;

    // Emulated-fleet firmware, so the SPs a launch flashes come from the same
    // release as the zones rather than from hand-staged files.
    let fw_dir = root.join(format!(".tuf-fw/{}", host.key));
    let fw = t.extract_firmware_into(&fw_dir)?;
    eprintln!("[voxel] extracted SP/RoT firmware -> {fw_dir}");

    // Ship the host artifacts: voxel-init seeds each M.2 boot image from them
    // at launch, and the phase 1 rom seeds the SP QSPI.
    let host_dir = cargo_bay.join("host");
    std::fs::create_dir_all(&host_dir)
        .with_context(|| format!("mkdir {host_dir}"))?;
    std::fs::copy(&host.boot_image, host_dir.join("boot-image.img"))
        .context("stage host boot image")?;
    std::fs::copy(&host.phase1, host_dir.join("phase1-gimlet.rom"))
        .context("stage host phase 1 rom")?;

    // The phase 2 sled-agent detects softnpu scrimlets at runtime, so this is
    // an override: a sled-agent package staged over the phase 2 one.
    if let Some(pkg) = sled_agent {
        let dir = cargo_bay.join("gz/sled-agent");
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("clear {dir}"))?;
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("mkdir {dir}"))?;
        let f =
            std::fs::File::open(pkg).with_context(|| format!("open {pkg}"))?;
        if pkg.as_str().ends_with(".gz") {
            tar::Archive::new(flate2::read::GzDecoder::new(f)).unpack(&dir)
        } else {
            tar::Archive::new(f).unpack(&dir)
        }
        .with_context(|| format!("unpack {pkg}"))?;
        std::fs::copy(
            dir.join("pkg/manifest.xml"),
            cargo_bay.join("gz/sled-agent.xml"),
        )
        .context("stage the softnpu sled-agent SMF manifest")?;
        eprintln!("[voxel] staged sled-agent from {pkg}");
    }

    // --- 3. omicron's prerequisites script, with voxel's OPTE install --------
    let omicron_src = tuf_omicron_src(&t, &root, rev)?;
    let tools = cargo_bay.join("tools");
    std::fs::create_dir_all(&tools)
        .with_context(|| format!("mkdir {tools}"))?;
    std::fs::copy(
        omicron_src.join("tools").join(PREREQUISITES),
        tools.join(PREREQUISITES),
    )
    .with_context(|| format!("stage tools/{PREREQUISITES}"))?;
    std::fs::write(tools.join("install_opte.sh"), INSTALL_OPTE)
        .context("stage tools/install_opte.sh")?;

    // --- 4. softnpu dendrite over the repo's ASIC switch zone ----------------
    let dendrite = tuf_softnpu_dendrite(
        &t,
        &root,
        rev,
        &cargo_bay.join("gz/switch.tar.gz"),
    )?;
    record_dendrite(&root, &cargo_bay.join("gz/switch.tar.gz"), &dendrite)?;
    let scrimlets = [0usize, num_gimlets.saturating_sub(1)];
    let fleet = voxel_config::sp::SpFleet::sim(num_gimlets);
    let mgs_config = voxel_config::mgs::switch_config(0, &fleet, &scrimlets);
    recompose_switch_zone(
        &cargo_bay.join("gz/switch.tar.gz"),
        &dendrite,
        &mgs_config,
    )?;

    // --- 5. sidecar-lite + the agent ------------------------------------------
    stage_sidecar(&root, &dendrite, &cargo_bay.join("sidecar"))?;
    stage_agent(&SLED_INIT, &cargo_bay)?;

    // --- 6. bake ---------------------------------------------------------------
    let network = builder_network(external)?;
    bake(BakeOpts {
        base_image: crate::imagebuild::HELIOS_BASE,
        role: "cp",
        cargo_bay: &cargo_bay,
        image_name: &image_name,
        dataset,
        disk_gb: 100,
        mem_gb: 16,
        cores: 8,
        network: &network,
        propolis_binary,
    })
    .await?;

    // --- 7. stamps -------------------------------------------------------------
    let (data_links, disks) =
        crate::topo::schema_from_checkout(&omicron_src)
            .context("derive sled schema from the repo's omicron sources")?;
    zfs::set(
        &zfs::Dataset::new(format!("{dataset}/img/{image_name}"))?,
        &[
            (crate::topo::PROP_DATA_LINKS, data_links.as_str()),
            (crate::topo::PROP_DISKS, disks.as_str()),
            (crate::topo::PROP_TUF_VERSION, &t.system_version),
            (crate::topo::PROP_TUF_FW, fw_dir.as_str()),
        ],
    )?;

    println!("built image {image_name}");
    println!(
        "\nthe image carries this release's emulated-fleet firmware and launch \
         uses it automatically.\n[sp] paths are only a fallback, for an image \
         built without --from-tuf:\n\
         gimlet_image = \"{}\"\n\
         sidecar_image = \"{}\"\n\
         rot_image = \"{}\"\n\
         bootleby_image = \"{}\"",
        fw.gimlet, fw.sidecar, fw.rot_a, fw.bootleby
    );
    Ok(())
}

/// A TUF repo's host OS, unpacked under a build root.
pub(crate) struct HostOs {
    /// Names the files below, from the repo's host artifact.
    key: String,
    boot_image: Utf8PathBuf,
    phase1: Utf8PathBuf,
    /// Has the two below.
    phase2: Utf8PathBuf,
    /// The phase 2 /opt/oxide and the sled-agent SMF manifest.
    gz: Utf8PathBuf,
    /// The phase 2 `OPTE_FILES`.
    opte: Utf8PathBuf,
}

impl HostOs {
    fn new(t: &crate::tufrepo::TufRepoSource, build_root: &Utf8Path) -> Self {
        let dir = build_root.join(".tuf-host");
        let key: String = t.host_sha().chars().take(12).collect();
        let phase2 = dir.join(format!("phase2-{key}"));
        Self {
            boot_image: dir.join(format!("boot-image-{key}.img")),
            phase1: dir.join(format!("phase1-{key}.rom")),
            gz: phase2.join("gz"),
            opte: phase2.join("opte"),
            phase2,
            key,
        }
    }
}

/// Unpack the repo's host OS under `build_root`, unless it already is. `phase2`
/// is moved into place last, so it exists only when the rest does. The build root
/// may be a topology zone's, which cannot do this itself.
pub(crate) fn lift_host_os(
    t: &crate::tufrepo::TufRepoSource,
    build_root: &Utf8Path,
) -> Result<HostOs> {
    let host = HostOs::new(t, build_root);
    if host.phase2.exists() {
        return Ok(host);
    }
    // The pool is imported under a fixed name.
    let _lock = crate::imagebuild::bake_lock()?;
    let dir = host.phase2.parent().context("the host OS cache has a parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("mkdir {dir}"))?;
    eprintln!("[voxel] extracting host artifacts -> {dir}");
    let (b, r) = t.extract_host_artifacts(&host.boot_image, &host.phase1)?;
    eprintln!("[voxel] host boot image {b} bytes, phase 1 rom {r} bytes");
    let payload = dir.join(format!("phase2-{}.img", host.key));
    crate::tufrepo::strip_boot_image_header(&host.boot_image, &payload)?;
    let partial = crate::imagebuild::fresh_dir(
        dir.join(format!("phase2-{}.partial", host.key)),
    )?;
    stage_from_phase2(
        &payload,
        &dir.join("mnt"),
        &partial.join("gz"),
        Some(&partial.join("opte")),
    )?;
    std::fs::rename(&partial, &host.phase2)
        .with_context(|| format!("rename {partial} to {}", host.phase2))?;
    let _ = std::fs::remove_file(&payload);
    Ok(host)
}

/// OPTE's kernel driver, relative to the root of the host OS. The rest of OPTE,
/// opteadm, is in /opt/oxide.
const OPTE_FILES: [&str; 3] = [
    "kernel/drv/amd64/xde",
    "kernel/drv/xde.conf",
    "usr/lib/devfsadm/linkmod/SUNW_xde_link.so",
];

/// Copy the `OPTE_FILES` under `root` to the same paths under `dest`.
fn copy_opte(root: &Utf8Path, dest: &Utf8Path) -> Result<()> {
    for file in OPTE_FILES {
        let to = dest.join(file);
        let dir = to.parent().context("an OPTE file has a parent")?;
        std::fs::create_dir_all(dir).with_context(|| format!("mkdir {dir}"))?;
        std::fs::copy(root.join(file), &to)
            .with_context(|| format!("copy the host OS's /{file}"))?;
    }
    Ok(())
}

/// Mount the phase 2 pool read-only under `mnt` and copy its /opt/oxide plus
/// the sled-agent SMF manifest into `dest`, and its OPTE driver into `opte` if
/// given. Runs under pfexec.
pub(crate) fn stage_from_phase2(
    payload: &Utf8Path,
    mnt: &Utf8Path,
    dest: &Utf8Path,
    opte: Option<&Utf8Path>,
) -> Result<()> {
    const POOL: &str = "voxeltuf";
    std::fs::create_dir_all(dest).with_context(|| format!("mkdir {dest}"))?;
    std::fs::create_dir_all(mnt.join("ramdisk"))
        .with_context(|| format!("mkdir {mnt}/ramdisk"))?;
    // Best effort teardown of a previous run.
    let _ = Command::new("umount").arg(mnt.join("ramdisk")).output();
    let _ = Command::new("zpool").args(["export", POOL]).output();

    let dev = {
        let out = Command::new("lofiadm")
            .args(["-a", payload.as_str()])
            .output()
            .context("run lofiadm -a")?;
        if out.status.success() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            // Already attached from a previous run; look the device up.
            let out = Command::new("lofiadm")
                .arg(payload.as_str())
                .output()
                .context("run lofiadm lookup")?;
            if !out.status.success() {
                bail!("lofiadm -a {payload} failed");
            }
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
    };
    let result = (|| -> Result<()> {
        // The pool is named rpool inside the image. Import it by id from the
        // lofi device, renamed, to keep it clear of the host's rpool.
        let scan = Command::new("zpool")
            .args(["import", "-d", "/dev/lofi"])
            .output()
            .context("run zpool import scan")?;
        let scan = String::from_utf8_lossy(&scan.stdout).to_string();
        let dev_name = dev.rsplit('/').next().unwrap_or(&dev);
        let mut guid = None;
        let mut current = None;
        for line in scan.lines() {
            let line = line.trim();
            if let Some(id) = line.strip_prefix("id: ") {
                current = Some(id.trim().to_string());
            }
            if line.starts_with(&format!("/dev/lofi/{dev_name}"))
                || line.starts_with(dev_name)
            {
                guid = current.clone();
            }
        }
        let guid = guid.with_context(|| {
            format!("no importable pool found on {dev} (scan:\n{scan})")
        })?;
        run(
            Command::new("zpool").args([
                "import",
                "-d",
                "/dev/lofi",
                "-o",
                "readonly=on",
                "-R",
                mnt.as_str(),
                &guid,
                POOL,
            ]),
            "zpool import phase 2 pool",
        )?;
        run(
            Command::new("mount").args([
                "-F",
                "zfs",
                &format!("{POOL}/ROOT/ramdisk"),
                mnt.join("ramdisk").as_str(),
            ]),
            "mount phase 2 ramdisk root",
        )?;
        let oxide = mnt.join("ramdisk/opt/oxide");
        for e in
            oxide.read_dir_utf8().with_context(|| format!("read {oxide}"))?
        {
            let e = e?;
            run(
                Command::new("cp").args([
                    "-rp",
                    e.path().as_str(),
                    dest.as_str(),
                ]),
                "copy phase 2 /opt/oxide entry",
            )?;
        }
        std::fs::copy(
            mnt.join("ramdisk/lib/svc/manifest/site/sled-agent.xml"),
            dest.join("sled-agent.xml"),
        )
        .context("copy sled-agent SMF manifest")?;
        opte.map_or(Ok(()), |opte| copy_opte(&mnt.join("ramdisk"), opte))
    })();
    let _ = Command::new("umount").arg(mnt.join("ramdisk")).output();
    let _ = Command::new("zpool").args(["export", POOL]).output();
    let _ = Command::new("lofiadm").args(["-d", &dev]).output();
    result
}

/// Replace the tofino dendrite in the switch zone of global-zone software
/// lifted from a phase 2 (`gz`). For the switch zone of a repo an image was
/// baked from, that is with the softnpu build the image has. For any other it is
/// with the one that release pins, whose commit is read from the sled-agent
/// VERSION file (`<version>+git<sha>`).
pub(crate) fn recompose_lifted_gz(gz: &Utf8Path) -> Result<()> {
    let root = build_root()?;
    let switch = gz.join("switch.tar.gz");
    let dendrite = match recorded_dendrite(&root, &switch)? {
        Some(dendrite) => dendrite,
        None => {
            let version =
                std::fs::read_to_string(gz.join("sled-agent/VERSION"))
                    .context("read the lifted sled-agent VERSION")?;
            let commit = version
                .trim()
                .rsplit_once("+git")
                .map(|(_, sha)| sha)
                .with_context(|| format!("no commit in version {version:?}"))?;
            let manifest =
                fetch_omicron_raw(&root, commit, "package-manifest.toml")?;
            fetch_dendrite(&root, &manifest, "dendrite-softnpu")?
        }
    };
    // Baked default. The switch enforcer installs the launch's config.
    let n = num_gimlets();
    let mgs_config = voxel_config::mgs::switch_config(
        0,
        &voxel_config::sp::SpFleet::sim(n),
        &[0, n.saturating_sub(1)],
    );
    recompose_switch_zone(&switch, &dendrite, &mgs_config)
}

const OMICRON_RAW_URL: &str =
    "https://raw.githubusercontent.com/oxidecomputer/omicron";
pub(crate) const BUILDOMAT_URL: &str =
    "https://buildomat.eng.oxide.computer/public/file/oxidecomputer";

fn raw_cache(build_root: &Utf8Path, sha: &str) -> Utf8PathBuf {
    build_root.join(format!(".omicron-raw/{sha}"))
}

/// Omicron's script to install what a sled needs. It runs the `install_opte.sh`
/// next to it.
const PREREQUISITES: &str = "install_runner_prerequisites.sh";

/// Stands in for omicron's `install_opte.sh`, to install the `OPTE_FILES`.
const INSTALL_OPTE: &str = include_str!("install_opte.sh");

/// The sources `schema_from_checkout` reads the sled config schema from.
const SCHEMA_SOURCES: [&str; 2] =
    ["sled-agent/src/config.rs", "sled-hardware/src/lib.rs"];

/// A checkout-shaped dir with the omicron source files a TUF image build
/// needs. A repo that carries them has the ones from the tree it was built
/// from, which GitHub does not if that tree had local changes.
fn tuf_omicron_src(
    t: &crate::tufrepo::TufRepoSource,
    build_root: &Utf8Path,
    rev: &str,
) -> Result<Utf8PathBuf> {
    let files = std::iter::once(format!("tools/{PREREQUISITES}"))
        .chain(SCHEMA_SOURCES.iter().map(|f| f.to_string()));
    let Some(sha) = t.omicron_src_sha() else {
        eprintln!(
            "[voxel] the repo carries no omicron source files; using the ones \
             on GitHub at {rev}, without any local changes it was built with"
        );
        for f in files {
            fetch_omicron_raw(build_root, rev, &f)?;
        }
        return Ok(raw_cache(build_root, rev));
    };
    let dir = build_root.join(format!(".tuf-omicron-src/{sha}"));
    std::fs::create_dir_all(&dir).with_context(|| format!("mkdir {dir}"))?;
    let tarball = dir.join("omicron-src.tar");
    t.extract_omicron_src(&tarball)?;
    let f = std::fs::File::open(&tarball)
        .with_context(|| format!("open {tarball}"))?;
    tar::Archive::new(f)
        .unpack(&dir)
        .with_context(|| format!("unpack {tarball}"))?;
    for f in files {
        if !dir.join(&f).exists() {
            bail!("the omicron source files in {} have no {f}", t.path);
        }
    }
    eprintln!("[voxel] using the repo's omicron source files");
    Ok(dir)
}

/// Fetch one file from the omicron repo at the pinned sha, via a sha-keyed
/// cache.
fn fetch_omicron_raw(
    build_root: &Utf8Path,
    sha: &str,
    rel: &str,
) -> Result<Utf8PathBuf> {
    let cached = raw_cache(build_root, sha).join(rel);
    if cached.exists() {
        return Ok(cached);
    }
    let dir = cached.parent().context("raw cache path has a parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("mkdir {dir}"))?;
    eprintln!("[voxel] fetching omicron:{rel} @ {sha}");
    run(
        Command::new("curl")
            .args(["-sSfL", "--retry", "5", "-o"])
            .arg(&cached)
            .arg(format!("{OMICRON_RAW_URL}/{sha}/{rel}")),
        "fetch omicron raw file",
    )?;
    Ok(cached)
}

const DPD: &str = "root/opt/oxide/dendrite/bin/dpd";

/// The softnpu dendrite zone to run with a repo whose switch zone is `switch`:
/// the repo's own, or for a repo without one the build its omicron commit
/// pins. A repo built with some other dendrite fails here, since the pinned
/// build would silently replace it.
fn tuf_softnpu_dendrite(
    t: &crate::tufrepo::TufRepoSource,
    build_root: &Utf8Path,
    rev: &str,
    switch: &Utf8Path,
) -> Result<Utf8PathBuf> {
    if let Some(sha) = t.softnpu_dendrite_sha() {
        let dir = build_root.join(".tuf-dendrite");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("mkdir {dir}"))?;
        let path = dir.join(format!("{sha}.tar.gz"));
        t.extract_softnpu_dendrite(&path)?;
        eprintln!("[voxel] using the repo's softnpu dendrite");
        return Ok(path);
    }
    const FIX: &str = "rebuild the repo with a releng that ships \
                       extra/dendrite-softnpu.tar.gz";
    let manifest = fetch_omicron_raw(build_root, rev, "package-manifest.toml")?;
    let pinned = fetch_dendrite(build_root, &manifest, "dendrite-asic")
        .with_context(|| {
            format!(
                "{} carries no softnpu dendrite, and its tofino dendrite \
                 could not be checked against omicron {}'s; {FIX}",
                t.path, t.commit
            )
        })?;
    if tar_member_sha(switch, DPD)? != tar_member_sha(&pinned, DPD)? {
        bail!(
            "{} was built with a dendrite other than the one omicron {} \
             pins, and carries no softnpu build of it; {FIX}",
            t.path,
            t.commit
        );
    }
    eprintln!(
        "[voxel] the repo carries no softnpu dendrite; using the build of the \
         dendrite its omicron commit pins"
    );
    fetch_dendrite(build_root, &manifest, "dendrite-softnpu")
}

/// Where the softnpu dendrite that goes with a repo's `switch` zone is recorded.
/// The zone has to be as the repo ships it, not recomposed.
fn dendrite_record(
    build_root: &Utf8Path,
    switch: &Utf8Path,
) -> Result<Utf8PathBuf> {
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(switch)
        .with_context(|| format!("open {switch}"))?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h).with_context(|| format!("read {switch}"))?;
    let sha: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(build_root.join(format!(".tuf-dendrite/for-switch-{sha}")))
}

/// Record that `dendrite` goes with the repo's `switch` zone, for when a sled
/// that powers on gets that zone from its boot M.2 again.
fn record_dendrite(
    build_root: &Utf8Path,
    switch: &Utf8Path,
    dendrite: &Utf8Path,
) -> Result<()> {
    let record = dendrite_record(build_root, switch)?;
    let dir = record.parent().context("the record has a parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("mkdir {dir}"))?;
    std::fs::write(&record, dendrite.as_str())
        .with_context(|| format!("write {record}"))
}

/// The dendrite recorded for the repo's `switch` zone, if there is one.
fn recorded_dendrite(
    build_root: &Utf8Path,
    switch: &Utf8Path,
) -> Result<Option<Utf8PathBuf>> {
    let record = dendrite_record(build_root, switch)?;
    if !record.exists() {
        return Ok(None);
    }
    let path = std::fs::read_to_string(&record)
        .with_context(|| format!("read {record}"))?;
    Ok(Some(path.into()))
}

/// The sha256 of one regular file in a tar.gz.
fn tar_member_sha(tarball: &Utf8Path, name: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    let f = std::fs::File::open(tarball)
        .with_context(|| format!("open {tarball}"))?;
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(f));
    for entry in ar.entries().with_context(|| format!("read {tarball}"))? {
        let mut entry = entry?;
        if entry.path()?.to_str() != Some(name) {
            continue;
        }
        let mut h = Sha256::new();
        std::io::copy(&mut entry, &mut h)
            .with_context(|| format!("read {name} in {tarball}"))?;
        return Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect());
    }
    bail!("{tarball} has no {name}")
}

/// Fetch a prebuilt dendrite zone (`dendrite-asic` or `dendrite-softnpu`) that
/// the package-manifest names (repo dendrite, source.commit + sha256), via a
/// rev-keyed cache.
fn fetch_dendrite(
    build_root: &Utf8Path,
    manifest: &Utf8Path,
    package: &str,
) -> Result<Utf8PathBuf> {
    let text = std::fs::read_to_string(manifest)
        .with_context(|| format!("read {manifest}"))?;
    let doc: toml::Table =
        text.parse().with_context(|| format!("parse {manifest}"))?;
    let pkg = doc
        .get("package")
        .and_then(|p| p.as_table())
        .and_then(|p| p.get(package))
        .with_context(|| {
            format!("package-manifest has no {package} package")
        })?;
    let get = |key: &str| {
        pkg.get("source")
            .and_then(|s| s.get(key))
            .and_then(|v| v.as_str())
            .with_context(|| format!("{package} has no source.{key}"))
    };
    let commit = get("commit")?;
    let sha256 = get("sha256")?;
    let cached =
        build_root.join(format!(".{package}/{commit}/{package}.tar.gz"));
    if !cached.exists() {
        let dir = cached.parent().context("cache path has a parent")?;
        std::fs::create_dir_all(dir).with_context(|| format!("mkdir {dir}"))?;
        eprintln!("[voxel] fetching {package} @ {commit}");
        run(
            Command::new("curl")
                .args(["-sSfL", "--retry", "10", "-o"])
                .arg(&cached)
                .arg(format!(
                    "{BUILDOMAT_URL}/dendrite/image/{commit}/{package}.tar.gz"
                )),
            &format!("fetch {package}"),
        )?;
    }
    let out = Command::new("digest")
        .args(["-a", "sha256", cached.as_str()])
        .output()
        .context("run digest -a sha256")?;
    let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if got != sha256 {
        let _ = std::fs::remove_file(&cached);
        bail!("{package} sha256 {got} != manifest {sha256}");
    }
    Ok(cached)
}

/// Rewrite the phase 2 switch zone for voxel: softnpu dendrite in place of the
/// tofino subtrees, and voxel's switch0 MGS config. The rest stays as shipped.
fn recompose_switch_zone(
    switch: &Utf8Path,
    dendrite: &Utf8Path,
    mgs_config: &str,
) -> Result<()> {
    const DENDRITE_TREES: [&str; 2] =
        ["root/opt/oxide/dendrite", "root/var/svc/manifest/site/dendrite"];
    const MGS_CONFIG: &str = "root/var/svc/manifest/site/mgs/config.toml";
    let staged = switch.with_extension("recomposed");
    {
        let out = std::fs::File::create(&staged)
            .with_context(|| format!("create {staged}"))?;
        let enc =
            flate2::write::GzEncoder::new(out, flate2::Compression::default());
        let mut builder = tar::Builder::new(enc);

        let in_dendrite = |p: &str| {
            DENDRITE_TREES.iter().any(|t| {
                p == *t || p.strip_prefix(t).is_some_and(|r| r.starts_with('/'))
            })
        };
        copy_tar_entries(switch, &mut builder, |p| {
            !in_dendrite(p) && p != MGS_CONFIG
        })?;
        copy_tar_entries(dendrite, &mut builder, in_dendrite)?;

        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(mgs_config.len() as u64);
        header.set_cksum();
        builder
            .append_data(&mut header, MGS_CONFIG, mgs_config.as_bytes())
            .context("append switch0 MGS config")?;
        builder.into_inner().context("finish tar")?.finish()?;
    }
    std::fs::rename(&staged, switch)
        .with_context(|| format!("replace {switch}"))?;
    eprintln!(
        "[voxel] recomposed switch zone (softnpu dendrite, voxel MGS config)"
    );
    Ok(())
}

/// Copy the entries of a tar.gz whose resolved paths pass `keep`, preserving
/// long names and links.
fn copy_tar_entries<W: std::io::Write>(
    from: &Utf8Path,
    builder: &mut tar::Builder<W>,
    keep: impl Fn(&str) -> bool,
) -> Result<()> {
    let f =
        std::fs::File::open(from).with_context(|| format!("open {from}"))?;
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(f));
    for entry in ar.entries().with_context(|| format!("read {from}"))? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let Some(p) = path.to_str() else { continue };
        if !keep(p) {
            continue;
        }
        let mut header = entry.header().clone();
        if let Some(link) = entry.link_name()? {
            builder.append_link(&mut header, &path, &link)?;
        } else {
            builder.append_data(&mut header, &path, &mut entry)?;
        }
    }
    Ok(())
}

/// A command in the omicron checkout with the PATH and RUSTFLAGS its build
/// needs. The ci-downloaded cockroach/clickhouse/dpd must be on PATH up front.
fn omicron_cmd(src: &Utf8Path, program: &str) -> Command {
    let mut c = Command::new(program);
    c.current_dir(src);
    let s = src;
    let existing = std::env::var("PATH").unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    c.env(
        "PATH",
        format!(
            "{s}/out/cockroachdb/bin:{s}/out/clickhouse:{s}/out/dendrite-stub/bin:\
             {home}/.cargo/bin:/opt/ooce/bin:{existing}"
        ),
    );
    if std::env::var("RUSTFLAGS").is_err() {
        c.env("RUSTFLAGS", OMICRON_RUSTFLAGS);
    }
    c
}

fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let status = cmd.status().with_context(|| format!("run {what}"))?;
    if !status.success() {
        bail!("{what} failed");
    }
    Ok(())
}

/// Resolve a rust toolchain binary: explicit override, then the rustup install
/// (pfexec drops `~/.cargo/bin` from PATH), then PATH.
fn toolchain_bin(name: &str) -> Utf8PathBuf {
    if let Ok(p) = std::env::var(name.to_uppercase()) {
        return Utf8PathBuf::from(p);
    }
    for home in
        [std::env::var("HOME").ok(), Some("/root".into())].into_iter().flatten()
    {
        let candidate = Utf8PathBuf::from(home).join(".cargo/bin").join(name);
        if candidate.exists() {
            return candidate;
        }
    }
    Utf8PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A softnpu dendrite zone with these of the `SIDECAR_FILES`.
    fn dendrite_with(path: &Utf8Path, files: &[&str]) {
        let gz = flate2::write::GzEncoder::new(
            std::fs::File::create(path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut b = tar::Builder::new(gz);
        let sidecar = SIDECAR_FILES
            .into_iter()
            .zip(DENDRITE_SIDECAR)
            .filter(|(f, _)| files.contains(f))
            .map(|(f, src)| (src.to_string(), f));
        for (name, data) in
            [(DPD.to_string(), "dpd")].into_iter().chain(sidecar)
        {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o755);
            h.set_size(data.len() as u64);
            b.append_data(&mut h, name, data.as_bytes()).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn dendrite_recorded_per_switch_zone() {
        let dir = Utf8PathBuf::from_path_buf(std::env::temp_dir())
            .unwrap()
            .join(format!("voxel-dendrite-record-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ours, other) = (dir.join("ours"), dir.join("other"));
        std::fs::write(&ours, "ours").unwrap();
        std::fs::write(&other, "other").unwrap();
        let dendrite = dir.join("dendrite.tar.gz");

        assert_eq!(recorded_dendrite(&dir, &ours).unwrap(), None);
        record_dendrite(&dir, &ours, &dendrite).unwrap();
        assert_eq!(recorded_dendrite(&dir, &ours).unwrap(), Some(dendrite));
        // Another release's switch zone does not get this one's dendrite.
        assert_eq!(recorded_dendrite(&dir, &other).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn opte_from_host_os() {
        let dir = Utf8PathBuf::from_path_buf(std::env::temp_dir())
            .unwrap()
            .join(format!("voxel-host-opte-{}", std::process::id()));
        let (root, dest) = (dir.join("root"), dir.join("opte"));
        for file in OPTE_FILES {
            // The bake's install script has to know about each one.
            assert!(INSTALL_OPTE.contains(file), "{file}");
            std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            std::fs::write(root.join(file), file).unwrap();
        }
        copy_opte(&root, &dest).unwrap();
        for file in OPTE_FILES {
            assert_eq!(std::fs::read_to_string(dest.join(file)).unwrap(), file);
        }

        std::fs::remove_file(root.join(OPTE_FILES[0])).unwrap();
        let err = copy_opte(&root, &dest).unwrap_err().to_string();
        assert!(err.contains(OPTE_FILES[0]), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sidecar_from_dendrite() {
        let dir = crate::util::temp_dir()
            .join(format!("voxel-sidecar-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let zone = dir.join("dendrite.tar.gz");

        dendrite_with(&zone, &[]);
        assert!(!extract_sidecar(&zone, &dir).unwrap());

        dendrite_with(&zone, &["scadm"]);
        let e = extract_sidecar(&zone, &dir).unwrap_err().to_string();
        assert!(e.ends_with("has only scadm of sidecar-lite"), "{e}");

        dendrite_with(&zone, &SIDECAR_FILES);
        assert!(extract_sidecar(&zone, &dir).unwrap());
        for f in SIDECAR_FILES {
            assert_eq!(std::fs::read_to_string(dir.join(f)).unwrap(), f);
        }

        // A local build wins over the dendrite's.
        let (local, dest) = (dir.join("local"), dir.join("dest"));
        std::fs::create_dir_all(&local).unwrap();
        for f in SIDECAR_FILES {
            std::fs::write(local.join(f), "local").unwrap();
        }
        let stage = |d: Option<&Utf8Path>, r: Option<&str>| {
            let (d, r) = (d.map(|d| d.to_string()), r.map(str::to_string));
            stage_sidecar_from(d, r, &dir, &zone, &dest)
        };
        for (from, want) in [(None, "scadm"), (Some(&*local), "local")] {
            stage(from, None).unwrap();
            let got = std::fs::read_to_string(dest.join("scadm")).unwrap();
            assert_eq!(got, want);
        }
        assert!(stage(Some(&local), Some("rev")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Which dendrite a real repo gets. Ignored by default: it needs a repo,
    /// the switch zone from its host OS (releng leaves it at
    /// `out/switch-asic.tar.gz`) and the network. Run with
    /// `VOXEL_TEST_REPO=<repo.zip> VOXEL_TEST_SWITCH=<switch.tar.gz>`; it
    /// prints the outcome.
    #[test]
    #[ignore]
    fn dendrite_for_repo() {
        let var = |k: &str| Utf8PathBuf::from(std::env::var(k).expect(k));
        let t = crate::tufrepo::TufRepoSource::load(&var("VOXEL_TEST_REPO"))
            .expect("loaded repo");
        let root = crate::util::temp_dir()
            .join(format!("voxel-dendrite-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let picked = tuf_softnpu_dendrite(
            &t,
            &root,
            &t.commit,
            &var("VOXEL_TEST_SWITCH"),
        );
        match &picked {
            Ok(path) => println!(
                "{}: {path}, dpd {}",
                tuf_image(&t),
                tar_member_sha(path, DPD).unwrap()
            ),
            Err(e) => println!("{}: refused: {e:#}", tuf_image(&t)),
        }
        std::fs::remove_dir_all(&root).ok();
    }
}
