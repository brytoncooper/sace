//! Real-binary lifecycle tests: the adapter never outlives a peer that can no longer read it,
//! and a one-shot pipe still gets every reply.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

/// The real adapter binary, with the `__sleep_ms` test hook enabled.
fn adapter() -> Command {
    let mut cmd = sace_host::command(env!("CARGO_BIN_EXE_sace-adapter-rs"));
    cmd.env("SACE_RS_TEST_HOOKS", "1")
        .env_remove("SACE_RS_CAPTURE_OUT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

/// Live child pids of `pid` (zombies excluded), from `ps`.
#[cfg(unix)]
fn children_of(pid: u32) -> Vec<u32> {
    let Ok(out) = sace_host::command("ps")
        .args(["-axo", "pid=,ppid=,stat="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let child: u32 = it.next()?.parse().ok()?;
            let parent: u32 = it.next()?.parse().ok()?;
            let stat = it.next().unwrap_or("");
            (parent == pid && !stat.starts_with('Z')).then_some(child)
        })
        .collect()
}

/// Is `pid` a live (non-zombie) process?
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    sace_host::command("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|o| {
            let stat = String::from_utf8_lossy(&o.stdout);
            !stat.trim().is_empty() && !stat.trim_start().starts_with('Z')
        })
}

/// Poll `done` every 100 ms for up to `tenths` tenths of a second.
#[cfg(unix)]
fn eventually(tenths: u32, mut done: impl FnMut() -> bool) -> bool {
    (0..tenths).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        done()
    })
}

/// The parent (this test) stays alive but closes BOTH pipes in the middle of a long request:
/// the adapter must notice, kill its children and exit, instead of finishing the request.
#[cfg(unix)]
#[test]
fn closed_pipes_mid_request_kill_children_and_exit_while_the_parent_lives() {
    let mut child = adapter().spawn().unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({ "id": 1, "method": "__sleep_ms", "params": { "ms": 60_000, "child": true } })
        )
        .unwrap();
    } // stdin closed
    let pid = child.id();
    let mut grandchild = None;
    assert!(
        eventually(50, || {
            grandchild = children_of(pid).into_iter().next();
            grandchild.is_some()
        }),
        "the request spawned its `sleep` child"
    );
    drop(child.stdout.take()); // nobody can read a reply any more
    assert!(
        eventually(100, || child.try_wait().unwrap().is_some()),
        "adapter exits within 10 s of both pipes closing, parent still alive"
    );
    let grandchild = grandchild.unwrap();
    assert!(
        eventually(30, || !alive(grandchild)),
        "its child {grandchild} was killed too"
    );
}

/// `printf '…' | sace-adapter-rs`: stdin is closed at once but stdout stays open, so a slow
/// request (long enough to be probed) and the queued one after it are both answered, and every
/// reply line is still exactly one JSON value.
#[test]
fn one_shot_pipe_still_gets_every_reply_after_stdin_eof() {
    let mut child = adapter().spawn().unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for req in [
            json!({ "id": 1, "method": "__sleep_ms", "params": { "ms": 2_500 } }),
            json!({ "id": 2, "method": "parse_symbol", "params": { "body": "pub struct S;" } }),
        ] {
            writeln!(stdin, "{req}").unwrap();
        }
    }
    let stdout = child.stdout.take().unwrap();
    let replies: Vec<Value> = BufReader::new(stdout)
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    assert!(child.wait().unwrap().success());
    let ids: Vec<u64> = replies.iter().map(|r| r["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, vec![1, 2]);
    assert!(
        replies.iter().all(|r| r["ok"] == json!(true)),
        "{replies:?}"
    );
}
