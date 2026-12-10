// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! voxel-init—the in-guest bring-up agent baked into voxel images.
//!
//! Replaces the per-node launch shell scripts (`gimlet-launch.sh`,
//! `router-launch.sh`): `voxel launch` runs `voxel-init <role>` inside each
//! guest. One binary, two roles, cross-compiled for both guest OSes—illumos
//! (the voxel-cp gimlet) and linux (the voxel-frr router). Everything is
//! orchestration of OS commands, so the same source builds for both targets;
//! only the role selected at runtime differs.

mod builder;
mod dirty_tracking;
mod gimlet;
mod install;
mod router;
mod sys;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "voxel-init",
    about = "In-guest bring-up agent for voxel racks"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Bring up a sled from a voxel-cp image (illumos / helios).
    Gimlet,
    /// Bring up a customer router/edge from a voxel-frr image (linux / debian).
    Router,
    /// Bring up the omicron build host from a voxel-builder image (helios).
    Builder,
    /// Image-BUILD-time install, run inside the builder guest by `image bake`.
    /// Installs baked software only; applies no topology configuration.
    Install {
        /// Which image is being baked.
        #[arg(long, value_enum)]
        role: InstallRole,
    },
    /// Internal: the `svc:/oxide/voxel-boot` SMF method.
    #[command(hide = true)]
    GimletBoot,
    /// Internal: the detached switch-config enforcer for a scrimlet's slot
    /// (spawned by `gimlet`)—swaps the launch-count MGS + sp-sim configs in.
    #[command(hide = true)]
    SwitchEnforcer { slot: u8 },
    /// Internal: the baked `svc:/oxide/voxel-switch-enforcer` SMF method. Runs at
    /// every boot, reads this scrimlet's slot from the cargo-bay, and enforces
    /// it—the reboot/restart-safe path (no-op on gimlets / switch0).
    #[command(hide = true)]
    SwitchEnforcerSvc,
    /// Internal: the detached watcher that turns off bhyve dirty page
    /// tracking for the instances on a sled (spawned by `gimlet`).
    #[command(hide = true)]
    DirtyTrackingOff,
}

/// Which image `install` is baking. Both arms build for both guest OSes; the
/// role picks the implementation at runtime, as with `gimlet` / `router`.
#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum InstallRole {
    /// voxel-cp control-plane image (illumos / helios).
    Cp,
    /// voxel-frr router image (linux / debian).
    Frr,
    /// voxel-builder omicron build host (illumos / helios).
    Builder,
}

fn main() {
    let result = match Cli::parse().cmd {
        Cmd::Gimlet => gimlet::bring_up(),
        Cmd::GimletBoot => {
            // Always exit 0: sled-agent depends on this service.
            if let Err(e) = gimlet::boot() {
                eprintln!("[voxel-init] boot bring-up failed: {e:#}");
            }
            Ok(())
        }
        Cmd::Router => router::bring_up(),
        Cmd::Builder => builder::bring_up(),
        Cmd::Install { role } => match role {
            InstallRole::Cp => install::build_control_plane_image(),
            InstallRole::Frr => install::build_frr_image(),
            InstallRole::Builder => install::build_builder_image(),
        },
        Cmd::SwitchEnforcer { slot } => {
            gimlet::switch_enforcer(slot);
            Ok(())
        }
        Cmd::SwitchEnforcerSvc => {
            gimlet::switch_enforcer_svc();
            Ok(())
        }
        Cmd::DirtyTrackingOff => dirty_tracking::watch(),
    };
    if let Err(e) = result {
        eprintln!("[voxel-init] FATAL: {e:#}");
        std::process::exit(1);
    }
}
