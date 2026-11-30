//! Real-binary tests of `-p`-scoped workspace validation with the direct-`rustc` engine: the
//! adapter binary is its own `RUSTC_WRAPPER` here, so captures and replays are the real thing.

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Adapter {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Adapter {
    fn spawn(state_dir: &Path) -> Adapter {
        Self::spawn_with(state_dir, &[])
    }

    fn spawn_with(state_dir: &Path, env: &[(&str, &str)]) -> Adapter {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sace-adapter-rs"))
            .env_remove("SACE_RS_CAPTURE_OUT")
            .env_remove("SACE_RS_ENGINE")
            .env_remove("SACE_RS_SCOPE")
            .env_remove("SACE_RS_ALL_TARGETS")
            .envs(env.iter().copied())
            .env("SACE_RS_SCRATCH_DIR", state_dir.join("scratch"))
            .env("SACE_RS_TARGET_DIR", state_dir.join("target"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Adapter {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({ "id": id, "method": method, "params": params })
        )
        .unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], json!(id));
        assert_eq!(reply["ok"], json!(true), "{reply}");
        reply["result"].clone()
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn package(name: &str, deps: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{deps}")
}

/// `base` <- `mid` <- `leaf`, plus an independent `other`.
fn workspace(dir: &Path) {
    write(
        dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    write(dir, "crates/base/Cargo.toml", &package("base", ""));
    write(
        dir,
        "crates/base/src/lib.rs",
        "pub fn base() -> u32 {\n    1\n}\n",
    );
    write(
        dir,
        "crates/mid/Cargo.toml",
        &package("mid", "[dependencies]\nbase = { path = \"../base\" }\n"),
    );
    write(
        dir,
        "crates/mid/src/lib.rs",
        "pub fn mid() -> u32 {\n    base::base() + 1\n}\n",
    );
    write(
        dir,
        "crates/leaf/Cargo.toml",
        &package("leaf", "[dependencies]\nmid = { path = \"../mid\" }\n"),
    );
    write(
        dir,
        "crates/leaf/src/lib.rs",
        "pub fn leaf() -> u32 {\n    mid::mid() + 1\n}\n",
    );
    write(dir, "crates/other/Cargo.toml", &package("other", ""));
    write(dir, "crates/other/src/lib.rs", "pub fn other() {}\n");
}

/// The id of the symbol `name` in the container at `path`.
fn symbol(snap: &Value, path: &str, name: &str) -> String {
    let containers = snap["containers"].as_object().unwrap();
    snap["symbols"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, s)| {
            s["display_name"] == json!(name)
                && containers[s["container_id"].as_str().unwrap()]["path_meta"] == json!(path)
        })
        .map(|(id, _)| id.clone())
        .unwrap()
}

fn validate(adapter: &mut Adapter, snap: &Value, sid: &str) -> Value {
    adapter.call(
        "validate_scoped",
        json!({ "snapshot": snap, "to_check": [sid], "engine": "rustc" }),
    )
}

/// A leaf edit captures and then replays `-p leaf` only; a peer's edit to the unselected
/// dependency `mid` (in the snapshot, not in the check set) must not replay against `mid`'s stale
/// `.rmeta`: it re-captures through cargo, which rebuilds `mid` and reports the broken call.
#[test]
fn scoped_replay_recaptures_when_an_unselected_dependency_changes() {
    let root = std::env::temp_dir().join(format!("sace_rs_scope_e2e_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let dir: PathBuf = root.join("ws");
    workspace(&dir);
    let mut adapter = Adapter::spawn(&root);
    let mut snap = adapter.call("import_repo", json!({ "repo_root": dir }));
    let leaf = symbol(&snap, "crates/leaf/src/lib.rs", "leaf");
    let mid = symbol(&snap, "crates/mid/src/lib.rs", "mid");

    snap["symbols"][&leaf]["body"] = json!("pub fn leaf() -> u32 {\n    mid::mid() + 2\n}");
    let v = validate(&mut adapter, &snap, &leaf);
    assert_eq!(v["diagnostics"], json!([]), "{v}");
    assert_eq!(v["backend"], json!("cargo-capture"), "{v}");
    assert_eq!(v["packages"], json!(["leaf"]), "{v}");

    snap["symbols"][&leaf]["body"] = json!("pub fn leaf() -> u32 {\n    mid::mid() + 3\n}");
    let v = validate(&mut adapter, &snap, &leaf);
    assert_eq!(v["backend"], json!("rustc-direct"), "{v}");
    assert_eq!(v["packages"], json!(["leaf"]), "{v}");
    assert_eq!(v["diagnostics"], json!([]), "{v}");

    snap["symbols"][&leaf]["body"] = json!("pub fn leaf() -> u32 {\n    mid::mid() + true\n}");
    let v = validate(&mut adapter, &snap, &leaf);
    assert_eq!(v["backend"], json!("rustc-direct"), "{v}");
    assert!(
        v["diagnostics"].to_string().contains("E0277"),
        "replayed rustc still type-checks: {v}"
    );

    // `mid` changes underneath (only its body, never in `to_check`).
    snap["symbols"][&leaf]["body"] = json!("pub fn leaf() -> u32 {\n    mid::mid() + 3\n}");
    snap["symbols"][&mid]["body"] = json!("pub fn mid(x: u32) -> u32 {\n    base::base() + x\n}");
    let v = validate(&mut adapter, &snap, &leaf);
    assert_eq!(v["backend"], json!("cargo-capture"), "{v}");
    assert!(
        v["note"]
            .as_str()
            .is_some_and(|n| n.contains("fingerprint changed")),
        "{v}"
    );
    assert!(
        v["diagnostics"].to_string().contains("E0061"),
        "the stale call is caught against the rebuilt dependency: {v}"
    );
    drop(adapter);
    let _ = fs::remove_dir_all(&root);
}

/// `mac` (a proc-macro crate with a `helper.rs`) <- `user`, plus an independent `other`.
fn macro_workspace(dir: &Path) {
    write(
        dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    write(
        dir,
        "crates/mac/Cargo.toml",
        &package("mac", "[lib]\nproc-macro = true\n"),
    );
    write(
        dir,
        "crates/mac/src/lib.rs",
        "mod helper;\n\nuse proc_macro::TokenStream;\n\n#[proc_macro]\npub fn answer(_input: TokenStream) -> TokenStream {\n    helper::value().parse().unwrap()\n}\n",
    );
    write(
        dir,
        "crates/mac/src/helper.rs",
        "pub fn value() -> &'static str {\n    \"42u32\"\n}\n",
    );
    write(
        dir,
        "crates/user/Cargo.toml",
        &package("user", "[dependencies]\nmac = { path = \"../mac\" }\n"),
    );
    write(
        dir,
        "crates/user/src/lib.rs",
        "pub fn user() -> u32 {\n    mac::answer!()\n}\n",
    );
    write(dir, "crates/other/Cargo.toml", &package("other", ""));
    write(dir, "crates/other/src/lib.rs", "pub fn other() {}\n");
}

/// A workspace with an unmodified primary proc-macro replays the crate that uses it directly,
/// both `-p`-scoped (the macro is a prebuilt dependency) and with `--workspace`
/// (`SACE_RS_SCOPE=0`: the macro's linking unit is pinned). Editing the macro crate (only in
/// the snapshot) re-captures through cargo, which rebuilds it and reports the new expansion.
#[test]
fn unmodified_proc_macro_replays_directly_and_editing_it_recaptures() {
    for (label, env, packages) in [
        ("scoped", &[][..], json!(["user"])),
        ("workspace", &[("SACE_RS_SCOPE", "0")][..], Value::Null),
    ] {
        let root =
            std::env::temp_dir().join(format!("sace_rs_scope_pm_{label}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir: PathBuf = root.join("ws");
        macro_workspace(&dir);
        let mut adapter = Adapter::spawn_with(&root, env);
        let mut snap = adapter.call("import_repo", json!({ "repo_root": dir }));
        let user = symbol(&snap, "crates/user/src/lib.rs", "user");
        let helper = symbol(&snap, "crates/mac/src/helper.rs", "value");

        snap["symbols"][&user]["body"] = json!("pub fn user() -> u32 {\n    mac::answer!() + 1\n}");
        let v = validate(&mut adapter, &snap, &user);
        assert_eq!(v["backend"], json!("cargo-capture"), "{label}: {v}");
        assert!(
            v["note"]
                .as_str()
                .is_some_and(|n| n.contains("cached") && !n.contains("not cached")),
            "{label}: the proc-macro no longer blocks caching: {v}"
        );
        assert_eq!(v["packages"], packages, "{label}: {v}");

        snap["symbols"][&user]["body"] = json!("pub fn user() -> u32 {\n    mac::answer!() + 2\n}");
        let v = validate(&mut adapter, &snap, &user);
        assert_eq!(v["backend"], json!("rustc-direct"), "{label}: {v}");
        assert_eq!(v["diagnostics"], json!([]), "{label}: {v}");

        // The macro now expands to a `bool`: `bool + u32` no longer type-checks in `user`.
        snap["symbols"][&helper]["body"] =
            json!("pub fn value() -> &'static str {\n    \"true\"\n}");
        let v = validate(&mut adapter, &snap, &user);
        assert_eq!(v["backend"], json!("cargo-capture"), "{label}: {v}");
        assert!(
            v["diagnostics"].to_string().contains("E0369"),
            "{label}: the edited macro is rebuilt, not replayed stale: {v}"
        );
        drop(adapter);
        let _ = fs::remove_dir_all(&root);
    }
}
