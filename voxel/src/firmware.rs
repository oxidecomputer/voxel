// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Firmware for an emulated fleet: the SP, RoT, and bootloader images that
//! omicron pins. releng assembles a TUF repo from the same pins, so a
//! source-built image gets the firmware that its omicron commit ships.
//! `launch --emu` runs that firmware.
//!
//! omicron pins the images in two places. The SP images are in a Hubris
//! release on GitHub ([`crate::sp_release`]). The RoT and bootloader images
//! are in permslip ([`crate::permslip`]).

use crate::{permslip, sp_release};
use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};

/// Fetch the fleet's firmware for the omicron checkout at `checkout` into
/// `cache/<key>`, and return that directory. The key is a hash of both pin
/// files. A directory that already has every image is reused.
///
/// The directory has the file names that `image create --from-tuf` extracts
/// and `launch --emu` reads.
pub(crate) fn fetch(
    checkout: &Utf8Path,
    cache: &Utf8Path,
) -> Result<Utf8PathBuf> {
    let read = |rel: &str| {
        let path = checkout.join(rel);
        std::fs::read_to_string(&path).with_context(|| format!("read {path}"))
    };
    let sp_attestation = read(sp_release::PIN_FILE)?;
    let permslip_pins = read(permslip::PIN_FILE)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(sp_attestation.as_bytes());
    hasher.update(permslip_pins.as_bytes());
    let key = hasher.finalize().to_hex()[..12].to_string();
    let dir = cache.join(key);

    let mut files = sp_release::files().into_iter().chain(permslip::files());
    if files.all(|file| dir.join(file).exists()) {
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("mkdir {dir}"))?;
    sp_release::fetch(&sp_attestation, &dir)?;
    permslip::fetch(&permslip_pins, &dir)?;
    Ok(dir)
}
