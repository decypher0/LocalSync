//! A push that carries only what changed (`Manifest::delta`).
//!
//! A full payload is a tar of entries (each folder's `source/`, its compose
//! file and review files, `db-dumps/`, `external/`). Two versions of a project
//! mostly share entries. The sender keeps an index of the full payload it
//! last sent a device ([`payload_index`]: each file's path and fingerprint).
//! For the next push, once the receiver confirms it holds exactly that
//! version and keeps its payload, [`make_delta`] leaves out every file whose
//! path and fingerprint are unchanged and lists them in `DeltaInfo::carried`.
//! The receiver puts the full payload back together from its own copy of the
//! version ([`expand_delta`]), checking each carried file's fingerprint, so
//! what runs is byte for byte what a full send would have carried.
//!
//! Nothing here depends on git: a file is the same when its bytes are. That
//! covers an unchanged database dump too, usually the biggest entry.
//! Directories are always sent (they carry no content).

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

use crate::types::{CarriedEntry, DeltaInfo, Snapshot};

fn decoder(bytes: &[u8]) -> Result<zstd::stream::read::Decoder<'static, std::io::BufReader<&[u8]>>> {
    zstd::stream::read::Decoder::new(bytes).context("initializing zstd decoder for a snapshot payload")
}

fn encoder() -> Result<zstd::stream::write::Encoder<'static, Vec<u8>>> {
    zstd::stream::write::Encoder::new(Vec::new(), 3).context("initializing zstd encoder")
}

/// Whether a tar entry is one a delta can leave out: a regular file or a
/// symlink (a directory has no content to carry).
fn carriable(kind: tar::EntryType) -> bool {
    kind.is_file() || kind.is_symlink()
}

/// A [`Read`] that hashes what passes through it.
struct Hashing<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

/// A fingerprint's hasher, primed with what besides the content makes two
/// entries the same: their kind, their mode (an executable bit is a change),
/// and a symlink's target.
fn primed(header: &tar::Header) -> Result<Sha256> {
    let mut h = Sha256::new();
    let kind = header.entry_type();
    h.update([if kind.is_symlink() { b'l' } else { b'f' }]);
    h.update(header.mode().unwrap_or(0).to_le_bytes());
    if kind.is_symlink() {
        let target = header.link_name_bytes().unwrap_or_default();
        h.update(&target[..]);
    }
    Ok(h)
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Every file (and symlink) in `payload`, with its fingerprint (sha256 of its
/// kind, mode and content), in payload order. Streams: an entry is hashed as
/// it is read, never held whole.
pub fn payload_index(payload: &[u8]) -> Result<Vec<CarriedEntry>> {
    let mut archive = tar::Archive::new(decoder(payload)?);
    let mut out = Vec::new();
    for entry in archive.entries().context("reading a snapshot payload")? {
        let entry = entry?;
        if !carriable(entry.header().entry_type()) {
            continue;
        }
        let path = entry.path()?.to_string_lossy().replace('\\', "/");
        let mut reading = Hashing { hasher: primed(entry.header())?, inner: entry };
        std::io::copy(&mut reading, &mut std::io::sink())?;
        out.push(CarriedEntry { path, sha256: hex(reading.hasher.finalize()) });
    }
    Ok(out)
}

/// `full` as a delta onto the version whose payload index is `base_index`
/// (and which the receiver files under `base_commits`), signed with `key` -
/// which must be `full`'s own sender key. Every file of `full` whose path and
/// fingerprint `base_index` already has is left out and listed as carried.
pub fn make_delta_with_key(
    full: &Snapshot,
    base_index: &[CarriedEntry],
    base_commits: Vec<String>,
    key: &ed25519_dalek::SigningKey,
) -> Result<Snapshot> {
    if key.verifying_key().to_bytes() != full.manifest.sender_pubkey {
        bail!("this device's key isn't the one the snapshot was signed with");
    }
    if full.manifest.delta.is_some() {
        bail!("the snapshot is already a delta");
    }
    let base: HashSet<(&str, &str)> = base_index.iter().map(|e| (e.path.as_str(), e.sha256.as_str())).collect();
    let current = payload_index(&full.payload)?;
    let carried: Vec<CarriedEntry> = current.into_iter().filter(|e| base.contains(&(e.path.as_str(), e.sha256.as_str()))).collect();
    let carried_paths: HashSet<&str> = carried.iter().map(|e| e.path.as_str()).collect();

    let mut tb = tar::Builder::new(encoder()?);
    let mut archive = tar::Archive::new(decoder(&full.payload)?);
    for entry in archive.entries().context("reading the snapshot payload")? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let shown = path.to_string_lossy().replace('\\', "/");
        if carriable(entry.header().entry_type()) && carried_paths.contains(shown.as_str()) {
            continue;
        }
        let mut header = entry.header().clone();
        tb.append_data(&mut header, &path, &mut entry).with_context(|| format!("adding {shown} to the delta"))?;
    }
    let payload = tb.into_inner().context("finalizing the delta tar")?.finish().context("finalizing the delta's zstd stream")?;

    let mut manifest = full.manifest.clone();
    manifest.delta = Some(DeltaInfo { base_commits, carried });
    let signature = crate::sign::sign_manifest(key, &manifest, &payload)?;
    Ok(Snapshot { manifest, signature, payload })
}

/// [`make_delta_with_key`] with this device's own sender identity.
pub fn make_delta(full: &Snapshot, base_index: &[CarriedEntry], base_commits: Vec<String>) -> Result<Snapshot> {
    let key = crate::sign::load_or_create_identity().context("loading sender identity")?;
    make_delta_with_key(full, base_index, base_commits, &key)
}

/// The full payload a delta stands for: its own entries, then each carried
/// file copied from `base_payload` (this device's copy of the version the
/// delta builds on), whose fingerprint must match. `delta`, `delta_payload`:
/// the manifest's `DeltaInfo` and the payload that came with it - check
/// their signature first; this only puts them together.
pub fn expand_delta(delta: &DeltaInfo, delta_payload: &[u8], base_payload: &[u8]) -> Result<Vec<u8>> {
    let mut wanted: HashMap<&str, &str> = delta.carried.iter().map(|e| (e.path.as_str(), e.sha256.as_str())).collect();
    let mut tb = tar::Builder::new(encoder()?);

    let mut sent = tar::Archive::new(decoder(delta_payload)?);
    for entry in sent.entries().context("reading the update")? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let mut header = entry.header().clone();
        tb.append_data(&mut header, &path, &mut entry).with_context(|| format!("adding {} to the update", path.display()))?;
    }

    let mut base = tar::Archive::new(decoder(base_payload)?);
    for entry in base.entries().context("reading this device's copy of the previous version")? {
        let entry = entry?;
        if !carriable(entry.header().entry_type()) {
            continue;
        }
        let path = entry.path()?.into_owned();
        let shown = path.to_string_lossy().replace('\\', "/");
        let Some(expected) = wanted.remove(shown.as_str()) else { continue };
        let mut header = entry.header().clone();
        let mut reading = Hashing { hasher: primed(&header)?, inner: entry };
        tb.append_data(&mut header, &path, &mut reading).with_context(|| format!("adding {shown} to the update"))?;
        if hex(reading.hasher.finalize()) != expected {
            bail!("{shown} in this device's copy of the previous version isn't the one the update builds on");
        }
    }
    if let Some(missing) = wanted.keys().next() {
        bail!("this device's copy of the previous version has no {missing}, which the update builds on");
    }
    let mut payload = tb.into_inner().context("finalizing the update")?;
    payload.flush()?;
    payload.finish().context("finalizing the update's zstd stream")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Manifest;

    fn payload(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut tb = tar::Builder::new(encoder().unwrap());
        let mut dir = tar::Header::new_gnu();
        dir.set_entry_type(tar::EntryType::Directory);
        dir.set_mode(0o755);
        dir.set_size(0);
        dir.set_cksum();
        tb.append_data(&mut dir, "app/source/", std::io::empty()).unwrap();
        for (path, data, mode) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(*mode);
            h.set_cksum();
            tb.append_data(&mut h, path, *data).unwrap();
        }
        tb.into_inner().unwrap().finish().unwrap()
    }

    /// Path -> (content, mode) of every file in `payload`.
    fn files(payload: &[u8]) -> std::collections::BTreeMap<String, (Vec<u8>, u32)> {
        let mut a = tar::Archive::new(decoder(payload).unwrap());
        a.entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.header().entry_type().is_file())
            .map(|mut e| {
                let p = e.path().unwrap().to_string_lossy().into_owned();
                let mode = e.header().mode().unwrap();
                let mut b = Vec::new();
                e.read_to_end(&mut b).unwrap();
                (p, (b, mode))
            })
            .collect()
    }

    fn signed(payload: Vec<u8>, key: &ed25519_dalek::SigningKey) -> Snapshot {
        let manifest = Manifest {
            project_name: "app".into(),
            git_commit: "c2".into(),
            git_parent_commit: Some("c1".into()),
            dependency_lock_hash: String::new(),
            db_seed_hash: String::new(),
            services: vec![],
            sender_pubkey: key.verifying_key().to_bytes(),
            created_at: time::OffsetDateTime::now_utc(),
            folders: vec![],
            database_dumps: vec![],
            externals: vec![],
            project_id: Some("p1".into()),
            delta: None,
        };
        let signature = crate::sign::sign_manifest(key, &manifest, &payload).unwrap();
        Snapshot { manifest, signature, payload }
    }

    #[test]
    fn a_delta_carries_only_what_changed_and_expands_to_the_full_payload() {
        let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let dump = vec![b'x'; 200_000];
        let v1 = payload(&[
            ("app/source/Main.java", b"class Main {}", 0o644),
            ("app/source/run.sh", b"echo hi", 0o644),
            ("app/source/Old.java", b"old", 0o644),
            ("db-dumps/app/appdb.sql", &dump, 0o644),
        ]);
        let v2 = payload(&[
            ("app/source/Main.java", b"class Main { int x; }", 0o644),
            ("app/source/run.sh", b"echo hi", 0o755),
            ("app/source/New.java", b"new", 0o644),
            ("db-dumps/app/appdb.sql", &dump, 0o644),
        ]);
        let full = signed(v2.clone(), &key);
        let delta = make_delta_with_key(&full, &payload_index(&v1).unwrap(), vec!["c1".into()], &key).unwrap();

        let info = delta.manifest.delta.clone().unwrap();
        let carried: Vec<&str> = info.carried.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(carried, vec!["db-dumps/app/appdb.sql"], "only the unchanged dump is left out; a mode change is a change");
        assert!(delta.payload.len() < full.payload.len());
        assert_eq!(files(&delta.payload).len(), 3);

        let expanded = expand_delta(&info, &delta.payload, &v1).unwrap();
        assert_eq!(files(&expanded), files(&v2), "what runs is what a full send carries");
        assert_eq!(delta.manifest.sender_pubkey, full.manifest.sender_pubkey);
    }

    #[test]
    fn a_base_that_isnt_the_one_the_delta_builds_on_is_refused() {
        let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let v1 = payload(&[("app/source/A.java", b"a", 0o644), ("app/source/B.java", b"b", 0o644)]);
        let v2 = payload(&[("app/source/A.java", b"a", 0o644), ("app/source/B.java", b"b2", 0o644)]);
        let delta = make_delta_with_key(&signed(v2, &key), &payload_index(&v1).unwrap(), vec!["c1".into()], &key).unwrap();
        let info = delta.manifest.delta.clone().unwrap();

        let edited = payload(&[("app/source/A.java", b"changed", 0o644)]);
        let err = expand_delta(&info, &delta.payload, &edited).unwrap_err().to_string();
        assert!(err.contains("app/source/A.java"), "{err}");
        let missing = payload(&[("app/source/B.java", b"b", 0o644)]);
        let err = expand_delta(&info, &delta.payload, &missing).unwrap_err().to_string();
        assert!(err.contains("has no app/source/A.java"), "{err}");
    }

    #[test]
    fn only_the_snapshots_own_key_can_make_its_delta() {
        let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let other = ed25519_dalek::SigningKey::from_bytes(&[8u8; 32]);
        let v = payload(&[("app/source/A.java", b"a", 0o644)]);
        assert!(make_delta_with_key(&signed(v, &key), &[], vec![], &other).is_err());
    }
}
