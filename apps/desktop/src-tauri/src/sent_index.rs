//! Sender side: for each device a project session sent to, the index of the
//! full payload it last sent there (`ls_snapshot::payload_index`: every
//! file's path and fingerprint). A later push to that device leaves out
//! every file the index already has (`ls_snapshot::make_delta`), once the
//! device confirms it still holds that version.
//!
//! One file per device, `sent-index/<session id>/<device>.json` in the app's
//! data folder, tagged with the snapshot id it describes, so an index that
//! doesn't match the device's marker is never used.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SentIndex {
    pub snapshot_id: String,
    pub entries: Vec<ls_snapshot::CarriedEntry>,
}

fn default_dir() -> Result<PathBuf, String> {
    let base = dirs::data_dir().ok_or("could not determine the OS data directory")?;
    Ok(base.join("localsync").join("sent-index"))
}

fn file_in(root: &Path, session_id: &str, device_key: &str) -> Option<PathBuf> {
    let ok = !session_id.is_empty() && session_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    // A device key can be an email ("cloud:<email>") or a code: hashed.
    let device: String = Sha256::digest(device_key.as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect();
    ok.then(|| root.join(session_id).join(format!("{device}.json")))
}

pub fn save_in(root: &Path, session_id: &str, device_key: &str, index: &SentIndex) -> Result<(), String> {
    let path = file_in(root, session_id, device_key).ok_or_else(|| format!("unusable session id {session_id}"))?;
    let dir = path.parent().expect("a file in a session folder");
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let bytes = serde_json::to_vec(index).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("writing {}: {e}", path.display()))
}

/// The index of what `device_key` last received, if it describes `snapshot_id`.
pub fn load_in(root: &Path, session_id: &str, device_key: &str, snapshot_id: &str) -> Option<SentIndex> {
    let bytes = std::fs::read(file_in(root, session_id, device_key)?).ok()?;
    let index: SentIndex = serde_json::from_slice(&bytes).ok()?;
    (index.snapshot_id == snapshot_id).then_some(index)
}

pub fn save(session_id: &str, device_key: &str, index: &SentIndex) -> Result<(), String> {
    save_in(&default_dir()?, session_id, device_key, index)
}

pub fn load(session_id: &str, device_key: &str, snapshot_id: &str) -> Option<SentIndex> {
    load_in(&default_dir().ok()?, session_id, device_key, snapshot_id)
}

/// Forgets every device's index for a deleted session.
pub fn remove_session(session_id: &str) {
    let Ok(root) = default_dir() else { return };
    if let Some(dir) = file_in(&root, session_id, "-").and_then(|p| p.parent().map(Path::to_path_buf)) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_is_only_used_for_the_version_it_describes() {
        let root = tempfile::tempdir().unwrap();
        let index = SentIndex { snapshot_id: "app@c1".into(), entries: vec![ls_snapshot::CarriedEntry { path: "a".into(), sha256: "h".into() }] };
        save_in(root.path(), "s1", "cloud:me@example.com", &index).unwrap();
        assert_eq!(load_in(root.path(), "s1", "cloud:me@example.com", "app@c1"), Some(index));
        assert_eq!(load_in(root.path(), "s1", "cloud:me@example.com", "app@c2"), None, "the device got another version since");
        assert_eq!(load_in(root.path(), "s1", "dev-other", "app@c1"), None);
        assert!(save_in(root.path(), "../s1", "d", &SentIndex { snapshot_id: String::new(), entries: vec![] }).is_err());
    }
}
