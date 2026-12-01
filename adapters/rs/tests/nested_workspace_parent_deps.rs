//! #92 regression: validating a member of a nested, standalone Cargo workspace whose `path`
//! dependencies climb out of that workspace into the parent repo (`../../../../crates/..`).
//! Real adapter binary, real `cargo` / `rustc`; the source repo must never be written to.

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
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
        let mut child = Command::new(env!("CARGO_BIN_EXE_sace-adapter-rs"))
            .env_remove("SACE_RS_CAPTURE_OUT")
            .env_remove("SACE_RS_ENGINE")
            .env_remove("SACE_RS_SCOPE")
            .env_remove("SACE_RS_ALL_TARGETS")
            .env_remove("SACE_REPO_ROOT")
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

/// Snapshot path of the nested-workspace member under test.
const WORKER_LIB: &str = "workspaces/nested_app/crates/app_worker/src/lib.rs";

/// Snapshot path of the root-workspace crate the nested member depends on.
const CORE_LIB: &str = "crates/shared_core/src/lib.rs";

/// `app_worker`'s path dependency on `shared_core`, relative to `app_worker`'s manifest dir:
/// up through `crates/`, `nested_app/` and `workspaces/` to the repo root.
const WORKER_TO_CORE: &str = "../../../../crates/shared_core";

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn package(name: &str, deps: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{deps}")
}

/// `crates/shared_util` <- `crates/shared_core` in the root workspace, plus a standalone nested
/// workspace `workspaces/nested_app` whose member `app_worker` reaches back up the tree for
/// `shared_core` (and, transitively, `shared_util`) by relative `path`.
fn nested_repo(dir: &Path) {
    write(
        dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"workspaces\"]\nresolver = \"2\"\n",
    );
    write(
        dir,
        "crates/shared_util/Cargo.toml",
        &package("shared_util", ""),
    );
    write(
        dir,
        "crates/shared_util/src/lib.rs",
        "pub fn base_factor() -> u32 {\n    2\n}\n",
    );
    write(
        dir,
        "crates/shared_core/Cargo.toml",
        &package(
            "shared_core",
            "[dependencies]\nshared_util = { path = \"../shared_util\" }\n",
        ),
    );
    write(
        dir,
        CORE_LIB,
        "pub fn scale(x: u32) -> u32 {\n    x * shared_util::base_factor()\n}\n",
    );
    write(
        dir,
        "workspaces/nested_app/Cargo.toml",
        "[workspace]\nmembers = [\"crates/app_worker\"]\nresolver = \"2\"\n",
    );
    write(
        dir,
        "workspaces/nested_app/crates/app_worker/Cargo.toml",
        &package(
            "app_worker",
            &format!("[dependencies]\nshared_core = {{ path = \"{WORKER_TO_CORE}\" }}\n"),
        ),
    );
    write(
        dir,
        WORKER_LIB,
        "pub fn work(x: u32) -> u32 {\n    shared_core::scale(x) + 1\n}\n",
    );
    // Guard the fixture itself: a miscounted `..` fails exactly like #92 and would stay red.
    let dep = dir
        .join("workspaces/nested_app/crates/app_worker")
        .join(WORKER_TO_CORE);
    assert!(
        dep.join("Cargo.toml").is_file(),
        "fixture path dep must resolve on disk: {}",
        dep.display()
    );
}

/// A fresh `<tmp>/<label>/{repo,scratch,target}` layout with the fixture under `repo`: the
/// adapter's scratch and target dirs are siblings of `repo`, never inside it.
fn fresh(label: &str) -> (PathBuf, PathBuf) {
    let root =
        std::env::temp_dir().join(format!("sace_rs_nested92_{label}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let repo = root.join("repo");
    nested_repo(&repo);
    (root, repo)
}

/// Every file under `root` (relative `/`-separated path -> bytes).
fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    out
}

/// Validation must never create, delete or rewrite a file in the source repo (no `Cargo.lock`,
/// no `target/`, no projected sources).
fn assert_repo_untouched(repo: &Path, before: &BTreeMap<String, Vec<u8>>) {
    let after = tree(repo);
    let changed: Vec<&String> = before
        .keys()
        .chain(after.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|p| before.get(*p) != after.get(*p))
        .collect();
    assert!(
        changed.is_empty(),
        "validation wrote into the source repo: {changed:?}"
    );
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
        .unwrap_or_else(|| panic!("no `{name}` in {path}"))
}

fn validate(adapter: &mut Adapter, snap: &Value, to_check: &[&str]) -> Value {
    adapter.call(
        "validate_scoped",
        json!({ "snapshot": snap, "to_check": to_check, "engine": "rustc" }),
    )
}

/// Diagnostics attributed to the symbol `sid`.
fn diags_on(v: &Value, sid: &str) -> Vec<Value> {
    v["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["symbol_id"] == json!(sid))
        .cloned()
        .collect()
}

/// #92: a valid edit inside a member of a nested standalone workspace whose path deps climb out
/// of that workspace must type-check cleanly. Before the fix the scratch mirror held only the
/// nested workspace, so `../../../../crates/shared_core` did not resolve and validation failed.
#[test]
fn valid_edit_in_nested_workspace_member_resolves_parent_path_deps() {
    let (root, repo) = fresh("valid");
    let mut adapter = Adapter::spawn(&root);
    let mut snap = adapter.call("import_repo", json!({ "repo_root": repo }));
    let before = tree(&repo);
    let work = symbol(&snap, WORKER_LIB, "work");

    // Calls through `shared_core` into the transitive `shared_util`, so both get compiled.
    snap["symbols"][&work]["body"] =
        json!("pub fn work(x: u32) -> u32 {\n    shared_core::scale(x) * 10 + 1\n}");
    let v = validate(&mut adapter, &snap, &[work.as_str()]);
    assert_eq!(v["diagnostics"], json!([]), "{v}");

    assert_repo_untouched(&repo, &before);
    drop(adapter);
    let _ = fs::remove_dir_all(&root);
}

/// A real type error in the nested member (`shared_core::scale` called with a `&str`) is
/// reported as rustc's own `E0308`, attributed to the edited symbol, its line and its snapshot
/// path: not a manifest-load failure, not a scratch-mirror path.
#[test]
fn type_error_calling_parent_crate_from_nested_workspace_is_reported_exactly() {
    let (root, repo) = fresh("type_error");
    let mut adapter = Adapter::spawn(&root);
    let mut snap = adapter.call("import_repo", json!({ "repo_root": repo }));
    let before = tree(&repo);
    let work = symbol(&snap, WORKER_LIB, "work");

    snap["symbols"][&work]["body"] =
        json!("pub fn work(x: u32) -> u32 {\n    shared_core::scale(\"not a number\") + x\n}");
    let v = validate(&mut adapter, &snap, &[work.as_str()]);
    let diags = v["diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), 1, "exactly the one rustc error: {v}");
    let d = &diags[0];
    assert_eq!(d["symbol_id"], json!(work), "{v}");
    assert_eq!(d["line"], json!(2), "{v}");
    let msg = d["message"].as_str().unwrap();
    assert!(msg.starts_with("error[E0308]: mismatched types"), "{v}");
    assert!(msg.contains(&format!("{WORKER_LIB}:2")), "{v}");

    assert_repo_untouched(&repo, &before);
    drop(adapter);
    let _ = fs::remove_dir_all(&root);
}

/// Editing `shared_core` (root workspace) and its nested-workspace caller `app_worker` together
/// validates the caller against the EDITED `shared_core` from the snapshot (not the on-disk copy,
/// not a stale capture from an earlier run) and never writes into the source repo.
#[test]
fn simultaneous_parent_and_nested_edits_validate_against_the_edited_parent() {
    let (root, repo) = fresh("simultaneous");
    let mut adapter = Adapter::spawn(&root);
    let mut snap = adapter.call("import_repo", json!({ "repo_root": repo }));
    let before = tree(&repo);
    let work = symbol(&snap, WORKER_LIB, "work");
    let scale = symbol(&snap, CORE_LIB, "scale");

    // Warm-up: a clean edit caches a capture against the on-disk `shared_core`.
    snap["symbols"][&work]["body"] =
        json!("pub fn work(x: u32) -> u32 {\n    shared_core::scale(x) + 2\n}");
    let v = validate(&mut adapter, &snap, &[work.as_str()]);
    assert_eq!(v["diagnostics"], json!([]), "warm-up: {v}");
    // The capture is cached and replayed, so the parent edit below must invalidate the replay
    // (a stale `shared_core` artifact would reject the two-argument call).
    let v = validate(&mut adapter, &snap, &[work.as_str()]);
    assert_eq!(v["diagnostics"], json!([]), "replay: {v}");
    assert_eq!(v["backend"], json!("rustc-direct"), "warm-up replays: {v}");

    // `scale` gains a parameter; the new call only compiles against the edited `shared_core`.
    snap["symbols"][&scale]["body"] = json!(
        "pub fn scale(x: u32, factor: u32) -> u32 {\n    x * factor * shared_util::base_factor()\n}"
    );
    // A signature change re-derives the contract, as `write_symbol` does.
    snap["symbols"][&scale]["contract"]["surface"] =
        json!("pub fn scale(x: u32, factor: u32) -> u32;");
    snap["symbols"][&work]["body"] =
        json!("pub fn work(x: u32) -> u32 {\n    shared_core::scale(x, 3) + 1\n}");
    let v = validate(&mut adapter, &snap, &[scale.as_str(), work.as_str()]);
    assert_eq!(
        v["diagnostics"],
        json!([]),
        "the nested caller must see the edited `shared_core`: {v}"
    );

    // Inverse: a one-argument call must now fail against the edited signature.
    snap["symbols"][&work]["body"] =
        json!("pub fn work(x: u32) -> u32 {\n    shared_core::scale(x) + 4\n}");
    let v = validate(&mut adapter, &snap, &[scale.as_str(), work.as_str()]);
    assert!(
        diags_on(&v, &work).iter().any(|d| d["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("error[E0061]"))),
        "the stale one-argument call is caught against the edited `shared_core`: {v}"
    );
    assert!(diags_on(&v, &scale).is_empty(), "{v}");

    // Revert the parent: the one-argument caller checks clean again (overlay restored).
    snap["symbols"][&scale]["body"] =
        json!("pub fn scale(x: u32) -> u32 {\n    x * shared_util::base_factor()\n}");
    snap["symbols"][&scale]["contract"]["surface"] = json!("pub fn scale(x: u32) -> u32;");
    let v = validate(&mut adapter, &snap, &[scale.as_str(), work.as_str()]);
    assert_eq!(v["diagnostics"], json!([]), "reverted parent: {v}");

    assert_repo_untouched(&repo, &before);
    drop(adapter);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn member_only_import_preserves_workspace_lints_and_patch() {
    let (root, repo) = fresh("member_policy");
    write(
        &repo,
        "Cargo.toml",
        r#"[workspace]
members = ["crates/*"]
exclude = ["vendor/policy-patch", "workspaces"]
resolver = "2"

[workspace.lints.rust]
unsafe_code = "forbid"

[patch.crates-io]
sace-test-local-policy = { path = "vendor/policy-patch" }
"#,
    );
    write(
        &repo,
        "vendor/policy-patch/Cargo.toml",
        &package("sace-test-local-policy", "[workspace]\n"),
    );
    write(
        &repo,
        "vendor/policy-patch/src/lib.rs",
        "pub fn number() -> u32 { 42 }\n",
    );
    write(
        &repo,
        "crates/policy/Cargo.toml",
        &package(
            "policy",
            "[lints]\nworkspace = true\n\n[dependencies]\nsace-test-local-policy = \"0.1.0\"\n",
        ),
    );
    write(
        &repo,
        "crates/policy/src/lib.rs",
        "pub fn value() -> u32 { sace_test_local_policy::number() }\n",
    );

    let mut adapter = Adapter::spawn(&root);
    let mut snap = adapter.call(
        "import_repo",
        json!({ "repo_root": repo.join("crates/policy") }),
    );
    let before = tree(&repo);
    let value = symbol(&snap, "src/lib.rs", "value");
    let clean = validate(&mut adapter, &snap, &[&value]);
    assert_eq!(clean["diagnostics"], json!([]), "{clean}");
    assert_eq!(
        clean["manifest_dirs"],
        json!([repo.join("crates/policy").to_string_lossy()]),
        "{clean}"
    );

    snap["symbols"][&value]["body"] =
        json!("pub fn value() -> u32 { unsafe { std::ptr::read(&42) } }");
    let invalid = validate(&mut adapter, &snap, &[&value]);
    assert!(
        diags_on(&invalid, &value).iter().any(|d| d["message"]
            .as_str()
            .is_some_and(|message| message.contains("usage of an `unsafe` block"))),
        "{invalid}"
    );

    assert_repo_untouched(&repo, &before);
    drop(adapter);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn nested_workspace_checks_sibling_path_and_patch_from_the_overlay() {
    let (root, repo) = fresh("sibling_policy");
    write(
        &repo,
        "workspaces/nested_app/Cargo.toml",
        r#"[workspace]
members = ["crates/app_worker"]
resolver = "2"

[patch.crates-io]
sace-test-sibling-patch = { path = "../patched" }
"#,
    );
    write(
        &repo,
        "workspaces/nested_app/crates/app_worker/Cargo.toml",
        &package(
            "app_worker",
            "[dependencies]\npeer = { path = \"../../../peer\" }\nsace-test-sibling-patch = \"0.1.0\"\n",
        ),
    );
    write(
        &repo,
        "workspaces/peer/Cargo.toml",
        &package("peer", "[workspace]\n"),
    );
    write(
        &repo,
        "workspaces/peer/src/lib.rs",
        "pub fn number() -> u32 { 1 }\n",
    );
    write(
        &repo,
        "workspaces/patched/Cargo.toml",
        &package("sace-test-sibling-patch", "[workspace]\n"),
    );
    let patched_lib = "workspaces/patched/src/lib.rs";
    write(&repo, patched_lib, "pub fn number() -> u32 { 2 }\n");
    write(
        &repo,
        WORKER_LIB,
        "pub fn work(x: u32) -> u32 { x + peer::number() + sace_test_sibling_patch::number() }\n",
    );

    let mut adapter = Adapter::spawn(&root);
    let mut snap = adapter.call("import_repo", json!({ "repo_root": repo }));
    let before = tree(&repo);
    let work = symbol(&snap, WORKER_LIB, "work");
    let patched = symbol(&snap, patched_lib, "number");
    let clean = validate(&mut adapter, &snap, &[&work]);
    assert_eq!(clean["diagnostics"], json!([]), "{clean}");

    snap["symbols"][&patched]["body"] = json!("pub fn number() -> bool { true }");
    snap["symbols"][&patched]["contract"]["surface"] = json!("pub fn number() -> bool;");
    let invalid = validate(&mut adapter, &snap, &[&work, &patched]);
    assert!(
        diags_on(&invalid, &work).iter().any(|d| d["message"]
            .as_str()
            .is_some_and(|message| message.contains("cannot add `bool` to `u32`"))),
        "{invalid}"
    );
    assert_eq!(
        invalid["manifest_dirs"].as_array().unwrap().len(),
        2,
        "{invalid}"
    );

    assert_repo_untouched(&repo, &before);
    drop(adapter);
    let _ = fs::remove_dir_all(&root);
}
