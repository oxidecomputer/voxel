#!/bin/bash
#:
#: name = "linux"
#: variety = "basic"
#: target = "ubuntu-22.04"
#: rust_toolchain = "stable"
#: output_rules = [
#:   "/work/voxel",
#:   "/work/voxel.sha256.txt",
#:   "/work/voxel.tar.gz",
#:   "/work/voxel.tar.gz.sha256.txt",
#: ]
#:
#: [dependencies.build]
#: job = "build"
#:
#: [[publish]]
#: series = "linux"
#: name = "voxel"
#: from_output = "/work/voxel"
#:
#: [[publish]]
#: series = "linux"
#: name = "voxel.sha256.txt"
#: from_output = "/work/voxel.sha256.txt"
#:
#: [[publish]]
#: series = "linux"
#: name = "voxel.tar.gz"
#: from_output = "/work/voxel.tar.gz"
#:
#: [[publish]]
#: series = "linux"
#: name = "voxel.tar.gz.sha256.txt"
#: from_output = "/work/voxel.tar.gz.sha256.txt"
#:

set -o errexit
set -o pipefail
set -o xtrace

cargo --version
rustc --version

function digest {
	sha256sum "$1" | awk '{print $1}'
}

# Some voxel code is compiled only on Linux, and the helios job never builds
# it. The helios job already checks formatting.
banner "check"
cargo clippy --locked --all-targets -- --deny warnings

banner "test"
cargo test --locked

banner "build"
cargo build --locked --release -p voxel

mkdir -p /work
cp target/release/voxel /work/voxel
digest /work/voxel > /work/voxel.sha256.txt

# Take both voxel-init binaries from the helios job. Sleds run illumos on a
# Linux host too, and the router agent is the same static binary on both.
banner "voxel-init"
for b in voxel-init voxel-init-linux; do
	[[ "$(digest "/input/build/out/$b")" == "$(cat "/input/build/out/$b.sha256.txt")" ]]
	cp "/input/build/out/$b" /work/
done

# The Linux sp-emu build this commit pins (pins.toml), verified against its
# published digest. A Linux host runs the SP fleet itself.
banner "sp-emu"
rev=$(awk '/^\[sp-emu\]/{f=1;next} /^\[/{f=0} f && $1=="rev"{gsub(/"/,""); print $3}' pins.toml)
url="https://buildomat.eng.oxide.computer/public/file/oxidecomputer/sp-emu/linux/$rev"
curl -sSfL --retry 5 -o /work/sp-emu "$url/sp-emu"
[[ "$(digest /work/sp-emu)" == "$(curl -sSfL --retry 5 "$url/sp-emu.sha256.txt")" ]]

# Build faux-mgs at the commit that pins.toml names. The
# management-gateway-service repository publishes only an illumos build.
banner "faux-mgs"
rev=$(awk '/^\[faux-mgs\]/{f=1;next} /^\[/{f=0} f && $1=="rev"{gsub(/"/,""); print $3}' pins.toml)
git clone https://github.com/oxidecomputer/management-gateway-service /work/mgs
(cd /work/mgs && git checkout --detach "$rev" &&
    cargo build --locked --release --bin faux-mgs)
cp /work/mgs/target/release/faux-mgs /work/faux-mgs

# Download the Linux propolis-server for the propolis commit that Cargo.toml
# pins, and check it against its published digest. Falcon cannot download a
# propolis-server for a Linux host.
banner "propolis"
propolis_rev=$(sed -n 's/^propolis-client = .*rev = "\([0-9a-f]\{40\}\)".*/\1/p' Cargo.toml)
[[ -n "$propolis_rev" ]]
url="https://buildomat.eng.oxide.computer/public/file/oxidecomputer/propolis/falcon-linux/$propolis_rev"
curl -sSfL --retry 5 -o /work/propolis-server "$url/propolis-server"
[[ "$(digest /work/propolis-server)" == "$(curl -sSfL --retry 5 "$url/propolis-server.sha256.txt")" ]]

# Build the sidecar-lite P4 program for Linux. The sidecar-lite repository
# publishes only an illumos build. propolis-server loads this library and
# calls it through a Rust trait, and Rust does not keep that interface stable
# between compiler versions. The build therefore uses the compiler that
# built the pinned propolis-server, not the one sidecar-lite names.
banner "sidecar-lite"
rev=$(sed -n 's/^const SIDECAR_LITE_REV: &str = "\([0-9a-f]\{40\}\)";$/\1/p' voxel/src/cpbuild.rs)
[[ -n "$rev" ]]
toolchain=$(curl -sSfL --retry 5 \
    "https://raw.githubusercontent.com/oxidecomputer/propolis/$propolis_rev/rust-toolchain.toml" |
    awk -F'"' '$1 ~ /^channel/ {print $2}')
[[ -n "$toolchain" ]]
rustup toolchain install "$toolchain" --profile minimal --no-self-update
git clone https://github.com/oxidecomputer/sidecar-lite /work/sidecar-lite
(cd /work/sidecar-lite && git checkout --detach "$rev" &&
    RUSTUP_TOOLCHAIN="$toolchain" \
        cargo build --locked --release -p sidecar-lite)
cp /work/sidecar-lite/target/release/libsidecar_lite.so /work/

chmod 755 /work/voxel /work/voxel-init /work/voxel-init-linux /work/sp-emu \
    /work/faux-mgs /work/propolis-server
(cd /work && tar czf voxel.tar.gz voxel voxel-init voxel-init-linux sp-emu \
    faux-mgs propolis-server libsidecar_lite.so)
digest /work/voxel.tar.gz > /work/voxel.tar.gz.sha256.txt
