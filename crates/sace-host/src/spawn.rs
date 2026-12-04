//! Bounded, non-interactive child processes whose whole tree dies on timeout.

use std::io;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// How often [`wait_bounded`] polls the child. The deadline itself is measured on the monotonic
/// clock ([`Instant`]), never by summing nominal sleeps: an oversleeping `thread::sleep` (a
/// loaded host, a descheduled VM) must not stretch the timeout (#237).
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How a [`spawn_bounded`] / [`wait_bounded`] child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundedExit {
    /// The child's exit status (after the kill, when it timed out).
    pub status: ExitStatus,
    /// The deadline passed and the child's process tree was killed.
    pub timed_out: bool,
}

impl BoundedExit {
    /// The child exited successfully before its deadline.
    pub fn success(&self) -> bool {
        self.status.success() && !self.timed_out
    }
}

/// Spawn `command` non-interactively: stdin is null, and on Unix the child leads its own process
/// group so [`kill_tree`] reaches every grandchild (an npm `.cmd` / `sh` shim starts the real
/// tool as a separate process). The caller still chooses stdout / stderr and the environment.
pub fn spawn_in_group(command: &mut Command) -> io::Result<Child> {
    spawn_in_group_with_stdin(command, Stdio::null())
}

/// [`spawn_in_group`] with the caller's `stdin` (e.g. [`Stdio::piped`] for a long-lived language
/// server the caller talks to over stdio); the child still leads its own process group, so
/// [`kill_tree`] reaches every grandchild.
pub fn spawn_in_group_with_stdin(command: &mut Command, stdin: Stdio) -> io::Result<Child> {
    command.stdin(stdin);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    command.spawn()
}

/// Wait for `child` at most `timeout` (monotonic wall time); past it, kill its whole tree ([`kill_tree`]) and reap
/// it. A failed poll also kills and reaps the tree before the error is returned.
#[expect(
    clippy::disallowed_methods,
    reason = "a child-process deadline is host wall time by definition: summing nominal sleeps \
              overshoots it on a loaded host (#237). The reading never feeds engine state or \
              replayed output; it only decides when a host child is killed"
)]
pub fn wait_bounded(child: &mut Child, timeout: Duration) -> io::Result<BoundedExit> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(BoundedExit {
                    status,
                    timed_out: false,
                });
            }
            Ok(None) => {}
            Err(error) => {
                kill_tree(child);
                let _ = child.wait();
                return Err(error);
            }
        }
        let remaining = deadline_remaining(timeout, start.elapsed());
        if remaining.is_zero() {
            kill_tree(child);
            let status = child.wait()?;
            return Ok(BoundedExit {
                status,
                timed_out: true,
            });
        }
        thread::sleep(POLL_INTERVAL.min(remaining).max(Duration::from_millis(1)));
    }
}

/// Time left before `timeout` once `elapsed` (measured on the monotonic clock) has passed; zero
/// once the deadline is reached.
fn deadline_remaining(timeout: Duration, elapsed: Duration) -> Duration {
    timeout.saturating_sub(elapsed)
}

/// [`spawn_in_group`] then [`wait_bounded`]: run `command` to completion or `timeout`.
pub fn spawn_bounded(command: &mut Command, timeout: Duration) -> io::Result<BoundedExit> {
    let mut child = spawn_in_group(command)?;
    wait_bounded(&mut child, timeout)
}

/// Kill `child`'s whole process tree, then `child` itself (best effort; never blocks on the
/// child). Unix: SIGKILL to its process group ([`kill_group_args`]; it leads one when spawned by
/// [`spawn_in_group`]). Windows: `taskkill /T /F` while the child still runs (an exited child's
/// tree can no longer be walked from its pid).
pub fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let _ = crate::command("kill")
            .args(kill_group_args(child.id()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        if matches!(child.try_wait(), Ok(None)) {
            let _ = crate::command("taskkill")
                .args(["/T", "/F", "/PID", &child.id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _ = child.kill();
}

/// `kill` arguments sending SIGKILL to process group `pid`: the POSIX `-s KILL` form, then `--`
/// so the negative group id is never parsed as an option. Ubuntu's `procps-ng` 4.x `kill` does
/// not signal the group for `-KILL -<pid>`, which let timed-out grandchildren survive.
pub fn kill_group_args(pid: u32) -> [String; 4] {
    [
        "-s".to_string(),
        "KILL".to_string(),
        "--".to_string(),
        format!("-{pid}"),
    ]
}

/// A timeout from a millisecond value (e.g. an `SACE_*_TIMEOUT_MS` variable): a positive integer
/// (surrounding whitespace allowed), else `default`.
pub fn timeout_from_value(raw: Option<&str>, default: Duration) -> Duration {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or(default, Duration::from_millis)
}

/// [`timeout_from_value`] of environment variable `var`.
pub fn timeout_from_env(var: &str, default: Duration) -> Duration {
    timeout_from_value(std::env::var(var).ok().as_deref(), default)
}

#[cfg(test)]
mod tests {
    use super::{deadline_remaining, kill_group_args, timeout_from_value};
    use std::time::Duration;

    #[test]
    fn the_deadline_is_elapsed_wall_time_not_a_count_of_polls() {
        let timeout = Duration::from_millis(100);
        assert_eq!(
            deadline_remaining(timeout, Duration::from_millis(30)),
            Duration::from_millis(70)
        );
        // One oversleeping poll past the deadline ends the wait at once.
        assert_eq!(
            deadline_remaining(timeout, Duration::from_millis(250)),
            Duration::ZERO
        );
        assert_eq!(deadline_remaining(timeout, timeout), Duration::ZERO);
    }

    #[test]
    fn kill_group_args_use_the_posix_signal_name_and_end_of_options() {
        assert_eq!(
            kill_group_args(4242),
            ["-s", "KILL", "--", "-4242"].map(String::from)
        );
    }

    #[test]
    fn timeouts_take_positive_milliseconds_else_the_default() {
        let d = Duration::from_mins(1);
        assert_eq!(
            timeout_from_value(Some("1500"), d),
            Duration::from_millis(1500)
        );
        assert_eq!(
            timeout_from_value(Some(" 20 "), d),
            Duration::from_millis(20)
        );
        assert_eq!(timeout_from_value(Some("0"), d), d);
        assert_eq!(timeout_from_value(Some("-5"), d), d);
        assert_eq!(timeout_from_value(Some("soon"), d), d);
        assert_eq!(timeout_from_value(None, d), d);
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::{spawn_bounded, spawn_in_group, wait_bounded};
    use std::fs;
    use std::process::Stdio;
    use std::thread;
    use std::time::{Duration, Instant};

    fn alive(pid: &str) -> bool {
        crate::command("kill")
            .args(["-0", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn a_quick_child_reports_its_own_status() {
        let mut command = crate::command("sh");
        command.args(["-c", "exit 3"]);
        let exit = spawn_bounded(&mut command, Duration::from_secs(30)).unwrap();
        assert!(!exit.timed_out);
        assert!(!exit.success());
        assert_eq!(exit.status.code(), Some(3));
    }

    #[test]
    fn stdin_is_null_so_a_reader_never_blocks() {
        let mut command = crate::command("sh");
        command.args(["-c", "cat >/dev/null"]);
        let exit = spawn_bounded(&mut command, Duration::from_secs(30)).unwrap();
        assert!(exit.success());
    }

    #[test]
    fn a_timed_out_child_loses_its_whole_process_tree() {
        let pid_file =
            std::env::temp_dir().join(format!("sace-host-tree-{}.pid", std::process::id()));
        let _ = fs::remove_file(&pid_file);
        let mut command = crate::command("sh");
        command
            .args(["-c", "sleep 60 & echo $! > \"$1\"; wait", "sh"])
            .arg(&pid_file);
        let exit = spawn_bounded(&mut command, Duration::from_millis(500)).unwrap();
        assert!(exit.timed_out);
        assert!(!exit.success());
        let grandchild = fs::read_to_string(&pid_file).unwrap();
        let grandchild = grandchild.trim();
        let mut gone = false;
        for _ in 0..200 {
            if !alive(grandchild) {
                gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = fs::remove_file(&pid_file);
        assert!(gone, "grandchild {grandchild} survived the timeout");
    }

    /// #237: the deadline is real elapsed time. A child that ignores the timeout is killed
    /// close to `timeout`, never after `timeout / POLL_INTERVAL` polls of drifting sleeps.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test measures the real wall time the bounded wait took"
    )]
    fn a_timed_out_wait_ends_near_its_wall_clock_deadline() {
        let mut command = crate::command("sh");
        command.args(["-c", "exec sleep 30"]);
        let mut child = spawn_in_group(&mut command).unwrap();
        let start = Instant::now();
        let exit = wait_bounded(&mut child, Duration::from_millis(300)).unwrap();
        let took = start.elapsed();
        assert!(exit.timed_out);
        assert!(took >= Duration::from_millis(300), "{took:?}");
        assert!(took < Duration::from_secs(10), "{took:?}");
    }
}
