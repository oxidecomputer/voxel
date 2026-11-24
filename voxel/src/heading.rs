// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `voxel heading <rev|name> [engage]`: everything from a fresh install to a
//! commtest-verified `--emu` rack running omicron `<rev>`, or whatever tree
//! the named builder `<name>` holds.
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

use crate::builder::Builder;
use crate::commtest;
use crate::imagebuild;
use crate::rack::{self, LaunchOpts};
use anyhow::{Context, Result, anyhow, bail};
use camino::{Utf8Path, Utf8PathBuf};
use voxel_config::{VoxelConfig, config as vcfg};

pub(crate) struct Opts<'a> {
    pub config_path: &'a Utf8Path,
    pub name: &'a str,
    pub rev: &'a str,
    pub engage: bool,
    /// Discard uncommitted changes in the builder's checkout.
    pub force: bool,
}

/// What the course needs and which parts of it already exist.
struct Plan {
    /// The builder's key: the rev's first 7 digits, or the builder name.
    key: String,
    /// A named builder, whose tree heading builds as it finds it.
    named: bool,
    frr: String,
    frr_ready: bool,
    builder: String,
    builder_ready: bool,
    cp: String,
    cp_ready: bool,
    cp_selected: bool,
    rack_up: bool,
    /// The builder image is needed: no cp image, and no builder disk for this
    /// rev or to copy one from.
    builder_needed: bool,
}

impl Plan {
    fn new(cfg: &VoxelConfig, rev: &str) -> Result<Self> {
        let (key, sha) = crate::builder::parse_id(rev)?;
        let named = sha.is_none();
        if named && !Builder::new(cfg.clone(), rev)?.exists()? {
            bail!(
                "no builder {key}; `pfexec voxel builder up {key}`, then fill \
                 it with `voxel builder sync <dir> --rev {key}` or rsync"
            );
        }
        let frr = cfg.image.frr_image();
        let builder = cfg.builder_image();
        let cp = cp_image(&key);
        let cp_selected = cfg.image.cp_image() == cp;
        let rack_up = rack_up(cfg);
        let cp_ready = match named {
            // The tree may have changed since the last build; only a rack
            // running the image keeps it.
            true => rack_up && cp_selected && image_exists(&cp),
            false => image_exists(&cp),
        };
        let builder_ready = image_exists(&builder);
        let builder_needed = !cp_ready
            && !builder_ready
            && Builder::new(cfg.clone(), rev)?.needs_image()?;
        Ok(Self {
            key,
            named,
            frr_ready: image_exists(&frr),
            builder_ready,
            cp_ready,
            cp_selected,
            rack_up,
            builder_needed,
            frr,
            builder,
            cp,
        })
    }

    fn print(&self, rev: &str) {
        let mark = |done: bool| if done { "done" } else { "todo" };
        match self.named {
            true => println!("heading: builder {rev}'s omicron tree"),
            false => println!("heading: omicron {rev}"),
        }
        println!("  [{}] frr image {}", mark(self.frr_ready), self.frr);
        let builder = match (self.builder_ready, self.builder_needed) {
            (true, _) => "done",
            (false, true) => "todo",
            (false, false) => "skip",
        };
        println!("  [{builder}] builder image {}", self.builder);
        let note = match (self.named, self.cp_ready) {
            (true, true) => {
                "; the rack is up on it, `voxel destroy` to rebuild".to_string()
            }
            (true, false) => ", rebuilt from its current tree".to_string(),
            (false, _) => String::new(),
        };
        println!(
            "  [{}] cp image {} (built in builder {}{note})",
            mark(self.cp_ready),
            self.cp,
            self.key
        );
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
    let rev = o.rev;
    let cfg = crate::load_config(o.config_path)?;
    let plan = Plan::new(&cfg, rev)?;
    plan.print(rev);
    if plan.rack_up && !plan.cp_selected {
        bail!(
            "a rack running {} is up; `voxel destroy` it first",
            cfg.image.cp_image()
        );
    }
    if !o.engage {
        println!("`pfexec voxel heading {rev} engage` to make it so");
        return Ok(());
    }
    // Every step creates datasets, vnics or VMs. Fail now, not after the
    // downloads.
    // SAFETY: geteuid(2) has no preconditions and does not dereference memory.
    if unsafe { libc::geteuid() } != 0 {
        bail!("engage needs root: `pfexec voxel heading {rev} engage`");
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
    if plan.builder_needed {
        step(&format!("building builder image {}", plan.builder));
        let version = label(&plan.builder, "voxel-builder-")?;
        imagebuild::create_builder(
            version,
            &dataset,
            Some(&cfg.external),
            rev,
            propolis,
        )
        .await?;
        back()?;
    }
    if !plan.cp_ready {
        step(&format!("building {} in the builder", plan.cp));
        let b = Builder::new(cfg.clone(), rev)?;
        if b.is_named() {
            // Nothing to check out: build the tree as it is.
            if !b.is_up()? {
                b.up(false, false, false).await?;
                back()?;
            }
        } else {
            if b.is_up()? {
                // `up` is what checks out the rev, so cycle a running builder.
                b.down(false, false).await?;
            }
            b.up(o.force, false, false).await?;
            back()?;
        }
        // The builder halts once the packaged tree is pulled, so it and the
        // bake VM never hold the host's memory at the same time.
        b.build(label(&plan.cp, "voxel-cp-")?, true).await?;
        back()?;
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
    match plan.named {
        true => step(&format!("arrived: builder {rev}'s tree")),
        false => step(&format!("arrived: omicron {rev}")),
    }
    Ok(())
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
}
