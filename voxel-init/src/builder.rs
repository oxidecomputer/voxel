// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `voxel-init builder`: launch-time bring-up of the build host, run by
//! `voxel builder up` from the staged agent at every boot. Network, root ssh,
//! an optional checkout switch, and the record `voxel builder status` reads.

use crate::sys::{
    bring_up_network, capture, note, run, run_quiet, setup_ssh, warn,
};
use anyhow::{Result, bail};
use std::fs;

const CARGO_BAY: &str = "/opt/cargo-bay";
const SRC: &str = "/work/omicron";
const RECORD: &str = "/opt/oxide/voxel/builder.toml";
/// The service of omicron's zone brand. At every boot it generates the zone
/// baseline with `pkg`, and it holds the pkg image lock while it does.
const BASELINE_SVC: &str = "svc:/system/omicron/baseline:default";

pub fn bring_up() -> Result<()> {
    // Delete the address object baked into the image. The external mode at
    // launch may differ from the bake's.
    run_quiet("ipadm", &["delete-addr", "vioif0/v4"]);
    bring_up_network()?;
    setup_ssh();
    wait_for_baseline();
    // The cargo-bay pull adds files and never removes them. The request is
    // deleted after use to keep it from reapplying at every boot.
    let rev_file = format!("{CARGO_BAY}/omicron-rev");
    if let Ok(rev) = fs::read_to_string(&rev_file) {
        let result = checkout(rev.trim());
        let _ = fs::remove_file(&rev_file);
        let _ = fs::remove_file(format!("{CARGO_BAY}/omicron-force"));
        result?;
    }
    write_record()?;
    let ip = capture("ipadm", &["show-addr", "-p", "-o", "addr", "vioif0/v4"])
        .unwrap_or_default();
    note(format!("builder ready at {ip}"));
    Ok(())
}

/// Wait until the baseline service has finished starting. An omicron build
/// begins by installing packages, and `pkg install` fails while another pkg
/// client holds the image lock.
fn wait_for_baseline() {
    note(format!("waiting for {BASELINE_SVC}"));
    // `svcadm enable -s` returns when the service is online, or when it
    // cannot come online without an administrator.
    if !run_quiet("svcadm", &["enable", "-s", BASELINE_SVC]) {
        warn(format!(
            "{BASELINE_SVC} did not come online; `svcs -xv` in the builder \
             says why"
        ));
    }
}

/// Files `voxel builder build` renders into the checkout on every build
/// (voxel's `image::RENDERED_SMF`). They are voxel's, not the user's, so they
/// don't make the tree dirty and are reset before switching revs.
const RENDERED_SMF: [&str; 3] = [
    "smf/mgs-sim/config.toml",
    "smf/sp-sim/config.toml",
    "smf/sled-agent/non-gimlet/config.toml",
];

/// Switch the checkout to `rev`. Refused on a dirty tree unless the host
/// staged `omicron-force`.
fn checkout(rev: &str) -> Result<()> {
    let mut status = vec!["-C", SRC, "status", "--porcelain", "--", "."];
    let excludes: Vec<String> =
        RENDERED_SMF.iter().map(|f| format!(":!{f}")).collect();
    status.extend(excludes.iter().map(String::as_str));
    let changes = capture("git", &status).unwrap_or_default();
    let dirty = !changes.trim().is_empty();
    reset_rendered()?;
    let force = fs::metadata(format!("{CARGO_BAY}/omicron-force")).is_ok();
    if dirty && !force {
        let lines: Vec<&str> = changes.lines().collect();
        let mut shown =
            lines.iter().take(20).copied().collect::<Vec<_>>().join("\n");
        if lines.len() > 20 {
            shown.push_str(&format!("\n... and {} more", lines.len() - 20));
        }
        bail!(
            "the omicron checkout in {SRC} has uncommitted changes:\n{shown}\n\
             pass --force to discard them, or sync them out first"
        );
    }
    note(format!("checking out omicron {rev}"));
    // A fetch failure is tolerated. The rev may already be local.
    let _ = run("git", &["-C", SRC, "fetch", "--all", "--tags", "-q"]);
    if dirty && !run("git", &["-C", SRC, "checkout", "-q", "--", "."]) {
        bail!("discard local changes in {SRC}");
    }
    if !run("git", &["-C", SRC, "checkout", "-q", rev]) {
        bail!("checkout omicron {rev}");
    }
    Ok(())
}

/// Put the rendered files back as the checkout has them: tracked ones from
/// the index, untracked ones removed. The next build renders them again.
fn reset_rendered() -> Result<()> {
    for rel in RENDERED_SMF {
        let tracked = run_quiet(
            "git",
            &["-C", SRC, "ls-files", "--error-unmatch", "--", rel],
        );
        if tracked {
            if !run("git", &["-C", SRC, "checkout", "-q", "--", rel]) {
                bail!("reset {SRC}/{rel}");
            }
        } else {
            let _ = fs::remove_file(format!("{SRC}/{rel}"));
        }
    }
    Ok(())
}

/// `/opt/oxide/voxel/builder.toml`: the checkout's commit and the image this
/// disk came from.
fn write_record() -> Result<()> {
    let commit = capture("git", &["-C", SRC, "rev-parse", "HEAD"])
        .unwrap_or_else(|| "unknown".into());
    let image = fs::read_to_string(format!("{CARGO_BAY}/builder-image"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into());
    fs::create_dir_all("/opt/oxide/voxel")
        .map_err(|e| anyhow::anyhow!("mkdir /opt/oxide/voxel: {e}"))?;
    fs::write(RECORD, format!("omicron = \"{commit}\"\nimage = \"{image}\"\n"))
        .map_err(|e| anyhow::anyhow!("write {RECORD}: {e}"))?;
    Ok(())
}
