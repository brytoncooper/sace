//! Round-trip coverage for independent Cargo workspaces with a parent path dependency.

#![allow(clippy::unwrap_used)]

use sace_mcp::{McpServer, ToolRequest, ToolResponse};
use sace_server::registry::{RepoHandle, RepoRegistry};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const APP: &str = "nested/app/src/lib.rs";
const ORIGINAL: &str = "// Preserve this header.\n\npub fn estimate() -> u32 {\n    shared::base() + 1\n}\n\npub fn untouched() -> u32 {\n    estimate() + shared::base()\n}\n";

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn write(repo: &Path, path: &str, source: &str) {
    let file = repo.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, source).unwrap();
}

fn fixture(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q", "-b", "main"]);
    for (key, value) in [
        ("user.name", "SACE Test"),
        ("user.email", "sace-test@localhost"),
        ("commit.gpgsign", "false"),
        ("core.hooksPath", "/dev/null"),
        ("core.autocrlf", "false"),
    ] {
        git(repo, &["config", key, value]);
    }
    write(
        repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/shared\"]\nexclude = [\"nested\"]\nresolver = \"2\"\n",
    );
    write(
        repo,
        "crates/shared/Cargo.toml",
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo,
        "crates/shared/src/lib.rs",
        "pub fn base() -> u32 {\n    40\n}\n",
    );
    write(
        repo,
        "nested/Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
    );
    write(
        repo,
        "nested/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = { path = \"../../crates/shared\" }\n",
    );
    write(repo, APP, ORIGINAL);
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "Import fixture"]);
}

fn tool(server: &mut McpServer, repo: &RepoHandle, name: &str, params: Value) -> ToolResponse {
    repo.mcp().with_writer_store(|store| {
        server.handle(
            store,
            repo.adapter().as_ref(),
            &ToolRequest {
                session_id: "nested-cargo".into(),
                tool: name.into(),
                params,
            },
        )
    })
}

fn ok(server: &mut McpServer, repo: &RepoHandle, name: &str, params: Value) -> Value {
    let response = tool(server, repo, name, params);
    assert!(response.ok, "{name}: {}", response.result);
    response.result
}

fn stage(server: &mut McpServer, repo: &RepoHandle, symbol: &str, old: &str, new: &str) -> Value {
    let tx = ok(server, repo, "begin_tx", json!({}))["tx_id"].clone();
    ok(
        server,
        repo,
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": symbol, "old": old, "new": new }),
    );
    tx
}

#[test]
fn nested_cargo_path_dependency_round_trip() {
    let adapter = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../adapters/rs/target/debug")
        .join(format!("sace-adapter-rs{}", std::env::consts::EXE_SUFFIX));
    if !adapter.is_file() {
        eprintln!(
            "Skipping nested Cargo corpus test: build {}",
            adapter.display()
        );
        return;
    }
    let scratch = std::env::temp_dir().join(format!("sace-layout-cargo-{}", std::process::id()));
    fs::create_dir(&scratch).unwrap();
    let scratch = Scratch(scratch);
    let root = scratch.0.join("repo");
    fixture(&root);

    let registry = RepoRegistry::open_at(scratch.0.join("data")).unwrap();
    let imported = registry
        .import_repo_with_adapters(
            "nested-cargo",
            &root,
            "corpus",
            vec![
                (
                    "rust".into(),
                    vec![adapter.canonicalize().unwrap().to_str().unwrap().into()],
                ),
                ("config".into(), vec!["builtin".into()]),
            ],
        )
        .unwrap();
    let repo = registry.open_or_get("nested-cargo").unwrap();
    let mut server = McpServer::new(2, 10).with_repo_root(root.clone());
    let symbols = ok(
        &mut server,
        &repo,
        "search_symbols",
        json!({"query": "estimate"}),
    );
    let symbol = symbols["matches"][0]["symbol_id"].as_str().unwrap();
    assert_eq!(symbols["matches"][0]["path"], APP);

    let tx = stage(
        &mut server,
        &repo,
        symbol,
        "shared::base() + 1",
        "shared::base() + 2",
    );
    let committed = ok(&mut server, &repo, "commit", json!({"tx_id": tx}));
    let tx = stage(
        &mut server,
        &repo,
        symbol,
        "shared::base() + 2",
        "shared::base().to_string()",
    );
    let rejected = tool(&mut server, &repo, "commit", json!({"tx_id": tx}));
    assert!(!rejected.ok, "broken type edit committed");
    assert!(
        rejected.result.to_string().contains("mismatched types"),
        "{}",
        rejected.result
    );
    assert_eq!(
        ok(&mut server, &repo, "head", json!({}))["commit_id"],
        committed["commit_id"]
    );
    assert!(git(&root, &["status", "--porcelain", "--untracked-files=all"]).is_empty());

    // Ask Git for the exact expected patch using a one-line edit to the original fixture.
    write(
        &root,
        APP,
        &ORIGINAL.replace("shared::base() + 1", "shared::base() + 2"),
    );
    let diff_args = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--full-index",
        "HEAD",
    ];
    let expected = git(&root, &diff_args);
    assert!(!expected.is_empty());
    write(&root, APP, ORIGINAL);

    let export = ok(
        &mut server,
        &repo,
        "export_git",
        json!({"out_dir": root, "surgical": true, "base_ref": imported.commit_id}),
    );
    assert_eq!(export["files_written"], json!([APP]));
    assert_eq!(export["spliced"], json!([APP]));
    assert_eq!(git(&root, &diff_args), expected);
    assert_eq!(
        git(&root, &["status", "--porcelain", "--untracked-files=all"]),
        format!(" M {APP}\n").into_bytes()
    );
}
