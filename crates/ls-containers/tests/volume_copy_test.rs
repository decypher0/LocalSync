//! `volume_copy`: what an update from another branch runs on when the
//! receiver keeps their data - a full copy, owners and modes included (a
//! database's files belong to its own user), with the original left as it
//! was for Roll back. Skips where Podman is absent.

use std::process::Command;

fn podman(args: &[&str]) -> (bool, String) {
    let out = Command::new("podman").args(args).output().expect("running podman");
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

fn in_volume(volume: &str, script: &str) -> String {
    let (ok, out) = podman(&["run", "--rm", "--network", "none", "-v", &format!("{volume}:/v"), "docker.io/library/busybox", "sh", "-c", script]);
    assert!(ok, "{out}");
    out
}

#[tokio::test]
async fn a_copy_has_everything_and_the_original_stays_as_it_was() {
    if !Command::new("podman").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: podman isn't installed");
        return;
    }
    let tag = std::process::id();
    let (from, to) = (format!("localsync-db-copytestfrom{tag}"), format!("localsync-db-copytestto{tag}"));
    let _ = podman(&["volume", "rm", "-f", &from, &to]);
    podman(&["volume", "create", &from]);
    in_volume(&from, "mkdir -p /v/data && echo rows > /v/data/t.ibd && chown -R 999:999 /v/data && chmod 600 /v/data/t.ibd");
    // An earlier attempt's copy is replaced, not merged into.
    podman(&["volume", "create", &to]);
    in_volume(&to, "echo stale > /v/stale");

    ls_containers::volume_copy(&from, &to).await.expect("copy");

    let listing = in_volume(&to, "ls /v; cat /v/data/t.ibd; ls -ln /v/data/t.ibd");
    assert!(listing.contains("rows"), "{listing}");
    assert!(!listing.contains("stale"), "{listing}");
    assert!(listing.contains("-rw-------") && listing.contains(" 999 "), "owner and mode kept: {listing}");

    // The new version writes to its copy; the original is untouched.
    in_volume(&to, "echo more >> /v/data/t.ibd");
    assert_eq!(in_volume(&from, "cat /v/data/t.ibd").trim(), "rows");

    let _ = podman(&["volume", "rm", "-f", &from, &to]);
}
