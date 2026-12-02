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

/// Model the config adapter's snapshot input using one live member per manifest.
fn snapshot_manifest(snapshot: &mut Value, path: &str, text: &str) {
    let mut container = snapshot["containers"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    let mut symbol = snapshot["symbols"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    let container_id = format!("config:{path}");
    let symbol_id = format!("{container_id}:body");
    container["container_id"] = json!(container_id);
    container["language"] = json!("config");
    container["path_meta"] = json!(path);
    container["members"] = json!([symbol_id]);
    symbol["container_id"] = json!(container_id);
    symbol["symbol_id"] = json!(symbol_id);
    symbol["language"] = json!("config");
    symbol["body"] = json!(text);
    snapshot["containers"][&container_id] = container;
    snapshot["symbols"][&symbol_id] = symbol;
}

#[test]
fn staged_manifests_and_new_crate_reuse_a_snapshot_only_mirror() {
    let root = std::env::temp_dir().join(format!("sace_rs_snapshot_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let repo = root.join("repo");
    let graph = root.join("fixture");
    let cache = root.join("cache");
    let workspace = "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n";
    let app_manifest = package("app", "");
    write(&repo, "Cargo.toml", workspace);
    write(&repo, "crates/app/Cargo.toml", &app_manifest);
    write(
        &repo,
        "crates/app/src/lib.rs",
        "pub fn app() -> u32 { 0 }\n",
    );
    let mut adapter = Adapter::spawn(&cache);
    adapter.call("import_repo", json!({ "repo_root": repo }));

    let edited_workspace =
        workspace.replace("\"crates/app\"", "\"crates/app\", \"crates/staged_dep\"");
    let edited_app = package(
        "app",
        "[dependencies]\nstaged_dep = { path = \"../staged_dep\" }\n",
    );
    let dep_manifest = package("staged_dep", "");
    write(&graph, "Cargo.toml", &edited_workspace);
    write(&graph, "crates/app/Cargo.toml", &edited_app);
    write(
        &graph,
        "crates/app/src/lib.rs",
        "pub fn app() -> u32 { staged_dep::answer() }\n",
    );
    write(&graph, "crates/staged_dep/Cargo.toml", &dep_manifest);
    write(
        &graph,
        "crates/staged_dep/src/lib.rs",
        "pub fn answer() -> u32 { 42 }\n",
    );
    let mut snapshot = adapter.call("import_repo", json!({ "repo_root": graph }));
    fs::remove_dir_all(&graph).unwrap();
    snapshot_manifest(&mut snapshot, "Cargo.toml", &edited_workspace);
    snapshot_manifest(&mut snapshot, "crates/app/Cargo.toml", &edited_app);
    snapshot_manifest(&mut snapshot, "crates/staged_dep/Cargo.toml", &dep_manifest);
    let app = symbol(&snapshot, "crates/app/src/lib.rs", "app");

    let first = validate(&mut adapter, &snapshot, &app);
    assert_eq!(first["diagnostics"], json!([]), "{first}");
    assert_eq!(first["packages"], json!(["app"]), "{first}");
    let mirror = fs::read_dir(cache.join("scratch"))
        .unwrap()
        .flatten()
        .find(|entry| entry.file_name().to_string_lossy().ends_with("-snapshot"))
        .unwrap()
        .path()
        .join("repo");
    let dep_source = mirror.join("crates/staged_dep/src/lib.rs");
    let dep_mtime = fs::metadata(&dep_source).unwrap().modified().unwrap();
    let target = fs::read_dir(cache.join("target"))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path()
        .join("debug/deps");
    let artifact = fs::read_dir(target)
        .unwrap()
        .flatten()
        .find(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("libstaged_dep-") && name.ends_with(".rmeta")
        })
        .unwrap()
        .path();
    let artifact_mtime = fs::metadata(&artifact).unwrap().modified().unwrap();

    snapshot["symbols"][&app]["body"] = json!("pub fn app() -> u32 { staged_dep::answer() + 1 }");
    let second = validate(&mut adapter, &snapshot, &app);
    assert_eq!(second["diagnostics"], json!([]), "{second}");
    assert_eq!(
        fs::metadata(dep_source).unwrap().modified().unwrap(),
        dep_mtime
    );
    assert_eq!(
        fs::metadata(artifact).unwrap().modified().unwrap(),
        artifact_mtime
    );

    snapshot_manifest(&mut snapshot, "crates/app/Cargo.toml", &app_manifest);
    let changed_manifest = validate(&mut adapter, &snapshot, &app);
    assert_eq!(
        changed_manifest["backend"], "cargo-capture",
        "{changed_manifest}"
    );
    assert!(
        changed_manifest["diagnostics"]
            .to_string()
            .contains("E0433"),
        "{changed_manifest}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("Cargo.toml")).unwrap(),
        workspace
    );
    assert_eq!(
        fs::read_to_string(repo.join("crates/app/Cargo.toml")).unwrap(),
        app_manifest
    );
    assert!(!repo.join("crates/staged_dep").exists());
    drop(adapter);
    fs::remove_dir_all(root).unwrap();
}

/// A SACE-only file as the router materializes it (#188): one `text` container holding one live
/// `verbatim_file` symbol. Re-adding a path replaces its text.
fn add_input(snap: &mut Value, path: &str, text: &str) {
    let cid = format!("ctr_input_{path}");
    let sid = format!("{cid}::validation_input");
    let mut ctr = snap["containers"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    ctr["container_id"] = json!(cid);
    ctr["path_meta"] = json!(path);
    ctr["language"] = json!("text");
    ctr["kind"] = json!("validation_input");
    ctr["members"] = json!([sid]);
    ctr["external_imports"] = json!([]);
    ctr["dep_order"] = json!([]);
    let mut sv = snap["symbols"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    sv["symbol_id"] = json!(sid);
    sv["container_id"] = json!(cid);
    sv["language"] = json!("text");
    sv["kind"] = json!("verbatim_file");
    sv["body"] = json!(text);
    sv["refs"] = json!([]);
    sv["parent_id"] = Value::Null;
    sv["alive"] = json!(true);
    sv["sym_ver"] = json!(1);
    snap["containers"][&cid] = ctr;
    snap["symbols"][&sid] = sv;
}

/// #188: SACE-only `include_str!` / `include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), ..))`
/// targets are reported by `validation_referenced_paths`; once materialized they compile under
/// direct rustc (cargo capture, then replay) scoped to `-p leaf`; and an edit of the asset alone
/// reaches the REPLAYED rustc (the replay fingerprint never caches a stale include).
#[test]
fn sace_only_include_targets_capture_and_replay_with_direct_rustc() {
    let root = std::env::temp_dir().join(format!("sace_rs_include_e2e_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let dir: PathBuf = root.join("ws");
    workspace(&dir);
    let mut adapter = Adapter::spawn(&root);
    let mut snap = adapter.call("import_repo", json!({ "repo_root": dir }));
    let leaf = symbol(&snap, "crates/leaf/src/lib.rs", "leaf");
    snap["symbols"][&leaf]["body"] = json!(
        "pub fn leaf() -> u32 {\n    let banner: &str = include_str!(\"../assets/banner.txt\");\n    let info: &[u8; 4] =\n        include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/assets/info.txt\"));\n    mid::mid() + banner.len() as u32 + u32::from(info[0])\n}"
    );
    let referenced = adapter.call(
        "validation_referenced_paths",
        json!({ "snapshot": snap, "to_check": [leaf] }),
    );
    assert_eq!(
        referenced["paths"],
        json!([
            "crates/leaf/assets/banner.txt",
            "crates/leaf/assets/info.txt"
        ])
    );

    add_input(&mut snap, "crates/leaf/assets/banner.txt", "hello\n");
    add_input(&mut snap, "crates/leaf/assets/info.txt", "abcd");
    let v = validate(&mut adapter, &snap, &leaf);
    assert_eq!(v["diagnostics"], json!([]), "{v}");
    assert_eq!(v["backend"], json!("cargo-capture"), "{v}");
    assert_eq!(v["packages"], json!(["leaf"]), "{v}");
    let v = validate(&mut adapter, &snap, &leaf);
    assert_eq!(v["backend"], json!("rustc-direct"), "{v}");
    assert_eq!(v["diagnostics"], json!([]), "{v}");

    add_input(&mut snap, "crates/leaf/assets/info.txt", "abcde");
    let v = validate(&mut adapter, &snap, &leaf);
    assert_eq!(v["backend"], json!("rustc-direct"), "{v}");
    assert!(
        v["diagnostics"].to_string().contains("E0308"),
        "the replayed rustc reads the edited asset: {v}"
    );
    assert!(
        !dir.join("crates/leaf/assets").exists(),
        "the assets never touch the checkout"
    );
    drop(adapter);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn typed_method_receivers_respect_local_shadowing() {
    let root = std::env::temp_dir().join(format!("sace_rs_receivers_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let repo = root.join("repo");
    write(&repo, "Cargo.toml", &package("method_receivers", ""));
    let path = "src/lib.rs";
    write(
        &repo,
        path,
        concat!(
            "struct Foo;\n",
            "struct Other;\n",
            "impl Foo { fn method(&self) {} }\n",
            "impl Other { fn method(&self) {} }\n",
            "fn argument(value: &Foo) { value.method(); }\n",
            "fn typed_local() { let value: &Other = &Other; value.method(); }\n",
            "fn shadowed(value: &Foo) { let value: &Other = &Other; value.method(); }\n",
            "fn restored(value: &Foo) { { let value: &Other = &Other; value.method(); } value.method(); }\n",
            "fn untyped(value: &Foo) { let value = &Other; value.method(); }\n",
            "fn matched(value: &Foo) { if let Some(value) = Some(&Other) { value.method(); } }\n",
            "trait HasMethod { fn method(&self); }\n",
            "fn generic<Foo: HasMethod>(value: &Foo) { value.method(); }\n",
        ),
    );

    let mut adapter = Adapter::spawn(&root);
    let snapshot = adapter.call("import_repo", json!({ "repo_root": repo }));
    let symbols = snapshot["symbols"].as_object().unwrap();
    let method = |parent: &str| {
        let parent_id = symbol(&snapshot, path, parent);
        symbols
            .iter()
            .find(|(_, method)| {
                method["parent_id"] == parent_id && method["display_name"] == "method"
            })
            .map(|(id, _)| id.as_str())
            .unwrap()
    };
    let foo = method("impl_Foo");
    let other = method("impl_Other");
    for (name, expected) in [
        ("argument", vec![foo]),
        ("typed_local", vec![other]),
        ("shadowed", vec![other]),
        ("restored", vec![foo, other]),
        ("untyped", vec![]),
        ("matched", vec![]),
        ("generic", vec![]),
    ] {
        let id = symbol(&snapshot, path, name);
        let refs = symbols[&id]["refs"].as_array().unwrap();
        let mut calls: Vec<_> = refs
            .iter()
            .filter(|edge| edge["kind"] == "Calls")
            .map(|edge| edge["to"].as_str().unwrap())
            .collect();
        calls.sort_unstable();
        let mut expected = expected;
        expected.sort_unstable();
        assert_eq!(calls, expected, "caller {name}: {refs:?}");
    }
    drop(adapter);
    fs::remove_dir_all(&root).unwrap();
}
