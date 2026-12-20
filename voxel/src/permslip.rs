// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! RoT and bootloader firmware for an emulated fleet, from permslip, Oxide's
//! firmware signing service. omicron pins the signed releases a build ships
//! in `tools/permslip_staging`, as blake3 hashes of permslip manifests.
//!
//! The SP images are not in permslip. See [`crate::sp_release`].

use crate::sp_host::{FETCH, fetch_text};
use crate::tufrepo::{BOOTLOADER_VARIANT, ROT_VARIANT};
use anyhow::{Context, Result, bail};
use camino::Utf8Path;
use serde::Deserialize;
use std::collections::BTreeMap;

const BASE_URL: &str = "https://permslip-staging.corp.oxide.computer";
/// omicron's list of pinned manifests: `<blake3> <name>` per line.
pub(crate) const PIN_FILE: &str = "tools/permslip_staging";

/// A permslip manifest: artifacts by kind, each named by board or variant.
#[derive(Deserialize)]
struct Manifest {
    artifact: BTreeMap<String, Vec<Artifact>>,
}

#[derive(Deserialize)]
struct Artifact {
    name: String,
    source: Source,
}

/// Where an artifact's bytes are. A RoT has one image for each slot.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum Source {
    File { hash: String },
    CompositeRot { archive_a: FileSource, archive_b: FileSource },
}

#[derive(Deserialize)]
struct FileSource {
    hash: String,
}

impl Source {
    /// The hash of the artifact's one image, or of a RoT's slot A image.
    fn image_hash(&self) -> &str {
        match self {
            Source::File { hash } => hash,
            Source::CompositeRot { archive_a, .. } => &archive_a.hash,
        }
    }
}

/// The file names [`fetch`] gives the RoT images and the bootloader.
const ROT_FILE: &str = "rot-a.zip";
const ROT_B_FILE: &str = "rot-b.zip";
const BOOTLOADER_FILE: &str = "bootleby.zip";

/// The files [`fetch`] writes.
pub(crate) fn files() -> [String; 3] {
    [ROT_FILE.into(), ROT_B_FILE.into(), BOOTLOADER_FILE.into()]
}

/// The images to take from the manifests, as (manifest kind, artifact name,
/// file name).
fn wanted() -> [(&'static str, String, &'static str); 2] {
    [
        ("gimlet_rot", ROT_VARIANT.into(), ROT_FILE),
        (
            "gimlet_rot_bootloader",
            format!("gimlet_rot_bootloader-{BOOTLOADER_VARIANT}"),
            BOOTLOADER_FILE,
        ),
    ]
}

/// Fetch the RoT images and the bootloader that `pins` names into `dir`.
/// `pins` is the content of [`PIN_FILE`].
pub(crate) fn fetch(pins: &str, dir: &Utf8Path) -> Result<()> {
    let mut manifests = Vec::new();
    for line in pins.lines() {
        let mut fields = line.split_whitespace();
        let (Some(hash), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        let text = fetch_artifact(hash)?;
        let manifest: Manifest = toml::from_str(
            &String::from_utf8(text)
                .with_context(|| format!("manifest {name} is not UTF-8"))?,
        )
        .with_context(|| format!("parse manifest {name}"))?;
        manifests.push(manifest);
    }
    for (kind, name, file) in wanted() {
        let source = manifests
            .iter()
            .flat_map(|m| m.artifact.get(kind).into_iter().flatten())
            .find(|a| a.name == name)
            .map(|a| &a.source)
            .with_context(|| format!("{PIN_FILE} names no {kind} {name}"))?;
        fetch_into(source.image_hash(), &name, dir, file)?;
        if let Source::CompositeRot { archive_b, .. } = source {
            fetch_into(&archive_b.hash, &name, dir, ROT_B_FILE)?;
        }
    }
    Ok(())
}

/// Fetch the image with this hash and write it to `file` in `dir`. `name`
/// is the artifact's name, which the progress message prints.
fn fetch_into(
    hash: &str,
    name: &str,
    dir: &Utf8Path,
    file: &str,
) -> Result<()> {
    eprintln!("[voxel] fetching {name} -> {file}");
    let data = fetch_artifact(hash)?;
    let part = dir.join(format!("{file}.part"));
    std::fs::write(&part, &data).with_context(|| format!("write {part}"))?;
    std::fs::rename(&part, dir.join(file))
        .with_context(|| format!("move {part} into place"))
}

/// GET one content-addressed artifact and verify it. permslip returns the
/// bytes as a JSON array.
fn fetch_artifact(hash: &str) -> Result<Vec<u8>> {
    let url = format!("{BASE_URL}/artifact/{hash}");
    let body = fetch_text(&url, FETCH)?;
    let data: Vec<u8> =
        serde_json::from_str(&body).with_context(|| format!("decode {url}"))?;
    let got = blake3::hash(&data).to_hex();
    if got.as_str() != hash {
        bail!("{url}: blake3 {got}, expected {hash}");
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_picks_slot_a_for_a_rot_and_the_file_otherwise() {
        let text = r#"
[[artifact.gimlet_rot]]
name = "oxide-rot-1-selfsigned-bart"
version = "1.0.38"
[artifact.gimlet_rot.source]
kind = "composite-rot"
[artifact.gimlet_rot.source.archive_a]
kind = "file"
hash = "aa"
[artifact.gimlet_rot.source.archive_b]
kind = "file"
hash = "bb"

[[artifact.gimlet_rot_bootloader]]
name = "gimlet_rot_bootloader-bart"
version = "1.4.1"
[artifact.gimlet_rot_bootloader.source]
kind = "file"
hash = "cc"
"#;
        let m: Manifest = toml::from_str(text).unwrap();
        let rot = &m.artifact["gimlet_rot"][0];
        assert_eq!(rot.name, ROT_VARIANT);
        assert_eq!(rot.source.image_hash(), "aa");
        let Source::CompositeRot { archive_b, .. } = &rot.source else {
            panic!("a gimlet_rot source is a composite-rot");
        };
        assert_eq!(archive_b.hash, "bb");
        let bootloader = &m.artifact["gimlet_rot_bootloader"][0];
        assert_eq!(bootloader.source.image_hash(), "cc");
    }
}
