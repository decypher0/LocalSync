//! Receiver side: a copy of the payload of each version a received session
//! holds, so a push that carries only what changed since that version
//! (`Manifest::delta`) can be put together here.
//!
//! One file per version, `received-payloads/<session id>/<key>.payload`
//! in the app's data folder, keyed by the version's per-folder commits (the
//! same ones a sender's `BaseCheck` is answered with). The payload is the
//! full, signature-checked one (a delta already put together), so the next
//! delta can build on it. Only the versions a session can still need are
//! kept: the one it holds, and the one a pending update would roll back to.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const DIR_NAME: &str = "received-payloads";

fn default_dir() -> Result<PathBuf, String> {
    let base = dirs::data_dir().ok_or("could not determine the OS data directory")?;
    Ok(base.join("localsync").join(DIR_NAME))
}

/// A session id as a folder name: only the characters LocalSync's own ids
/// use, so nothing in one can point outside the store.
fn session_dir(root: &Path, session_id: &str) -> Option<PathBuf> {
    let ok = !session_id.is_empty() && session_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then(|| root.join(session_id))
}

/// The file name a version's payload is kept under.
pub fn key(commits: &[String]) -> String {
    let digest = Sha256::digest(commits.join("\n").as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn file_in(root: &Path, session_id: &str, commits: &[String]) -> Option<PathBuf> {
    Some(session_dir(root, session_id)?.join(format!("{}.payload", key(commits))))
}

pub fn save_in(root: &Path, session_id: &str, commits: &[String], payload: &[u8]) -> Result<(), String> {
    let path = file_in(root, session_id, commits).ok_or_else(|| format!("unusable session id {session_id}"))?;
    let dir = path.parent().expect("a file in a session folder");
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let tmp = path.with_extension("payload.tmp");
    std::fs::write(&tmp, payload).map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("writing {}: {e}", path.display()))
}

pub fn load_in(root: &Path, session_id: &str, commits: &[String]) -> Option<Vec<u8>> {
    std::fs::read(file_in(root, session_id, commits)?).ok()
}

pub fn has_in(root: &Path, session_id: &str, commits: &[String]) -> bool {
    file_in(root, session_id, commits).is_some_and(|p| p.is_file())
}

/// Deletes every kept payload of `session_id` except those of `keep`.
pub fn keep_only_in(root: &Path, session_id: &str, keep: &[&[String]]) {
    let Some(dir) = session_dir(root, session_id) else { return };
    let wanted: Vec<String> = keep.iter().map(|c| format!("{}.payload", key(c))).collect();
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !wanted.contains(&name) {
            if let Err(e) = std::fs::remove_file(entry.path()) {
                log::warn!("payload_store: couldn't delete {}: {e}", entry.path().display());
            }
        }
    }
}

pub fn remove_session_in(root: &Path, session_id: &str) {
    if let Some(dir) = session_dir(root, session_id) {
        if dir.is_dir() {
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                log::warn!("payload_store: couldn't delete {}: {e}", dir.display());
            }
        }
    }
}

/// Bytes on disk of every kept payload.
pub fn total_bytes_in(root: &Path) -> u64 {
    let Ok(sessions) = std::fs::read_dir(root) else { return 0 };
    sessions
        .flatten()
        .filter_map(|s| std::fs::read_dir(s.path()).ok())
        .flat_map(|files| files.flatten())
        .filter_map(|f| f.metadata().ok())
        .map(|m| m.len())
        .sum()
}

pub fn save(session_id: &str, commits: &[String], payload: &[u8]) -> Result<(), String> {
    save_in(&default_dir()?, session_id, commits, payload)
}

pub fn load(session_id: &str, commits: &[String]) -> Option<Vec<u8>> {
    load_in(&default_dir().ok()?, session_id, commits)
}

pub fn has(session_id: &str, commits: &[String]) -> bool {
    default_dir().is_ok_and(|d| has_in(&d, session_id, commits))
}

pub fn keep_only(session_id: &str, keep: &[&[String]]) {
    if let Ok(d) = default_dir() {
        keep_only_in(&d, session_id, keep);
    }
}

pub fn remove_session(session_id: &str) {
    if let Ok(d) = default_dir() {
        remove_session_in(&d, session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn keeps_one_payload_per_version_and_drops_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        save_in(r, "r1", &c(&["a1"]), b"v1").unwrap();
        save_in(r, "r1", &c(&["a2"]), b"v2").unwrap();
        save_in(r, "r1", &c(&["a3"]), b"v3").unwrap();
        assert_eq!(load_in(r, "r1", &c(&["a2"])).as_deref(), Some(&b"v2"[..]));
        assert!(!has_in(r, "r2", &c(&["a2"])), "another session's versions are its own");

        keep_only_in(r, "r1", &[&c(&["a3"]), &c(&["a2"])]);
        assert!(!has_in(r, "r1", &c(&["a1"])));
        assert!(has_in(r, "r1", &c(&["a2"])) && has_in(r, "r1", &c(&["a3"])));
        assert_eq!(total_bytes_in(r), 4);

        remove_session_in(r, "r1");
        assert!(!has_in(r, "r1", &c(&["a3"])));
    }

    #[test]
    fn a_session_id_cant_point_outside_the_store() {
        let root = tempfile::tempdir().unwrap();
        assert!(save_in(root.path(), "../x", &c(&["a1"]), b"v").is_err());
        assert!(!has_in(root.path(), "", &c(&["a1"])));
    }
}
