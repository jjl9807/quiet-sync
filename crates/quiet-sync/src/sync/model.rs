//! Quiet object version 1. Hash the original payload, including its exact JSON encoding.

use std::io::Write;

use axum::body::Bytes;
use serde::{Deserialize, Deserializer};
use sha1::{Digest, Sha1};

use super::{Error, Result};

pub(super) const MAX_BLOB: usize = 32 << 20;
pub(super) const MAX_META: usize = 4 << 20;
pub(super) const MAX_BATCH: usize = MAX_BLOB + (64 << 10);
pub(super) const CHUNK_SIZE: i64 = 8 << 20;
const MAX_FILE: i64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Blob,
    Tree,
    Commit,
    Chunks,
}

impl Kind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::Chunks => "chunks",
        }
    }

    pub(super) fn parse(raw: &str) -> Result<Self> {
        match raw {
            "blob" => Ok(Self::Blob),
            "tree" => Ok(Self::Tree),
            "commit" => Ok(Self::Commit),
            "chunks" => Ok(Self::Chunks),
            _ => Err(Error::BadObject),
        }
    }
}

pub(super) fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn hasher(kind: Kind, size: usize) -> Sha1 {
    Sha1::new_with_prefix(format!("{} {size}\0", kind.as_str()))
}

pub(super) fn hash(kind: Kind, body: &[u8]) -> String {
    format!(
        "{:x}",
        hasher(kind, body.len()).chain_update(body).finalize()
    )
}

#[derive(Clone, Debug)]
pub(super) struct Frame {
    pub(super) sha: String,
    pub(super) kind: Kind,
    pub(super) body: Bytes,
}

impl Frame {
    pub(super) fn validate(&self) -> Result<Vec<(String, Kind)>> {
        if self.body.len() > MAX_BLOB || (self.kind != Kind::Blob && self.body.len() > MAX_META) {
            return Err(Error::TooLarge);
        }
        if !valid_sha(&self.sha) || hash(self.kind, &self.body) != self.sha {
            return Err(Error::BadObject);
        }
        Ok(match self.kind {
            Kind::Blob => vec![],
            Kind::Commit => vec![(commit(&self.body)?.tree, Kind::Tree)],
            Kind::Tree => tree(&self.body)?.into_iter().map(Entry::edge).collect(),
            Kind::Chunks => chunks(&self.body)?
                .chunks
                .into_iter()
                .map(|sha| (sha, Kind::Blob))
                .collect(),
        })
    }

    pub(super) fn append_to(&self, out: &mut Vec<u8>) {
        writeln!(
            out,
            "{} {} {}",
            self.sha,
            self.kind.as_str(),
            self.body.len()
        )
        .unwrap();
        out.extend_from_slice(&self.body);
    }
}

pub(super) fn frames(mut input: Bytes) -> Result<Vec<Frame>> {
    if input.len() > MAX_BATCH {
        return Err(Error::TooLarge);
    }
    let mut frames = Vec::new();
    while !input.is_empty() {
        if frames.len() == 40 {
            return Err(Error::Invalid);
        }
        let nl = input
            .iter()
            .position(|&b| b == b'\n')
            .ok_or(Error::Invalid)?;
        let line = std::str::from_utf8(&input[..nl]).map_err(|_| Error::Invalid)?;
        let mut fields = line.split(' ');
        let (Some(sha), Some(kind), Some(len), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(Error::Invalid);
        };
        if !valid_sha(sha) {
            return Err(Error::BadObject);
        }
        let kind = Kind::parse(kind)?;
        if !len.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Invalid);
        }
        let len: usize = len.parse().map_err(|_| Error::Invalid)?;
        if len > input.len() - (nl + 1) {
            return Err(Error::Invalid);
        }
        let sha = sha.to_owned();
        input = input.slice(nl + 1..);
        frames.push(Frame {
            sha,
            kind,
            body: input.split_to(len),
        });
    }
    Ok(frames)
}

#[derive(Debug, Deserialize)]
pub(super) struct Commit {
    v: i64,
    pub(super) tree: String,
    // A root commit explicitly encodes null. A missing parent field is malformed.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) parent: Option<String>,
    pub(super) device: String,
    pub(super) device_name: String,
    pub(super) time: i64,
    pub(super) message: String,
    enc: String,
    format: i64,
    #[serde(rename = "app")]
    _app: String,
}

pub(super) fn commit(body: &[u8]) -> Result<Commit> {
    let c: Commit = serde_json::from_slice(body).map_err(|_| Error::BadObject)?;
    if c.v != 1
        || c.enc != "none"
        || c.format != 6
        || !valid_sha(&c.tree)
        || c.parent.as_deref().is_some_and(|id| !valid_sha(id))
        || c.time.unsigned_abs() > (1 << 53) - 1
        || c.device.contains('\0')
        || c.device_name.contains('\0')
        || c.message.contains('\0')
    {
        return Err(Error::BadObject);
    }
    Ok(c)
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum EntryKind {
    Dir,
    File,
}

// Optional tree fields are omitted, never null.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) name: String,
    kind: EntryKind,
    pub(super) sha: String,
    #[serde(default, deserialize_with = "present")]
    pub(super) size: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    pub(super) chunks: Option<String>,
}

impl Entry {
    fn edge(self) -> (String, Kind) {
        match (self.kind, self.chunks) {
            (EntryKind::Dir, _) => (self.sha, Kind::Tree),
            (EntryKind::File, Some(id)) => (id, Kind::Chunks),
            (EntryKind::File, None) => (self.sha, Kind::Blob),
        }
    }
}

pub(super) fn tree(body: &[u8]) -> Result<Vec<Entry>> {
    let entries: Vec<Entry> = serde_json::from_slice(body).map_err(|_| Error::BadObject)?;
    let mut previous = "";
    for e in &entries {
        let name = e.name.as_str();
        if name <= previous
            || matches!(name, "." | "..")
            || name.contains(['/', '\0'])
            || !valid_sha(&e.sha)
        {
            return Err(Error::BadObject);
        }
        match (&e.kind, e.size) {
            (EntryKind::Dir, None) if e.chunks.is_none() => {}
            (EntryKind::File, Some(size))
                if (0..=MAX_FILE).contains(&size)
                    && (size > MAX_BLOB as i64) == e.chunks.is_some()
                    && e.chunks.as_deref().is_none_or(valid_sha) => {}
            _ => return Err(Error::BadObject),
        }
        previous = name;
    }
    Ok(entries)
}

#[derive(Debug, Deserialize)]
pub(super) struct Chunks {
    pub(super) size: i64,
    pub(super) sha: String,
    pub(super) chunks: Vec<String>,
}

pub(super) fn chunks(body: &[u8]) -> Result<Chunks> {
    let c: Chunks = serde_json::from_slice(body).map_err(|_| Error::BadObject)?;
    if !(MAX_BLOB as i64 + 1..=MAX_FILE).contains(&c.size)
        || !valid_sha(&c.sha)
        || c.chunks.len() as i64 != (c.size + CHUNK_SIZE - 1) / CHUNK_SIZE
        || !c.chunks.iter().all(|id| valid_sha(id))
    {
        return Err(Error::BadObject);
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const EMPTY: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    fn frame(kind: Kind, body: impl Into<Bytes>) -> Frame {
        let body = body.into();
        Frame {
            sha: hash(kind, &body),
            kind,
            body,
        }
    }

    // Vectors from s1dashu/quiet-md, 1809f7a2862db3373c70b59cbc35429567aebd29, cloud/shared/vectors.json. Copyright (c) 2026 s1dashu. MIT License (see LICENSE).
    #[test]
    fn quiet_vectors_preserve_bytes_and_references() -> Result<()> {
        let blob = frame(Kind::Blob, "中文\n");
        let mut wire = vec![];
        blob.append_to(&mut wire);
        assert_eq!(
            wire,
            "0c3dd90b19be56e9cd94f052f74526aac2458521 blob 7\n中文\n".as_bytes()
        );

        let tree = frame(
            Kind::Tree,
            r#"[{"name":".assets","kind":"dir","sha":"01704555d3be59fda548e5524445e25b07c9b509"},{"name":"a \"q\"\n.md","kind":"file","sha":"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391","size":0},{"name":"big.bin","kind":"file","sha":"c1b0730e0133447badcfd47fd144e254807b06e1","size":41943040,"chunks":"8b29664cb0e39cf7a7bfcacaf161a48766e160b2"},{"name":"周报.xml","kind":"file","sha":"ff29a91370f76c53086929f3cbc7686369dde8a8","size":6}]"#,
        );
        assert_eq!(tree.sha, "7b687d5d2b99e42b8faf56bd0bce66babb0e023d");
        let edges = tree.validate()?;
        assert_eq!(edges[0].1, Kind::Tree);
        assert_eq!(edges[1], (EMPTY.to_owned(), Kind::Blob));
        assert_eq!(
            edges[2],
            (
                "8b29664cb0e39cf7a7bfcacaf161a48766e160b2".to_owned(),
                Kind::Chunks
            )
        );

        let commit = frame(
            Kind::Commit,
            r#"{"v":1,"tree":"7b687d5d2b99e42b8faf56bd0bce66babb0e023d","parent":null,"device":"d1","device_name":"Mac 😀","time":1764000000000,"message":"周报 (Mac)","enc":"none","format":6,"app":"0.2.1/macos"}"#,
        );
        assert_eq!(commit.sha, "2703d566ad6b823440c3ce5f5c2b857fb1c73f11");
        assert_eq!(commit.validate()?, [(tree.sha, Kind::Tree)]);

        // The miniature list in the encoding vector is smaller than the protocol's chunk threshold.
        let list = frame(
            Kind::Chunks,
            r#"{"size":3,"sha":"f2ba8f84ab5c1bce84a7b441cb1959cfc7093b7f","chunks":["9ae9e86b7bd6cb1472d9373702d8249973da0832","3410062ba67c5ed59b854387a8bc0ec012479368"]}"#,
        );
        assert_eq!(list.sha, "72990ddba65154501d19e3f57e1efc0e6e65a05c");
        Ok(())
    }

    #[test]
    fn frames_use_byte_lengths_and_count_duplicates() -> Result<()> {
        let mut wire = vec![];
        frame(Kind::Blob, "").append_to(&mut wire);
        frame(Kind::Blob, "\n\0").append_to(&mut wire);
        let parsed = frames(wire.repeat(20).into())?;
        assert_eq!(parsed.len(), 40);
        assert_eq!(parsed[0].sha, EMPTY);
        assert_eq!(parsed[1].body, "\n\0");
        assert!(matches!(
            frames(wire.repeat(21).into()),
            Err(Error::Invalid)
        ));
        wire.pop();
        assert!(matches!(frames(wire.into()), Err(Error::Invalid)));
        assert!(matches!(
            frames(format!("{EMPTY} blob {}\n", usize::MAX).into()),
            Err(Error::Invalid)
        ));
        Ok(())
    }

    #[test]
    fn tree_and_manifest_boundaries() -> Result<()> {
        let entry = |name: &str| json!({"kind":"file","name":name,"size":0,"sha":EMPTY});
        let valid = |value: serde_json::Value| tree(&serde_json::to_vec(&value).unwrap()).is_ok();
        assert!(valid(json!([entry(".quiet-folder"), entry("中文.md")])));
        for name in ["", ".", "..", "a/b", "a\0b"] {
            assert!(!valid(json!([entry(name)])));
        }
        assert!(!valid(json!([entry("x"), entry("x")])));
        assert!(!valid(json!([entry("z"), entry("a")])));
        let mut file = entry("x");
        file["size"] = json!(MAX_BLOB);
        assert!(valid(json!([file])));
        file["size"] = json!(MAX_BLOB + 1);
        assert!(!valid(json!([file])));
        file["chunks"] = json!(EMPTY);
        assert!(valid(json!([file])));
        let list = json!({"size":MAX_BLOB+1,"sha":EMPTY,"chunks":vec![EMPTY;5]});
        let refs = frame(Kind::Chunks, list.to_string()).validate()?;
        assert_eq!(refs, vec![(EMPTY.to_owned(), Kind::Blob); 5]);
        Ok(())
    }
}
