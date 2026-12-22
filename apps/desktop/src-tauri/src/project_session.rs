//! The one model of "a send" (rebuilt in the session-model refactor).
//!
//! A [`ProjectSession`] is a persistent, project-scoped *workspace*, not a
//! connection: "this project (folders + database plan), prepared and ready
//! to send", plus a history of every device it has been sent to and - per
//! device - what that specific device last received (its [`DeviceMarker`]).
//! A connection to a device is ephemeral and never lives in here: connect,
//! transfer, disconnect, every time (see `session_commands::
//! send_project_session`).
//!
//! Everything in this file is pure data + logic (no Tauri, no network), so
//! the model's core behaviors - per-device markers being independent,
//! deciding what a push needs to diff against, save-vs-discard - are
//! unit-testable here without a running app.

use serde::{Deserialize, Serialize};

use crate::commands::FolderPlanDto;

/// How many past sends are remembered per device. Bounded so a long-lived
/// saved session's file can't grow forever.
const MAX_SEND_HISTORY: usize = 50;

/// One folder's commit, keyed by the folder's path as the user chose it.
/// `commit` covers uncommitted edits too (`ls_snapshot::snapshot_commit`);
/// `dump` fingerprints the folder's database dump file, so a re-exported
/// dump is a change to push even when no code changed.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FolderCommit {
    pub path: String,
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump: Option<String>,
    /// The folder's own tree id at `commit` (`ls_snapshot::folder_tree`):
    /// committing an edit that was already sent changes `commit` but not
    /// this, and is not a change to push. `None` on markers from before this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// Content fingerprint of each file from outside the project chosen to
    /// travel with this folder (`externals::externals_fingerprint`), by
    /// external id: editing one is a change to push.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub externals: std::collections::BTreeMap<String, String>,
    /// The folder's real `HEAD` commit at the time (`commit` may be a commit
    /// LocalSync made of HEAD plus uncommitted edits): what a later send
    /// checks the history against. `None` on markers from before this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The branch checked out at the time (`ls_snapshot::current_branch`).
    /// `None` on markers from before this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// Whether `now` moved somewhere else than forward from `sent`: another
/// branch, or the same branch with its history rewritten (`sent`'s HEAD is no
/// longer an ancestor of `now`'s). Such an update replaces the receiver's copy
/// rather than building on it. `None` when it moved forward, or when `sent`
/// is from before branches were recorded. `is_ancestor(a, b)`: is `a` an
/// ancestor of (or the same as) `b` in the folder's repository.
pub fn branch_switch(sent: &FolderCommit, now: &FolderCommit, is_ancestor: impl Fn(&str, &str) -> bool) -> Option<ls_snapshot::BranchSwitch> {
    let (from, to) = (sent.branch.as_ref()?, now.branch.as_ref()?);
    if from != to {
        return Some(ls_snapshot::BranchSwitch { from: from.clone(), to: to.clone() });
    }
    match (&sent.head, &now.head) {
        (Some(a), Some(b)) if !is_ancestor(a, b) => Some(ls_snapshot::BranchSwitch { from: from.clone(), to: to.clone() }),
        _ => None,
    }
}

impl FolderCommit {
    /// Same folder with the same content (same commit, or same tree), dump
    /// and external files.
    pub fn same_content(&self, other: &FolderCommit) -> bool {
        self.path == other.path
            && self.dump == other.dump
            && self.externals == other.externals
            && (self.commit == other.commit || (self.tree.is_some() && self.tree == other.tree))
    }
}

/// What one specific device last received from this session - the point a
/// later push to *that device* diffs against. Independent per device: two
/// devices that received different versions each keep their own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceMarker {
    pub snapshot_id: String,
    pub commits: Vec<FolderCommit>,
    /// RFC3339.
    pub sent_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SendRecord {
    pub sent_at: String,
    pub snapshot_id: String,
}

/// A device this session has sent to. `key` is the stable identity the
/// session files it under: a discovered device's persistent id when it has
/// one, otherwise a per-send key for a device reached by pasted code (a
/// code-based receiver has no identity of its own to recognize later).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub key: String,
    pub name: String,
    pub marker: Option<DeviceMarker>,
    pub history: Vec<SendRecord>,
    /// Size and duration of the last completed transfer to this device, for
    /// its transfer speed. `None` for records saved before this existed.
    #[serde(default)]
    pub last_transfer: Option<TransferStats>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TransferStats {
    pub bytes: u64,
    pub duration_ms: u64,
}

impl TransferStats {
    /// Bytes per second; `None` for a transfer too quick to time.
    pub fn bytes_per_sec(&self) -> Option<u64> {
        (self.duration_ms > 0).then(|| self.bytes * 1000 / self.duration_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectSession {
    pub id: String,
    pub title: String,
    pub folders: Vec<FolderPlanDto>,
    /// RFC3339.
    pub created_at: String,
    pub devices: Vec<DeviceRecord>,
    /// New (untracked) files the user chose not to send, as
    /// `<folder path>/<path relative to it>`: the folder's path exactly as in
    /// `folders`, then `/`, then git's `/`-separated path inside it.
    #[serde(default)]
    pub excluded_paths: Vec<String>,
    /// Secret-looking new files (`ls_snapshot::looks_secret`) the user chose
    /// to send anyway, same format. Any other new file is sent unless it is
    /// in `excluded_paths`.
    #[serde(default)]
    pub included_paths: Vec<String>,
}

/// The receiver didn't hold what a push would diff against (or no longer has
/// the project): the full snapshot went instead.
pub const FULL_DIFFERENT_VERSION: &str = "the receiver had a different version";
/// The receiver didn't say which version it holds (an older LocalSync, or no
/// reply in time): the full snapshot went instead.
pub const FULL_NO_ANSWER: &str = "the receiver didn't confirm which version it has";
/// What the device last received is gone from the project's git history
/// (pruned, or the history was rewritten): the full snapshot went instead.
pub const FULL_BASE_GONE: &str = "the version last sent is no longer in git";

/// What a push that diffs against a device's marker sends, once the receiver
/// has answered which version it holds (`ls_net::ControlMessage::BaseCheck`).
#[derive(Debug, Clone, PartialEq)]
pub enum PushBase {
    /// The receiver holds every commit the diff is against.
    Diff,
    /// Send the full snapshot instead, for this reason (shown to the sender).
    Full(&'static str),
}

/// Decides [`PushBase`]. `parents` is, per folder, the commit the diff is
/// against (`None` for a folder that goes in full anyway). `answer` is the
/// receiver's reply: `None` for no reply, `Some(None)` for "no session for
/// this project", `Some(Some(commits))` for the per-folder commits it holds.
pub fn push_base(parents: &[Option<String>], answer: Option<Option<&[String]>>) -> PushBase {
    let Some(held) = answer else { return PushBase::Full(FULL_NO_ANSWER) };
    let Some(held) = held else { return PushBase::Full(FULL_DIFFERENT_VERSION) };
    let holds_every_parent = parents
        .iter()
        .enumerate()
        .all(|(i, parent)| parent.as_ref().is_none_or(|p| held.get(i) == Some(p)));
    if holds_every_parent {
        PushBase::Diff
    } else {
        PushBase::Full(FULL_DIFFERENT_VERSION)
    }
}

impl ProjectSession {
    pub fn new(id: String, title: String, folders: Vec<FolderPlanDto>, created_at: String) -> Self {
        Self { id, title, folders, created_at, devices: Vec::new(), excluded_paths: Vec::new(), included_paths: Vec::new() }
    }

    /// Which of `folder`'s new files its snapshot includes.
    pub fn new_file_selection(&self, folder: &str) -> ls_snapshot::NewFileSelection {
        let prefix = format!("{folder}/");
        let inside = |paths: &Vec<String>| -> Vec<String> {
            paths.iter().filter_map(|p| p.strip_prefix(prefix.as_str())).map(str::to_string).collect()
        };
        ls_snapshot::NewFileSelection { excluded: inside(&self.excluded_paths), included: inside(&self.included_paths) }
    }

    /// Ticks (`include`) or unticks one of `folder`'s new files (`path`
    /// relative to it). The last choice for a file is the one that counts.
    pub fn set_new_file_included(&mut self, folder: &str, path: &str, include: bool) {
        let key = format!("{folder}/{path}");
        self.excluded_paths.retain(|p| *p != key);
        self.included_paths.retain(|p| *p != key);
        if include {
            self.included_paths.push(key);
        } else {
            self.excluded_paths.push(key);
        }
    }

    pub fn device(&self, key: &str) -> Option<&DeviceRecord> {
        self.devices.iter().find(|d| d.key == key)
    }

    /// Records a completed send to `key`: files the device under this
    /// session (creating its record the first time), moves *its own* marker
    /// to what it just received, and appends to *its own* history. No other
    /// device's marker is touched.
    pub fn record_send(&mut self, key: &str, name: &str, marker: DeviceMarker) {
        let record = SendRecord { sent_at: marker.sent_at.clone(), snapshot_id: marker.snapshot_id.clone() };
        match self.devices.iter_mut().find(|d| d.key == key) {
            Some(device) => {
                device.name = name.to_string();
                device.marker = Some(marker);
                device.history.push(record);
                if device.history.len() > MAX_SEND_HISTORY {
                    let excess = device.history.len() - MAX_SEND_HISTORY;
                    device.history.drain(0..excess);
                }
            }
            None => self.devices.push(DeviceRecord {
                key: key.to_string(),
                name: name.to_string(),
                marker: Some(marker),
                history: vec![record],
                last_transfer: None,
            }),
        }
    }

    /// Records how big and how long the last transfer to `key` was.
    pub fn set_last_transfer(&mut self, key: &str, stats: TransferStats) {
        if let Some(d) = self.devices.iter_mut().find(|d| d.key == key) {
            d.last_transfer = Some(stats);
        }
    }

    /// The device this session most recently sent to, if any.
    pub fn last_device(&self) -> Option<&DeviceRecord> {
        self.devices
            .iter()
            .filter(|d| d.marker.is_some())
            .max_by(|a, b| a.marker.as_ref().unwrap().sent_at.cmp(&b.marker.as_ref().unwrap().sent_at))
    }

    /// For each of this session's folders, in order, the commit `key` last
    /// received for that same folder - what a push to that device should
    /// diff against. `None` for a device with no marker, or for a folder
    /// that device never received (e.g. added to the session since).
    pub fn parent_commits_for(&self, key: &str) -> Vec<Option<String>> {
        let marker = self.device(key).and_then(|d| d.marker.as_ref());
        self.folders
            .iter()
            .map(|f| marker.and_then(|m| m.commits.iter().find(|c| c.path == f.path)).map(|c| c.commit.clone()))
            .collect()
    }

    /// True if `key` already has exactly what `current` is - nothing to push.
    /// A device with no marker is never up to date.
    pub fn is_up_to_date(&self, key: &str, current: &[FolderCommit]) -> bool {
        match self.device(key).and_then(|d| d.marker.as_ref()) {
            Some(marker) => {
                current.len() == marker.commits.len()
                    && current.iter().all(|c| marker.commits.iter().any(|m| m.same_content(c)))
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(path: &str) -> FolderPlanDto {
        FolderPlanDto { path: path.to_string(), dump: None, compose: None, externals: vec![] }
    }

    fn commits(pairs: &[(&str, &str)]) -> Vec<FolderCommit> {
        pairs.iter().map(|(p, c)| FolderCommit { path: p.to_string(), commit: c.to_string(), dump: None, tree: None, externals: Default::default(), ..Default::default() }).collect()
    }

    fn marker(id: &str, pairs: &[(&str, &str)]) -> DeviceMarker {
        DeviceMarker { snapshot_id: id.to_string(), commits: commits(pairs), sent_at: "2026-01-01T00:00:00Z".to_string() }
    }

    fn session() -> ProjectSession {
        ProjectSession::new("s1".into(), "proj".into(), vec![folder("/a"), folder("/b")], "2026-01-01T00:00:00Z".into())
    }

    #[test]
    fn a_new_session_has_no_devices_and_no_markers() {
        let s = session();
        assert!(s.devices.is_empty());
        assert_eq!(s.parent_commits_for("anyone"), vec![None, None]);
        assert!(!s.is_up_to_date("anyone", &commits(&[("/a", "1"), ("/b", "1")])));
    }

    #[test]
    fn each_device_keeps_its_own_independent_marker() {
        let mut s = session();
        // Device A received v1, then later v2; device B only ever got v1.
        s.record_send("dev-a", "Alice", marker("p@v1", &[("/a", "a1"), ("/b", "b1")]));
        s.record_send("dev-b", "Bob", marker("p@v1", &[("/a", "a1"), ("/b", "b1")]));
        s.record_send("dev-a", "Alice", marker("p@v2", &[("/a", "a2"), ("/b", "b1")]));

        assert_eq!(s.parent_commits_for("dev-a"), vec![Some("a2".into()), Some("b1".into())]);
        assert_eq!(s.parent_commits_for("dev-b"), vec![Some("a1".into()), Some("b1".into())]);
        assert_eq!(s.devices.len(), 2, "same device must be one record, not one per send");
        assert_eq!(s.device("dev-a").unwrap().history.len(), 2);
        assert_eq!(s.device("dev-b").unwrap().history.len(), 1);
    }

    #[test]
    fn up_to_date_is_judged_per_device_against_the_current_commits() {
        let mut s = session();
        s.record_send("dev-a", "Alice", marker("p@v2", &[("/a", "a2"), ("/b", "b1")]));
        s.record_send("dev-b", "Bob", marker("p@v1", &[("/a", "a1"), ("/b", "b1")]));
        let now = commits(&[("/a", "a2"), ("/b", "b1")]);
        assert!(s.is_up_to_date("dev-a", &now), "A already has the current version");
        assert!(!s.is_up_to_date("dev-b", &now), "B is behind and still needs a push");
    }

    #[test]
    fn same_content_under_a_new_commit_is_up_to_date_but_a_new_dump_is_not() {
        let mut s = session();
        let fc = |commit: &str, tree: Option<&str>, dump: Option<&str>| FolderCommit {
            path: "/a".into(),
            commit: commit.into(),
            dump: dump.map(Into::into),
            tree: tree.map(Into::into),
            externals: Default::default(),
            ..Default::default()
        };
        let sent = DeviceMarker { snapshot_id: "p@wt".into(), commits: vec![fc("wt1", Some("t1"), Some("10:1"))], sent_at: "2026-01-01T00:00:00Z".into() };
        s.record_send("dev-a", "Alice", sent);
        assert!(s.is_up_to_date("dev-a", &[fc("c2", Some("t1"), Some("10:1"))]), "the sent edit, committed since");
        assert!(!s.is_up_to_date("dev-a", &[fc("c3", Some("t2"), Some("10:1"))]), "new content");
        assert!(!s.is_up_to_date("dev-a", &[fc("wt1", Some("t1"), Some("11:2"))]), "a re-exported dump");
        assert!(!s.is_up_to_date("dev-a", &[fc("c2", None, Some("10:1"))]), "unknown tree: only the commit can say");
    }

    #[test]
    fn an_edited_file_from_outside_the_project_is_a_change_to_push() {
        let mut s = session();
        let fc = |ext: &[(&str, &str)]| FolderCommit {
            path: "/a".into(),
            commit: "c1".into(),
            dump: None,
            tree: Some("t1".into()),
            externals: ext.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            ..Default::default()
        };
        s.record_send("dev-a", "Alice", DeviceMarker { snapshot_id: "p@c1".into(), commits: vec![fc(&[("x1", "fp1")])], sent_at: "2026-01-01T00:00:00Z".into() });
        assert!(s.is_up_to_date("dev-a", &[fc(&[("x1", "fp1")])]));
        assert!(!s.is_up_to_date("dev-a", &[fc(&[("x1", "fp2")])]), "edited");
        assert!(!s.is_up_to_date("dev-a", &[fc(&[])]), "no longer chosen");
        // A marker saved before this existed reads back with none.
        let old: FolderCommit = serde_json::from_str(r#"{"path":"/a","commit":"c1","tree":"t1"}"#).unwrap();
        assert!(old.externals.is_empty());
        assert!(!serde_json::to_string(&fc(&[])).unwrap().contains("externals"), "none: not written");
    }

    #[test]
    fn a_folder_the_device_never_received_has_no_parent() {
        let mut s = session();
        s.record_send("dev-a", "Alice", marker("p@v1", &[("/a", "a1")])); // never got /b
        assert_eq!(s.parent_commits_for("dev-a"), vec![Some("a1".into()), None]);
    }

    #[test]
    fn re_sending_updates_the_device_name_and_bounds_its_history() {
        let mut s = session();
        for i in 0..(MAX_SEND_HISTORY + 5) {
            s.record_send("dev-a", &format!("Name {i}"), marker(&format!("p@{i}"), &[("/a", "x")]));
        }
        let d = s.device("dev-a").unwrap();
        assert_eq!(d.history.len(), MAX_SEND_HISTORY);
        assert_eq!(d.name, format!("Name {}", MAX_SEND_HISTORY + 4));
        assert_eq!(d.history.last().unwrap().snapshot_id, format!("p@{}", MAX_SEND_HISTORY + 4));
    }

    #[test]
    fn the_last_device_is_the_newest_send_and_keeps_its_transfer_speed() {
        let mut s = session();
        assert!(s.last_device().is_none(), "nothing sent yet: no previous recipient");
        let mut older = marker("p@v1", &[("/a", "a1")]);
        older.sent_at = "2026-01-01T00:00:00Z".into();
        let mut newer = marker("p@v1", &[("/a", "a1")]);
        newer.sent_at = "2026-02-01T00:00:00Z".into();
        s.record_send("dev-b", "Bob", newer);
        s.record_send("dev-a", "Alice", older);
        assert_eq!(s.last_device().unwrap().key, "dev-b");

        s.set_last_transfer("dev-b", TransferStats { bytes: 10_000_000, duration_ms: 4_000 });
        s.set_last_transfer("nobody", TransferStats { bytes: 1, duration_ms: 1 });
        assert_eq!(s.device("dev-b").unwrap().last_transfer.unwrap().bytes_per_sec(), Some(2_500_000));
        assert_eq!(s.device("dev-a").unwrap().last_transfer, None);
        assert_eq!(TransferStats { bytes: 5, duration_ms: 0 }.bytes_per_sec(), None);
    }

    #[test]
    fn a_record_saved_before_transfer_stats_still_loads() {
        let json = r#"{"key":"k","name":"n","marker":null,"history":[]}"#;
        assert_eq!(serde_json::from_str::<DeviceRecord>(json).unwrap().last_transfer, None);
    }

    #[test]
    fn new_file_choices_are_kept_per_folder_and_the_last_one_counts() {
        let mut s = session();
        assert_eq!(s.new_file_selection("/a"), ls_snapshot::NewFileSelection::default());
        s.set_new_file_included("/a", "notes.txt", false);
        s.set_new_file_included("/a", ".env", true);
        s.set_new_file_included("/b", "notes.txt", true);
        let a = s.new_file_selection("/a");
        assert_eq!(a.excluded, vec!["notes.txt".to_string()]);
        assert_eq!(a.included, vec![".env".to_string()]);
        assert!(!a.includes("notes.txt"), "unticked");
        assert!(a.includes(".env"), "a secret-looking file the user ticked");
        assert!(!a.includes("id_rsa"), "secret-looking files start unticked");
        assert!(a.includes("src/new.rs"), "every other new file is sent");
        assert!(s.new_file_selection("/b").includes("notes.txt"), "another folder's choice is its own");

        s.set_new_file_included("/a", "notes.txt", true);
        s.set_new_file_included("/a", ".env", false);
        let a = s.new_file_selection("/a");
        assert!(a.includes("notes.txt") && !a.includes(".env"));
        assert_eq!(s.excluded_paths, vec!["/a/.env".to_string()], "one entry per file, not a growing log");
    }

    #[test]
    fn a_session_saved_before_new_file_choices_still_loads() {
        let mut v = serde_json::to_value(session()).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("excluded_paths");
        obj.remove("included_paths");
        let loaded: ProjectSession = serde_json::from_value(v).unwrap();
        assert!(loaded.excluded_paths.is_empty() && loaded.included_paths.is_empty());
    }

    #[test]
    fn a_push_diffs_only_when_the_receiver_holds_what_it_is_against() {
        fn ids(c: &[&str]) -> Vec<String> {
            c.iter().map(|s| s.to_string()).collect()
        }
        fn check(parents: &[Option<String>], held: Option<Vec<String>>) -> PushBase {
            push_base(parents, Some(held.as_deref()))
        }
        let parents = vec![Some("a1".to_string()), None];
        assert_eq!(check(&parents, Some(ids(&["a1", "b9"]))), PushBase::Diff, "a folder sent in full anyway needs no match");
        assert_eq!(check(&parents, Some(ids(&["a0", "b1"]))), PushBase::Full(FULL_DIFFERENT_VERSION));
        assert_eq!(check(&parents, Some(ids(&[]))), PushBase::Full(FULL_DIFFERENT_VERSION));
        assert_eq!(check(&parents, None), PushBase::Full(FULL_DIFFERENT_VERSION), "the receiver's session is gone");
        assert_eq!(push_base(&parents, None), PushBase::Full(FULL_NO_ANSWER), "an older receiver never answers");
        let both = vec![Some("a1".to_string()), Some("b1".to_string())];
        assert_eq!(check(&both, Some(ids(&["a1", "b1"]))), PushBase::Diff);
        assert_eq!(check(&both, Some(ids(&["a1"]))), PushBase::Full(FULL_DIFFERENT_VERSION));
    }

    #[test]
    fn a_session_round_trips_through_json_unchanged() {
        let mut s = session();
        s.record_send("dev-a", "Alice", marker("p@v1", &[("/a", "a1"), ("/b", "b1")]));
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<ProjectSession>(&json).unwrap(), s);
    }

    #[test]
    fn another_branch_or_a_rewritten_history_is_a_branch_switch() {
        let fc = |branch: Option<&str>, head: Option<&str>| FolderCommit {
            path: "/a".into(),
            commit: "c".into(),
            branch: branch.map(Into::into),
            head: head.map(Into::into),
            ..Default::default()
        };
        // h1 -> h2 on main; h9 is on another line of history.
        let ancestor = |a: &str, b: &str| a == b || (a == "h1" && b == "h2");
        let sw = |from: &str, to: &str| Some(ls_snapshot::BranchSwitch { from: from.into(), to: to.into() });

        assert_eq!(branch_switch(&fc(Some("main"), Some("h1")), &fc(Some("main"), Some("h2")), ancestor), None, "moved forward");
        assert_eq!(branch_switch(&fc(Some("main"), Some("h1")), &fc(Some("main"), Some("h1")), ancestor), None, "same commit");
        assert_eq!(branch_switch(&fc(Some("A"), Some("h1")), &fc(Some("B"), Some("h2")), ancestor), sw("A", "B"), "another branch, even one built on A");
        assert_eq!(branch_switch(&fc(Some("main"), Some("h2")), &fc(Some("main"), Some("h9")), ancestor), sw("main", "main"), "reset or rebased");
        assert_eq!(branch_switch(&fc(None, None), &fc(Some("B"), Some("h2")), ancestor), None, "a marker from before branches were recorded");
    }
}
