//! Push update over real transfers (same box), for the two things it does
//! beyond a plain send:
//!
//! - **only what changed** goes over the wire once the receiver holds the
//!   version the sender last sent it (and keeps its payload): the receiver
//!   puts the full payload back together from its own copy, so what it ends
//!   up with is exactly what a full send would have carried;
//! - **a branch switch** on the sender (another branch, or the same one with
//!   its history rewritten) is shown before the push (`project_changes`) and
//!   named in the manifest the receiver reviews.
//!
//! Needs no Podman: nothing is run.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use localsync_desktop::commands::{self, FolderPlanDto};
use localsync_desktop::session_commands::{self, SendRequest};
use localsync_desktop::state::AppState;
use tauri::Manager;

type Handle = tauri::AppHandle<tauri::test::MockRuntime>;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

fn make_project(base: &Path) -> PathBuf {
    let root = base.join("branchy");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("README.md"), "v1\n").unwrap();
    std::fs::write(root.join("docker-compose.yml"), "services: {}\n").unwrap();
    for i in 0..40 {
        std::fs::write(root.join(format!("src/File{i}.java")), format!("class File{i} {{}}\n").repeat(200)).unwrap();
    }
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "one"]);
    root
}

async fn signaling_url(port: u16) -> (String, Option<tokio::process::Child>) {
    if let Ok(url) = std::env::var("LS_NET_TEST_SIGNALING_URL") {
        return (url, None);
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../apps/signaling-server/index.js");
    let child = tokio::process::Command::new("node")
        .arg(script)
        .env("PORT", port.to_string())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn `node` for the signaling server");
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (format!("ws://127.0.0.1:{port}"), Some(child))
}

fn request(session_id: &str, device_key: Option<&str>, since_last: bool, room: &str, url: &str) -> SendRequest {
    SendRequest {
        session_id: session_id.to_string(),
        room_code: room.to_string(),
        signaling_url: url.to_string(),
        require_accept: false,
        sender_name: String::new(),
        device_key: device_key.map(str::to_string),
        device_name: "Bob".to_string(),
        since_last,
    }
}

async fn send(sender: &Handle, receiver: &Handle, request: SendRequest) -> (session_commands::SendResult, commands::IncomingSnapshotInfo) {
    let receiver_handle = receiver.clone();
    let (room, url) = (request.room_code.clone(), request.signaling_url.clone());
    let recv = tokio::spawn(async move {
        let state = receiver_handle.state::<AppState>();
        commands::receive_snapshot(receiver_handle.clone(), state, room, url).await
    });
    let sent = session_commands::send_project_session(sender.clone(), sender.state::<AppState>(), request).await.expect("send should succeed");
    let info = recv.await.unwrap().expect("receive should succeed");
    (sent, info)
}

/// Path -> fingerprint of every file in a payload.
fn files(payload: &[u8]) -> std::collections::BTreeMap<String, String> {
    ls_snapshot::payload_index(payload).unwrap().into_iter().map(|e| (e.path, e.sha256)).collect()
}

/// What the receiver now holds for the project, as the payload it kept.
fn held_payload(receiver: &Handle, info: &commands::IncomingSnapshotInfo) -> Vec<u8> {
    let state = receiver.state::<AppState>();
    let sessions = state.received_sessions.lock().unwrap();
    let session = sessions.get(&info.received_session_id).expect("the received session");
    localsync_desktop::payload_store::load(&session.id, &session.held_commits()).expect("the receiver keeps the payload of what it holds")
}

#[tokio::test]
async fn a_push_carries_only_what_changed_and_names_a_branch_switch() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }, home.path());
    std::env::set_var("XDG_DATA_HOME", home.path().join("data"));
    let base = tempfile::tempdir().unwrap();
    let project = make_project(base.path());
    let (url, _server) = signaling_url(8171).await;

    let sender_app = tauri::test::mock_app();
    sender_app.manage(AppState::default());
    let sender = sender_app.handle().clone();
    let receiver_app = tauri::test::mock_app();
    receiver_app.manage(AppState::default());
    let receiver = receiver_app.handle().clone();

    let folders = vec![FolderPlanDto { path: project.display().to_string(), dump: None, compose: None, externals: vec![] }];
    let sid = session_commands::create_project_session(sender.state::<AppState>(), folders, None).await.unwrap().id;

    // ---- 1. first send: everything ----
    let (first, info1) = send(&sender, &receiver, request(&sid, None, false, "bsA", &url)).await;
    assert!(first.changed_only.is_none(), "a first send carries everything");
    assert!(info1.manifest.delta.is_none());
    let device = first.device_key.clone();

    // ---- 2. a commit on the same branch: only what changed ----
    std::fs::write(project.join("README.md"), "v2\n").unwrap();
    git(&project, &["commit", "-q", "-am", "two"]);
    let changes = session_commands::project_changes(sender.state::<AppState>(), sid.clone()).await.unwrap();
    assert!(changes.folders[0].branch_switch.is_none(), "moving forward on main is no branch switch");

    let (push, info2) = send(&sender, &receiver, request(&sid, Some(&device), true, "bsB", &url)).await;
    let only = push.changed_only.expect("the receiver holds what it was sent: only what changed goes");
    assert!(only.unchanged_files >= 40, "the untouched sources stay on the receiver: {only:?}");
    assert!(only.sent_files < only.unchanged_files, "{only:?}");
    assert!(info2.manifest.delta.is_some());
    assert!(info2.diff.entries.iter().any(|e| e.path.ends_with("README.md")), "the review still shows what changed");

    // What the receiver put together is what a full send carries.
    let index = localsync_desktop::sent_index::load(&sid, &device, &push.snapshot_id).expect("the sender kept what it sent");
    let sent_files: std::collections::BTreeMap<String, String> = index.entries.into_iter().map(|e| (e.path, e.sha256)).collect();
    assert_eq!(files(&held_payload(&receiver, &info2)), sent_files, "byte for byte what the sender's full payload holds");

    // ---- 3. another branch, not built on what was sent ----
    git(&project, &["checkout", "-q", "-b", "feature", "HEAD~1"]);
    std::fs::write(project.join("src/File1.java"), "class File1 { int onFeature; }\n").unwrap();
    git(&project, &["commit", "-q", "-am", "feature work"]);

    let changes = session_commands::project_changes(sender.state::<AppState>(), sid.clone()).await.unwrap();
    assert_eq!(
        changes.folders[0].branch_switch,
        Some(ls_snapshot::BranchSwitch { from: "main".into(), to: "feature".into() }),
        "shown before the push"
    );

    let (push3, info3) = send(&sender, &receiver, request(&sid, Some(&device), true, "bsC", &url)).await;
    assert_eq!(
        info3.manifest.folders[0].branch_switch,
        Some(ls_snapshot::BranchSwitch { from: "main".into(), to: "feature".into() }),
        "the receiver's review is told"
    );
    assert!(push3.changed_only.is_some(), "a branch switch is still only what differs");
    assert!(files(&held_payload(&receiver, &info3)).keys().any(|p| p.ends_with("src/File1.java")));

    // Send again (everything, no diff) still tells the receiver: it lands
    // there as an update too.
    git(&project, &["checkout", "-q", "main"]);
    let (again, info_again) = send(&sender, &receiver, request(&sid, Some(&device), false, "bsF", &url)).await;
    assert!(again.changed_only.is_none(), "Send again carries everything");
    assert_eq!(info_again.manifest.folders[0].branch_switch, Some(ls_snapshot::BranchSwitch { from: "feature".into(), to: "main".into() }));
    git(&project, &["checkout", "-q", "feature"]);
    let (_, back) = send(&sender, &receiver, request(&sid, Some(&device), true, "bsG", &url)).await;
    assert_eq!(back.manifest.folders[0].branch_switch, Some(ls_snapshot::BranchSwitch { from: "main".into(), to: "feature".into() }));

    // ---- 4. moving forward on the new branch is no switch any more ----
    std::fs::write(project.join("README.md"), "feature v2\n").unwrap();
    git(&project, &["commit", "-q", "-am", "more"]);
    let changes = session_commands::project_changes(sender.state::<AppState>(), sid.clone()).await.unwrap();
    assert!(changes.folders[0].branch_switch.is_none());

    // ---- 5. the same branch with its history rewritten ----
    git(&project, &["reset", "-q", "--hard", "HEAD~1"]);
    std::fs::write(project.join("README.md"), "rewritten\n").unwrap();
    git(&project, &["commit", "-q", "-am", "rewritten"]);
    let (_, info5) = send(&sender, &receiver, request(&sid, Some(&device), true, "bsD", &url)).await;
    // The device holds what push 3 sent ("feature work"), still an ancestor
    // of the new commit: no switch.
    assert!(info5.manifest.folders[0].branch_switch.is_none(), "the version the device holds is still in the history");

    git(&project, &["reset", "-q", "--hard", "HEAD~2"]);
    std::fs::write(project.join("README.md"), "rewritten again\n").unwrap();
    git(&project, &["commit", "-q", "-am", "rewritten again"]);
    let (_, info6) = send(&sender, &receiver, request(&sid, Some(&device), true, "bsE", &url)).await;
    assert_eq!(
        info6.manifest.folders[0].branch_switch,
        Some(ls_snapshot::BranchSwitch { from: "feature".into(), to: "feature".into() }),
        "what the device holds was reset away"
    );
}
