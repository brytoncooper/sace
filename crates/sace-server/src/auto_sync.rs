use crate::AppState;
use crate::mcp_http::McpEnv;
use crate::registry::{RepoEntry, RepoRegistry};
use crate::repo_layout::RepoLayout;
use sace_engine::Clock;
use sace_mcp::repo_config::{GitBridge, LocalConfig};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::{sync::watch, task::JoinHandle};

pub(crate) fn status_path(entry: &RepoEntry) -> PathBuf {
    entry
        .db_path
        .with_file_name(format!("{}.sync.json", entry.repo_id))
}

pub async fn run(state: AppState, mut stop: watch::Receiver<bool>) {
    let mut schedule = BTreeMap::<String, (u64, JoinHandle<()>)>::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tick.tick() => {}
        }
        let now = state.registry.clock().now_ms();
        let entries = state.registry.list();
        schedule.retain(|repo, (_, job)| {
            !job.is_finished()
                || entries
                    .iter()
                    .any(|entry| entry.repo_id == *repo && entry.auto_sync_secs.is_some())
        });
        for entry in entries {
            let Some(seconds) = entry
                .auto_sync_secs
                .filter(|seconds| (1..=86400).contains(seconds))
            else {
                continue;
            };
            if schedule
                .get(&entry.repo_id)
                .is_some_and(|(due, job)| *due > now || !job.is_finished())
            {
                continue;
            }
            let repo = entry.repo_id.clone();
            let state = state.clone();
            let cancel = stop.clone();
            let worker =
                tokio::task::spawn_blocking(move || sync_and_record(&state, &entry, &cancel));
            schedule.insert(
                repo,
                (now.saturating_add(seconds.saturating_mul(1_000)), worker),
            );
        }
    }
    for (_, job) in schedule.into_values() {
        let _ = job.await;
    }
}

fn sync_and_record(state: &AppState, entry: &RepoEntry, cancel: &watch::Receiver<bool>) {
    let now = state.registry.clock().now_ms();
    let status = match sync_one(&state.registry, entry, cancel) {
        Ok(report) => {
            if let Some(commit) = &report.merge_commit {
                state.publish_commit(
                    &entry.repo_id,
                    &commit.commit_id,
                    "sace-auto-sync",
                    commit.written_symbols.iter().cloned().collect(),
                );
            }
            json!({
                "last_attempt_ms": now, "outcome": report.outcome, "git_sha": report.sync.git_to,
                "conflicts": report.conflicts,
            })
        }
        Err(step) => json!({ "last_attempt_ms": now, "outcome": "error", "stage": step }),
    };
    if let Ok(bytes) = serde_json::to_vec(&status)
        && let Err(error) = crate::registry::write_atomic(&status_path(entry), &bytes)
    {
        eprintln!("sace-server: cannot record automatic Git sync status: {error}");
    }
}

fn sync_one(
    registry: &RepoRegistry,
    entry: &RepoEntry,
    cancel: &watch::Receiver<bool>,
) -> Result<sace_git::PullReport, &'static str> {
    let root = entry.repo_root.as_deref().ok_or("checkout unavailable")?;
    // Open a separate connection and parser so network I/O, diffing and importing
    // never occupy the repository's active commit writer or adapter workers.
    let mut store = SqliteStore::open(&entry.db_path, registry.config().store_cache_cap)
        .map_err(|_| "open sync store")?;
    // `sace.toml` (#142) at `main`: the same adapter layout and path scope the repo's live
    // routers use (so `[repo] exclude` paths are never re-imported), and `[bridges.git]`
    // overlaid by `local.toml` in place of the built-in remote / branch / tracking ref.
    let layout = RepoLayout::at_ref(&store, "main", &entry.repo_id);
    let bridge = git_bridge(&layout, &registry.config().data_dir, &entry.repo_id)?;
    let remote = bridge.remote.as_deref().unwrap_or("origin");
    // `sace.toml` is agent-editable: only a remote the checkout already configures is fetched,
    // never a URL or path written into `[bridges.git] remote`.
    crate::cli::git::origin_url(root, remote).map_err(|_| "unknown git remote")?;
    fetch(root, remote, registry.clock().as_ref(), cancel)?;
    let router = crate::registry::spawn_adapters_with_layout(&entry.adapters, Some(root), &layout)
        .map_err(|_| "load sync adapters")?;
    let defaults = sace_git::PullOptions::default();
    sace_git::pull_from_git(
        &mut store,
        router.as_ref(),
        root,
        &sace_git::PullOptions {
            remote,
            remote_branch: bridge.branch.as_deref().unwrap_or(defaults.remote_branch),
            tracking_ref: bridge
                .tracking_ref
                .as_deref()
                .unwrap_or(defaults.tracking_ref),
            fetch: false,
            agent: "sace-auto-sync",
            ..defaults
        },
    )
    .map_err(|_| "pull and merge")
}

/// `[bridges.git]` of `layout` overlaid by the repo's `local.toml` (an unreadable or invalid
/// `local.toml` fails the sync rather than silently pulling the wrong branch).
fn git_bridge(
    layout: &RepoLayout,
    data_dir: &Path,
    repo_id: &str,
) -> Result<GitBridge, &'static str> {
    let committed = layout.config().map(|c| c.git.clone()).unwrap_or_default();
    let local = crate::repo_layout::read_local_text(data_dir, repo_id)
        .map_err(|_| "read local.toml")?
        .map(|text| LocalConfig::parse(&text))
        .transpose()
        .map_err(|_| "invalid local.toml")?;
    Ok(local.map_or_else(|| committed.clone(), |l| committed.overlaid(&l.git)))
}

fn fetch(
    root: &Path,
    remote: &str,
    clock: &dyn Clock,
    cancel: &watch::Receiver<bool>,
) -> Result<(), &'static str> {
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "protocol.ext.allow=never",
            "fetch",
            "--quiet",
            "--",
            remote,
        ])
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        // Never a Git Credential Manager GUI prompt on a background fetch.
        .env("GCM_INTERACTIVE", "never")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(stop) = std::env::var_os("SACE_MANAGED_STOP").map(PathBuf::from)
        && let Some(home) = stop.parent()
        && let Ok(url) = crate::cli::git::origin_url(root, remote)
    {
        crate::cli::git::configure_auth(home, &url, &mut command)
            .map_err(|_| "configure Git credentials")?;
    }
    // Its own process group, so a timeout also ends `git-remote-https` / `ssh` children.
    let mut child = sace_host::spawn_in_group(&mut command).map_err(|_| "start git fetch")?;
    let timeout = fetch_timeout_ms(
        std::env::var("SACE_AUTO_SYNC_FETCH_TIMEOUT_MS")
            .ok()
            .as_deref(),
    );
    let deadline = clock.now_ms().saturating_add(timeout);
    loop {
        if let Some(status) = child.try_wait().map_err(|_| "wait for git fetch")? {
            return if status.success() {
                Ok(())
            } else {
                Err("git fetch failed")
            };
        }
        // `serve` awaits this worker on shutdown: a stop request (or a dropped sender) ends the
        // fetch now instead of after its deadline.
        let stopping = *cancel.borrow() || cancel.has_changed().is_err();
        if stopping || clock.now_ms() >= deadline {
            sace_host::kill_tree(&mut child);
            let _ = child.wait();
            return Err(if stopping {
                "git fetch cancelled: server stopping"
            } else {
                "git fetch timed out"
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) fn status(entry: &RepoEntry) -> Option<Value> {
    entry.auto_sync_secs.map(|seconds| {
        let last = std::fs::read(status_path(entry))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        json!({ "interval_secs": seconds, "last": last })
    })
}

/// Default deadline of one background `git fetch`: a large repository's first fetch over a slow
/// link needs minutes (a 30 s cap killed it every cycle, so it never completed).
const FETCH_TIMEOUT: Duration = Duration::from_mins(10);

/// The background fetch deadline in ms: `SACE_AUTO_SYNC_FETCH_TIMEOUT_MS` (a positive integer),
/// else [`FETCH_TIMEOUT`].
fn fetch_timeout_ms(raw: Option<&str>) -> u64 {
    u64::try_from(sace_host::timeout_from_value(raw, FETCH_TIMEOUT).as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{fetch_timeout_ms, run, status_path};
    use crate::auth::TokenStore;
    use crate::metrics::ServerMetrics;
    use crate::registry::{RegistryConfig, RepoRegistry};
    use crate::{AppState, ServerConfig};
    use sace_engine::Clock;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::watch;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(path: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
        let output = Command::new("git").current_dir(path).args(args).output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }
        Ok(String::from_utf8(output.stdout)?.trim_end().into())
    }

    /// #221: the background fetch deadline defaults to minutes, not 30 s, and is configurable.
    #[test]
    fn fetch_timeout_defaults_to_ten_minutes_and_takes_an_override() {
        assert_eq!(fetch_timeout_ms(None), 600_000);
        assert_eq!(fetch_timeout_ms(Some("1800000")), 1_800_000);
        assert_eq!(fetch_timeout_ms(Some("0")), 600_000);
        assert_eq!(fetch_timeout_ms(Some("soon")), 600_000);
    }

    /// The checkout's only remote is `upstream` and `sace.toml` says so (`[bridges.git]`), and it
    /// excludes `vendor/**`: the worker fetches and pulls `upstream` and never imports the
    /// excluded Markdown file the update adds (the overlay takes the router's path scope).
    #[tokio::test]
    async fn worker_syncs_a_registered_repo_with_its_sace_toml_without_moving_its_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = sace_mcp::SystemClock.now_ms();
        let scratch = Scratch(
            std::env::temp_dir().join(format!("sace-auto-sync-{}-{id}", std::process::id())),
        );
        let remote = scratch.0.join("remote");
        fs::create_dir_all(&remote)?;
        git(&remote, &["init", "-b", "main"])?;
        fs::write(remote.join("README.md"), "# Initial\n")?;
        fs::write(
            remote.join("sace.toml"),
            "[repo]\nexclude = [\"vendor/**\"]\n\n[bridges.git]\nremote = \"upstream\"\n",
        )?;
        git(&remote, &["add", "--all"])?;
        let commit = |message| {
            git(
                &remote,
                &[
                    "-c",
                    "user.name=SACE Test",
                    "-c",
                    "user.email=sace@example.invalid",
                    "commit",
                    "-m",
                    message,
                ],
            )
        };
        commit("initial")?;
        git(
            &scratch.0,
            &["clone", "--origin", "upstream", "remote", "local"],
        )?;
        let checkout = scratch.0.join("local");
        let baseline = git(&checkout, &["rev-parse", "HEAD"])?;
        let config = RegistryConfig::new(scratch.0.join("data"));
        let registry = RepoRegistry::open(config.clone(), Arc::new(sace_mcp::SystemClock))?;
        let mut entry = registry.new_entry(
            "test",
            Some(checkout.clone()),
            vec![
                ("config".into(), vec!["builtin".into()]),
                ("markdown".into(), vec!["builtin".into()]),
            ],
        )?;
        entry.auto_sync_secs = Some(1);
        registry.import_configured_repo(entry.clone(), &checkout, "test")?;
        let registry = Arc::new(RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock))?);
        assert_eq!(
            registry
                .get_entry("test")
                .ok_or("saved repo missing")?
                .auto_sync_secs,
            Some(1)
        );
        fs::write(remote.join("README.md"), "# Updated\n")?;
        fs::create_dir_all(remote.join("vendor"))?;
        fs::write(remote.join("vendor").join("notes.md"), "# Vendored\n")?;
        git(&remote, &["add", "--all"])?;
        commit("update")?;
        let expected = git(&remote, &["rev-parse", "HEAD"])?;
        let state = AppState::new(
            ServerConfig::default(),
            Arc::new(TokenStore::new()),
            registry,
            Arc::new(ServerMetrics::new()),
        );
        let (stop, watch) = watch::channel(false);
        let task = tokio::spawn(run(state, watch));
        let updated = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let found = fs::read(status_path(&entry))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
                if found.as_ref().and_then(|value| value["git_sha"].as_str()) == Some(&expected) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        stop.send_replace(true);
        task.await?;
        updated?;
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"])?, baseline);
        let store = sace_store_sqlite::SqliteStore::open(&entry.db_path, 16)?;
        let (_, paths) = crate::repo_layout::snapshot_config_text(&store, "main")?;
        assert!(paths.contains("README.md"), "{paths:?}");
        assert!(
            !paths.contains("vendor/notes.md"),
            "an excluded path was imported: {paths:?}"
        );
        Ok(())
    }
}
