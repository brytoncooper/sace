use sace_server::registry::{RegistryConfig, RepoHandle, RepoRegistry};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const APP: &str =
    "def target():\r\n    return 41\r\n\r\n\r\ndef untouched():\r\n    return target() + 1\r\n";

const README: &[u8] = b"# Layout fixture\r\n\r\nA checkout with Windows line endings.\r\n";
const CONFIG: &[u8] = b"[project]\r\nname = \"layout-fixture\"\r\nversion = \"1.0.0\"\r\n";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::unwrap_used)]
fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .args(["-c", "color.ui=false", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[allow(clippy::panic, clippy::unwrap_used)]
fn mcp(repo: &RepoHandle, name: &str, arguments: Value) -> Value {
    let mut request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name },
    });
    request["params"]["arguments"] = arguments;
    let (response, _, _) =
        repo.mcp()
            .dispatch_runtime_rpc(repo.adapter().as_ref(), "crlf-corpus", &request);
    let response = response.unwrap();
    let content = response
        .pointer("/result/content/0/text")
        .unwrap_or_else(|| {
            panic!("{name}: {response}");
        });
    let envelope: Value = serde_json::from_str(content.as_str().unwrap()).unwrap();
    assert_eq!(envelope["ok"], true, "{name}: {envelope}");
    envelope["result"].clone()
}

#[test]
fn crlf_checkout_import_edit_and_surgical_export() {
    let fixture =
        Fixture(std::env::temp_dir().join(format!("sace-layout-crlf-{}", std::process::id())));
    let checkout = fixture.0.join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let checkout = checkout.canonicalize().unwrap();
    git(&checkout, &["init", "-q"]);
    git(&checkout, &["config", "core.autocrlf", "true"]);
    git(&checkout, &["config", "user.name", "SACE Test"]);
    git(&checkout, &["config", "user.email", "sace@example.invalid"]);
    fs::write(checkout.join("app.py"), APP).unwrap();
    fs::write(checkout.join("README.md"), README).unwrap();
    fs::write(checkout.join("pyproject.toml"), CONFIG).unwrap();
    git(&checkout, &["add", "app.py", "README.md", "pyproject.toml"]);
    git(
        &checkout,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "fixture"],
    );
    assert!(git(&checkout, &["status", "--porcelain=v1"]).is_empty());
    assert_eq!(fs::read(checkout.join("app.py")).unwrap(), APP.as_bytes());

    let mut config = RegistryConfig::new(fixture.0.join("data"));
    config.compiler.max_workers = 1;
    let registry = RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
    let adapter =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/py/sace_adapter_py.py");
    registry
        .import_repo_with_adapters(
            "fixture",
            &checkout,
            "seed",
            vec![
                (
                    "python".to_owned(),
                    vec![
                        if cfg!(windows) { "python" } else { "python3" }.to_owned(),
                        "-B".to_owned(),
                        adapter.to_string_lossy().into_owned(),
                    ],
                ),
                ("markdown".to_owned(), vec!["builtin".to_owned()]),
                ("config".to_owned(), vec!["builtin".to_owned()]),
            ],
        )
        .unwrap();
    let repo = registry.open_or_get("fixture").unwrap();
    let base = mcp(&repo, "head", json!({}))["commit_id"].clone();
    let outline = mcp(&repo, "read_container", json!({ "path": "app.py" }));
    let symbols = outline["outline"].as_array().unwrap();
    let symbol_id = |name: &str| {
        symbols
            .iter()
            .find(|symbol| symbol["name"] == name)
            .unwrap()["symbol_id"]
            .clone()
    };
    let target = symbol_id("target");
    let untouched = json!({ "symbol_id": symbol_id("untouched") });
    let before = mcp(&repo, "read_symbol", untouched.clone())["symbol"]["body"].clone();
    assert!(before.as_str().unwrap().contains("return target() + 1"));
    let tx = mcp(&repo, "begin_tx", json!({}))["tx_id"].clone();
    mcp(
        &repo,
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": target, "old": "return 41", "new": "return 42" }),
    );
    mcp(
        &repo,
        "commit",
        json!({ "tx_id": tx, "message": "Edit target" }),
    );
    assert_eq!(
        mcp(&repo, "read_symbol", untouched)["symbol"]["body"],
        before
    );
    mcp(
        &repo,
        "export_git",
        json!({ "out_dir": checkout, "base_ref": base, "surgical": true }),
    );

    let expected = APP.replace("return 41", "return 42");
    assert_eq!(
        fs::read(checkout.join("app.py")).unwrap(),
        expected.as_bytes()
    );
    assert_eq!(fs::read(checkout.join("README.md")).unwrap(), README);
    assert_eq!(fs::read(checkout.join("pyproject.toml")).unwrap(), CONFIG);
    assert_eq!(
        git(&checkout, &["status", "--porcelain=v1"]),
        b" M app.py\n"
    );
    let diff = git(
        &checkout,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-indent-heuristic",
            "-U0",
            "--",
            "app.py",
        ],
    );
    let diff = String::from_utf8(diff).unwrap();
    let hunk = diff
        .lines()
        .position(|line| line.starts_with("@@"))
        .unwrap();
    let offset = diff
        .split_inclusive('\n')
        .take(hunk)
        .map(str::len)
        .sum::<usize>();
    assert_eq!(
        &diff.as_bytes()[offset..],
        b"@@ -2 +2 @@ def target():\n-    return 41\n+    return 42\n"
    );
}
