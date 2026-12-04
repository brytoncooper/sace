//! Portable "is this PID running?" probe: ONE implementation for scratch GC, upgrade
//! supervision and tests (`/proc/<pid>` on Linux, `ps -p` on other Unixes, `tasklist` on
//! Windows).

#[cfg(any(unix, windows))]
use std::process::{Command, Stdio};

/// Result of a portable "is this PID running?" probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PidLiveness {
    /// The process exists (possibly owned by another user, or a zombie not yet reaped).
    Alive,
    /// The process definitely does not exist.
    Dead,
    /// The probe could not decide: callers that delete or kill must treat it like `Alive`.
    Unknown,
}

/// Liveness of `pid` on this host. `0` is never a real process (`Unknown`); this process is
/// `Alive`.
#[must_use]
pub fn pid_liveness(pid: u32) -> PidLiveness {
    if pid == 0 {
        return PidLiveness::Unknown;
    }
    if pid == std::process::id() {
        return PidLiveness::Alive;
    }
    probe_other_pid(pid)
}

/// `true` only when [`pid_liveness`] is sure `pid` is running.
#[must_use]
pub fn pid_alive(pid: u32) -> bool {
    pid_liveness(pid) == PidLiveness::Alive
}

#[cfg(target_os = "linux")]
fn probe_other_pid(pid: u32) -> PidLiveness {
    if !std::path::Path::new("/proc/self").exists() {
        return probe_with_ps(pid);
    }
    match std::fs::symlink_metadata(format!("/proc/{pid}")) {
        Ok(_) => PidLiveness::Alive,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => PidLiveness::Dead,
        Err(_) => PidLiveness::Unknown,
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn probe_other_pid(pid: u32) -> PidLiveness {
    probe_with_ps(pid)
}

/// `ps -p <pid> -o pid=` lists the PID when it exists (any owner) and prints nothing with exit
/// status 1 when it does not; anything else (spawn failure, stderr, other status) is `Unknown`.
#[cfg(unix)]
fn probe_with_ps(pid: u32) -> PidLiveness {
    let pid_text = pid.to_string();
    let Ok(output) = Command::new("ps")
        .args(["-p", pid_text.as_str(), "-o", "pid="])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
    else {
        return PidLiveness::Unknown;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.split_whitespace().any(|field| field == pid_text) {
        PidLiveness::Alive
    } else if output.status.code() == Some(1)
        && stdout.trim().is_empty()
        && output.stderr.is_empty()
    {
        PidLiveness::Dead
    } else {
        PidLiveness::Unknown
    }
}

/// `tasklist /FI "PID eq <pid>" /NH /FO CSV` prints a quoted CSV row whose second field is the
/// PID when it exists, and an unquoted (localized) notice when it does not.
#[cfg(windows)]
fn probe_other_pid(pid: u32) -> PidLiveness {
    let filter = format!("PID eq {pid}");
    let Ok(output) = Command::new("tasklist")
        .args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"])
        .stdin(Stdio::null())
        .output()
    else {
        return PidLiveness::Unknown;
    };
    if !output.status.success() {
        return PidLiveness::Unknown;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let quoted = format!(r#""{pid}""#);
    if stdout
        .lines()
        .any(|line| line.split(',').nth(1) == Some(quoted.as_str()))
    {
        PidLiveness::Alive
    } else if stdout.contains('"') {
        PidLiveness::Unknown
    } else {
        PidLiveness::Dead
    }
}

#[cfg(not(any(unix, windows)))]
fn probe_other_pid(_pid: u32) -> PidLiveness {
    PidLiveness::Unknown
}

#[cfg(test)]
mod tests {
    use super::{PidLiveness, pid_alive, pid_liveness};

    #[test]
    fn this_process_is_alive_and_pid_zero_is_unknown() {
        assert_eq!(pid_liveness(std::process::id()), PidLiveness::Alive);
        assert!(pid_alive(std::process::id()));
        assert_eq!(pid_liveness(0), PidLiveness::Unknown);
    }

    #[cfg(unix)]
    #[test]
    fn an_exited_and_reaped_child_is_dead() -> std::io::Result<()> {
        let mut child = std::process::Command::new("true").spawn()?;
        let pid = child.id();
        child.wait()?;
        assert_eq!(pid_liveness(pid), PidLiveness::Dead);
        Ok(())
    }
}
