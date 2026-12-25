// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Voxel - a first-class CLI for launching and operating an image-backed
//! virtual Oxide rack.
//!
//! Sleds boot the `voxel-cp` image, routers boot `voxel-frr`, and every
//! per-node config is generated on the fly from a [`VoxelConfig`] (`voxel.toml`)
//! by the `voxel-config` crate - no static a4x2 files. libfalcon is used as a
//! library (`Runner`), so `voxel` owns its own command tree rather than wrapping
//! falcon's CLI.
//!
//! libfalcon -> Helios only. Run after building voxel-cp / voxel-frr images.
//!
//! This file holds the CLI surface (clap), config discovery/loading, and the
//! startup that anchors voxel to its project root; the commands themselves live
//! in the topic modules below.

use anyhow::{Context, Error, bail};
use camino::{Utf8Path, Utf8PathBuf};
use clap::{Parser, Subcommand};
use std::fs;
use voxel_config::VoxelConfig;

mod access;
mod builder;
mod commission;
mod commtest;
mod config_cmd;
mod cpbuild;
mod disks;
mod heading;
mod image;
mod imagebuild;
mod isolated_external;
mod multirack_join;
mod net;
mod network;
mod node;
mod permslip;
mod power;
mod rack;
mod repocmd;
mod rss;
mod rss_request;
mod sp_cmd;
mod sp_host;
mod ssh_keys;
mod topo;
mod tufrepo;
mod util;
mod zfs;
mod zone;

#[derive(Parser)]
#[command(
    name = "voxel",
    version,
    about = "Launch and operate an image-backed virtual Oxide rack"
)]
struct Cli {
    /// voxel.toml to use (default: ~/.config/voxel/voxel.toml, then /etc/voxel/voxel.toml).
    #[arg(long, global = true, env = "VOXEL_CONFIG", value_parser = abs_path)]
    config: Option<Utf8PathBuf>,

    /// Root that cargo-bay/, .falcon/ and image-build/ live under.
    #[arg(long, global = true, env = "VOXEL_WORKDIR", value_parser = abs_path)]
    workdir: Option<Utf8PathBuf>,

    /// Topology (falcon deployment) name.
    #[arg(long, global = true, default_value = "voxel", env = "VOXEL_NAME")]
    name: String,

    /// zfs dataset falcon uses (default: `rpool/falcon`).
    #[arg(long, global = true)]
    dataset: Option<String>,

    /// Build root for `image create` (default: `$HOME/voxel-builds`).
    #[arg(long, global = true, value_parser = abs_path)]
    build_root: Option<Utf8PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Launch the rack and stream RSS bring-up progress.
    Launch {
        /// Don't watch RSS bring-up after launch.
        #[arg(long)]
        no_progress: bool,
        /// Don't set the host route to the rack's external network after launch.
        #[arg(long)]
        no_route: bool,
        /// Run the rack on emulated hardware: real-firmware SPs and RoTs on
        /// `sp-emu` instead of `sp-sim`. Rack setup goes through wicketd's
        /// commission API as on every launch.
        ///
        /// Firmware comes from the image's own TUF repo (`image create
        /// --from-tuf`), so an --emu rack runs the release it reports.
        #[arg(long)]
        emu: bool,
        /// Let sled-agent initialize the rack itself from a staged
        /// config-rss.toml instead of driving setup through wicketd's
        /// commission API. sp-sim only.
        #[arg(long, conflicts_with = "emu")]
        init_rss: bool,
        /// Run the emulated fleet on the firmware in DIR instead of the
        /// image's own: sp-gimlet-c.zip, sp-sidecar-c.zip, rot-a.zip and
        /// bootleby.zip, laid out as `image create --from-tuf` extracts them.
        ///
        /// For trying a hubris build before it ships. The rack then reports a
        /// release it is not running, so say so wherever that is claimed.
        #[arg(long, value_name = "DIR", value_parser = abs_path)]
        sp_firmware: Option<Utf8PathBuf>,
    },
    /// Set course for an omicron: build whatever images are missing, point
    /// `image.cp` at the result, `launch --emu`, `status` and `commtest`.
    /// Without `engage`, print the plan.
    ///
    /// Steps already done are skipped. A commit is built in its own builder,
    /// a named builder's tree is built as it stands, and a TUF repo is not
    /// built at all: the rack runs what is in it.
    Heading {
        /// What to run: an omicron commit sha (7-40 hex digits; not a branch
        /// or tag), the name of a builder (`voxel builder up <name>`), or the
        /// path of a TUF repo (anything with a `/` or ending in `.zip`).
        #[arg(value_parser = heading::Source::parse)]
        source: heading::Source,
        #[command(subcommand)]
        engage: Option<HeadingCmd>,
    },
    /// A persistent omicron build host: build cp images in-guest with no
    /// toolchain on the host, and iterate on an omicron tree between builds.
    Builder {
        #[command(subcommand)]
        cmd: BuilderCmd,
    },
    /// (debug) Print the typed commission rack-setup config body as JSON.
    #[command(hide = true)]
    CommissionDryrun {
        /// Rack index (0-based).
        #[arg(default_value_t = 0)]
        rack: usize,
    },
    /// (Re)point the host route for the rack's external net at ce's current IP.
    Route {
        /// Print the route command instead of applying it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Destroy the rack.
    Destroy,
    /// Open a serial console to a node (^q to exit).
    Serial { node: String },
    /// Print topology information.
    Info,
    /// Watch RSS bring-up progress on a running rack.
    Status,
    /// Inspect or edit configuration.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Manage image bundles.
    Image {
        #[command(subcommand)]
        cmd: ImageCmd,
    },
    /// Inspect, configure, and validate the rack network.
    Network {
        #[command(subcommand)]
        cmd: NetworkCmd,
    },
    /// Run topologies side by side on one host, each in its own zone.
    ///
    /// Run in the global zone, as root. Each zone gets a LAN VNIC, a
    /// delegated dataset and a copy of this voxel configured for isolated
    /// external networking; then voxel runs in the zone as on any host.
    Zone {
        #[command(subcommand)]
        cmd: ZoneCmd,
    },
    /// Operate and manage the emulated SPs (`sp-emu`) of an `--emu` rack.
    Sp {
        #[command(subcommand)]
        cmd: SpCmd,
    },
    /// Access a sled's global zone (ls / login / exec).
    Host {
        #[command(subcommand)]
        cmd: HostCmd,
    },
    /// Access a switch zone / technician port (ls / login / exec).
    Tp {
        #[command(subcommand)]
        cmd: TpCmd,
    },
    /// TUF repo operator helpers against a live rack.
    Repo {
        #[command(subcommand)]
        cmd: RepoCmd,
    },
    /// Build and run Omicron's commit-matched end-to-end connectivity test.
    ///
    /// Arguments after `--` are passed directly to commtest. If no command is
    /// supplied, defaults to `run`; voxel supplies the rack API and a test IP
    /// pool unless those are explicitly overridden.
    Commtest {
        /// Build and run this Omicron checkout's commtest as-is instead of
        /// the built-in one (for versions it lacks, such as multicast).
        #[arg(long, value_name = "PATH", value_parser = abs_path)]
        source: Option<Utf8PathBuf>,

        /// Rack to target (1-based).
        #[arg(long, default_value_t = 1)]
        rack: usize,

        /// Override the derived Nexus API URL.
        #[arg(long, value_name = "URL")]
        api: Option<String>,

        /// Connectivity phase to run (`uni` and `multi` are accepted aliases).
        #[arg(long, value_enum, default_value_t = commtest::Traffic::Unicast)]
        traffic: commtest::Traffic,

        /// Run an already-built commtest binary.
        #[arg(long)]
        no_build: bool,

        /// Arguments passed to Omicron commtest (place them after `--`).
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// (internal) Omicron's commtest library, run by `voxel commtest` as a
    /// child so its output can be mirrored. Arguments after `--` are
    /// commtest's own.
    #[command(hide = true)]
    CommtestExec {
        /// Resolve HOST to IP in commtest's HTTP clients instead of asking the
        /// system resolver. The URL's port is kept.
        #[arg(long, value_name = "HOST=IP")]
        resolve: Option<String>,
        /// PEM CA certificate commtest's HTTP clients trust for the API.
        #[arg(long, value_name = "FILE")]
        cacert: Option<Utf8PathBuf>,
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum HeadingCmd {
    /// Make it so. Needs root (`pfexec`).
    Engage {
        /// Discard uncommitted changes in the builder's omicron checkout.
        /// Has no effect with a named builder, which is never checked out.
        /// Not for a TUF repo, which has no builder.
        #[arg(long)]
        force: bool,
        /// Do it in this topology zone, creating it if need be (see `voxel
        /// zone`). Run from the global zone.
        #[arg(long, value_name = "NAME")]
        zone: Option<String>,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the effective configuration.
    Show,
    /// Read a dotted key, e.g. `network.bgp_asn`.
    Get { key: String },
    /// Set a dotted scalar key, e.g. `topology.sleds 3`.
    Set { key: String, value: String },
    /// Validate and install a prepared voxel.toml.
    Load {
        #[arg(value_parser = abs_path)]
        file: Utf8PathBuf,
    },
}

#[derive(Subcommand)]
enum BuilderCmd {
    /// Boot the builder for an omicron commit and check it out, or a named
    /// builder whose checkout is left alone (fill it with `builder sync`).
    /// Its first `up` copies the most recently used builder's disk (warm
    /// caches), or clones the builder image if there is none; later ones
    /// reuse the disk.
    Up {
        /// omicron commit sha, naming the builder by its first 7 digits; or
        /// a builder name (a lowercase letter, then up to 10 lowercase
        /// letters, digits or '_').
        rev: String,
        /// Discard uncommitted changes in the checkout.
        #[arg(long)]
        force: bool,
        /// Discard the existing disk and start from the builder image again.
        #[arg(long)]
        fresh: bool,
        /// With --fresh: don't prompt for confirmation.
        #[arg(long, requires = "fresh")]
        yes: bool,
    },
    /// Halt a builder. The disk is kept unless --destroy.
    Down {
        /// The builder's omicron sha or name; optional if only one is up.
        rev: Option<String>,
        /// Destroy the disk and its snapshots too.
        #[arg(long)]
        destroy: bool,
        /// With --destroy: don't prompt for confirmation.
        #[arg(long, requires = "destroy")]
        yes: bool,
    },
    /// List the builders, or show one's state, checkout and snapshots.
    Status {
        /// The builder's omicron sha or name.
        rev: Option<String>,
    },
    /// Open a root shell in a builder.
    Login {
        /// The builder's omicron sha or name; optional if only one is up.
        rev: Option<String>,
    },
    /// Push a local omicron checkout into a builder's (target/ and out/
    /// are left alone).
    Sync {
        /// The omicron checkout to push.
        #[arg(value_parser = abs_path)]
        dir: Utf8PathBuf,
        /// The builder's omicron sha or name; optional if only one is up.
        #[arg(long)]
        rev: Option<String>,
    },
    /// Build and package omicron in a builder, then bake `voxel-cp-<label>`.
    Build {
        /// The builder's omicron sha or name; optional if only one is up.
        rev: Option<String>,
        /// Image label; the image is named `voxel-cp-<label>`. Defaults to
        /// the builder's sha or name. (Not `--name`: that is the global rack
        /// name.)
        #[arg(long)]
        label: Option<String>,
    },
    /// Snapshot a builder disk.
    Snap {
        /// Snapshot label.
        label: String,
        /// The builder's omicron sha or name; optional if only one is up.
        #[arg(long)]
        rev: Option<String>,
    },
    /// Roll a builder disk back to a snapshot (requires down).
    Restore {
        /// Snapshot label.
        label: String,
        /// The builder's omicron sha or name; optional if there is one builder.
        #[arg(long)]
        rev: Option<String>,
    },
}

#[derive(Subcommand)]
enum ImageCmd {
    /// List image bundles on disk.
    #[command(visible_alias = "list")]
    Ls,
    /// Build a `voxel-cp` image for an omicron commit (from source).
    ///
    /// `--src <path>` instead builds an existing omicron checkout/worktree AS-IS
    /// (the dev loop: your working-tree edits, warm target).
    Create {
        /// omicron git commit (or tag) to build and pin the image to (default:
        /// the omicron rev voxel itself is pinned to, or the rev a `--from-tuf`
        /// repo was built from). With `--src` this is an optional image label
        /// (default: the checkout's HEAD).
        commit: Option<String>,
        /// Build from an existing omicron checkout/worktree AS-IS (host build,
        /// for dev): skips clone + checkout so your working-tree edits are built.
        #[arg(long, value_parser = abs_path)]
        src: Option<Utf8PathBuf>,
        /// Build the image from this TUF repo's artifacts with no omicron
        /// compile: zones + corpus byte exact, GZ software from the host OS
        /// phase 2 payload, switch zone recomposed for softnpu.
        #[arg(long, value_name = "REPO_ZIP", value_parser = abs_path)]
        from_tuf: Option<Utf8PathBuf>,
        /// With --from-tuf: an omicron-sled-agent package tar staged in place
        /// of the phase 2 sled-agent, for trying a sled-agent build. The
        /// phase 2 one detects softnpu scrimlets at runtime.
        #[arg(
            long,
            value_name = "PKG_TAR",
            requires = "from_tuf",
            value_parser = abs_path
        )]
        sled_agent: Option<Utf8PathBuf>,
    },
    /// Export an image bundle to a file for distribution.
    ///
    /// Default: a `zfs send | zstd` stream (`<name>.zfs.zst`); `--raw` makes a
    /// portable `<name>.raw.xz` disk image instead.
    Export {
        /// Image name (e.g. `voxel-cp-a3fee0ec`).
        name: String,
        /// Output file (default `<name>.zfs.zst`, or `<name>.raw.xz` with --raw).
        #[arg(value_parser = abs_path)]
        out: Option<Utf8PathBuf>,
        /// Portable raw disk image (`dd | xz`) instead of a zfs stream.
        #[arg(long)]
        raw: bool,
    },
    /// Import an image bundle (`.zfs.zst` or `.raw.xz`) from `image export`.
    Import {
        /// File to import (name is derived from it).
        #[arg(value_parser = abs_path)]
        file: Utf8PathBuf,
    },
    /// Remove an image bundle (`zfs destroy <dataset>/img/<name>`).
    Rm {
        /// Image name to remove.
        name: String,
        /// Don't prompt for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Tear down a leftover image-build VM (from a `create*` run that was
    /// killed before cleaning up): its propolis, vnic and disk. Built images
    /// are not touched. The next `create*` also does this on its own.
    Clean,
    /// Build a `voxel-frr` customer-router image.
    CreateFrr {
        /// Image label; the image is named `voxel-frr-<version>`.
        #[arg(default_value = "proto")]
        version: String,
    },
    /// Build a `voxel-builder` image: an omicron build host with git, rustup
    /// and omicron's builder prerequisites.
    CreateBuilder {
        /// Image label; the image is named `voxel-builder-<version>`.
        #[arg(default_value = "proto")]
        version: String,
        /// omicron rev to check out in the image (default: voxel's pinned rev).
        #[arg(long)]
        omicron: Option<String>,
    },
}

#[derive(Subcommand)]
enum NetworkCmd {
    /// Show the per-rack network projection, switches, and the auto cross-rack
    /// sidecar interconnect mesh.
    Show,
    /// Bring up a switch port's link on a running rack (transient).
    ///
    /// Creates (if needed) + enables the link via `swadm`; run on both ends.
    /// Nexus reaps manual swadm links in ~30s; persistent config must use the
    /// API.
    LinkUp {
        /// Switch: `switch0` | `switch1` | `switchN` | `rackR/switchS` | node `gN`.
        switch: String,
        /// Switch port (e.g. `qsfp2`); the link is created as `<port>/0`.
        port: String,
        /// Link speed (default 40G, matching the qsfp uplinks).
        #[arg(long, default_value = "40G")]
        speed: String,
        /// Forward error correction (default none).
        #[arg(long, default_value = "none")]
        fec: String,
    },
    /// Take down a switch port's link (disable + delete) on a running rack,
    /// e.g. `voxel network link-down switch0 qsfp2`.
    LinkDown { switch: String, port: String },
    /// Validate live networking: link states, BGP sessions, routes, host routes.
    Validate {
        /// Full `swadm`/`mgadm` output instead of summary counts.
        #[arg(long)]
        detail: bool,
    },
    /// Manage the isolated ("fake") external segment (`[external] mode = "isolated"`).
    External {
        #[command(subcommand)]
        cmd: ExternalCmd,
    },
}

#[derive(Subcommand)]
enum ExternalCmd {
    /// Stand the segment up (the same path `launch` uses).
    Up {
        /// Print the host commands instead of running them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Tear the segment down (VNIC + etherstub + NAT rules ~ ipv4-forwarding
    /// stays).
    Down {
        /// Print the host commands instead of running them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Assert the whole path is live (uplink, links, NAT); PASS/FAIL per item.
    Check,
}

#[derive(Subcommand)]
enum ZoneCmd {
    /// Create a topology zone, or bring one back (after `down` or a host
    /// reboot), and install this voxel in it.
    Up {
        /// Topology zone name (the zone is `voxel-<name>`).
        #[arg(value_name = "NAME")]
        zone: String,
        /// Link the zone's LAN VNIC goes over (default: the link carrying the
        /// default route).
        #[arg(long)]
        link: Option<String>,
        /// Keys the zone's root accepts over ssh (default, on first `up`:
        /// your ~/.ssh/authorized_keys, then root's).
        #[arg(long, value_parser = abs_path)]
        authorized_keys: Option<Utf8PathBuf>,
        /// zfs pool for the zone's datasets (default: falcon's dataset's).
        #[arg(long)]
        pool: Option<String>,
    },
    /// Halt and remove a topology zone and its VNIC, keeping its datasets.
    Down {
        #[arg(value_name = "NAME")]
        zone: String,
        /// Take the zone down even with a rack running in it.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        pool: Option<String>,
    },
    /// `down`, then destroy the zone's datasets: images, disks and workdir.
    Destroy {
        #[arg(value_name = "NAME")]
        zone: String,
        #[arg(long)]
        force: bool,
        /// Don't ask for confirmation.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        pool: Option<String>,
    },
    /// List topology zones, including ones down with datasets left.
    #[command(visible_alias = "list")]
    Ls {
        #[arg(long)]
        pool: Option<String>,
    },
    /// Log into a topology zone's console shell (zlogin).
    Login {
        #[arg(value_name = "NAME")]
        zone: String,
    },
}

#[derive(Subcommand)]
enum SpCmd {
    /// List the live SPs over MGS: type, serial, power, archive id.
    ///
    /// Via faux-mgs in the switch zone; needs a running `--emu` rack.
    #[command(visible_alias = "list")]
    Ls {
        /// Which switch zone to query (`switch0`|`switch1`|`<scrimlet>`).
        #[arg(long, default_value = "switch0")]
        switch: String,
    },
    /// Show one SP's state: serial, power, RoT, archive.
    #[command(visible_alias = "state")]
    Info {
        /// Target SP: serial (e.g. BRM44220001), node (sidecar | g0 | g1 ...),
        /// or sim addr ([::1]:33310 | 33310).
        target: String,
        #[arg(long, default_value = "switch0")]
        switch: String,
    },
    /// Show an SP's power state.
    #[command(visible_alias = "st")]
    Status {
        /// Target SP: serial, node (sidecar | g0 ...), or sim addr.
        target: String,
        #[arg(long, default_value = "switch0")]
        switch: String,
    },
    /// Inject an NMI into the host via the SP.
    Nmi {
        /// Target SP: serial, node (sidecar | g0 ...), or sim addr.
        target: String,
        #[arg(long, default_value = "switch0")]
        switch: String,
    },
    /// Pass a raw faux-mgs command to an SP.
    ///
    /// The command's own args follow after `-e`, e.g. `-e inventory`,
    /// `-e read-caboose 0`, `-e dump count`, `-e dump read --index 0`. Everything
    /// after `-e` is passed through (a quoted string works too).
    Exec {
        /// Target SP: serial, node (sidecar | g0 ...), or sim addr.
        target: String,
        #[arg(long, default_value = "switch0")]
        switch: String,
        /// The faux-mgs command + its args (`-e read-caboose 0`).
        #[arg(short = 'e', long = "exec", num_args = 1.., allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Check whether `launch --emu` is ready (artifacts present; no rack needed).
    Ready,
    /// Re-flash a live SP (or the shared RoT) and restart its sp-emu service.
    ///
    /// `<image>` is a hubris `.zip` for an SP, or a raw oxide-rot-1 image for
    /// target `rot` (restarts every RoT bridge). Live + ephemeral (reverts on
    /// relaunch; bake via `image create`).
    Reflash {
        /// Target: `sidecar` | `gN` | a port | `rot`.
        target: String,
        /// Hubris `.zip` (SP) or raw oxide-rot-1 flash image (target `rot`).
        #[arg(value_parser = abs_path)]
        image: Utf8PathBuf,
        #[arg(long, default_value = "switch0")]
        switch: String,
    },
    /// Enable (or `--off`) the humility SWD debug listeners for one SP.
    ///
    /// Toggles `SP_EMU_NO_DEBUG` + restarts the SP (~30s preboot). On enable,
    /// prints the humility ports + attach command. Live + ephemeral.
    Debug {
        /// Target SP: `sidecar` | `gN` | a port.
        target: String,
        /// Disable debug (re-suppress the listeners) instead of enabling.
        #[arg(long)]
        off: bool,
        #[arg(long, default_value = "switch0")]
        switch: String,
    },
    /// Force + decode a crash dump of one live emulated SP.
    ///
    /// Arms the SP for dumps (a one-time ~30s restart if needed), triggers a
    /// humility RAM snapshot in-zone, pulls it to the host, and runs `humility
    /// hydrate` + `tasks`/`ringbuf`. Needs `humility` on PATH (or `$VOXEL_HUMILITY`).
    Dump {
        /// Target SP: `sidecar` | `gN` | a port.
        target: String,
        /// Run humility `ringbuf` instead of `tasks` on the hydrated dump.
        #[arg(long)]
        ringbuf: bool,
        #[arg(long, default_value = "switch0")]
        switch: String,
    },
    /// Drive one host<->SP IPCC exchange over the SP's control UART (RFD 316).
    ///
    /// Arms the SP's UART7 with a socket (`SP_EMU_HOST_UART`, a one-time ~30s
    /// restart), plays the host from in-zone, sends a `HostToSp` request, and
    /// decodes the `SpToHost` reply - proving the emulated SP speaks IPCC.
    Ipcc {
        /// Target SP: `sidecar` | `gN` | a port.
        target: String,
        /// Request to send: identity (VPD) | bsu (boot storage unit) | macs |
        /// status (host boot options) | inventory.
        #[arg(long, default_value = "identity")]
        cmd: String,
        #[arg(long, default_value = "switch0")]
        switch: String,
    },
    /// Internal: the `svc:/oxide/voxel-power` SMF method. Syncs sled power to
    /// the SPs' host power bridges.
    #[command(hide = true)]
    Watch {
        /// Follow one rack instead of all of them.
        #[arg(long)]
        rack: Option<usize>,
    },
}

#[derive(Subcommand)]
enum HostCmd {
    /// List sleds and their external IPs.
    Ls,
    /// SSH into a sled's global zone or a router: `voxel host login g1`.
    Login {
        #[arg(default_value = "g0")]
        node: String,
    },
    /// Run a command in a sled's global zone or on a router:
    /// `voxel host exec -c "svcs -x" g1`.
    Exec {
        /// Command to run (quote multi-word commands).
        #[arg(short = 'c', long = "command")]
        command: String,
        /// Target sled or router (g0, g1, ..., cr1, ...).
        #[arg(default_value = "g0")]
        node: String,
    },
    /// Power a node off at the hypervisor: `voxel host off g1`.
    Off { node: String },
    /// Power a node back on from its captured instance.
    On { node: String },
    /// Reset a node (a propolis reboot).
    Reset { node: String },
}

#[derive(Subcommand)]
enum TpCmd {
    /// List switch zones (scrimlets) and their external IPs.
    Ls,
    /// SSH into a switch zone (technician port): `voxel tp login switch0`.
    ///
    /// Drops you in oxz_switch, where the dendrite/maghemite tools live
    /// (`swadm`, `dpd`, `mgadm`).
    Login {
        #[arg(default_value = "switch0")]
        switch: String,
    },
    /// Run a command in a switch zone: `voxel tp exec -c "swadm link ls" switch0`.
    Exec {
        /// Command to run in oxz_switch (quote multi-word commands).
        #[arg(short = 'c', long = "command")]
        command: String,
        /// Target switch (`switch0` | `switchN` | `rackR/switchS` | scrimlet node).
        #[arg(default_value = "switch0")]
        switch: String,
    },
}

#[derive(Subcommand)]
enum RepoCmd {
    /// Seed every sled's artifact stores with a repo's targets and cross-sync
    /// Nexus-derived artifacts, so a just-set target release converges without
    /// waiting out TUF replication. Run after the repo upload.
    Seed {
        /// The TUF repo zip that was uploaded.
        #[arg(value_parser = abs_path)]
        repo: Utf8PathBuf,
    },
}

// ---------------------------------------------------------------------------
// Config loading + project-root resolution
// ---------------------------------------------------------------------------

fn config_text(path: &Utf8Path) -> anyhow::Result<String> {
    if path.exists() {
        Ok(fs::read_to_string(path)
            .with_context(|| format!("read {}", path))?)
    } else {
        Ok(VoxelConfig::default().to_toml())
    }
}

fn load_config(path: &Utf8Path) -> anyhow::Result<VoxelConfig> {
    let text = config_text(path)?;
    let cfg = VoxelConfig::from_toml(&text)
        .with_context(|| format!("parse {}", path))?;
    cfg.topology.validate().map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
    Ok(cfg)
}

/// clap parser for path arguments. main chdirs to the workdir before
/// dispatching, so relative paths must be resolved while parsing, against
/// the directory voxel was invoked from.
fn abs_path(s: &str) -> Result<Utf8PathBuf, String> {
    Ok(absolutize(Utf8PathBuf::from(s)))
}

/// Make a path absolute against the current directory, dropping `.`
/// components so `./x` reads as `<cwd>/x`.
fn absolutize(p: Utf8PathBuf) -> Utf8PathBuf {
    let abs = if p.is_absolute() {
        p
    } else {
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|d| Utf8PathBuf::try_from(d).ok())
            .unwrap_or_default();
        cwd.join(p)
    };
    abs.components()
        .filter(|c| !matches!(c, camino::Utf8Component::CurDir))
        .collect()
}

/// Discover the `voxel.toml` to use, as an absolute path. Order: explicit
/// `--config`/`$VOXEL_CONFIG` -> the user config `~/.config/voxel/voxel.toml` ->
/// `/etc/voxel/voxel.toml`. The user config is the default *and* where a fresh
/// `config set` writes, so edits and launches always hit the same file no matter
/// the CWD - no implicit project-local `./voxel.toml` to silently diverge from
/// (use `--config` / `config load` for a one-off). Falls back to `./voxel.toml`
/// only if `$HOME` is unset.
fn discover_config(explicit: Option<&Utf8Path>) -> Utf8PathBuf {
    if let Some(p) = explicit {
        return absolutize(p.to_path_buf());
    }
    let user = std::env::var("HOME")
        .ok()
        .map(|h| Utf8PathBuf::from(h).join(".config/voxel/voxel.toml"));
    if let Some(cand) = &user
        && cand.is_file()
    {
        return cand.clone();
    }
    let etc = Utf8PathBuf::from("/etc/voxel/voxel.toml");
    if etc.is_file() {
        return etc;
    }
    // Nothing exists yet: default to the user config so a fresh `config set`
    // creates it there (only fall back to ./voxel.toml if $HOME is unset).
    user.unwrap_or_else(|| absolutize(Utf8PathBuf::from("voxel.toml")))
}

/// Resolve falcon settings (flag > voxel.toml `[falcon]` > existing env) and
/// export them as `FALCON_DATASET` / `VOXEL_OMICRON_SRC`, so falcon's `Runner`,
/// the sled-schema detection, the `image` commands, and any subprocess all see
/// one consistent value. An unset var falls back to its built-in default
/// (falcon's `rpool/falcon`).
/// Locate `<build_root>/omicron-<commit>`, matching a short image label
/// against full-sha checkout dirs (and vice versa) when the exact directory
/// is absent. Ambiguous matches fall back to the exact path.
fn find_omicron_checkout(build_root: &str, commit: &str) -> String {
    let exact = format!("{build_root}/omicron-{commit}");
    if Utf8PathBuf::from(&exact).is_dir() {
        return exact;
    }
    let mut candidates: Vec<String> = std::fs::read_dir(build_root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|n| {
            let sha = n.strip_prefix("omicron-")?;
            (sha.starts_with(commit) || commit.starts_with(sha))
                .then(|| format!("{build_root}/{n}"))
        })
        .collect();
    if candidates.len() == 1 { candidates.pop().unwrap() } else { exact }
}

fn resolve_falcon_env(cli: &Cli, cfg: Option<&VoxelConfig>) {
    let dataset = cli
        .dataset
        .clone()
        .or_else(|| cfg.and_then(|c| c.falcon.dataset.clone()))
        .or_else(|| std::env::var("FALCON_DATASET").ok());
    if let Some(d) = dataset {
        // SAFETY: runs before tokio spawns any worker, while the process is
        // still single-threaded. No concurrent getenv can race the write.
        unsafe {
            std::env::set_var("FALCON_DATASET", d);
        }
    }
    // Resolve the build root first (cli > config > env); the omicron source
    // path below derives from it. Exported as-is, defaulted only for the derive.
    let build_root = cli
        .build_root
        .as_ref()
        .map(|p| p.to_string())
        .or_else(|| cfg.and_then(|c| c.falcon.build_root.clone()))
        .or_else(|| std::env::var("BUILD_ROOT").ok());
    if let Some(b) = &build_root {
        // SAFETY: same single-threaded argument as FALCON_DATASET above.
        unsafe {
            std::env::set_var("BUILD_ROOT", b);
        }
    }
    let build_root_eff = build_root.unwrap_or_else(|| {
        format!(
            "{}/voxel-builds",
            std::env::var("HOME").unwrap_or_else(|_| "/root".into())
        )
    });
    // The omicron checkout the CP image was built from, derived from the image
    // commit. Only schema detection reads it; $VOXEL_OMICRON_SRC overrides.
    let omicron_src = std::env::var("VOXEL_OMICRON_SRC").ok().or_else(|| {
        cfg.and_then(|c| c.image.cp_commit())
            .map(|commit| find_omicron_checkout(&build_root_eff, &commit))
    });
    if let Some(s) = omicron_src {
        // SAFETY: same single-threaded argument as FALCON_DATASET above.
        unsafe {
            std::env::set_var("VOXEL_OMICRON_SRC", s);
        }
    }
}

/// `chdir` to the project root. `cargo-bay/`, `.falcon/` and `image-build/`
/// are CWD-relative and must resolve from any invocation directory.
/// Root: `--workdir`/`$VOXEL_WORKDIR` > `[falcon].workdir` > the discovered
/// `voxel.toml`'s directory.
///
/// An explicit workdir (flag, env or config) that is not a directory is an
/// error. Falling back to the invocation directory would scatter a rack's
/// state wherever voxel happened to be run. Only the implicit config-dir
/// default is skipped when absent.
fn anchor_workdir(
    cli: &Cli,
    cfg: Option<&VoxelConfig>,
    config_path: &Utf8Path,
) -> anyhow::Result<()> {
    let explicit =
        cli.workdir.clone().map(|p| (p, "--workdir/$VOXEL_WORKDIR")).or_else(
            || {
                cfg.and_then(|c| c.falcon.workdir.clone())
                    .map(|p| (Utf8PathBuf::from(p), "falcon.workdir"))
            },
        );
    if let Some((root, source)) = &explicit
        && !root.is_dir()
    {
        bail!(
            "workdir {root} (from {source}) does not exist; create it \
             (`mkdir -p {root}`) or point {source} at an existing directory"
        );
    }
    let root = explicit
        .map(|(p, _)| p)
        .or_else(|| config_path.parent().map(Utf8Path::to_path_buf));
    if let Some(root) = root
        && root.is_dir()
    {
        std::env::set_current_dir(&root)
            .with_context(|| format!("chdir to workdir {}", root))?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let cli = Cli::parse();
    // Anchor to the project root before anything touches cargo-bay/.falcon.
    let config_path = discover_config(cli.config.as_deref());
    // A missing config means defaults; an existing one that fails to load or
    // parse must not (it silently dropped settings like falcon.dataset).
    let cfg = match load_config(&config_path) {
        Ok(c) => Some(c),
        Err(e) if config_path.is_file() => return Err(e),
        Err(_) => None,
    };
    resolve_falcon_env(&cli, cfg.as_ref());
    // `voxel config` stays usable with a bad workdir, so it can be fixed.
    if let Err(e) = anchor_workdir(&cli, cfg.as_ref(), &config_path)
        && !matches!(cli.cmd, Cmd::Config { .. })
    {
        return Err(e);
    }
    match &cli.cmd {
        Cmd::Launch { no_progress, no_route, emu, init_rss, sp_firmware } => {
            let opts = rack::LaunchOpts {
                no_progress: *no_progress,
                no_route: *no_route,
                emu: *emu,
                init_rss: *init_rss,
                sp_firmware: sp_firmware.as_deref(),
                config_path: &config_path,
            };
            rack::cmd_launch(&load_config(&config_path)?, &cli.name, opts).await
        }
        Cmd::Heading {
            source,
            engage: Some(HeadingCmd::Engage { force, zone: Some(zone) }),
        } => heading::run_in_zone(
            source,
            *force,
            &zone::Zone::new(zone, &zone::default_pool())?,
        ),
        Cmd::Heading { source, engage } => {
            heading::run(heading::Opts {
                config_path: &config_path,
                name: &cli.name,
                source,
                engage: engage.is_some(),
                force: matches!(
                    engage,
                    Some(HeadingCmd::Engage { force: true, .. })
                ),
            })
            .await
        }
        Cmd::CommissionDryrun { rack } => {
            commission::dryrun(&load_config(&config_path)?, *rack)
        }
        Cmd::Route { dry_run } => {
            rack::cmd_route(&load_config(&config_path)?, &cli.name, *dry_run)
                .await
        }
        Cmd::Destroy => {
            rack::cmd_destroy(&load_config(&config_path)?, &cli.name)
        }
        Cmd::Serial { node } => {
            access::cmd_serial(&load_config(&config_path)?, &cli.name, node)
                .await
        }
        Cmd::Info => rack::cmd_info(&load_config(&config_path)?, &cli.name),
        Cmd::Status => {
            rack::cmd_status(&load_config(&config_path)?, &cli.name).await
        }
        Cmd::Commtest { source, rack, api, traffic, no_build, args } => {
            commtest::run(
                &load_config(&config_path)?,
                commtest::Options {
                    config_path: &config_path,
                    source: source.as_deref(),
                    rack: *rack,
                    api_override: api.as_deref(),
                    traffic: *traffic,
                    no_build: *no_build,
                    passthrough: args,
                },
            )
        }
        Cmd::CommtestExec { resolve, cacert, args } => {
            commtest::exec(resolve.as_deref(), cacert.as_deref(), args).await
        }
        Cmd::Config { cmd } => config_cmd::cmd_config(&config_path, cmd),
        Cmd::Image { cmd } => match cmd {
            ImageCmd::Create { commit, src, from_tuf, sled_agent } => {
                cpbuild::create(
                    commit.as_deref(),
                    src.as_deref(),
                    from_tuf.as_deref(),
                    sled_agent.as_deref(),
                    &image::falcon_dataset(),
                    cfg.as_ref().map(|c| &c.external),
                    cfg.as_ref()
                        .and_then(|c| c.falcon.propolis_binary.as_deref()),
                )
                .await
            }
            ImageCmd::CreateFrr { version } => {
                imagebuild::create_frr(
                    version,
                    &image::falcon_dataset(),
                    cfg.as_ref().map(|c| &c.external),
                    cfg.as_ref()
                        .and_then(|c| c.falcon.propolis_binary.as_deref()),
                )
                .await
            }
            ImageCmd::Clean => imagebuild::clean(&image::falcon_dataset()),
            ImageCmd::CreateBuilder { version, omicron } => {
                let rev = match omicron.as_deref() {
                    Some(r) => r,
                    None if !cpbuild::PINNED_OMICRON_REV.is_empty() => {
                        cpbuild::PINNED_OMICRON_REV
                    }
                    None => {
                        bail!("voxel has no pinned omicron; pass --omicron")
                    }
                };
                imagebuild::create_builder(
                    version,
                    &image::falcon_dataset(),
                    cfg.as_ref().map(|c| &c.external),
                    rev,
                    cfg.as_ref()
                        .and_then(|c| c.falcon.propolis_binary.as_deref()),
                )
                .await
            }
            other => image::cmd_image(
                other,
                cfg.as_ref().map(|c| c.image.cp_image()),
            ),
        },
        Cmd::Builder { cmd } => {
            use builder::Builder;
            let cfg = load_config(&config_path)?;
            let pick = |rev: &Option<String>| {
                Builder::pick(cfg.clone(), rev.as_deref())
            };
            match cmd {
                BuilderCmd::Up { rev, force, fresh, yes } => {
                    Builder::new(cfg.clone(), rev)?
                        .up(*force, *fresh, *yes)
                        .await
                }
                BuilderCmd::Down { rev, destroy, yes } => {
                    pick(rev)?.down(*destroy, *yes).await
                }
                BuilderCmd::Status { rev: None } => Builder::list(&cfg),
                BuilderCmd::Status { rev } => pick(rev)?.status(),
                BuilderCmd::Login { rev } => pick(rev)?.login(),
                BuilderCmd::Sync { dir, rev } => pick(rev)?.sync(dir),
                BuilderCmd::Build { rev, label } => {
                    let b = pick(rev)?;
                    let label =
                        label.clone().unwrap_or_else(|| b.key().to_string());
                    b.build(&label, false).await
                }
                BuilderCmd::Snap { label, rev } => pick(rev)?.snap(label).await,
                BuilderCmd::Restore { label, rev } => pick(rev)?.restore(label),
            }
        }
        Cmd::Zone { cmd } => {
            let pool = |p: &Option<String>| {
                p.clone().unwrap_or_else(zone::default_pool)
            };
            match cmd {
                ZoneCmd::Up { zone, link, authorized_keys, pool: p } => {
                    zone::Zone::new(zone, &pool(p))?
                        .up(link.as_deref(), authorized_keys.as_deref())
                }
                ZoneCmd::Down { zone, force, pool: p } => {
                    zone::Zone::new(zone, &pool(p))?.down(*force)
                }
                ZoneCmd::Destroy { zone, force, yes, pool: p } => {
                    zone::Zone::new(zone, &pool(p))?.destroy(*force, *yes)
                }
                ZoneCmd::Ls { pool: p } => zone::list(&pool(p)),
                ZoneCmd::Login { zone } => {
                    zone::Zone::new(zone, &zone::default_pool())?.login()
                }
            }
        }
        Cmd::Network { cmd } => match cmd {
            NetworkCmd::Show => network::show(&load_config(&config_path)?),
            NetworkCmd::LinkUp { switch, port, speed, fec } => {
                network::link_up(
                    &load_config(&config_path)?,
                    &cli.name,
                    switch,
                    port,
                    speed,
                    fec,
                )
                .await
            }
            NetworkCmd::LinkDown { switch, port } => {
                network::link_down(
                    &load_config(&config_path)?,
                    &cli.name,
                    switch,
                    port,
                )
                .await
            }
            NetworkCmd::Validate { detail } => {
                network::validate(
                    &load_config(&config_path)?,
                    &cli.name,
                    *detail,
                )
                .await
            }
            NetworkCmd::External { cmd } => {
                let cfg = load_config(&config_path)?;
                match cmd {
                    ExternalCmd::Up { dry_run } => isolated_external::up(
                        &cfg.external,
                        isolated_external::DryRun::from_flag(*dry_run),
                    ),
                    ExternalCmd::Down { dry_run } => isolated_external::down(
                        &cfg.external,
                        isolated_external::DryRun::from_flag(*dry_run),
                    ),
                    ExternalCmd::Check => {
                        isolated_external::check(&cfg.external)
                    }
                }
            }
        },
        Cmd::Sp { cmd } => {
            sp_cmd::cmd_sp(&load_config(&config_path)?, &cli.name, cmd).await
        }
        Cmd::Host { cmd } => match cmd {
            HostCmd::Ls => {
                access::cmd_host_ls(&load_config(&config_path)?, &cli.name)
                    .await
            }
            HostCmd::Login { node } => {
                access::cmd_host_login(
                    &load_config(&config_path)?,
                    &cli.name,
                    node,
                )
                .await
            }
            HostCmd::Exec { command, node } => {
                access::cmd_host_exec(
                    &load_config(&config_path)?,
                    &cli.name,
                    node,
                    command,
                )
                .await
            }
            HostCmd::Off { node } => {
                let cfg = load_config(&config_path)?;
                node::cmd_host_power(&cfg, &cli.name, node, node::Power::Off)
                    .await
            }
            HostCmd::On { node } => {
                let cfg = load_config(&config_path)?;
                node::cmd_host_power(&cfg, &cli.name, node, node::Power::On)
                    .await
            }
            HostCmd::Reset { node } => {
                let cfg = load_config(&config_path)?;
                node::cmd_host_power(&cfg, &cli.name, node, node::Power::Reset)
                    .await
            }
        },
        Cmd::Tp { cmd } => match cmd {
            TpCmd::Ls => {
                access::cmd_tp_ls(&load_config(&config_path)?, &cli.name).await
            }
            TpCmd::Login { switch } => {
                access::cmd_tp_login(
                    &load_config(&config_path)?,
                    &cli.name,
                    switch,
                )
                .await
            }
            TpCmd::Exec { command, switch } => {
                access::cmd_tp_exec(
                    &load_config(&config_path)?,
                    &cli.name,
                    switch,
                    command,
                )
                .await
            }
        },
        Cmd::Repo { cmd } => match cmd {
            RepoCmd::Seed { repo } => {
                repocmd::cmd_repo_seed(
                    &load_config(&config_path)?,
                    &cli.name,
                    repo,
                )
                .await
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::find_omicron_checkout;

    #[test]
    fn builder_takes_a_rev() {
        use super::{BuilderCmd, Cli, Cmd};
        use clap::Parser;
        let parse = |args: &[&str]| {
            let mut v = vec!["voxel", "builder"];
            v.extend_from_slice(args);
            match Cli::try_parse_from(v).map(|c| c.cmd) {
                Ok(Cmd::Builder { cmd }) => Ok(cmd),
                Ok(_) => panic!("not a builder command"),
                Err(e) => Err(e),
            }
        };
        assert!(parse(&["up"]).is_err());
        assert!(matches!(
            parse(&["up", "5ce2b2c", "--force"]).unwrap(),
            BuilderCmd::Up { ref rev, force: true, .. } if rev == "5ce2b2c"
        ));
        assert!(matches!(
            parse(&["sync", "/tmp", "--rev", "scratch"]).unwrap(),
            BuilderCmd::Sync { rev: Some(ref r), .. } if r == "scratch"
        ));
        assert!(matches!(
            parse(&["down"]).unwrap(),
            BuilderCmd::Down { rev: None, .. }
        ));
        assert!(matches!(
            parse(&["build", "5ce2b2c"]).unwrap(),
            BuilderCmd::Build { rev: Some(_), label: None }
        ));
        assert!(matches!(
            parse(&["snap", "before", "--rev", "5ce2b2c"]).unwrap(),
            BuilderCmd::Snap { ref label, rev: Some(_) } if label == "before"
        ));
    }

    #[test]
    fn heading_parses_source_then_engage() {
        use clap::Parser;
        let cli = super::Cli::try_parse_from([
            "voxel", "heading", "5ce2b2c", "engage",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            super::Cmd::Heading {
                source: super::heading::Source::Builder(ref id),
                engage: Some(super::HeadingCmd::Engage {
                    force: false,
                    zone: None
                }),
            } if id == "5ce2b2c"
        ));
        let cli = super::Cli::try_parse_from([
            "voxel", "heading", "5ce2b2c", "engage", "--force",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            super::Cmd::Heading {
                engage: Some(super::HeadingCmd::Engage { force: true, .. }),
                ..
            }
        ));
        let cli = super::Cli::try_parse_from([
            "voxel",
            "heading",
            "./repo.zip",
            "engage",
            "--zone",
            "r1",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            super::Cmd::Heading {
                source: super::heading::Source::Tuf(_),
                engage: Some(super::HeadingCmd::Engage {
                    force: false,
                    zone: Some(ref zone),
                }),
            } if zone == "r1"
        ));
        let cli = super::Cli::try_parse_from(["voxel", "heading", "5ce2b2c"])
            .unwrap();
        assert!(matches!(cli.cmd, super::Cmd::Heading { engage: None, .. }));
    }

    #[test]
    fn checkout_lookup_matches_short_and_full_shas() {
        let root = crate::util::temp_dir().join("voxel-checkout-lookup");
        let _ = std::fs::remove_dir_all(&root);
        for d in ["omicron-21dae8a64f00baa5", "omicron-43bb5af", "rss-gen-x"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let find = |c: &str| find_omicron_checkout(root.as_str(), c);
        // Exact directory wins untouched.
        assert!(find("43bb5af").ends_with("omicron-43bb5af"));
        // Short image label resolves to the full-sha checkout dir.
        assert!(find("21dae8a64").ends_with("omicron-21dae8a64f00baa5"));
        // Full sha resolves to a short-named checkout dir.
        assert!(find("43bb5af99ec").ends_with("omicron-43bb5af"));
        // No match falls back to the exact (nonexistent) path.
        assert!(find("deadbeef").ends_with("omicron-deadbeef"));
    }
}
