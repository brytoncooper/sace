//! The real `sace-mcp` binary over stdio (`--adapter markdown=builtin`, no sidecar): `stage_batch`
//! all-or-nothing staging and the `--tx-warn-threshold` soft tx-size advisory (issue #40).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn spawn(args: &[&str]) -> Self {
        // Raw canonical tools need an explicit non-`sgp` profile (`sgp` is the enforced default).
        let mut child = sace_host::command(env!("CARGO_BIN_EXE_sace-mcp"))
            .args(args)
            .args(["--tool-profile", "full"])
            .env_remove("SACE_MD_LINK_RATCHET")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn sace-mcp binary");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(line.trim()).expect("invalid jsonrpc response");
        assert_eq!(resp["id"], json!(id));
        assert!(resp.get("error").is_none(), "jsonrpc error: {resp}");
        resp["result"].clone()
    }

    fn tool(&mut self, name: &str, arguments: &Value) -> Value {
        let res = self.call(
            "tools/call",
            &json!({ "name": name, "arguments": arguments }),
        );
        let text = res["content"][0]["text"].as_str().expect("text content");
        serde_json::from_str(text).expect("tool response must be JSON")
    }

    fn body(&mut self, sid: &str) -> String {
        let r = self.tool("read_symbol", &json!({ "symbol_id": sid }));
        r["result"]["symbol"]["body"]
            .as_str()
            .unwrap_or_else(|| panic!("read_symbol {sid}: {r}"))
            .to_string()
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const GUIDE_MD: &str = "# Guide\n\nIntro.\n\n## Alpha\n\nText alpha.\n\n## Beta\n\nText beta.\n";

#[test]
fn stage_batch_over_stdio_is_atomic_and_tx_warn_threshold_flag_is_advisory_only() {
    let base = std::env::temp_dir().join(format!("sace-mcp-batch-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let proj = base.join("proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("guide.md"), GUIDE_MD).unwrap();
    let db = base.join("batch.sace.db");
    let mut c = McpClient::spawn(&[
        "--db",
        db.to_str().unwrap(),
        "--import",
        proj.to_str().unwrap(),
        "--adapter",
        "markdown=builtin",
        "--tx-warn-threshold",
        "2",
    ]);
    c.call(
        "initialize",
        &json!({ "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "batch", "version": "0" } }),
    );
    let tools = c.call("tools/list", &json!({}));
    assert!(tools.to_string().contains("\"stage_batch\""), "{tools}");

    let hash = sace_model::sha256_hex(b"guide.md");
    let alpha = format!("sym_md_{hash}__alpha");
    let beta = format!("sym_md_{hash}__beta");
    let (alpha, beta) = (alpha.as_str(), beta.as_str());
    let alpha_edit = c.body(alpha).replace("Text alpha.", "Text alpha, batched.");
    let beta_edit = c.body(beta).replace("Text beta.", "Text beta, batched.");

    // A failing op rolls the whole batch back and keeps the tx alive.
    let tx = c.tool("begin_tx", &json!({}))["result"]["tx_id"]
        .as_u64()
        .unwrap();
    let r = c.tool(
        "stage_batch",
        &json!({ "tx_id": tx, "ops": [
            { "op": "write_symbol", "symbol_id": alpha, "body": alpha_edit },
            { "op": "write_symbol", "symbol_id": format!("sym_md_{hash}__missing"), "body": "## Missing\n" },
        ] }),
    );
    assert_eq!(r["ok"], json!(false), "{r}");
    assert_eq!(r["result"]["op_index"], json!(1), "{r}");
    assert_eq!(r["result"]["tx_alive"], json!(true), "{r}");
    let staged = c.tool("read_symbol", &json!({ "symbol_id": alpha, "tx_id": tx }));
    assert!(
        staged["result"]["symbol"]["body"]
            .as_str()
            .is_some_and(|b| b.contains("Text alpha.")),
        "op #0 was rolled back: {staged}"
    );

    // The same tx then stages both sections in one batch: 2 staged items hit the threshold.
    let r = c.tool(
        "stage_batch",
        &json!({ "tx_id": tx, "ops": [
            { "op": "write_symbol", "symbol_id": alpha, "body": alpha_edit },
            { "op": "write_symbol", "symbol_id": beta, "body": beta_edit },
        ] }),
    );
    assert_eq!(r["ok"], json!(true), "{r}");
    assert_eq!(r["result"]["op_count"], json!(2), "{r}");
    let warnings = r["result"]["warnings"].as_array().expect("advisory");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("advisory threshold 2"),
        "{r}"
    );
    let done = c.tool("commit", &json!({ "tx_id": tx, "message": "batched" }));
    assert_eq!(
        done["ok"],
        json!(true),
        "advisory never blocks commit: {done}"
    );
    assert!(c.body(alpha).contains("Text alpha, batched."));
    assert!(c.body(beta).contains("Text beta, batched."));

    drop(c);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn tx_warn_threshold_rejects_a_non_integer() {
    let base = std::env::temp_dir().join(format!("sace-mcp-batch-bad-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let out = sace_host::command(env!("CARGO_BIN_EXE_sace-mcp"))
        .args([
            "--db",
            base.join("x.db").to_str().unwrap(),
            "--adapter",
            "markdown=builtin",
            "--tx-warn-threshold",
            "lots",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--tx-warn-threshold expects"));
    let _ = fs::remove_dir_all(&base);
}
