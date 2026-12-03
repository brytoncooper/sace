use sace_engine::Clock;
use sace_mcp::scratch_gc::{
    PidProbe, ScratchSweepConfig, ScratchSweepReport, SystemPidProbe, cleanup_own_targets,
    sweep_stale_scratch_with,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::watch;

/// Set only during shutdown once no test call can still be using a target directory.
static TEST_TARGETS_CLOSED: RwLock<bool> = RwLock::new(false);

/// Lifecycle settings for the server process's scratch directories.
#[derive(Clone, Debug)]
pub struct ScratchMaintenance {
    temp_root: PathBuf,
    interval: Option<Duration>,
    keep_targets: bool,
}

impl ScratchMaintenance {
    /// Read the server lifecycle overrides once at startup.
    #[must_use]
    pub fn from_env(temp_root: PathBuf) -> Self {
        let interval = std::env::var("SACE_SCRATCH_SWEEP_SECS").ok();
        let keep_targets = std::env::var("SACE_KEEP_TEST_TARGET_ON_EXIT").ok();
        Self::new(temp_root, interval.as_deref(), keep_targets.as_deref())
    }

    fn new(temp_root: PathBuf, interval: Option<&str>, keep_targets: Option<&str>) -> Self {
        let seconds = interval
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(900);
        Self {
            temp_root,
            interval: (seconds != 0).then(|| Duration::from_secs(seconds)),
            keep_targets: keep_targets.is_some_and(|value| value.trim() == "1"),
        }
    }

    /// Sweep at startup, then wait between sweeps. A stop signal cancels the scan
    /// between entries and joins the blocking worker before returning.
    pub async fn run(self, stop: watch::Receiver<bool>, clock: Arc<dyn Clock>) {
        let config = ScratchSweepConfig::from_env(UNIX_EPOCH);
        self.run_with_probe(stop, clock, config, SystemPidProbe)
            .await;
    }

    async fn run_with_probe(
        self,
        mut stop: watch::Receiver<bool>,
        clock: Arc<dyn Clock>,
        config: ScratchSweepConfig,
        probe: impl PidProbe + Clone + Send + 'static,
    ) {
        let mut trigger = "startup";
        while !*stop.borrow() {
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancel);
            let temp_root = self.temp_root.clone();
            let probe = probe.clone();
            let clock = Arc::clone(&clock);
            let mut sweep_config = config.clone();
            let mut worker = tokio::task::spawn_blocking(move || {
                let now = UNIX_EPOCH
                    .checked_add(Duration::from_millis(clock.now_ms()))
                    .unwrap_or(UNIX_EPOCH);
                sweep_config.now = now;
                let report =
                    sweep_stale_scratch_with(&temp_root, &sweep_config, &probe, &worker_cancel);
                log_report(trigger, &report);
            });

            let (result, stopping) = tokio::select! {
                biased;
                _ = stop.changed() => {
                    cancel.store(true, Ordering::Relaxed);
                    (worker.await, true)
                }
                result = &mut worker => (result, false),
            };
            if let Err(error) = result {
                eprintln!("sace-server: scratch {trigger} sweep task failed: {error}");
            }
            if stopping {
                return;
            }
            let Some(interval) = self.interval else {
                return;
            };
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                () = tokio::time::sleep(interval) => trigger = "periodic",
            }
        }
    }

    /// Reclaim this process's build directories after both listeners have drained.
    pub async fn cleanup_on_exit(self) {
        self.cleanup_after_tests(&TEST_TARGETS_CLOSED).await;
    }

    async fn cleanup_after_tests(self, targets_closed: &RwLock<bool>) {
        if self.keep_targets {
            return;
        }
        // An HTTP client can disconnect while its blocking test command still runs.
        if !close_test_target_admission(targets_closed) {
            eprintln!("sace-server: skipping scratch shutdown cleanup while tests are active");
            return;
        }
        let result = tokio::task::spawn_blocking(move || {
            let report = cleanup_own_targets(&self.temp_root, std::process::id());
            log_report("shutdown", &report);
        })
        .await;
        if let Err(error) = result {
            eprintln!("sace-server: scratch shutdown cleanup task failed: {error}");
        }
    }
}

/// Keep shutdown cleanup out of a target directory until its test call finishes.
pub(crate) fn reserve_test_target() -> Option<RwLockReadGuard<'static, bool>> {
    let closed = TEST_TARGETS_CLOSED.read().ok()?;
    (!*closed).then_some(closed)
}

fn close_test_target_admission(targets_closed: &RwLock<bool>) -> bool {
    let Ok(mut closed) = targets_closed.try_write() else {
        return false;
    };
    *closed = true;
    true
}

fn log_report(trigger: &str, report: &ScratchSweepReport) {
    if !report.removed.is_empty() || !report.warnings.is_empty() || !report.errors.is_empty() {
        eprintln!(
            "sace-server: scratch {trigger} sweep removed {} dir(s), reclaimed {} bytes ({} warnings, {} errors)",
            report.removed.len(),
            report.reclaimed_bytes,
            report.warnings.len(),
            report.errors.len(),
        );
        for detail in report.warnings.iter().chain(&report.errors).take(5) {
            eprintln!("sace-server: scratch {trigger} sweep: {detail}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ScratchMaintenance, close_test_target_admission};
    use sace_engine::{Clock, SimClock};
    use sace_mcp::SystemClock;
    use sace_mcp::scratch_gc::{PidLiveness, PidProbe, ScratchSweepConfig, TARGET_ROOT};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, RwLock};
    use std::time::{Duration, UNIX_EPOCH};
    use tokio::sync::watch;

    const OTHER_PID: u32 = 1;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
            let now = SystemClock.now_ms();
            let seq = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "sace-server-scratch-gc-test-{}-{now}-{seq}",
                std::process::id()
            ));
            fs::create_dir(&root).expect("create isolated temp root");
            Self(root)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone)]
    struct DeadOwner;

    impl PidProbe for DeadOwner {
        fn liveness(&self, _: u32) -> PidLiveness {
            PidLiveness::Dead
        }
    }

    fn target(root: &Path, pid: u32) -> PathBuf {
        let name = format!("0000000000000000-p{pid}");
        let target = root.join(TARGET_ROOT).join(name);
        fs::create_dir_all(&target).expect("create target fixture");
        target
    }

    async fn wait_until_removed(path: &Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("scratch sweep should remove fixture");
    }

    #[test]
    fn lifecycle_config_parses_intervals_and_exit_opt_out() {
        let settings = |interval, keep| ScratchMaintenance::new(PathBuf::new(), interval, keep);
        let default = Some(Duration::from_mins(15));
        let configured = Some(Duration::from_mins(1));
        assert_eq!(settings(None, None).interval, default);
        assert_eq!(settings(Some("invalid"), None).interval, default);
        assert_eq!(settings(Some(" 60 "), None).interval, configured);
        assert_eq!(settings(Some("0"), None).interval, None);
        assert!(!settings(None, None).keep_targets);
        assert!(!settings(None, Some("0")).keep_targets);
        assert!(settings(None, Some("1")).keep_targets);
    }

    #[tokio::test]
    async fn zero_interval_still_runs_startup_sweep_once() {
        let root = TempRoot::new();
        let dead = target(root.path(), OTHER_PID);
        let own = target(root.path(), std::process::id());
        let (_stop, stop_receiver) = watch::channel(false);
        let settings = ScratchMaintenance::new(root.path().to_owned(), Some("0"), None);

        settings
            .run_with_probe(
                stop_receiver,
                Arc::new(SystemClock),
                ScratchSweepConfig::new(UNIX_EPOCH),
                DeadOwner,
            )
            .await;

        assert!(!dead.exists());
        assert!(own.is_dir());
    }

    #[tokio::test]
    async fn periodic_sweep_runs_again_and_stops() {
        let root = TempRoot::new();
        let first = target(root.path(), OTHER_PID);
        let (stop, stop_receiver) = watch::channel(false);
        let mut settings = ScratchMaintenance::new(root.path().to_owned(), None, None);
        settings.interval = Some(Duration::from_millis(10));
        // Advance past the scratch TTL without waiting in real time.
        let aged_now = SystemClock.now_ms().saturating_add(7_200_000);
        let clock = Arc::new(SimClock::new(aged_now));
        let config = ScratchSweepConfig::new(UNIX_EPOCH);
        let task = tokio::spawn(settings.run_with_probe(stop_receiver, clock, config, DeadOwner));
        wait_until_removed(&first).await;

        let second = root.path().join(format!("sace-run-tests-{OTHER_PID}-1"));
        fs::create_dir(&second).expect("create scratch fixture between sweeps");
        let export = root.path().join(format!("sace-exportpr-{OTHER_PID}-2"));
        fs::create_dir(&export).expect("create export scratch fixture between sweeps");
        wait_until_removed(&second).await;
        wait_until_removed(&export).await;

        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("scratch maintenance should stop")
            .expect("maintenance task should succeed");
    }

    #[tokio::test]
    async fn shutdown_cleans_only_own_targets_unless_opted_out() {
        let root = TempRoot::new();
        let own = target(root.path(), std::process::id());
        let other = target(root.path(), OTHER_PID);
        let same_prefix = root
            .path()
            .join(TARGET_ROOT)
            .join(format!("0000000000000000-p{}2", std::process::id()));
        fs::create_dir(&same_prefix).expect("create target fixture with a longer PID");
        let gate = RwLock::new(false);

        ScratchMaintenance::new(root.path().to_owned(), None, Some("1"))
            .cleanup_after_tests(&gate)
            .await;
        assert!(own.is_dir());

        ScratchMaintenance::new(root.path().to_owned(), None, None)
            .cleanup_after_tests(&gate)
            .await;
        assert!(!own.exists());
        assert!(other.is_dir());
        assert!(same_prefix.is_dir());
        assert!(*gate.read().expect("read shutdown admission gate"));
    }

    #[test]
    fn target_admission_stays_open_while_a_test_can_still_write() {
        let gate = RwLock::new(false);
        let reservation = gate.read().expect("reserve target");
        assert!(!close_test_target_admission(&gate));
        assert!(!*reservation);
        drop(reservation);

        assert!(close_test_target_admission(&gate));
        assert!(*gate.read().expect("read shutdown admission gate"));
    }
}
