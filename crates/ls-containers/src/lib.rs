//! Turns a verified snapshot into running (sandboxed, ephemeral) containers.
//!
//! No custom compose parser, no custom image-layer cache: `podman-compose`
//! does the actual bring-up (shelled out to via `tokio::process`), and
//! Podman's own build/pull caches image layers by content hash for free.
//! The one thing this crate manages itself is the database data volume
//! (MySQL, Postgres, ...), named deterministically from
//! `manifest.db_seed_hash` so a second snapshot of the same project/seed
//! reuses the already-seeded volume instead of re-running init scripts.

mod compose;
mod podman;
mod provisioning;
pub mod readiness;

pub use podman::ServiceState;
pub use provisioning::{ensure_podman_ready, setup, ProvisioningLog};

use anyhow::{Context, Result};
use ls_security::VerifiedSnapshot;
use std::path::{Path, PathBuf};

/// A live `podman-compose` project brought up from a verified snapshot.
pub struct RunningSession {
    pub project_name: String,
    /// Passed to `podman-compose -p`, so `stop_session` tears down only
    /// this run's containers/network.
    pub compose_project_name: String,
    /// (service_name, "host:container") pairs read from the (rewritten)
    /// `docker-compose.yml`, so the caller/UI knows what localhost port to
    /// hit.
    pub service_ports: Vec<(String, String)>,
    /// Whether the database data volume already existed before this run (a
    /// cache hit on `db_seed_hash`) vs. a cold start that had to re-seed.
    pub db_cache_hit: bool,
    /// Directory actually holding `docker-compose.yml` (rewritten) - the
    /// unpacked snapshot's own root for the older, pre-round-17 single-
    /// folder path, or one level down (`<unpacked root>/<folder label>`)
    /// for a round-17+ wizard send with exactly one folder, since
    /// `create_snapshot_multi` nests every folder's files under its own
    /// label unconditionally (see `run_snapshot`'s own comment on
    /// `compose_root`). `stop_session` needs it as the cwd for
    /// `podman-compose down` to find the same project. `pub` (receiver-
    /// session-model round): a `ReceivedSession` persists this value as its
    /// own `compose_dir` so a later `run_existing` call - after an app
    /// restart, with no `VerifiedSnapshot` in memory - knows where to run
    /// `podman-compose up` again without re-unpacking anything.
    pub compose_dir: PathBuf,
    /// Every service `up` is expected to start (those without `profiles:`).
    pub started_by_default: Vec<String>,
}

/// Unpack `verified`'s payload into a fresh subdirectory of `work_dir`,
/// enforce `ls_security::default_policy()` on every service in its
/// `docker-compose.yml` (never trust the snapshot's own compose settings for
/// this), point any database service at the deterministic seed-hash-keyed
/// volume, and bring the project up via `podman-compose`.
pub async fn run_snapshot(verified: &VerifiedSnapshot, work_dir: &Path) -> Result<RunningSession> {
    run_snapshot_on_volume(verified, work_dir, None).await
}

/// [`run_snapshot`], with the database services pointed at `db_volume`
/// instead of the volume `manifest.db_seed_hash` names - what an update that
/// keeps the receiver's own data needs: its dump changed (so the seed-hash
/// volume would be a different, freshly imported one), but the version it
/// replaces ran on `db_volume`. `None` is exactly `run_snapshot`.
pub async fn run_snapshot_on_volume(verified: &VerifiedSnapshot, work_dir: &Path, db_volume: Option<&str>) -> Result<RunningSession> {
    // The readiness gate: podman + podman-compose present, a stopped podman
    // machine started, and a memory-limited test container really runs
    // (cached on success). Never installs anything - that's the setup
    // wizard's job. Every step is logged to ProvisioningLog::open_default()'s
    // file; falls back to stderr if the OS data dir can't be determined,
    // still running the same gate.
    //
    // Kept for the rest of this function (not just this preflight check) so
    // `podman::compose_up` below can stream its own real, live output into
    // the same file - previously only the (near-instant, on Linux) preflight
    // checks ever wrote here, so a live-tailing UI had nothing to show
    // during the actual slow part of a run (round 12: root cause of the
    // "Show details" panel going silent almost immediately in real use).
    let log = match ProvisioningLog::open_default() {
        Ok(log) => {
            readiness::ensure_ready_for_run(&log).await?;
            Some(log)
        }
        Err(e) => {
            eprintln!("provisioning log unavailable ({e:#}), continuing without one");
            readiness::gate(None).await?;
            None
        }
    };

    let manifest = &verified.snapshot().manifest;

    let compose_dir = work_dir.join(unpack_dir_name(&manifest.project_name, &manifest.git_commit));
    unpack_payload(&verified.snapshot().payload, &compose_dir).await?;
    write_unpack_marker(&compose_dir, &manifest.project_name, &manifest.git_commit).await;

    // Round 30: a real bug found in real cross-machine testing, root-caused
    // by directly reproducing it rather than guessed at - a project sent
    // through the Send wizard (`share_snapshot_wizard` ->
    // `ls_snapshot::create_snapshot_multi`, the only Send path since round
    // 20) fails here even when it has a perfectly real `docker-compose.yml`,
    // because `bundle::merge_folder_payloads` nests *every* folder's files
    // under its own `manifest.folders[i].name` label - unconditionally,
    // with no special case for exactly one folder - while this function
    // always looked for `docker-compose.yml` at the payload's own top
    // level. `manifest.folders` is empty only for the older, pre-round-17
    // `create_snapshot` single-folder path (see its own doc comment),
    // which never nests anything and keeps working unchanged below. A
    // genuinely multi-folder send (2+) has no single compose file to run
    // at all by design - round 17's own doc comment on
    // `create_snapshot_multi` is explicit that running several raw folders
    // together was deliberately out of scope - so that case still falls
    // through to the same "no docker-compose.yml" path as a genuinely
    // uncontainerized project, just with a real, actionable message now
    // instead of a bare internal-looking string.
    let compose_root = match manifest.folders.as_slice() {
        [only_folder] => compose_dir.join(&only_folder.name),
        _ => compose_dir.clone(),
    };

    let compose_path = compose_root.join("docker-compose.yml");
    let original_yaml = tokio::fs::read_to_string(&compose_path).await.context(
        "This project arrived without run instructions (no docker-compose.yml), so LocalSync \
         doesn't know how to build or run it. Ask the sender to finish Setup for this project in \
         LocalSync (it creates the run instructions for them) and send it again.",
    )?;

    let database_services = compose::database_service_names(manifest);
    let db_volume = db_volume.map(str::to_string).unwrap_or_else(|| compose::db_volume_name(&manifest.db_seed_hash));
    let policy = ls_security::default_policy();
    let rewritten = compose::apply_policy(&original_yaml, &policy, &database_services, &db_volume)?;
    tokio::fs::write(&compose_path, &rewritten).await?;

    // Cache-hit check has to happen before `up` creates/touches the volume.
    let db_cache_hit = if database_services.is_empty() {
        false
    } else {
        podman::volume_exists(&db_volume).await.unwrap_or(false)
    };

    bring_up(&compose_root, &manifest.project_name, &manifest.git_commit, db_cache_hit, log.as_ref()).await
}

/// Brings up an already-unpacked, already-policy-rewritten project directory
/// (the `compose_dir`/`compose_root` a prior [`run_snapshot`] produced)
/// without re-unpacking or re-verifying anything - what re-running a
/// `ReceivedSession` after an app restart needs, since the original signed
/// snapshot bytes are never persisted (only what was already unpacked to disk
/// the first time is). `project_name`/`git_commit` are only used to derive
/// the same deterministic `compose_project_name` `run_snapshot` used, so
/// `stop_session` (and a second `run_existing`/`run_snapshot` of the exact
/// same version) target the same podman-compose project.
///
/// `db_cache_hit` on the returned [`RunningSession`] is always `false` here,
/// not a real cache-hit check - unlike `run_snapshot`, this function never
/// has the original `Manifest` (it isn't persisted; only the unpacked,
/// already-rewritten `docker-compose.yml` is), so it can't compute
/// `db_volume_name` from `manifest.db_seed_hash` the way `run_snapshot` does.
/// The compose file at `compose_root` already has its database service's
/// named volume pinned to the right (deterministic) volume from the original
/// run - `podman-compose up` reuses it exactly as before regardless of what
/// this field reports - so the only cost is this one informational field
/// being unable to distinguish "reused the seeded volume" from "seeded it
/// fresh" on a re-run. Reporting a wrong `true`/`false` guess would be worse
/// than an honestly-unknown `false`, so it's documented here rather than
/// guessed.
pub async fn run_existing(compose_root: &Path, project_name: &str, git_commit: &str) -> Result<RunningSession> {
    // Checked before any podman preflight (which can be slow, and on
    // Windows/macOS can actually try to provision Podman) - a missing
    // directory is a deterministic, immediate, and much more likely cause
    // of failure here than an environment problem, and callers/tests
    // shouldn't need a working Podman install just to see this error.
    anyhow::ensure!(
        tokio::fs::try_exists(compose_root).await.unwrap_or(false),
        "{} no longer exists - this session's files aren't on disk any more, so it can't be \
         re-run without receiving it again",
        compose_root.display()
    );

    let log = match ProvisioningLog::open_default() {
        Ok(log) => {
            readiness::ensure_ready_for_run(&log).await?;
            Some(log)
        }
        Err(e) => {
            eprintln!("provisioning log unavailable ({e:#}), continuing without one");
            readiness::gate(None).await?;
            None
        }
    };

    bring_up(compose_root, project_name, git_commit, false, log.as_ref()).await
}

/// Shared tail of [`run_snapshot`] and [`run_existing`]: read the (already
/// policy-rewritten) compose file at `compose_root`, bring it up, and return
/// the resulting [`RunningSession`]. `db_cache_hit` is passed in rather than
/// computed here since only `run_snapshot` has the manifest needed to
/// compute it - see `run_existing`'s own doc comment on why it can't.
/// Shown when Podman can't apply the sandbox's memory limit. The limit stays
/// enforced (never relaxed to make a run "work"); this only says why nothing
/// can start, in place of crun's raw error.
pub const MEMORY_LIMIT_UNSUPPORTED: &str = "Podman on this computer can't apply the memory limit LocalSync's sandbox puts on every container, so no container can start. This is a problem with how the Podman machine is set up, not with the project. On Windows it is caused by the WSL 3.0.1 update (kernel 6.18), which broke memory limits for Podman; rolling WSL back to a 2.x version fixes it. See docs/troubleshooting.md.";

/// True when container output shows the memory limit couldn't be applied:
/// crun failing to write the cgroup's `memory.max` because the memory
/// controller isn't delegated to it, e.g.
/// `crun: open `memory.max` for writing: No such file or directory`.
pub fn is_memory_limit_unsupported(output: &str) -> bool {
    output.contains("memory.max") && (output.contains("No such file or directory") || output.contains("Permission denied"))
}

/// Podman lost its service partway through a run (the gate passed, possibly
/// from its cache): forget the cached pass and point at Setup, which tells a
/// stuck service from a stopped machine and offers the fix.
pub fn podman_unreachable() -> String {
    readiness::invalidate_probe_cache();
    format!(
        "{}: Podman can't reach its service inside its virtual machine.\nOpen Setup in LocalSync to fix it.",
        readiness::NOT_READY_PREFIX
    )
}

/// A failed `up` with that cause gets the plain explanation on top; the raw
/// output is kept underneath for anyone diagnosing it.
fn explain_up_failure(e: anyhow::Error) -> anyhow::Error {
    let text = format!("{e:#}");
    if is_memory_limit_unsupported(&text) {
        e.context(MEMORY_LIMIT_UNSUPPORTED)
    } else if readiness::is_socket_error(&text) {
        e.context(podman_unreachable())
    } else {
        e
    }
}

async fn bring_up(
    compose_root: &Path,
    project_name: &str,
    git_commit: &str,
    db_cache_hit: bool,
    log: Option<&ProvisioningLog>,
) -> Result<RunningSession> {
    let compose_path = compose_root.join("docker-compose.yml");
    let rewritten = tokio::fs::read_to_string(&compose_path)
        .await
        .with_context(|| format!("reading the already-rewritten docker-compose.yml at {}", compose_path.display()))?;
    let service_ports = compose::parse_service_ports(&rewritten)?;

    let compose_project_name = compose_project_name(project_name, git_commit);

    // Database volumes that don't exist yet are created - and seeded - by
    // this Run. Only those may be discarded if the database then fails to
    // start: an existing volume is the cache of an import that already
    // finished.
    let databases = compose::pinned_db_volumes(&rewritten)?;
    let mut fresh_volumes = Vec::new();
    for (_, volume) in &databases {
        if !podman::volume_exists(volume).await.unwrap_or(true) {
            fresh_volumes.push(volume.clone());
        }
    }

    // podman-compose resolves docker-compose.yml (and any relative `build:`
    // context inside it) from its own current directory, not from an
    // explicit -f flag - compose_root, not the unpacked payload's own root,
    // is what must be passed here (and to compose_down, via
    // RunningSession.compose_dir below) whenever a single folder's own
    // files live nested one level down.
    // `up` can fail after creating some containers/the network. Nothing holds
    // a RunningSession for the caller to stop, so clean up here rather than
    // leave them running.
    if let Err(e) = podman::compose_up(compose_root, &compose_project_name, log).await {
        // A failed start may mean Podman itself broke since the last good
        // probe: make the next Run re-check instead of trusting the cache.
        readiness::invalidate_probe_cache();
        if let Err(down_err) = podman::compose_down(compose_root, &compose_project_name, log).await {
            eprintln!("cleanup after a failed `up` also failed: {down_err:#}");
        }
        return Err(explain_up_failure(e));
    }

    // A database that crashes during its first-boot import (a bad dump, an
    // interrupted run) must fail the Run, not leave a half-imported volume
    // that the next Run would reuse - MySQL/Postgres skip their init scripts
    // when the data directory already exists, so the import would never be
    // retried. podman-compose 1.0.6 ignores `depends_on: condition:
    // service_healthy`, so this is checked here rather than left to compose.
    let say = |msg: String| match log {
        Some(l) => l.info(&msg),
        None => eprintln!("[info] {msg}"),
    };
    say("containers started".to_string());
    for (service, _) in &databases {
        say(format!("waiting for the database ({service}) to pass its health check"));
        let waited = wait_for_database(&compose_project_name, service, database_start_timeout()).await;
        match &waited {
            Ok(()) => say(format!("database ({service}) is healthy")),
            Err(reason) => say(format!("database ({service}) failed to start: {reason}")),
        }
        if let Err(reason) = waited {
            let logs = podman::service_logs(&compose_project_name, service, 60).await.unwrap_or_default();
            if let Err(down_err) = podman::compose_down(compose_root, &compose_project_name, log).await {
                eprintln!("cleanup after a database failed to start also failed: {down_err:#}");
            }
            for volume in &fresh_volumes {
                if let Err(e) = podman::volume_remove(volume).await {
                    eprintln!("couldn't discard the half-initialized database volume {volume}: {e:#}");
                }
            }
            let logs = if logs.trim().is_empty() { String::new() } else { format!("\n\nThe database's log:\n{logs}") };
            anyhow::bail!("{reason}{logs}");
        }
    }

    // A service that crashes right after starting (e.g. it writes somewhere
    // the sandbox's read-only filesystem doesn't allow) must fail the Run -
    // not show as running, with an address that answers nothing. Exit code 0
    // is a one-shot job that finished (a migration, say), not a crash.
    // ponytail: one look after a short grace period; a service that crashes
    // later than that is still reported running until the page's next check.
    tokio::time::sleep(settle_time()).await;
    for service in default_services(&rewritten) {
        if databases.iter().any(|(db, _)| db == &service) {
            continue;
        }
        if let Ok(ServiceState::Exited(code)) = podman::service_state(&compose_project_name, &service).await {
            if code == 0 {
                continue;
            }
            say(format!("service `{service}` stopped with exit code {code} right after starting"));
            let logs = podman::service_logs(&compose_project_name, &service, 40).await.unwrap_or_default();
            if let Err(down_err) = podman::compose_down(compose_root, &compose_project_name, log).await {
                eprintln!("cleanup after a service crashed on start also failed: {down_err:#}");
            }
            let logs = if logs.trim().is_empty() { String::new() } else { format!("\n\nIts log:\n{logs}") };
            anyhow::bail!(
                "The `{service}` service stopped (exit code {code}) right after starting, so the project isn't running. \
                 LocalSync runs containers with a read-only filesystem (only /tmp is writable) - a program that writes \
                 anywhere else fails like this.{logs}"
            );
        }
    }

    Ok(RunningSession {
        project_name: project_name.to_string(),
        compose_project_name,
        service_ports,
        db_cache_hit,
        // compose_root, not the unpacked payload's own root - stop_session
        // must `cd` to the exact same directory compose_up just did, or
        // podman-compose down would look for docker-compose.yml (and this
        // run's own project state) in the wrong place.
        compose_dir: compose_root.to_path_buf(),
        started_by_default: default_services(&rewritten),
    })
}

/// How long [`wait_until_healthy`] waits. `LOCALSYNC_HEALTH_TIMEOUT_SECS`
/// overrides it.
fn health_timeout() -> std::time::Duration {
    let secs = std::env::var("LOCALSYNC_HEALTH_TIMEOUT_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(180);
    std::time::Duration::from_secs(secs)
}

/// Waits until every service `up` started passes its own health check - one
/// that defines none counts once it runs, a one-shot job once it exited 0.
/// What an update waits for before the version it replaces is let go. `Err`
/// (a plain reason, with the service's log) if a service stops, or isn't
/// healthy within the timeout.
pub async fn wait_until_healthy(session: &RunningSession) -> std::result::Result<(), String> {
    let project = &session.compose_project_name;
    let with_log = |reason: String, logs: String| {
        if logs.trim().is_empty() { reason } else { format!("{reason}\n\nIts log:\n{logs}") }
    };
    let timeout = health_timeout();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut waiting = session.started_by_default.clone();
    // A service with no health check of its own counts once it has run
    // through one wait without its container restarting: with `restart:
    // on-failure` a crashing app keeps coming back, and a single look can
    // catch it in one of its brief "running" moments.
    let mut restarts_seen: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    // One look past the deadline for a service that was running at its first
    // look and only needs the second: one sweep of several services can
    // itself take longer than a short timeout.
    let mut overtime_used = false;
    loop {
        let mut not_yet = Vec::new();
        let mut confirming = Vec::new();
        for service in &waiting {
            match podman::service_state(project, service).await {
                Ok(ServiceState::Exited(0)) => continue,
                Ok(ServiceState::Exited(code)) => {
                    let logs = podman::service_logs(project, service, 40).await.unwrap_or_default();
                    return Err(with_log(format!("The `{service}` service stopped (exit code {code}) while starting."), logs));
                }
                Ok(ServiceState::Missing | ServiceState::NotStarted) => {
                    return Err(format!("The `{service}` service's container isn't running."));
                }
                _ => {}
            }
            let ready = match podman::service_health(project, service).await {
                Ok(podman::Health::Healthy) => true,
                Ok(podman::Health::NoCheck) => match podman::restart_count(project, service).await {
                    Ok(Some(n)) => {
                        let stable = restarts_seen.insert(service.clone(), n) == Some(n);
                        if !stable {
                            confirming.push(service.clone());
                        }
                        stable
                    }
                    _ => false,
                },
                _ => false,
            };
            if !ready {
                not_yet.push(service.clone());
            }
        }
        let Some(first) = not_yet.first() else { return Ok(()) };
        let only_confirming = not_yet.iter().all(|s| confirming.contains(s));
        if tokio::time::Instant::now() >= deadline && !(only_confirming && !overtime_used) {
            let logs = podman::service_logs(project, first, 40).await.unwrap_or_default();
            return Err(with_log(
                format!("The `{first}` service didn't pass its health check within {}s.", timeout.as_secs()),
                logs,
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            overtime_used = true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        waiting = not_yet;
    }
}

/// How long after starting a service must still be up to count as started.
/// `LOCALSYNC_SETTLE_SECS` overrides it.
fn settle_time() -> std::time::Duration {
    let secs = std::env::var("LOCALSYNC_SETTLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(4);
    std::time::Duration::from_secs(secs)
}

/// How long a database gets to start (and import its dump) before the Run
/// fails. Generous: a large dump takes a while. `LOCALSYNC_DB_START_TIMEOUT_SECS`
/// overrides it.
fn database_start_timeout() -> std::time::Duration {
    let secs = std::env::var("LOCALSYNC_DB_START_TIMEOUT_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(600);
    std::time::Duration::from_secs(secs)
}

/// Polls `service`'s container until its own health check passes. `Err` (a
/// plain reason) if it exits or isn't healthy within `timeout`. A database
/// with no health check defined can't be waited on, so it isn't.
async fn wait_for_database(project: &str, service: &str, timeout: std::time::Duration) -> std::result::Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match podman::service_state(project, service).await {
            Ok(ServiceState::Exited(code)) => {
                return Err(format!(
                    "The database (`{service}`) stopped with exit code {code} while starting. When a database dump is included this almost always means the dump failed to import - the database's own log below shows the exact SQL error."
                ))
            }
            Ok(ServiceState::Missing | ServiceState::NotStarted) => {
                return Err(format!("The database's container (`{service}`) is not running."))
            }
            _ => {}
        }
        match podman::service_health(project, service).await {
            Ok(podman::Health::Healthy | podman::Health::NoCheck) => return Ok(()),
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "The database (`{service}`) didn't become ready within {}s. A large dump can take longer to import - its log below shows how far it got.",
                timeout.as_secs()
            ));
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Whether the compose project `project_name`@`git_commit` (the same naming
/// `run_snapshot`/`run_existing` use) has a running container right now.
/// Every running compose project's name (see `compose_project_name`), in
/// one blocking `podman ps`.
pub fn running_compose_projects() -> Result<std::collections::HashSet<String>> {
    podman::running_compose_projects()
}

/// Blocking (a quick `podman ps`).
pub fn project_running(project_name: &str, git_commit: &str) -> Result<bool> {
    podman::project_running(&compose_project_name(project_name, git_commit))
}

/// The ("service", "host:container") ports declared in the already-unpacked,
/// policy-rewritten compose file at `compose_dir` - what a Run of it
/// published. For a session reopened after a restart, with no
/// `RunningSession` left in memory.
pub fn declared_service_ports(compose_dir: &Path) -> Result<Vec<(String, String)>> {
    let path = compose_dir.join("docker-compose.yml");
    let yaml = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    compose::parse_service_ports(&yaml)
}

/// Tears down `project_name`@`git_commit`'s containers by its compose project
/// directly, from the directory it was brought up in - no `RunningSession`
/// handle needed (e.g. after an app restart). The DB volume is kept (the
/// cache), same as `stop_session`.
pub async fn stop_project(compose_dir: &Path, project_name: &str, git_commit: &str) -> Result<()> {
    let log = ProvisioningLog::open_default().ok();
    podman::compose_down(compose_dir, &compose_project_name(project_name, git_commit), log.as_ref()).await
}

/// Tear down this run's containers/network. The named DB volume is
/// intentionally left alone — it's the cache.
pub async fn stop_session(session: &RunningSession) -> Result<()> {
    // Best-effort logging only - a missing/unopenable log must never block
    // actually tearing the session down (same non-fatal fallback style
    // `run_snapshot` already uses above).
    let log = ProvisioningLog::open_default().ok();
    podman::compose_down(&session.compose_dir, &session.compose_project_name, log.as_ref()).await
}

/// Services of `yaml` that `up` starts by default (not behind a `profiles:` opt-in).
fn default_services(yaml: &str) -> Vec<String> {
    serde_yaml::from_str::<serde_yaml::Value>(yaml)
        .ok()
        .and_then(|doc| doc.get("services").and_then(|s| s.as_mapping()).cloned())
        .map(|services| {
            services
                .iter()
                .filter(|(_, def)| def.get("profiles").is_none())
                .filter_map(|(name, _)| name.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Services that have no started container right now.
///
/// `run_snapshot` succeeding does not mean everything is up: podman-compose
/// (1.0.x) exits 0 even when an image build failed or a container couldn't be
/// created/started (a taken port, an unpullable image), so callers that need
/// to know - the compose wizard's test run - check with this. (Not enforced
/// inside `run_snapshot`: that would change what a receiver's Run reports.)
pub async fn services_not_started(session: &RunningSession) -> Vec<String> {
    let mut missing = Vec::new();
    for name in &session.started_by_default {
        // A `podman ps` hiccup must not condemn a fine run: only a definite
        // Missing/NotStarted counts.
        if let Ok(ServiceState::Missing | ServiceState::NotStarted) =
            podman::service_state(&session.compose_project_name, name).await
        {
            missing.push(name.clone());
        }
    }
    missing
}

/// What the given service's container in `session` is doing. Lets a caller
/// notice "the app crashed" instead of waiting on a port that will never open.
pub async fn service_state(session: &RunningSession, service: &str) -> Result<ServiceState> {
    podman::service_state(&session.compose_project_name, service).await
}

/// The last `tail` lines of `service`'s container output (stdout then
/// stderr) - the real reason an app that started but isn't reachable failed.
/// Removes the database volume a snapshot with this `db_seed_hash` uses
/// (no-op if there is none). For throwaway runs like the compose wizard's
/// test run: a failed first-boot import leaves a half-initialized volume
/// behind, and reusing it would skip the import next time and look healthy.
pub async fn remove_db_volume(db_seed_hash: &str) -> Result<()> {
    podman::volume_remove(&compose::db_volume_name(db_seed_hash)).await
}

/// `podman volume rm -f` of one named volume (and any container using it).
pub async fn remove_volume(name: &str) -> Result<()> {
    podman::volume_remove(name).await
}

pub async fn service_logs(session: &RunningSession, service: &str, tail: usize) -> Result<String> {
    podman::service_logs(&session.compose_project_name, service, tail).await
}

/// File written at the root of every directory `run_snapshot` unpacks a
/// snapshot into, so the desktop app's Storage view can tell, for certain,
/// that a folder inside a (user-chosen, could-be-anything) work directory
/// is one LocalSync itself created - and is therefore safe to delete.
pub const UNPACK_MARKER: &str = ".localsync-unpacked";

/// Best-effort: a missing marker only means the Storage view falls back to
/// recognizing the folder by its layout, never that a Run should fail.
async fn write_unpack_marker(dir: &Path, project_name: &str, git_commit: &str) {
    let created_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let body = serde_json::json!({ "project": project_name, "git_commit": git_commit, "created_at": created_at });
    if let Err(e) = tokio::fs::write(dir.join(UNPACK_MARKER), body.to_string()).await {
        eprintln!("couldn't write {} in {}: {e}", UNPACK_MARKER, dir.display());
    }
}

/// Every `localsync-db-*` volume name an already-rewritten compose file in
/// `compose_dir` pins (top-level `volumes.<key>.name`, which `apply_policy`
/// sets) - which database volume(s) a received session uses, readable with
/// no manifest in hand. Empty if the file is missing or unreadable.
pub fn pinned_volumes_in(compose_dir: &Path) -> Vec<String> {
    let Ok(yaml) = std::fs::read_to_string(compose_dir.join("docker-compose.yml")) else { return Vec::new() };
    let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(&yaml) else { return Vec::new() };
    let Some(volumes) = doc.get("volumes").and_then(|v| v.as_mapping()) else { return Vec::new() };
    volumes
        .values()
        .filter_map(|v| v.get("name").and_then(|n| n.as_str()))
        .filter(|n| n.starts_with("localsync-db-"))
        .map(String::from)
        .collect()
}

pub use compose::db_volume_name;
pub use podman::{
    disk_totals, image_remove, images, volume_copy, volume_exists, volume_remove_unused, volume_usage, DiskTotals, ImageInfo, VolumeUsage,
};

async fn unpack_payload(payload: &[u8], dest: &Path) -> Result<()> {
    let payload = payload.to_vec();
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        std::fs::create_dir_all(&dest)?;
        // Round 36: matches ls-snapshot's own switch from gzip to zstd.
        let zstd = zstd::stream::read::Decoder::new(payload.as_slice())
            .context("initializing zstd decoder for snapshot payload")?;
        tar::Archive::new(zstd)
            .unpack(&dest)
            .map_err(|e| anyhow::anyhow!(describe_unpack_error(&e, &dest)))?;
        Ok(())
    })
    .await
    .context("unpack task panicked")??;
    Ok(())
}

/// `tar` reports every extraction failure as only "failed to unpack `<path>`"
/// - the real reason (disk full, permission denied, a corrupt/cut-off
/// stream) is nested one or two errors down, and shown alone that message
/// gives the person nothing to act on. This walks the whole chain, reports
/// the root cause, and adds a hint for the causes that have an obvious fix.
fn describe_unpack_error(e: &(dyn std::error::Error + 'static), dest: &Path) -> String {
    let mut root: &(dyn std::error::Error + 'static) = e;
    let mut kind = None;
    let mut cur = Some(e);
    while let Some(err) = cur {
        root = err;
        cur = match err.downcast_ref::<std::io::Error>() {
            // io::Error::source() skips the error it wraps (it returns that
            // error's own source), so descend via get_ref() to visit every
            // layer instead of stepping over one.
            Some(io) => {
                kind = Some(io.kind());
                io.get_ref().map(|inner| inner as &(dyn std::error::Error + 'static)).or_else(|| err.source())
            }
            None => err.source(),
        };
    }
    let hint = match kind {
        Some(std::io::ErrorKind::StorageFull) => {
            " - the disk is full. On some Linux systems /tmp is RAM-backed and small: set the              work directory to a folder on a disk with room for the project and its database dump."
        }
        Some(std::io::ErrorKind::PermissionDenied) => {
            " - LocalSync isn't allowed to write there, or a file from an earlier run belongs              to another user. Choose a different work directory, or delete that folder."
        }
        Some(std::io::ErrorKind::UnexpectedEof) | Some(std::io::ErrorKind::InvalidData) => {
            " - the received project data looks corrupted or cut off. Ask the sender to send it again."
        }
        _ => "",
    };
    // tar's own outer message is what names the file that failed; the root
    // cause says why. Both, unless they're the same text.
    let (outer, root) = (e.to_string(), root.to_string());
    if outer == root {
        format!("couldn't unpack the project into {}: {root}{hint}", dest.display())
    } else {
        format!("couldn't unpack the project into {}: {outer}: {root}{hint}", dest.display())
    }
}

/// Filesystem-path- and compose-project-name-safe: manifest fields are
/// signed but still attacker-influenceable content, not something to trust
/// blindly in a path. Collapses anything that isn't alnum/-/_ to '-', which
/// also kills path traversal ("../../etc" -> "-------etc").
fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "x".to_string()
    } else {
        cleaned
    }
}

/// Name of the directory `run_snapshot` unpacks `project_name`@`git_commit`
/// into, directly inside the work directory.
pub fn unpack_dir_name(project_name: &str, git_commit: &str) -> String {
    format!("{}-{}", sanitize(project_name), sanitize(git_commit))
}

/// `pub` (receiver-session-model round): the desktop app's receiver-side
/// commands need to compute this same deterministic name from a
/// `ReceivedSession`'s `title`/`git_commit` alone (with no `RunningSession`
/// in hand) to check whether a session's compose project is currently
/// tracked in `AppState::sessions` - the exact key `run_snapshot`/
/// `run_existing` both already insert under.
pub fn compose_project_name(project_name: &str, git_commit: &str) -> String {
    let short_commit = &git_commit[..git_commit.len().min(12)];
    format!(
        "localsync-{}-{}",
        sanitize(project_name),
        sanitize(short_commit)
    )
    .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact error a Windows Podman machine gave after the WSL 3.0.1
    /// update, as `podman-compose up` reports it.
    const REAL_CRUN_ERROR: &str = "Error: unable to start container \"714e1edf2360\": crun: open `memory.max` for writing: No such file or directory: OCI runtime attempted to invoke a command that was not found";

    #[test]
    fn a_memory_limit_failure_gets_the_plain_explanation_first_and_keeps_the_raw_error() {
        let raw = anyhow::anyhow!("subprocess exited with exit status: 125. Last output:
{REAL_CRUN_ERROR}")
            .context("podman-compose up failed");
        let msg = format!("{:#}", explain_up_failure(raw));
        assert!(msg.starts_with(MEMORY_LIMIT_UNSUPPORTED), "{msg}");
        assert!(msg.contains("memory.max"), "the raw cause stays available: {msg}");
        assert!(MEMORY_LIMIT_UNSUPPORTED.contains("WSL") && MEMORY_LIMIT_UNSUPPORTED.contains("2.x"));
    }

    #[test]
    fn a_lost_podman_socket_mid_run_points_at_setup() {
        let raw = anyhow::anyhow!("Error: unable to connect to Podman socket: failed to connect: ssh: rejected: connect failed (open failed)")
            .context("podman-compose up failed");
        let msg = format!("{:#}", explain_up_failure(raw));
        assert!(msg.starts_with(readiness::NOT_READY_PREFIX) && msg.contains("Open Setup"), "{msg}");
        assert!(msg.contains("ssh: rejected"), "{msg}");
    }

    #[test]
    fn other_up_failures_are_left_exactly_as_they_were() {
        for other in [
            "Error: Dockerfile not found in source",
            "bind: address already in use",
            "open `cpu.max` for writing: No such file or directory",
            "memory.max is 1073741824",
        ] {
            let msg = format!("{:#}", explain_up_failure(anyhow::anyhow!("{other}").context("podman-compose up failed")));
            assert_eq!(msg, format!("podman-compose up failed: {other}"));
        }
    }

    #[test]
    fn sanitize_strips_path_traversal() {
        assert_eq!(sanitize("../../etc/passwd"), "------etc-passwd");
        assert_eq!(sanitize("my-project_1"), "my-project_1");
        assert_eq!(sanitize(""), "x");
    }

    #[test]
    fn compose_project_name_is_lowercase_and_truncates_commit() {
        let name = compose_project_name("Demo App", "deadbeefCAFE1234567890");
        assert_eq!(name, "localsync-demo-app-deadbeefcafe");
    }

    // --- Integration path: needs a real podman + podman-compose. Skips
    // (with a printed reason) rather than failing when they're not
    // installed, per the task: don't block on Podman being present, but
    // keep the path written and ready to run the moment it is.
    #[tokio::test]
    async fn run_and_stop_a_real_snapshot() {
        if !podman::podman_available() || !podman::podman_compose_available() {
            eprintln!(
                "skipping run_and_stop_a_real_snapshot: podman/podman-compose not found on PATH"
            );
            return;
        }

        let verified = build_verified_snapshot();
        let work_dir = tempfile::tempdir().unwrap();

        let session = run_snapshot(&verified, work_dir.path())
            .await
            .expect("run_snapshot should bring the project up");

        assert_eq!(session.project_name, "demo");
        assert!(!session.db_cache_hit, "first run should be a cold start");
        assert!(session
            .service_ports
            .iter()
            .any(|(svc, port)| svc == "web" && port == "8080:80"));

        stop_session(&session)
            .await
            .expect("stop_session should tear the project down");
    }

    /// The actual point of `run_existing`: after `run_snapshot` has already
    /// unpacked + policy-rewritten + brought a project up once, a second
    /// bring-up against the exact same on-disk directory - with no
    /// `VerifiedSnapshot` at all, simulating "the app restarted and the
    /// original signed bytes are gone" - must succeed the same way.
    #[tokio::test]
    async fn run_existing_brings_up_an_already_unpacked_project_with_no_verified_snapshot_in_hand() {
        if !podman::podman_available() || !podman::podman_compose_available() {
            eprintln!(
                "skipping run_existing_brings_up_an_already_unpacked_project_with_no_verified_snapshot_in_hand: \
                 podman/podman-compose not found on PATH"
            );
            return;
        }

        // A distinct project name/port from `run_and_stop_a_real_snapshot`'s
        // own fixture (both `#[tokio::test]`s in this same binary run
        // concurrently by default) - otherwise the two race for the same
        // host port and the same compose project name.
        let verified = build_verified_snapshot_with("run-existing-demo", "cafef00d", "18080:80");
        let work_dir = tempfile::tempdir().unwrap();

        let first = run_snapshot(&verified, work_dir.path()).await.expect("first run_snapshot should bring the project up");
        let compose_root = first.compose_dir.clone();
        stop_session(&first).await.expect("stop_session should tear the first run down");

        // Nothing from `verified`/`first` is used past this point - only the
        // directory `run_snapshot` already unpacked and rewrote to disk.
        let second = run_existing(&compose_root, "run-existing-demo", "cafef00d")
            .await
            .expect("run_existing should bring the same on-disk project back up without a VerifiedSnapshot");

        assert_eq!(second.project_name, "run-existing-demo");
        assert_eq!(second.compose_project_name, first.compose_project_name, "same project+commit must map to the same compose project");
        assert!(second.service_ports.iter().any(|(svc, port)| svc == "web" && port == "18080:80"));

        stop_session(&second).await.expect("stop_session should tear the re-run down");
    }

    /// `run_existing` must fail clearly, not panic or hang, when the
    /// directory it's asked to re-run no longer exists on disk (e.g. the
    /// user deleted the work dir between runs).
    #[tokio::test]
    async fn run_existing_fails_clearly_when_the_compose_dir_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("never-existed");
        let result = run_existing(&gone, "demo", "deadbeef").await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("run_existing against a missing directory should not succeed"),
        };
        assert!(format!("{err:#}").contains("no longer exists"), "{err:#}");
    }

    fn build_verified_snapshot() -> VerifiedSnapshot {
        build_verified_snapshot_with("demo", "deadbeef", "8080:80")
    }

    /// Same fixture, parameterized so tests that run concurrently in this
    /// same binary (Rust's default `#[tokio::test]` behavior) don't race for
    /// the same host port or the same deterministic compose project name.
    fn build_verified_snapshot_with(project_name: &str, git_commit: &str, port_mapping: &str) -> VerifiedSnapshot {
        let compose_yaml = format!(
            // Python's server keeps running on the read-only root filesystem
            // (nginx:alpine exits writing its cache, which fails the Run).
            "services:\n  web:\n    image: docker.io/library/python:3.12-slim\n    command: [\"python\", \"-m\", \"http.server\", \"80\"]\n    ports:\n      - \"{port_mapping}\"\n"
        );
        build_verified_snapshot_from_yaml(project_name, git_commit, port_mapping, &compose_yaml)
    }

    /// Like `build_verified_snapshot_with`, but with the whole compose file
    /// given (for failures a plain nginx service can't produce).
    fn build_verified_snapshot_from_yaml(
        project_name: &str,
        git_commit: &str,
        port_mapping: &str,
        compose_yaml: &str,
    ) -> VerifiedSnapshot {
        use ed25519_dalek::{Signer, SigningKey};
        use ls_snapshot::{Manifest, ServiceDef, Snapshot};
        use rand::rngs::OsRng;
        use sha2::{Digest, Sha256};
        use std::io::Write;

        let mut builder = tar::Builder::new(Vec::new());
        let data = compose_yaml.as_bytes();
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_cksum();
        builder
            .append_data(&mut header, "docker-compose.yml", data)
            .unwrap();
        let tar_bytes = builder.into_inner().unwrap();

        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        encoder.write_all(&tar_bytes).unwrap();
        let payload = encoder.finish().unwrap();

        let signing_key = SigningKey::generate(&mut OsRng);
        let manifest = Manifest {
            project_name: project_name.into(),
            git_commit: git_commit.into(),
            git_parent_commit: None,
            dependency_lock_hash: "0".repeat(64),
            db_seed_hash: "0".repeat(64),
            services: vec![ServiceDef {
                name: "web".into(),
                image_or_build: "image:nginx:alpine".into(),
                ports: vec![port_mapping.into()],
                depends_on: vec![],
            }],
            sender_pubkey: signing_key.verifying_key().to_bytes(),
            created_at: time::OffsetDateTime::now_utc(),
            folders: vec![],
            database_dumps: vec![],
            externals: Vec::new(),
            project_id: None,
            delta: None,
        };

        let manifest_digest = Sha256::digest(serde_json::to_vec(&manifest).unwrap());
        let payload_digest = Sha256::digest(&payload);
        let mut message = [0u8; 64];
        message[..32].copy_from_slice(&manifest_digest);
        message[32..].copy_from_slice(&payload_digest);
        let signature = signing_key.sign(&message).to_bytes();

        let snapshot = Snapshot {
            manifest,
            signature,
            payload,
        };
        ls_security::verify(snapshot, &[]).expect("test snapshot should verify")
    }

    /// Unpacking a payload that carries a real SQL dump, built by the real
    /// `create_snapshot_multi` (not a hand-rolled tar), byte-exact - and a
    /// second unpack into the same directory, which is what a retried Run
    /// does (the snapshot is put back after a failed Run, then unpacked into
    /// the same `<project>-<commit>` dir again). Dump size is
    /// `LS_DUMP_TEST_MB` (default small) so size-dependent problems can be
    /// reproduced without editing the test.
    #[tokio::test]
    async fn unpack_payload_extracts_a_real_sql_dump_exactly_and_can_rerun_into_the_same_dir() {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        use std::process::Command;

        let mb: u64 = std::env::var("LS_DUMP_TEST_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(16);
        let base = tempfile::tempdir().unwrap();
        let project = base.path().join("xusom-admin");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("docker-compose.yml"), "services: {}
").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "-A"],
            vec!["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-q", "-m", "init"],
        ] {
            assert!(Command::new("git").args(&args).current_dir(&project).status().unwrap().success());
        }

        let dump_path = base.path().join("xusom.sql");
        {
            let mut f = std::io::BufWriter::new(std::fs::File::create(&dump_path).unwrap());
            let (mut written, mut i) = (0u64, 0u64);
            while written < mb * 1024 * 1024 {
                let line = format!("INSERT INTO `users` VALUES ({i}, 'user{i}@example.com', 'row {}');
", i.wrapping_mul(2654435761) % 1_000_003);
                f.write_all(line.as_bytes()).unwrap();
                written += line.len() as u64;
                i += 1;
            }
        }
        let expected = Sha256::digest(std::fs::read(&dump_path).unwrap());

        let snapshot = ls_snapshot::create_snapshot_multi(
            &[ls_snapshot::FolderSpec { path: project.clone(), parent_commit: None }],
            &[ls_snapshot::PendingDump {
                folder_index: 0,
                schema: "xusom".to_string(),
                source: ls_snapshot::DumpSource::FilePath(dump_path.clone()),
                engine: "mysql".to_string(),
            }],
        )
        .expect("create_snapshot_multi");

        let dest = base.path().join("work").join("xusom-admin-abc");
        for attempt in 1..=2 {
            unpack_payload(&snapshot.payload, &dest)
                .await
                .unwrap_or_else(|e| panic!("unpack attempt {attempt} failed: {e:#}"));
            let unpacked = dest.join("db-dumps/xusom-admin/xusom.sql");
            assert_eq!(
                Sha256::digest(std::fs::read(&unpacked).unwrap()),
                expected,
                "unpacked dump differs from the original after attempt {attempt}"
            );
        }
    }

    /// When `up` really fails (podman-compose exits nonzero), the error carries
    /// podman-compose's own explanation - not just "exit status: 1" - and
    /// nothing is left behind. (A missing build context is one of the few
    /// failures podman-compose 1.0.x reports with a nonzero exit; its
    /// build/start failures exit 0, see `services_not_started`.)
    #[tokio::test]
    async fn a_failed_up_reports_podman_composes_real_reason_and_leaves_nothing() {
        if !podman::podman_available() || !podman::podman_compose_available() {
            eprintln!("skipping a_failed_up_reports...: podman/podman-compose not found on PATH");
            return;
        }
        let yaml = r#"
services:
  a:
    image: docker.io/library/python:3.12-slim
    command: ["python", "-m", "http.server", "80"]
  b:
    build: ./no-such-directory
    depends_on: [a]
"#;
        let verified = build_verified_snapshot_from_yaml("failed-up-cleanup", "deadbeef", "8080:80", yaml);
        let work_dir = tempfile::tempdir().unwrap();
        let err = match run_snapshot(&verified, work_dir.path()).await {
            Ok(session) => {
                let _ = stop_session(&session).await;
                panic!("run_snapshot must fail: b's build context does not exist");
            }
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("podman-compose up failed"), "{err}");
        assert!(err.contains("Dockerfile not found"), "podman-compose's real reason is missing: {err}");
        assert!(podman_ps_names("localsync-failed-up-cleanup-deadbeef").is_empty(), "containers left behind");
    }

    /// The other half: `up` exits 0 although service `b` never started (its
    /// image can't be pulled). `run_snapshot` still returns Ok - unchanged
    /// behavior - and `services_not_started` is how a caller finds out.
    #[tokio::test]
    async fn services_not_started_finds_a_service_podman_compose_silently_failed_to_start() {
        if !podman::podman_available() || !podman::podman_compose_available() {
            eprintln!("skipping services_not_started...: podman/podman-compose not found on PATH");
            return;
        }
        let yaml = r#"
services:
  a:
    image: docker.io/library/python:3.12-slim
    command: ["python", "-m", "http.server", "80"]
  b:
    image: localhost/localsync-definitely-not-here:1
    depends_on: [a]
"#;
        let verified = build_verified_snapshot_from_yaml("silent-start-failure", "deadbeef", "8080:80", yaml);
        let work_dir = tempfile::tempdir().unwrap();
        let session = run_snapshot(&verified, work_dir.path()).await.expect("podman-compose exits 0 here");
        let missing = services_not_started(&session).await;
        stop_session(&session).await.unwrap();
        assert_eq!(missing, vec!["b".to_string()]);
        assert!(podman_ps_names("localsync-silent-start-failure-deadbeef").is_empty(), "stop_session left containers behind");
    }

    /// A service that crashes right after starting fails the Run (with its
    /// log) instead of being reported running; a one-shot job that finishes
    /// with exit 0 next to it does not.
    #[tokio::test]
    async fn a_service_that_crashes_right_after_starting_fails_the_run() {
        if !podman::podman_available() || !podman::podman_compose_available() {
            eprintln!("skipping a_service_that_crashes...: podman/podman-compose not found on PATH");
            return;
        }
        let crashing = r#"
services:
  web:
    image: docker.io/library/python:3.12-slim
    command: ["python", "-c", "import sys; print('cannot write my cache'); sys.exit(3)"]
"#;
        let verified = build_verified_snapshot_from_yaml("crash-on-start", "deadbeef", "18181:80", crashing);
        let work_dir = tempfile::tempdir().unwrap();
        let err = match run_snapshot(&verified, work_dir.path()).await {
            Ok(session) => {
                let _ = stop_session(&session).await;
                panic!("a service that exited 3 must fail the Run");
            }
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("`web` service stopped (exit code 3) right after starting"), "{err}");
        assert!(err.contains("cannot write my cache"), "its log is in the error: {err}");
        assert!(podman_ps_names("localsync-crash-on-start-deadbeef").is_empty(), "containers left behind");

        let one_shot = r#"
services:
  web:
    image: docker.io/library/python:3.12-slim
    command: ["python", "-m", "http.server", "80"]
  migrate:
    image: docker.io/library/python:3.12-slim
    command: ["python", "-c", "print('migrated')"]
"#;
        let verified = build_verified_snapshot_from_yaml("one-shot-ok", "deadbeef", "18182:80", one_shot);
        let session = run_snapshot(&verified, work_dir.path()).await.expect("a job that finished with exit 0 is not a crash");
        stop_session(&session).await.unwrap();
    }

    fn podman_ps_names(project: &str) -> Vec<String> {
        let out = std::process::Command::new("podman")
            .args(["ps", "-a", "--filter", &format!("label=io.podman.compose.project={project}"), "--format", "{{.Names}}"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).lines().map(String::from).collect()
    }

    #[test]
    fn describe_unpack_error_reports_the_root_cause_and_a_hint_not_just_tars_wrapper() {
        // tar nests the real io error inside its own wrappers; any nesting
        // reproduces the shape.
        let leaf = std::io::Error::new(std::io::ErrorKind::StorageFull, "No space left on device (os error 28)");
        let wrapped = std::io::Error::other(std::io::Error::other(leaf));
        let msg = describe_unpack_error(&wrapped, Path::new("/tmp/localsync-work/p-abc"));
        assert!(msg.contains("/tmp/localsync-work/p-abc"), "{msg}");
        assert!(msg.contains("No space left on device"), "root cause missing: {msg}");
        assert!(msg.contains("disk is full"), "hint missing: {msg}");
    }

    #[tokio::test]
    async fn unpack_failure_surfaces_the_underlying_cause() {
        // A directory squatting where the dump file has to go makes tar's
        // extraction fail for a real, non-space reason. The message must
        // say why - not just name the file.
        let dest = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dest.path().join("db-dumps/xusom-admin/xusom.sql/blocker")).unwrap();
        let mut tb = tar::Builder::new(zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap());
        let data = b"INSERT INTO t VALUES (1);";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        tb.append_data(&mut header, "db-dumps/xusom-admin/xusom.sql", &data[..]).unwrap();
        let payload = tb.into_inner().unwrap().finish().unwrap();

        let err = unpack_payload(&payload, dest.path()).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("xusom.sql"), "{msg}");
        assert!(
            msg.matches(':').count() >= 2 && !msg.trim_end().ends_with("xusom.sql"),
            "message names the file but not why it failed: {msg}"
        );
    }
}
