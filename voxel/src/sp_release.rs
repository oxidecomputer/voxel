// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! SP firmware for an emulated fleet, from a Hubris release on GitHub.
//!
//! omicron pins the release in `tools/brussels/hubris-sp.sigstore.json`.
//! That file is GitHub's attestation for the release. It names the
//! repository and the tag, and it lists a SHA-256 digest for every file in
//! the release. The release's `omicron-metadata.json` names the archive for
//! each board.
//!
//! [`fetch`] checks every file it downloads against the digest that the
//! attestation lists for it. It does not verify the attestation's signature.
//! An image build already trusts the omicron checkout it builds from, and
//! the digests come from that checkout.

use crate::sp_host::{FETCH, download};
use crate::tufrepo::{GIMLET_BOARD, SIDECAR_BOARD};
use anyhow::{Context, Result, bail};
use base64::Engine;
use camino::Utf8Path;
use serde::Deserialize;
use std::collections::BTreeMap;

/// omicron's attestation for the pinned SP release.
pub(crate) const PIN_FILE: &str = "tools/brussels/hubris-sp.sigstore.json";

/// The release file that names the archive for each board.
const METADATA: &str = "omicron-metadata.json";

/// The boards whose SP images an emulated fleet boots.
const BOARDS: [&str; 2] = [GIMLET_BOARD, SIDECAR_BOARD];

/// The attestation file. The statement is base64 JSON inside the envelope.
#[derive(Deserialize)]
struct Bundle {
    #[serde(rename = "dsseEnvelope")]
    dsse_envelope: Envelope,
}

#[derive(Deserialize)]
struct Envelope {
    payload: String,
}

#[derive(Deserialize)]
struct Statement {
    subject: Vec<Subject>,
    predicate: Predicate,
}

/// One entry of the statement's subject list. The entry for the release's
/// source commit has a `uri` and no `name`, and its digest is not a SHA-256.
#[derive(Deserialize)]
struct Subject {
    name: Option<String>,
    digest: Digest,
}

#[derive(Deserialize)]
struct Digest {
    sha256: Option<String>,
}

#[derive(Deserialize)]
struct Predicate {
    repository: String,
    tag: String,
}

/// `omicron-metadata.json`: the release's boards by name.
#[derive(Deserialize)]
struct Metadata {
    boards: BTreeMap<String, Board>,
}

/// One board. Only an entry with kind `sp` is an SP image. The RoT and
/// bootloader kinds have other fields, which are ignored here.
#[derive(Deserialize)]
struct Board {
    kind: String,
    archive: Option<String>,
}

impl Metadata {
    /// The name of the SP archive for `board`.
    fn sp_archive(&self, board: &str) -> Result<&str> {
        let entry = self
            .boards
            .get(board)
            .with_context(|| format!("{METADATA} has no board {board}"))?;
        match (entry.kind.as_str(), entry.archive.as_deref()) {
            ("sp", Some(archive)) => Ok(archive),
            (kind, _) => bail!(
                "{METADATA} board {board} has kind {kind}, expected an sp \
                 with an archive"
            ),
        }
    }
}

/// A pinned release: where it is, and the SHA-256 of each of its files.
struct Release {
    repository: String,
    tag: String,
    sha256: BTreeMap<String, String>,
}

impl Release {
    fn parse(attestation: &str) -> Result<Self> {
        let bundle: Bundle = serde_json::from_str(attestation)
            .with_context(|| format!("parse {PIN_FILE}"))?;
        let payload = base64::engine::general_purpose::STANDARD
            .decode(&bundle.dsse_envelope.payload)
            .with_context(|| format!("decode the payload of {PIN_FILE}"))?;
        let statement: Statement = serde_json::from_slice(&payload)
            .with_context(|| format!("parse the statement in {PIN_FILE}"))?;
        let sha256 = statement
            .subject
            .into_iter()
            .filter_map(|s| Some((s.name?, s.digest.sha256?)))
            .collect();
        let Predicate { repository, tag } = statement.predicate;
        Ok(Self { repository, tag, sha256 })
    }

    /// Download the release file `name` to `dest`. `dest` is removed if its
    /// SHA-256 is not the one the attestation lists.
    fn download(&self, name: &str, dest: &Utf8Path) -> Result<()> {
        let Self { repository, tag, sha256 } = self;
        let want = sha256.get(name).with_context(|| {
            format!("{PIN_FILE} lists no file {name} in release {tag}")
        })?;
        let url = format!(
            "https://github.com/{repository}/releases/download/{tag}/{name}"
        );
        let got = download(&url, dest, FETCH)?;
        if got != *want {
            let _ = std::fs::remove_file(dest);
            bail!("{url}: sha256 {got}, expected {want}");
        }
        Ok(())
    }
}

/// The file name [`fetch`] gives the SP image for `board`.
fn file_name(board: &str) -> String {
    format!("sp-{board}.zip")
}

/// The files [`fetch`] writes.
pub(crate) fn files() -> [String; 2] {
    BOARDS.map(file_name)
}

/// Fetch the SP images of the release that `attestation` pins into `dir`.
/// `attestation` is the content of [`PIN_FILE`].
pub(crate) fn fetch(attestation: &str, dir: &Utf8Path) -> Result<()> {
    let release = Release::parse(attestation)?;
    let metadata_path = dir.join(METADATA);
    release.download(METADATA, &metadata_path)?;
    let text = std::fs::read_to_string(&metadata_path)
        .with_context(|| format!("read {metadata_path}"))?;
    let metadata: Metadata = serde_json::from_str(&text)
        .with_context(|| format!("parse {metadata_path}"))?;

    for board in BOARDS {
        let archive = metadata.sp_archive(board)?;
        let file = file_name(board);
        eprintln!(
            "[voxel] fetching {archive} from {} {} -> {file}",
            release.repository, release.tag
        );
        let part = dir.join(format!("{file}.part"));
        release.download(archive, &part)?;
        std::fs::rename(&part, dir.join(&file))
            .with_context(|| format!("move {part} into place"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_reads_the_tag_and_the_named_digests() {
        let statement = r#"{
            "subject": [
                {"uri": "pkg:github/oxidecomputer/hubris@all-sp-v1.87.0",
                 "digest": {"sha1": "e6c7"}},
                {"name": "build-gimlet-c-image-default.zip",
                 "digest": {"sha256": "e03f"}},
                {"name": "omicron-metadata.json",
                 "digest": {"sha256": "c152"}}
            ],
            "predicate": {
                "repository": "oxidecomputer/hubris",
                "tag": "all-sp-v1.87.0"
            }
        }"#;
        let payload =
            base64::engine::general_purpose::STANDARD.encode(statement);
        let attestation =
            format!(r#"{{"dsseEnvelope": {{"payload": "{payload}"}}}}"#);

        let release = Release::parse(&attestation).unwrap();
        assert_eq!(release.repository, "oxidecomputer/hubris");
        assert_eq!(release.tag, "all-sp-v1.87.0");
        // The source commit entry has no name, so it is not a file.
        assert_eq!(release.sha256.len(), 2);
        assert_eq!(release.sha256["build-gimlet-c-image-default.zip"], "e03f");
    }

    #[test]
    fn metadata_names_the_archive_of_an_sp_board_only() {
        let metadata: Metadata = serde_json::from_str(
            r#"{
                "metadata_version": 4,
                "version": "1.87.0",
                "boards": {
                    "gimlet-c": {
                        "kind": "sp",
                        "archive": "build-gimlet-c-image-default.zip"
                    },
                    "oxide-rot-1": {
                        "kind": "rot",
                        "archive_a": "a.zip",
                        "archive_b": "b.zip"
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            metadata.sp_archive("gimlet-c").unwrap(),
            "build-gimlet-c-image-default.zip"
        );
        assert!(metadata.sp_archive("oxide-rot-1").is_err());
        assert!(metadata.sp_archive("sidecar-c").is_err());
    }
}
