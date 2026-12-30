#!/bin/bash
#
# Install OPTE from a TUF repo's host OS. The image bake puts this in place of
# omicron's install_opte.sh, which downloads OPTE.
#
# opteadm is not here because it comes with the rest of the host OS's
# /opt/oxide.

set -o errexit
set -o pipefail
set -o xtrace

SRC=/opt/cargo-bay/opte

# Safe to run again, and replaces an OPTE that the base image has.
rem_drv xde || true

for f in kernel/drv/amd64/xde kernel/drv/xde.conf \
    usr/lib/devfsadm/linkmod/SUNW_xde_link.so; do
	mkdir -p "/$(dirname "$f")"
	cp "$SRC/$f" "/$f"
	chown root:sys "/$f"
	chmod 0755 "/$f"
done
chmod 0644 /kernel/drv/xde.conf

add_drv xde

# pkg would check that the kernel is new enough. Loading the driver at least
# finds a mismatch now and not when a rack starts.
modload -p drv/xde

# The boot archive has the driver registration.
bootadm update-archive
