# voxel

**V**irtual **OX**ide **E**mulation **L**ab. A tool for standing up emulated Oxide
rack deployments on a single Helios host.

Voxel emulates an Oxide rack's control plane;
[omicron] software on [falcon]-managed propolis VMs, with
SoftNPU switches and FRR routers. Pick a platform version and a topology
(sled count, multi-rack, BGP/static) and launch. It succeeds the `a4x2`
testbed topology, reworked around a first-class CLI and on-the-fly config
generation.

## Layout

- **`voxel/`**: CLI and launcher
- **`voxel-config/`**: the `VoxelConfig` model (`voxel.toml`) and all per-topology
  config generation (sled-agent, RSS, FRR, MGS/SP-sim).
- **`voxel-init/`**: the in-guest bring-up agent baked into the images (gimlet/router
  roles).

See [`docs/parameters.md`](docs/parameters.md) for the `voxel.toml` reference,
there are a LOT of tuning knobs.

## Installing from CI

Every CI build of a commit publishes `voxel-up.sh` beside its artifacts. On a
Helios host, from the directory to work in:

```sh
curl -sSfL https://buildomat.eng.oxide.computer/public/file/oxidecomputer/voxel/release/<sha>/voxel-up.sh | sh
. .voxel/env
```

This installs `voxel`, `voxel-init`, `voxel-init-linux` and `sp-emu` in
`./.voxel/bin` and writes `./.voxel/voxel.toml`. falcon's dataset goes on
`fpool` if the host has one, else `rpool` (`VOXEL_POOL` overrides). Your
`~/.config/voxel` is not touched. CI does not publish rack images. To build
them and bring up a rack for an omicron commit in one go:

```sh
voxel heading 5ce2b2c            # print the plan: what exists, what will run
pfexec voxel heading 5ce2b2c engage     # make it so
```

`engage` builds whatever is missing: the frr and builder images, and
`voxel-cp-<sha>` in the builder. It then points `image.cp` at that image and
runs `launch --emu`, `status` and `commtest`. Finished steps are skipped, so
rerunning `engage` after a failure picks up where it stopped, and a heading
for a new commit reuses the frr image. Each commit gets its own builder
(`voxel builder status` lists them), and a new one starts as a copy of the
most recently used builder's disk, so cargo's caches carry over; an existing
`voxel-cp-<sha>` skips the builder entirely. A rack already up on a
different image stops it; `voxel destroy` first. The builder's checkout must
be clean, or pass `engage --force` to discard its changes.

For a tree that isn't on GitHub, give heading a named builder instead of a
sha. It builds `voxel-cp-<name>` from whatever the builder holds, with no
checkout, and rebuilds it on every `engage` unless a rack is already up on
it:

```sh
pfexec voxel builder up scratch
voxel builder sync ~/omicron --rev scratch   # or rsync into /work/omicron
pfexec voxel heading scratch engage
```

To run a TUF repo, give heading its path. Nothing is compiled and no builder is
involved: the image is baked from the repo's own artifacts.

```sh
pfexec voxel heading out/releng/repo.zip engage
```

The image is named `voxel-cp-<sha>-tuf-<id>`, where `<id>` comes from the repo's
contents, so a rebuilt repo gets a new image. The repo's switch zone has the
Tofino build of dendrite, which voxel replaces with the SoftNPU build the repo
carries in `extra/`. If a repo has none, voxel uses the one its omicron commit
pins, but only when the repo was built with that same dendrite; otherwise it
stops.

To run several racks side by side, give each its own topology zone. This
creates zone `voxel-r1` if there is none and does everything in it:

```sh
pfexec voxel heading out/releng/repo.zip engage --zone r1
```

It works for a commit or a named builder too. A TUF repo's host OS can only be
unpacked in the global zone, so run this from there, not in the zone.

### Building the archive yourself

`cargo xtask dist` builds exactly what CI publishes (CI runs this command),
on a Helios host with rustup:

```sh
cargo xtask dist                     # writes out/dist/
out/dist/voxel-up.sh --archive out/dist/voxel.tar.gz
```

`out/dist/` holds `voxel`, `voxel-init`, `voxel-init-linux` (static musl),
the pinned `sp-emu`, `voxel.tar.gz` bundling all four, a `.sha256.txt` for
each, and `voxel-up.sh`. `--archive` installs a local tarball instead of
fetching one and checks it against `<archive>.sha256.txt` when that exists.
Copy the tarball, its digest and the script to another host to install there.

## Building

```sh
cargo build
```

`voxel` links omicron's own RSS config types (the `rack-init-config` crate in
omicron, pinned to a commit), so `config-rss.toml` is rendered in-process and schema
drift surfaces at voxel compile time.

## Quickstart

For a complete walkthrough, from preparing a Helios host through launching,
accessing, and tearing down a rack, see the
[operator guide](docs/operator-guide.adoc).

> [!NOTE] Whenever the command `voxel` is mentioned, the best way to use it is
> to access the debug build: `./target/debug/voxel <command>`

1. `cargo build` builds voxel.
2. `voxel image create` builds omicron with a pinned commit and bakes `voxel-cp-<HASH>`
   (30-45 min).
3. `voxel image create-frr proto` bakes `voxel-frr-proto` (omicron-independent;
   build once, reuse for any commit). It stages the static Linux `voxel-init`,
   which CI publishes as `voxel-init-linux` next to `voxel`. From a checkout,
   cross-compile it once first:

   ```sh
   rustup target add x86_64-unknown-linux-musl
   RUSTFLAGS='-C linker=rust-lld -C link-self-contained=yes' \
       cargo build --release -p voxel-init --target x86_64-unknown-linux-musl
   ```
4. Configure using the image name from step 2 (`voxel image ls` lists it):

```
voxel config set image.cp voxel-cp-<HASH>
voxel config set image.frr voxel-frr-proto
```

5. `pfexec voxel launch`

A few notes: by default, this will all happen under $HOME. If you don't like
that or need to improve performance by using a separate disk, there are some
knobs set via `voxel config set`:

* `falcon.dataset`: Location for built control plane snapshots, exported as
  `FALCON_DATASET`, with images and topo zvols under `<ds>/img/...`
* falcon.build_root: Location where omicron will clone and compile for new
  images, exported as `BUILD_ROOT`, holding the omicron checkout
* falcon.workdir: Location where voxel will do its configuration and setup for
  new launches
* falcon.ssh_pubkey: SSH public key staged into every node allowing
  `ssh root@<node>` to work by key instead of via the empty root password. This
  defaults to the first of `~/.ssh/id_ed25519.pub`, `id_ecdsa.pub`,
  `id_rsa.pub`; set it explicitly for a key with another name
  (`voxel config set falcon.ssh_pubkey ~/.ssh/github_ed25519.pub`), or to `""`
  for none

## Privileges

Voxel commands need different privileges:

- `voxel launch`, `voxel destroy`, and image builds run under `pfexec`. They
  manage zfs datasets, data links, and zones, so they need full root.
- `voxel network external ...` runs unprivileged. Voxel escalates each
  mutating host command through `pfexec` itself, and `--dry-run` prints those
  as `+ pfexec ...` lines.
- `voxel commtest` needs raw ICMP sockets: run it as root, or as a user with
  the `net_icmpaccess` privilege described below. With `--source` it refuses
  to *build* the checkout as root, since root-owned build output would break
  your next build there; build it as yourself and pass `--no-build`.

## omicron commtest

`voxel commtest` runs omicron's rack connectivity test against a launched rack.
By default it runs omicron's `commtest` library, linked into voxel, so it needs
no toolchain on the host. On a default (TLS) rack voxel hands it HTTP clients
that resolve the recovery silo's name through the rack's own DNS and trust the
rack's CA, so the host needs no `/etc/hosts` entry either. Voxel derives the API endpoint and takes a test IP
pool from the range directly above the configured service pool.

```sh
# Unicast connectivity, with voxel's built-in commtest.
voxel commtest

# Run both phases from a local multicast-capable checkout, unmodified.
voxel commtest --source /oxide/workspace/omicron --traffic both

# Pass commtest arguments after `--` (the default multicast group is
# 239.1.1.1 when no --mcast-group is supplied).
voxel commtest --source /oxide/workspace/omicron --traffic multi -- run \
  --test-duration 5m --mcast-group 239.10.0.1

# Clean up the resources commtest created.
voxel commtest -- cleanup
```

`--source` builds and runs that checkout's own commtest, for versions the
built-in one lacks (today, the multicast phases); it needs `cargo` on the host,
and because upstream commtest uses the system resolver, the silo name must
resolve on the host (voxel prints the `/etc/hosts` line when it does not).
`--no-build` reuses `<omicron>/target/debug/commtest`.

`--traffic` accepts `unicast`/`uni`, `multicast`/`multi`, or `both`. The
multicast modes need `--source` with a checkout that supports them; voxel
detects that from the source and refuses otherwise.

The API endpoint comes from the configuration alone: `https://<silo>.sys.<rack
zone>`, resolved through the rack's DNS and trusted through the CA the launch
saved in `.falcon/rack<N>-ca.pem` under the workdir. Nothing is probed. A rack
launched with `--init-rss` serves plain HTTP with no CA, which the
configuration does not record, so pass its endpoint with `--api
http://<nexus ip>`.

Voxel only injects the arguments commtest has no default for, so everything
after `--` reaches it unchanged:

- `--ip-pool-begin` and `--ip-pool-end` override the derived pool. Pass both.
  Passing one alone is refused, because the half voxel derives would overlap
  the service pool.
- `--mcast-group` (repeatable, `GROUP[@SRC,...]`) replaces voxel's default group
  of `239.1.1.1`. `--mcast-deny-group` on its own, the source-filter negative
  test, also runs the multicast phase, so voxel adds no default group when it
  is present.
- `--test-duration`, `--warmup`, `--packet-rate`, and `--icmp-loss-tolerance`
  keep commtest's defaults of `100s`, `0s`, `10`, and `0`.
- `--api-timeout` (default `60m`) is a top-level argument, so it goes before
  the `run` subcommand.

commtest opens raw ICMP sockets, so it needs `net_icmpaccess` as an effective
privilege. On a dedicated development system, an administrator can add it to a
user's default privileges:

```sh
pfexec usermod -K defaultpriv=basic,net_icmpaccess "$USER"
```

Start a new login session afterward and confirm that `ppriv $$` lists
`net_icmpaccess` in the effective set.

## Isolated external network (optional)

By default (`[external] mode = "lan"`), every node's external NIC lands on the
host's default-route interface (or `$EXT_INTERFACE`) and leases an address from
whatever DHCP serves the network that link attaches to. That is option 1 ("an
existing IPv4 network") of omicron's [how-to-run external networking].
On a host without such a network, voxel can instead build the whole external
segment itself, option 2 ("an external network that only exists on your test
machine") of the same doc, which a4x2 required the user to plumb by hand.

```
voxel config set external.mode isolated
voxel config set external.uplink igb0   # physical NAT uplink for the segment
```

`launch` (and `image create`) then stand up the segment with an
etherstub (`voxel_ext_stub0`, capped at `[external].mtu`, which defaults to 1500
like a physical external network so that voxel-init's jumbo probe classifies the
nodes' external NICs correctly), a host VNIC `voxel_ext0` holding the gateway
address (`[external].host_ip`, default `172.30.199.199`), and IPv4 forwarding
plus an ipnat rule out `uplink`.
Node addresses are static because voxel numbers every sled and router
deterministically from `[external].ip_start` (default `172.30.199.10`) and stages
`<addr>/<prefix>` + gateway + DNS into that node's cargo-bay (`external-net`).

The in-guest agent (`voxel-init`) applies the staged address on both sleds and
routers. No DHCP server runs on the segment. The nodes' addresses stay in use
after bring-up (RSS progress is polled over SSH to them, each router NATs rack
egress out its own external address, and the host route to each rack points at
the customer-edge router, `ce`), which is why the segment must exist before
boot.

Operator commands (the same code paths launch uses):

```
voxel network external up      # stand the segment up (--dry-run to preview)
voxel network external check   # PASS/FAIL per item (uplink, links, NAT)
voxel network external down    # remove VNIC + etherstub + NAT rules
```

Notes:
- `down` removes voxel's two map rules with `ipnat -r`, which deletes only
  the matching rules, so unrelated rules survive. ipv4-forwarding stays
  enabled, as it is a host-global setting.
- Unlike the how-to-run recipe, voxel never persists the NAT rules to
  `/etc/ipf/ipnat.conf`: they are loaded at runtime only, so voxel doesn't
  own a shared system file. They don't survive a reboot, and the next
  `launch` (or `up`) reloads them.
- `[external].mtu` must stay below 9000: voxel-init classifies a sled NIC as
  underlay iff it accepts mtu=9000, so the external link has to reject jumbo
  for classification to work. Isolated mode needs the explicit cap because an
  etherstub comes up at MTU 9000, the same as the underlay links; `lan` mode
  inherits a sub-9000 MTU from the physical link for free (launch still
  refuses a >=9000 external link). Raising the mtu (e.g. to 8900) exercises
  jumbo external ingress, which only matters for external-to-external
  forwarding through the switch, whereas guest delivery is capped by the VPC MTU
  regardless.
- If you set `[topology].ce_external_ip`, keep it outside the static node
  range (sleds count up from `ip_start`, then routers in `topology.routers`
  order).
- The manually-run `build-frr.sh` doesn't read the config, so on an isolated
  box export `EXT_INTERFACE=voxel_ext_stub0` and
  `VOXEL_BUILDER_NET="172.30.199.198/24 172.30.199.199"` (the builder gets
  `host_ip - 1`) when baking the FRR image. Export `FALCON_DATASET` to match
  `falcon.dataset` for the same reason; otherwise, the bake registers the image
  under falcon's default dataset, `launch` keeps using the old one, and
  nothing reports an error.
- A manually plumbed fake network (`fake_external0` etc.) can coexist because
  voxel's link names are distinct, and `$EXT_INTERFACE` always wins.

## Emulated SPs and RoTs (sp-emu, optional)

By default voxel backs each SP with omicron's `sp-sim`. To run real SP and RoT
firmware, voxel uses [sp-emu], which boots unmodified Hubris on emulated
STM32H7 and LPC55 cores.

1. Build sp-emu:

   ```
   git clone git@github.com:oxidecomputer/sp-emu.git
   cd sp-emu && cargo build --release        # produces target/release/sp-emu
   ```

2. Point voxel at it in `voxel.toml`:

   ```toml
   [sp]
   emu = ["sidecar", "g0", "g1", "g2"]   # SPs running real firmware
   emu_bin = "/path/to/sp-emu/target/release/sp-emu"
   faux_mgs = "/path/to/faux-mgs"        # optional, for `voxel sp` operator commands
   ```

3. Launch the emulated fleet:

   ```
   voxel launch --emu
   ```

   `--emu` runs stock SP and RoT firmware behind MGS. Rack setup goes
   through wicketd's commission API on every
   launch, `--emu` or not; `launch --init-rss` is the sp-sim-only shortcut
   that stages a config-rss.toml for sled-agent to initialize the rack
   itself.

The firmware itself comes from the image's own TUF repo: `image create
--from-tuf` extracts the gimlet and sidecar SP archives, the RoT slot A image
and the RoT bootloader, and stamps their location on the image, so a rack
cannot boot firmware that disagrees with the release it reports.

To boot *different* firmware - which is how you give a firmware update
something to do, or test a hubris change, name the images in `[sp]` and they
win over the image's own:

```toml
[sp]
gimlet_image  = "/path/to/hubris/.../build-gimlet-image-c.zip"
sidecar_image = "/path/to/hubris/.../build-sidecar-image-c.zip"
rot_image     = "/path/to/rot-bart-a.zip"
bootleby_image = "/path/to/bootleby-bart.zip"
```

When you build a cp image, voxel bakes the sp-emu binary into it, so a launched
rack is self-contained and `emu_bin` can be left unset at launch. Setting
`emu_bin` at launch stages it on the fly instead, which is useful for iterating
on sp-emu without rebaking.

[omicron]: https://github.com/oxidecomputer/omicron
[falcon]: https://github.com/oxidecomputer/falcon
[how-to-run external networking]: https://github.com/oxidecomputer/omicron/blob/main/docs/how-to-run.adoc#external-networking
[sp-emu]: https://github.com/oxidecomputer/sp-emu
