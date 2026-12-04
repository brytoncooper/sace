//! End-to-end stdio JSON-RPC 2.0 integration test for the usable `sace-mcp` local server binary
//! backed by persistent `SQLite` WAL storage and the real TypeScript 7 (`tsgo`) adapter.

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
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

impl McpClient {
    fn spawn(db_path: &Path, import_dir: &Path) -> Self {
        let adapter_js = workspace_root().join("adapters/ts/dist/index.js");
        Self::spawn_args(&[
            "--db",
            db_path.to_str().unwrap(),
            "--adapter-cmd",
            "node",
            "--adapter-arg",
            adapter_js.to_str().unwrap(),
            "--import",
            import_dir.to_str().unwrap(),
            "--cache-cap",
            "8",
            "--tool-profile",
            "full",
        ])
    }

    fn spawn_args(args: &[&str]) -> Self {
        let bin = env!("CARGO_BIN_EXE_sace-mcp");
        let mut child = sace_host::command(bin)
            .args(args)
            // Hermetic profile: only `--tool-profile` picks one (the default is `sgp`).
            .env_remove("SACE_TOOL_PROFILE")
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

    fn notify(&mut self, method: &str, params: &Value) {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        self.stdin.flush().unwrap();
    }

    /// The whole JSON-RPC response of one request (`result` or `error`).
    fn raw(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(line.trim()).expect("invalid jsonrpc response");
        assert_eq!(resp["id"], json!(id));
        resp
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        self.stdin.flush().unwrap();

        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(line.trim()).expect("invalid jsonrpc response");
        assert_eq!(resp["id"], json!(id));
        assert!(
            resp.get("error").is_none(),
            "unexpected jsonrpc error: {resp}"
        );
        resp["result"].clone()
    }

    fn call_tool(&mut self, name: &str, arguments: &Value) -> Value {
        let res = self.call(
            "tools/call",
            &json!({ "name": name, "arguments": arguments }),
        );
        let text = res["content"][0]["text"]
            .as_str()
            .expect("missing text content");
        serde_json::from_str(text).expect("tool response must be JSON")
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn live_sace_mcp_stdio_server_end_to_end_with_tsgo_and_sqlite_persistence() {
    // One test per process: the pid is unique among concurrent runs; stale dirs are cleared.
    let base = std::env::temp_dir().join(format!("sace-mcp-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let proj_dir = base.join("proj");
    let export_dir = base.join("export");
    let db_path = base.join("repo.sace.db");

    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(
        proj_dir.join("src/math.ts"),
        "export function add(a: number, b: number): number {\n  return a + b;\n}\n",
    )
    .unwrap();
    fs::write(proj_dir.join("README.txt"), "scaffold from --import\n").unwrap();
    fs::write(
        proj_dir.join("src/app.ts"),
        "import { add } from \"./math.js\";\nexport function run(): number {\n  return add(2, 3);\n}\n",
    )
    .unwrap();

    let (add_sym_id, committed_id) = {
        let mut client = McpClient::spawn(&db_path, &proj_dir);

        // 1. Standard MCP handshake + notification + ping + tools/list
        let init = client.call(
            "initialize",
            &json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "sace-e2e-test", "version": "0.1.0" }
            }),
        );
        assert_eq!(init["serverInfo"]["name"], "sace-mcp");

        client.notify("notifications/initialized", &json!({}));
        let ping = client.call("ping", &json!({}));
        assert_eq!(ping, json!({}));

        let tools = client.call("tools/list", &json!({}));
        let tool_list = tools["tools"].as_array().unwrap();
        assert!(
            tool_list.len() >= 27,
            "expected >= 27 SACE MCP tools, got {}",
            tool_list.len()
        );
        for name in [
            "export_git",
            "slice_pr",
            "sync_from_git",
            "create_container",
            "delete_container",
            "update_container_imports",
            "create_symbol",
            "run_tests",
        ] {
            assert!(
                tool_list.iter().any(|t| t["name"] == name),
                "missing MCP tool `{name}`"
            );
        }

        // The binary wires `--import` as the `run_tests` scaffolding root (copied, never mutated).
        let rt = client.call_tool(
            "run_tests",
            &json!({ "command": "sh", "args": ["-c", "cat README.txt && test -f src/math.ts"] }),
        );
        assert!(rt["ok"].as_bool().unwrap(), "{rt}");
        assert_eq!(rt["result"]["passed"], true, "{rt}");
        assert_eq!(rt["result"]["stdout"], "scaffold from --import\n", "{rt}");
        assert_eq!(rt["result"]["scaffold_files"], 1, "{rt}");

        // 2. Inspect HEAD, search & read symbol
        let head1 = client.call_tool("head", &json!({}));
        assert!(head1["ok"].as_bool().unwrap());
        let initial_commit = head1["result"]["commit_id"].as_str().unwrap().to_string();

        let search = client.call_tool("search_symbols", &json!({ "query": "add" }));
        assert!(search["ok"].as_bool().unwrap());
        let add_id = search["result"]["matches"][0]["symbol_id"]
            .as_str()
            .unwrap()
            .to_string();

        assert_batch_discovery(&mut client, &add_id);

        let read = client.call_tool("read_symbol", &json!({ "symbol_id": add_id }));
        assert!(read["ok"].as_bool().unwrap());
        assert!(
            read["result"]["symbol"]["body"]
                .as_str()
                .unwrap()
                .contains("return a + b;")
        );

        // 3. Open handle-only tx, edit via replace_in_symbol (validated by tsgo), commit
        let tx = client.call_tool("begin_tx", &json!({}));
        assert!(tx["ok"].as_bool().unwrap());
        let tx_id = tx["result"]["tx_id"].as_u64().unwrap();

        let edit = client.call_tool(
            "replace_in_symbol",
            &json!({
                "tx_id": tx_id,
                "symbol_id": add_id,
                "old": "return a + b;",
                "new": "return a + b + 0;"
            }),
        );
        assert!(edit["ok"].as_bool().unwrap(), "edit failed: {edit}");
        assert_eq!(
            edit["result"]["advisory_diagnostics"]
                .as_array()
                .unwrap()
                .len(),
            0,
            "tsgo should report zero errors on valid edit"
        );

        let commit = client.call_tool("commit", &json!({ "tx_id": tx_id }));
        assert!(commit["ok"].as_bool().unwrap(), "commit failed: {commit}");
        let new_commit = commit["result"]["commit_id"].as_str().unwrap().to_string();
        assert_ne!(new_commit, initial_commit);
        if std::env::var_os("SACE_AGENT_ID").is_none() {
            assert_eq!(
                commit["result"]["agent_id"], "sace-e2e-test",
                "the MCP initialize clientInfo.name authors the session's commits: {commit}"
            );
        }

        // 4. One-way deterministic export to disk & GC sweep
        let exp = client.call_tool(
            "export_git",
            &json!({ "out_dir": export_dir.to_str().unwrap() }),
        );
        assert!(exp["ok"].as_bool().unwrap(), "export_git failed: {exp}");
        let exported_math = fs::read_to_string(export_dir.join("src/math.ts")).unwrap();
        assert!(exported_math.contains("return a + b + 0;"));

        let gc = client.call_tool("gc_sweep", &json!({}));
        assert!(gc["ok"].as_bool().unwrap());
        assert_eq!(gc["result"]["active_txs"], 0);

        (add_id, new_commit)
    };

    // 5. Restart fresh server process on the same SQLite WAL DB and verify durability
    {
        // `--agent-id` forces the commit author (over clientInfo.name and SACE_AGENT_ID).
        let adapter_js = workspace_root().join("adapters/ts/dist/index.js");
        let mut client2 = McpClient::spawn_args(&[
            "--db",
            db_path.to_str().unwrap(),
            "--adapter-cmd",
            "node",
            "--adapter-arg",
            adapter_js.to_str().unwrap(),
            "--import",
            proj_dir.to_str().unwrap(),
            "--agent-id",
            "ci-bot",
            "--tool-profile",
            "full",
        ]);
        let _ = client2.call(
            "initialize",
            &json!({ "clientInfo": { "name": "overridden-client" } }),
        );
        let tx2 = client2.call_tool("begin_tx", &json!({}));
        assert_eq!(tx2["result"]["agent_id"], "ci-bot", "{tx2}");
        let tx2_id = tx2["result"]["tx_id"].as_u64().unwrap();
        assert!(
            client2.call_tool("abort", &json!({ "tx_id": tx2_id }))["ok"]
                .as_bool()
                .unwrap()
        );
        let head2 = client2.call_tool("head", &json!({}));
        assert!(head2["ok"].as_bool().unwrap());
        assert_eq!(
            head2["result"]["commit_id"].as_str().unwrap(),
            committed_id,
            "SQLite WAL store must persist committed HEAD across server restarts"
        );
        let read2 = client2.call_tool("read_symbol", &json!({ "symbol_id": add_sym_id }));
        assert!(
            read2["result"]["symbol"]["body"]
                .as_str()
                .unwrap()
                .contains("return a + b + 0;")
        );
    }

    let _ = fs::remove_dir_all(&base);
}

/// The real binary with repeatable `--adapter <lang>=<cmd>[,<arg>...]` routes: ONE server and ONE
/// DB over the TypeScript (comma form) and Python (JSON argv form) sidecars, with a
/// cross-language contract between them.
#[test]
fn polyglot_sace_mcp_binary_with_repeated_adapter_flags() {
    let base = std::env::temp_dir().join(format!("sace-mcp-poly-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let proj = base.join("proj");
    fs::create_dir_all(proj.join("web")).unwrap();
    fs::create_dir_all(proj.join("jobs")).unwrap();
    fs::write(
        proj.join("web/event.ts"),
        "export interface ClickEvent {\n  // @sace-contract ClickEvent producer\n  user_id: string;\n  x: number;\n  y: number;\n}\n",
    )
    .unwrap();
    fs::write(
        proj.join("jobs/ingest.py"),
        "from typing import TypedDict\n\n\n# @sace-contract ClickEvent consumer\nclass ClickEvent(TypedDict):\n    user_id: str\n    x: float\n    y: float\n",
    )
    .unwrap();
    let db = base.join("poly.sace.db");
    let root = workspace_root();
    let ts = format!(
        "typescript=node,{}",
        root.join("adapters/ts/dist/index.js").display()
    );
    let py = format!(
        "python={}",
        json!([
            if cfg!(windows) { "python" } else { "python3" },
            "-B",
            root.join("adapters/py/sace_adapter_py.py")
                .to_str()
                .unwrap()
        ])
    );
    let mut client = McpClient::spawn_args(&[
        "--db",
        db.to_str().unwrap(),
        "--import",
        proj.to_str().unwrap(),
        "--adapter",
        &ts,
        "--adapter",
        &py,
        "--tool-profile",
        "full",
    ]);
    client.call(
        "initialize",
        &json!({ "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "poly", "version": "0" } }),
    );

    let found = client.call_tool("search_symbols", &json!({ "query": "ClickEvent" }));
    let list = found["result"]["matches"].as_array().unwrap();
    let id_of = |kind: &str| {
        list.iter()
            .find(|m| m["kind"] == kind)
            .map(|m| m["symbol_id"].as_str().unwrap().to_string())
    };
    let ts_id = id_of("interface").expect("TS producer imported");
    let py_id = id_of("class").expect("Python consumer imported");

    let callers = client.call_tool("callers", &json!({ "symbol_id": ts_id }));
    assert!(
        callers["result"]["callers"].to_string().contains(&py_id),
        "callers(TS producer) must list the Python consumer: {callers}"
    );

    let hits = client.call_tool(
        "grep_graph",
        &json!({ "pattern": "@sace-contract ClickEvent" }),
    );
    assert_eq!(
        hits["result"]["hits"].as_array().unwrap().len(),
        2,
        "{hits}"
    );

    // Breaking the TS producer (x: number -> string) is rejected with a Python-anchored diagnostic.
    let tx = client.call_tool("begin_tx", &json!({}))["result"]["tx_id"]
        .as_u64()
        .unwrap();
    client.call_tool(
        "replace_in_symbol",
        &json!({ "tx_id": tx, "symbol_id": ts_id, "old": "x: number", "new": "x: string" }),
    );
    let res = client.call_tool("commit", &json!({ "tx_id": tx }));
    let text = res.to_string();
    assert_eq!(res["ok"], json!(false), "{text}");
    assert!(
        text.contains(&py_id) && text.contains("expects Float"),
        "cross-language break must be rejected via the binary: {text}"
    );
    drop(client);
    let _ = fs::remove_dir_all(&base);
}

fn assert_batch_discovery(client: &mut McpClient, add_id: &str) {
    let batch_search = client.call_tool(
        "search_symbols",
        &json!({ "queries": ["add", "ad", "run"] }),
    );
    assert_eq!(batch_search["ok"], true, "{batch_search}");
    let matches = batch_search["result"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["symbol_id"], add_id);
    assert_eq!(matches[1]["name"], "run");

    let batch_grep = client.call_tool(
        "grep_graph",
        &json!({ "patterns": ["return", "add(2, 3)"], "path_prefix": "src/app.ts" }),
    );
    assert_eq!(batch_grep["ok"], true, "{batch_grep}");
    let batch = &batch_grep["result"];
    let first = &batch["groups"][0]["hits"][0]["symbol_id"];
    assert_eq!(*first, batch["groups"][1]["hits"][0]["symbol_id"]);
    assert_eq!(batch["symbols"].as_object().unwrap().len(), 1);
    assert_eq!(
        batch["symbols"][first.as_str().unwrap()]["path"],
        "src/app.ts"
    );

    let batch_read = client.call_tool(
        "read_container",
        &json!({ "paths": ["src/math.ts", "src/app.ts"], "bodies": true }),
    );
    assert_eq!(batch_read["ok"], true, "{batch_read}");
    assert!(
        batch_read["result"]["containers"][1]["files"]["src/app.ts"]
            .as_str()
            .unwrap()
            .contains("return add(2, 3);")
    );
}

/// The binary's default profile is `sgp`, enforced at the stdio boundary: `tools/list` shows
/// only `sgp`, raw `tools/call` is refused, `sgp` pipelines run, and `--tool-profile core` stays
/// the explicit escape hatch.
#[test]
fn default_stdio_profile_is_sgp_only_and_core_is_an_explicit_escape_hatch() {
    let base = std::env::temp_dir().join(format!("sace-mcp-sgp-only-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("repo");
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::write(repo.join("docs/guide.md"), "# Guide\n\nHello.\n").unwrap();
    let db = base.join("graph.db");
    let args = [
        "--db",
        db.to_str().unwrap(),
        "--adapter",
        "markdown=builtin",
        "--import",
        repo.to_str().unwrap(),
    ];
    let mut client = McpClient::spawn_args(&args);
    let init = client.call("initialize", &json!({}));
    assert!(init["instructions"].as_str().unwrap().contains("`sgp`"));
    let listed = client.call("tools/list", &json!({}));
    let names: Vec<_> = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].clone())
        .collect();
    assert_eq!(names, [json!("sgp")], "{listed}");
    for (tool, arguments) in [
        ("head", json!({})),
        ("read_container", json!({ "path": "docs/guide.md" })),
        (
            "write_file",
            json!({ "tx_id": 1, "path": "x.md", "content": "x" }),
        ),
    ] {
        let refused = client.raw(
            "tools/call",
            &json!({ "name": tool, "arguments": arguments }),
        );
        assert_eq!(refused["error"]["code"], -32003, "{refused}");
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&format!(
                    "tool `{tool}` is disabled under the `sgp` profile"
                )),
            "{refused}"
        );
    }
    let ran = client.call_tool(
        "sgp",
        &json!({ "steps": [
            { "op": "head" },
            { "op": "list", "prefix": "docs/" },
            { "op": "write_file", "path": "docs/new.md", "content": "# New\n" },
            { "op": "preview" },
            { "op": "commit", "message": "Add new doc over sgp" },
        ] }),
    );
    assert_eq!(ran["ok"], true, "{ran}");
    assert!(
        ran["result"]["steps"][4]["result"]["commit_id"].is_string(),
        "{ran}"
    );
    assert_eq!(ran["result"]["tx_alive"], false, "{ran}");
    drop(client);

    // The explicit escape hatch: canonical tools are listed and callable again.
    let mut core = McpClient::spawn_args(&[&args[..], &["--tool-profile", "core"]].concat());
    core.call("initialize", &json!({}));
    let head = core.call_tool("head", &json!({}));
    assert_eq!(head["ok"], true, "{head}");
    drop(core);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn graph_stdio_profile_reads_cross_file_neighbors() {
    let base = std::env::temp_dir().join(format!("sace-mcp-graph-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("src/math.ts"),
        "export function add(): number { return 1; }\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/app.ts"),
        "import { add } from \"./math.js\";\nexport function run(): number { return add(); }\n",
    )
    .unwrap();
    let db_path = base.join("graph.db");
    let adapter_js = workspace_root().join("adapters/ts/dist/index.js");
    let mut client = McpClient::spawn_args(&[
        "--db",
        db_path.to_str().unwrap(),
        "--adapter-cmd",
        "node",
        "--adapter-arg",
        adapter_js.to_str().unwrap(),
        "--import",
        repo.to_str().unwrap(),
        "--tool-profile",
        "graph",
    ]);
    let init = client.call("initialize", &json!({}));
    assert!(
        init["instructions"]
            .as_str()
            .unwrap()
            .contains("read_neighborhood")
    );
    let reply = client.call("tools/list", &json!({}));
    let tools = reply["tools"].as_array().unwrap();
    for name in [
        "search_symbols",
        "grep_graph",
        "callers",
        "read_symbol",
        "read_symbols",
        "read_neighborhood",
        "run_tests",
    ] {
        assert!(tools.iter().any(|t| t["name"] == name), "{name}: {reply}");
    }
    for name in [
        "read_container",
        "list_containers",
        "export_git",
        "gc_sweep",
    ] {
        assert!(!tools.iter().any(|t| t["name"] == name), "{name}: {reply}");
    }

    let found = client.call_tool("search_symbols", &json!({ "query": "run" }));
    let id = &found["result"]["matches"][0]["symbol_id"];
    assert!(id.is_string(), "{found}");
    let read = client.call_tool(
        "read_neighborhood",
        &json!({ "symbol_ids": [id], "dep_depth": 1 }),
    );
    assert_eq!(read["ok"], true, "{read}");
    assert_eq!(read["result"]["targets"][0]["symbol_id"], *id);
    let neighbors = read["result"]["neighbors"].as_array().unwrap();
    let add = neighbors
        .iter()
        .find(|symbol| symbol["display_name"] == "add")
        .unwrap();
    assert_eq!(add["dependency_hop"], 1, "{read}");
    assert!(add.get("body").is_none(), "{read}");
    drop(client);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn apply_edits_over_stdio_runs_tests_against_the_staged_revision() {
    let base = std::env::temp_dir().join(format!("sace-mcp-apply-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let proj = base.join("proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("demo.py"), "def answer():\n    return 1\n").unwrap();
    let db = base.join("repo.db");
    let root = workspace_root();
    let python = if cfg!(windows) { "python" } else { "python3" };
    let adapter = format!(
        "python={}",
        json!([python, "-B", root.join("adapters/py/sace_adapter_py.py")]),
    );
    let mut client = McpClient::spawn_args(&[
        "--db",
        db.to_str().unwrap(),
        "--import",
        proj.to_str().unwrap(),
        "--adapter",
        &adapter,
        "--tool-profile",
        "core",
    ]);
    client.call(
        "initialize",
        &json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "stdio-apply", "version": "1" },
        }),
    );
    let tools = client.call("tools/list", &json!({}));
    assert!(
        tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "apply_edits")
    );
    let found = client.call_tool("search_symbols", &json!({ "query": "answer" }));
    let sid = &found["result"]["matches"][0]["symbol_id"];
    let op =
        json!({ "op": "write_symbol", "symbol_id": sid, "body": "def answer():\n    return 2\n" });
    let failed = client.call_tool("apply_edits", &json!({
        "ops": [op],
        "test": { "command": python, "args": ["-B", "-c", "from demo import answer; assert answer() == 1"], "projection": "delta" },
    }));
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["result"]["test"]["passed"], false);
    assert_eq!(failed["result"]["tx_alive"], false);
    let read = client.call_tool("read_symbol", &json!({ "symbol_id": sid }));
    assert!(
        read["result"]["symbol"]["body"]
            .as_str()
            .unwrap()
            .contains("return 1")
    );
    let result = client.call_tool("apply_edits", &json!({
        "ops": [op],
        "message": "checked answer",
        "test": { "command": python, "args": ["-B", "-c", "from demo import answer; assert answer() == 2"], "projection": "delta" },
    }));
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["test"]["passed"], true);
    assert_eq!(result["result"]["message"], "checked answer");
    assert_eq!(result["result"]["agent_id"], "stdio-apply");
    drop(client);
    fs::remove_dir_all(base).unwrap();
}
