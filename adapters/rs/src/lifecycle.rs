//! Process lifecycle: the sidecar must never outlive its parent.
//!
//! A watchdog thread polls the parent pid. When the parent dies (the sidecar is reparented to
//! init or a subreaper), nobody can ever read a reply, so the watchdog SIGKILLs every descendant
//! process (`cargo`, `rustc`, `rust-analyzer`, …) and exits at once — even in the middle of a long
//! `import_repo` or validation that is not reading stdin.
//!
//! Children deliberately stay in the adapter's process group, so a signal to the whole group
//! (Ctrl-C on a foreground `sace-mcp`, a supervisor killing the group) still reaches them.
//!
//! A clean stdin EOF is NOT a reason to abort: `echo '{…}' | sace-adapter-rs` closes stdin before
//! the reply is written, and the caller is still waiting for it. `main` drains queued requests and
//! returns normally (so destructors run) after EOF.

use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

/// How often the watchdog checks the parent.
#[cfg(unix)]
pub const WATCHDOG_PERIOD: std::time::Duration = std::time::Duration::from_millis(100);

/// Every descendant of `root` in a `(pid, ppid)` table, parents before children.
pub fn descendants(root: u32, table: &[(u32, u32)]) -> Vec<u32> {
    let mut kids: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (pid, ppid) in table {
        kids.entry(*ppid).or_default().push(*pid);
    }
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let mut out = Vec::new();
    let mut queue = std::collections::VecDeque::from([root]);
    while let Some(p) = queue.pop_front() {
        for c in kids.get(&p).into_iter().flatten() {
            if *c != root && seen.insert(*c) {
                out.push(*c);
                queue.push_back(*c);
            }
        }
    }
    out
}

/// SIGKILL every descendant of this process (parents first, so nothing respawns).
pub fn kill_descendants() {
    let Ok(ps) = Command::new("ps")
        .args(["-axo", "pid=,ppid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    let table: Vec<(u32, u32)> = String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect();
    let pids = descendants(std::process::id(), &table);
    if pids.is_empty() {
        return;
    }
    let _ = Command::new("kill")
        .arg("-KILL")
        .args(pids.iter().map(u32::to_string))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Start the watchdog (unix only): exits when the parent dies, or when the parent stays alive
/// but has closed both pipes in the middle of a request ([`stdout_reader_gone`]).
pub fn start_watchdog() {
    #[cfg(unix)]
    {
        let initial = std::os::unix::process::parent_id();
        let spawned = std::thread::Builder::new()
            .name("sace-parent-watchdog".into())
            .spawn(move || {
                let mut ticks = 0u32;
                loop {
                    std::thread::sleep(WATCHDOG_PERIOD);
                    if std::os::unix::process::parent_id() != initial {
                        abandon(&format!("parent process {initial} is gone"));
                    }
                    ticks = ticks.wrapping_add(1);
                    if ticks.is_multiple_of(PROBE_EVERY_TICKS) && stdout_reader_gone() {
                        abandon("stdin is at EOF and stdout is closed while a request runs");
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!("[sace-adapter-rs] cannot start the parent watchdog: {e}");
        }
    }
}

/// Watchdog ticks between two stdout probes ([`stdout_reader_gone`]): about once a second.
#[cfg(unix)]
pub const PROBE_EVERY_TICKS: u32 = 10;

/// Set by the stdin reader at EOF.
static STDIN_CLOSED: AtomicBool = AtomicBool::new(false);

/// A request is being handled and its reply not yet written.
static BUSY: AtomicBool = AtomicBool::new(false);

/// The stdin reader saw EOF: a running request may now be the last one anybody reads.
pub fn note_stdin_closed() {
    STDIN_CLOSED.store(true, Ordering::SeqCst);
}

/// `true` before a request is handled; `false` with the stdout lock HELD, right before its
/// reply is written, so a probe never lands after the last reply line.
pub fn set_busy(busy: bool) {
    BUSY.store(busy, Ordering::SeqCst);
}

/// Probe whether anybody still reads `out`, with no `unsafe` and no new dependency: write ONE
/// space (JSON whitespace, so it only ever prefixes the reply line still being produced) and
/// flush. Rust ignores `SIGPIPE`, so a pipe whose read end is closed reports `BrokenPipe`.
#[cfg(unix)]
pub fn probe(out: &mut impl std::io::Write) -> std::io::Result<()> {
    out.write_all(b" ")?;
    out.flush()
}

/// Closed-pipe detection while the parent stays alive: once stdin is at EOF and a request is
/// running, probe stdout ([`probe`]) under its lock. `true` when nobody can read the reply.
/// With stdin open, or between requests, stdout is never touched, so normal replies and
/// one-shot `echo '{…}' | sace-adapter-rs` output are unchanged (bar leading spaces on a
/// slow reply).
#[cfg(unix)]
fn stdout_reader_gone() -> bool {
    if !STDIN_CLOSED.load(Ordering::SeqCst) || !BUSY.load(Ordering::SeqCst) {
        return false;
    }
    let mut out = std::io::stdout().lock();
    BUSY.load(Ordering::SeqCst) && probe(&mut out).is_err()
}

/// Nobody can ever read a reply: SIGKILL every descendant and exit at once.
pub fn abandon(reason: &str) -> ! {
    eprintln!("[sace-adapter-rs] {reason}; killing children and exiting");
    kill_descendants();
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descendants_are_parents_first_and_exclude_unrelated_processes() {
        let table = [
            (1, 0),
            (10, 1),
            (20, 10),
            (21, 10),
            (30, 20),
            (40, 1),
            (50, 40),
        ];
        assert_eq!(descendants(10, &table), vec![20, 21, 30]);
        assert_eq!(descendants(30, &table), Vec::<u32>::new());
    }

    #[cfg(unix)]
    #[test]
    fn probe_reports_a_closed_reader_and_writes_only_json_whitespace() {
        use std::io::Read;
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        probe(&mut writer).unwrap();
        let mut buf = [0u8; 1];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b" ");
        let reply: serde_json::Value = serde_json::from_str("  {\"id\": 1}").unwrap();
        assert_eq!(reply["id"], 1, "a probed reply line still parses");
        drop(reader);
        // A parallel test's fork can hold a copy of the read end until its `exec`: retry briefly.
        let broken = (0..100).find_map(|_| match probe(&mut writer) {
            Err(e) => Some(e.kind()),
            Ok(()) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                None
            }
        });
        assert_eq!(broken, Some(std::io::ErrorKind::BrokenPipe));
    }

    #[cfg(unix)]
    #[test]
    fn stdout_is_only_probed_after_stdin_eof_during_a_request() {
        // Neither flag set in this test process: the watchdog never writes to stdout.
        assert!(!STDIN_CLOSED.load(Ordering::SeqCst));
        assert!(!stdout_reader_gone());
    }
}
