// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `voxel heading <rev|name|repo.zip> [engage]`: everything from a fresh
//! install to a commtest-verified `--emu` rack running omicron `<rev>`,
//! whatever tree the named builder `<name>` holds, or a TUF repo.
//!
//! The steps are the ones an operator would otherwise run by hand: the frr
//! and builder images, a `voxel-cp-<rev>` image built in the builder,
//! `image.cp` pointed at it, `launch --emu`, `status` and `commtest`. A step
//! whose result already exists is skipped, so `engage` resumes after a
//! failure and a second heading reuses the frr and builder images. Each rev
//! gets its own builder (see `builder`), copied from the most recently used
//! one when there is one, so the builder image is only needed for the very
//! first, and not at all once the cp image exists. Without `engage` it only
//! prints the plan.
//!
//! A named builder (see `builder`) is never checked out: its tree arrives by
//! `voxel builder sync` or rsync and can change at any time, so its
//! `voxel-cp-<name>` image is rebuilt on every engage. The one exception is a
//! rack already up on that image, which is kept; `voxel destroy` it to
//! rebuild.
//!
//! A TUF repo needs no builder: its image is baked straight from its
//! artifacts (see `cpbuild`), and named by its contents, so a rebuilt repo
//! gets a new image.
//!
//! `engage --zone <name>` does it all in a topology zone (see `zone`), brought
//! up if need be. The global zone's only other part is to unpack a TUF repo's
//! host OS, which a zone cannot do.

use crate::builder::Builder;
use crate::commtest;
use crate::cpbuild;
use crate::imagebuild;
use crate::rack::{self, LaunchOpts};
use crate::tufrepo::TufRepoSource;
use crate::zone::Zone;
use anyhow::{Context, Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use voxel_config::{VoxelConfig, config as vcfg};

/// What to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// A builder id: an omicron commit sha or a builder name.
    Builder(String),
    /// A TUF repo zip, as an absolute path.
    Tuf(Utf8PathBuf),
}

impl Source {
    /// The clap parser. Neither form of builder id can hold a `/` or a `.`,
    /// so a path is never taken for one.
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        if s.contains('/') || s.ends_with(".zip") {
            return crate::abs_path(s).map(Self::Tuf);
        }
        match crate::builder::parse_id(s) {
            Ok(_) => Ok(Self::Builder(s.to_string())),
            Err(e) => Err(format!(
                "{e}, nor the path of a TUF repo (with a '/' or ending in .zip)"
            )),
        }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Builder(id) => f.write_str(id),
            Self::Tuf(path) => f.write_str(path.as_str()),
        }
    }
}

pub(crate) struct Opts<'a> {
    pub config_path: &'a Utf8Path,
    pub name: &'a str,
    pub source: &'a Source,
    pub engage: bool,
    /// Discard uncommitted changes in the builder's checkout.
    pub force: bool,
}

/// How the cp image gets built.
enum Build {
    Builder(BuilderPlan),
    Tuf(TufRepoSource),
}

struct BuilderPlan {
    /// The builder id as given.
    id: String,
    /// The builder's key: the rev's first 7 digits, or the builder name.
    key: String,
    /// A named builder, whose tree heading builds as it finds it.
    named: bool,
    image: String,
    image_ready: bool,
    /// The builder image is needed: no cp image, and no builder disk for this
    /// rev or to copy one from.
    image_needed: bool,
}

/// What the course needs and which parts of it already exist.
struct Plan {
    build: Build,
    frr: String,
    frr_ready: bool,
    cp: String,
    cp_ready: bool,
    cp_selected: bool,
    rack_up: bool,
}

impl Plan {
    fn new(cfg: &VoxelConfig, source: &Source) -> Result<Self> {
        let frr = cfg.image.frr_image();
        let rack_up = rack_up(cfg);
        let selected = |cp: &str| cfg.image.cp_image() == cp;
        let (build, cp, cp_ready) = match source {
            Source::Tuf(path) => {
                let t = TufRepoSource::load(path)?;
                let cp = cpbuild::tuf_image(&t);
                // The bake stamps the firmware last, so an image without it
                // was interrupted, and could not `launch --emu` anyway.
                let ready = image_exists(&cp)
                    && crate::topo::tuf_firmware(&cp).is_some();
                (Build::Tuf(t), cp, ready)
            }
            Source::Builder(id) => {
                let (key, sha) = crate::builder::parse_id(id)?;
                let named = sha.is_none();
                if named && !Builder::new(cfg.clone(), id)?.exists()? {
                    bail!(
                        "no builder {key}; `pfexec voxel builder up {key}`, \
                         then fill it with `voxel builder sync <dir> --rev \
                         {key}` or rsync"
                    );
                }
                let cp = cp_image(&key);
                let cp_ready = match named {
                    // The tree may have changed since the last build; only a
                    // rack running the image keeps it.
                    true => rack_up && selected(&cp) && image_exists(&cp),
                    false => image_exists(&cp),
                };
                let image = cfg.builder_image();
                let image_ready = image_exists(&image);
                let image_needed = !cp_ready
                    && !image_ready
                    && Builder::new(cfg.clone(), id)?.needs_image()?;
                let plan = BuilderPlan {
                    id: id.clone(),
                    key,
                    named,
                    image,
                    image_ready,
                    image_needed,
                };
                (Build::Builder(plan), cp, cp_ready)
            }
        };
        Ok(Self {
            build,
            frr_ready: image_exists(&frr),
            cp_ready,
            cp_selected: selected(&cp),
            rack_up,
            frr,
            cp,
        })
    }

    /// What the rack will run, for the first and last lines of output.
    fn destination(&self) -> String {
        match &self.build {
            Build::Builder(b) if b.named => {
                format!("builder {}'s omicron tree", b.id)
            }
            Build::Builder(b) => format!("omicron {}", b.id),
            Build::Tuf(t) => {
                format!("TUF repo {} ({})", t.path, t.system_version)
            }
        }
    }

    fn print(&self) {
        let mark = |done: bool| if done { "done" } else { "todo" };
        println!("heading: {}", self.destination());
        println!("  [{}] frr image {}", mark(self.frr_ready), self.frr);
        let how = match &self.build {
            Build::Builder(b) => {
                let builder = match (b.image_ready, b.image_needed) {
                    (true, _) => "done",
                    (false, true) => "todo",
                    (false, false) => "skip",
                };
                println!("  [{builder}] builder image {}", b.image);
                let note = match (b.named, self.cp_ready) {
                    (true, true) => {
                        "; the rack is up on it, `voxel destroy` to rebuild"
                    }
                    (true, false) => ", rebuilt from its current tree",
                    (false, _) => "",
                };
                format!("built in builder {}{note}", b.key)
            }
            Build::Tuf(_) => "baked from the repo".to_string(),
        };
        println!("  [{}] cp image {} ({how})", mark(self.cp_ready), self.cp);
        if let Build::Tuf(t) = &self.build {
            println!(
                "         softnpu dendrite: {}",
                match t.softnpu_dendrite_sha() {
                    Some(_) => "the repo's",
                    None =>
                        "not in the repo; its omicron commit's pin, if the \
                         repo was built with that dendrite",
                }
            );
            println!(
                "         omicron source files: {}",
                match t.omicron_src_sha() {
                    Some(_) => "the repo's",
                    None => "not in the repo; GitHub's at its omicron commit",
                }
            );
            println!(
                "         sidecar-lite: the softnpu dendrite's, or voxel's \
                 pin if it has none"
            );
            println!("         not from the repo: voxel-init");
        }
        println!("  [{}] image.cp = {}", mark(self.cp_selected), self.cp);
        let launch = match (self.rack_up, self.cp_selected) {
            (false, _) => "todo",
            (true, true) => "done",
            (true, false) => "BLOCKED: a rack on another image is up",
        };
        println!("  [{launch}] launch --emu");
        println!("  [todo] status");
        println!("  [todo] commtest");
    }
}

pub(crate) async fn run(o: Opts<'_>) -> Result<()> {
    let source = o.source;
    if o.force && matches!(source, Source::Tuf(_)) {
        bail!("--force is for a builder's checkout; a TUF repo has none");
    }
    let cfg = crate::load_config(o.config_path)?;
    let plan = Plan::new(&cfg, source)?;
    plan.print();
    let arrived = format!("arrived: {}", plan.destination());
    if plan.rack_up && !plan.cp_selected {
        bail!(
            "a rack running {} is up; `voxel destroy` it first",
            cfg.image.cp_image()
        );
    }
    if !o.engage {
        println!("`pfexec voxel heading {source} engage` to make it so");
        return Ok(());
    }
    // Every step creates datasets, vnics or VMs. Fail now, not after the
    // downloads.
    // SAFETY: geteuid(2) has no preconditions and does not dereference memory.
    if unsafe { libc::geteuid() } != 0 {
        bail!("engage needs root: `pfexec voxel heading {source} engage`");
    }
    if !plan.cp_ready
        && let Build::Tuf(t) = &plan.build
    {
        cpbuild::tuf_preflight(t)?;
    }

    // Image builds cd into image-build/; everything after them expects the
    // workdir (`.falcon`, `builder/`).
    let workdir = Utf8PathBuf::try_from(std::env::current_dir()?)
        .context("non-utf8 working directory")?;
    let back = || {
        std::env::set_current_dir(&workdir)
            .with_context(|| format!("cd {workdir}"))
    };
    let dataset = crate::image::falcon_dataset();
    let propolis = cfg.falcon.propolis_binary.as_deref();

    if !plan.frr_ready {
        step(&format!("building frr image {}", plan.frr));
        let version = label(&plan.frr, "voxel-frr-")?;
        imagebuild::create_frr(
            version,
            &dataset,
            Some(&cfg.external),
            propolis,
        )
        .await?;
        back()?;
    }
    match plan.build {
        Build::Builder(b) => {
            if b.image_needed {
                step(&format!("building builder image {}", b.image));
                let version = label(&b.image, "voxel-builder-")?;
                imagebuild::create_builder(
                    version,
                    &dataset,
                    Some(&cfg.external),
                    &b.id,
                    propolis,
                )
                .await?;
                back()?;
            }
            if !plan.cp_ready {
                step(&format!("building {} in the builder", plan.cp));
                let builder = Builder::new(cfg.clone(), &b.id)?;
                if builder.is_named() {
                    // Nothing to check out: build the tree as it is.
                    if !builder.is_up()? {
                        builder.up(false, false, false).await?;
                        back()?;
                    }
                } else {
                    if builder.is_up()? {
                        // `up` is what checks out the rev, so cycle a running
                        // builder.
                        builder.down(false, false).await?;
                    }
                    builder.up(o.force, false, false).await?;
                    back()?;
                }
                // The builder halts once the packaged tree is pulled, so it
                // and the bake VM never hold the host's memory at the same
                // time.
                builder.build(label(&plan.cp, "voxel-cp-")?, true).await?;
                back()?;
            }
        }
        Build::Tuf(t) => {
            if !plan.cp_ready {
                step(&format!("baking {} from {}", plan.cp, t.path));
                cpbuild::create_from_tuf(
                    t,
                    None,
                    None,
                    &dataset,
                    Some(&cfg.external),
                    propolis,
                )
                .await?;
                back()?;
            }
        }
    }
    if !plan.cp_selected {
        step(&format!("image.cp = {}", plan.cp));
        set_config(o.config_path, "image.cp", &plan.cp)?;
    }
    let cfg = crate::load_config(o.config_path)?;

    if plan.rack_up {
        step("rack already up on this image; skipping launch");
    } else {
        step("launching the rack (--emu)");
        rack::cmd_launch(
            &cfg,
            o.name,
            LaunchOpts {
                no_progress: false,
                no_route: false,
                emu: true,
                init_rss: false,
                sp_firmware: None,
                config_path: o.config_path,
            },
        )
        .await?;
        back()?;
    }

    step("status");
    rack::cmd_status(&cfg, o.name).await?;

    step("commtest");
    commtest::run(
        &cfg,
        commtest::Options {
            config_path: o.config_path,
            source: None,
            rack: 1,
            api_override: None,
            traffic: commtest::Traffic::Unicast,
            no_build: false,
            passthrough: &[],
        },
    )?;
    step(&arrived);
    Ok(())
}

/// `engage --zone`: the same heading, run by the voxel in topology zone `zone`.
pub(crate) fn run_in_zone(
    source: &Source,
    force: bool,
    zone: &Zone,
) -> Result<()> {
    if force && matches!(source, Source::Tuf(_)) {
        bail!("--force is for a builder's checkout; a TUF repo has none");
    }
    // Before the zone goes up, so a bad repo fails first.
    let repo = match source {
        Source::Tuf(path) => Some(TufRepoSource::load(path)?),
        Source::Builder(_) => None,
    };
    zone.up(None, None)?;
    let arg = match &repo {
        Some(t) => {
            let image = cpbuild::tuf_image(t);
            if !zone.has_image(&image) {
                step(&format!("unpacking the repo's host OS for {zone}"));
                cpbuild::lift_host_os(t, &zone.build_root()?)?;
            }
            step(&format!("copying the repo into {zone}"));
            zone.add_file(&t.path, &format!("{image}.zip"))?.to_string()
        }
        None => source.to_string(),
    };
    step(&format!("continuing in {zone}"));
    let mut args = vec!["heading", &arg, "engage"];
    if force {
        args.push("--force");
    }
    zone.voxel(&args)
}

fn step(what: &str) {
    eprintln!("[voxel] heading: {what}");
}

/// The cp image for a builder key: `voxel-cp-<first 7>` for a rev, the
/// shape `image.cp_commit` reads back to find the checkout, or
/// `voxel-cp-<name>` for a named builder.
fn cp_image(key: &str) -> String {
    format!("voxel-cp-{key}")
}

/// The `<label>` of an image named `<prefix><label>`, which is all the image
/// builders take.
fn label<'a>(image: &'a str, prefix: &str) -> Result<&'a str> {
    image.strip_prefix(prefix).filter(|l| !l.is_empty()).ok_or_else(|| {
        anyhow!(
            "image {image} is missing and its name is not {prefix}<label>, \
             so heading cannot build it; build it by hand or change the config"
        )
    })
}

fn image_exists(image: &str) -> bool {
    crate::image::ensure_image(image).is_ok()
}

/// Whether the rack's first sled is running in this workdir.
fn rack_up(cfg: &VoxelConfig) -> bool {
    cfg.sleds().first().is_some_and(|s| {
        imagebuild::propolis_alive(Utf8Path::new(".falcon"), &s.name)
    })
}

fn set_config(path: &Utf8Path, key: &str, value: &str) -> Result<()> {
    let text = crate::config_text(path)?;
    let updated = vcfg::set(&text, key, value).map_err(|e| anyhow!(e))?;
    std::fs::write(path, updated).with_context(|| format!("write {path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revs_and_names() {
        let key = |id| crate::builder::key(id).unwrap();
        assert_eq!(
            cp_image(&key("5ce2b2c132de306765c8aad0df9d1cd0d55d4021")),
            "voxel-cp-5ce2b2c"
        );
        assert_eq!(cp_image(&key("scratch")), "voxel-cp-scratch");
        assert_eq!(label("voxel-frr-proto", "voxel-frr-").unwrap(), "proto");
        assert!(label("my-frr", "voxel-frr-").is_err());
    }

    #[test]
    fn sources() {
        let builder = |s: &str| Source::Builder(s.to_string());
        assert_eq!(Source::parse("5ce2b2c"), Ok(builder("5ce2b2c")));
        assert_eq!(Source::parse("scratch"), Ok(builder("scratch")));
        assert_eq!(
            Source::parse("/a/repo.zip"),
            Ok(Source::Tuf("/a/repo.zip".into()))
        );
        // Relative paths resolve against the invocation directory, because
        // main changes to the workdir before heading runs.
        let cwd =
            Utf8PathBuf::try_from(std::env::current_dir().unwrap()).unwrap();
        for (given, want) in [
            ("repo.zip", "repo.zip"),
            ("./repo.zip", "repo.zip"),
            ("out/releng/repo", "out/releng/repo"),
        ] {
            assert_eq!(Source::parse(given), Ok(Source::Tuf(cwd.join(want))));
        }
        let err = Source::parse("Not-A-Source").unwrap_err();
        assert!(err.contains("commit sha"), "{err}");
        assert!(err.contains("TUF repo"), "{err}");
    }
}
