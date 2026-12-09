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

# The helios job checks formatting. This one checks the code which is built
# only on a Linux host.
banner "check"
cargo clippy --locked --all-targets -- --deny warnings

banner "test"
cargo test --locked

banner "build"
cargo build --locked --release -p voxel

mkdir -p /work
cp target/release/voxel /work/voxel
digest /work/voxel > /work/voxel.sha256.txt

# A sled is an illumos guest on either host, so the sled's voxel-init comes
# from the helios job, as does the router's static one.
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

chmod 755 /work/voxel /work/voxel-init /work/voxel-init-linux /work/sp-emu
(cd /work && tar czf voxel.tar.gz voxel voxel-init voxel-init-linux sp-emu)
digest /work/voxel.tar.gz > /work/voxel.tar.gz.sha256.txt
