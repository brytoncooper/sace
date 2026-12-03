#![allow(clippy::unwrap_used)]

mod corpus {
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;

    use axum::{Router, body::Body};
    use http::{HeaderMap, Request, StatusCode};
    use http_body_util::BodyExt as _;
    use sace_server::auth::{Role, TokenStore};
    use sace_server::metrics::ServerMetrics;
    use sace_server::registry::{RegistryConfig, RepoRegistry};
    use sace_server::{AppState, ServerConfig, build_router};
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn output(command: &mut Command) -> Vec<u8> {
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{command:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    }

    fn git(root: &Path, args: &[&str]) -> Vec<u8> {
        output(
            Command::new("git")
                .current_dir(root)
                .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
                .args(args),
        )
    }

    struct Mcp {
        router: Router,
        token: String,
        session: Option<http::HeaderValue>,
    }

    impl Mcp {
        async fn post(&self, request: Value) -> (HeaderMap, Value) {
            let mut builder = Request::post("/v1/repos/corpus/mcp")
                .header("accept", "application/json")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", self.token));
            if let Some(session) = &self.session {
                builder = builder.header("mcp-session-id", session);
            }
            let response = self
                .router
                .clone()
                .oneshot(builder.body(Body::from(request.to_string())).unwrap())
                .await
                .unwrap();
            let (parts, body) = response.into_parts();
            let bytes = body.collect().await.unwrap().to_bytes();
            assert_eq!(parts.status, StatusCode::OK, "{bytes:?}");
            (parts.headers, serde_json::from_slice(&bytes).unwrap())
        }

        async fn call(&self, name: &str, args: Value) -> Value {
            let (_, reply) = self
                .post(json!({
                    "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": {"name": name, "arguments": args}
                }))
                .await;
            assert!(reply.get("error").is_none(), "{name}: {reply}");
            let payload: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(payload["ok"], true, "{name}: {payload}");
            payload["result"].clone()
        }
    }

    fn has_ts_checker_on_path() -> bool {
        ["tsgo", "tsc"]
            .into_iter()
            .any(|bin| sace_host::resolve_program(bin, None).is_some())
    }

    async fn round_trip_with_adapter(
        label: &str,
        adapter_spec: &str,
        fixtures: &[(&str, &str)],
        target: &str,
        old: &str,
        new: &str,
    ) {
        let shared_node_modules =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/ts/node_modules");
        if adapter_spec == "typescript=builtin"
            && !has_ts_checker_on_path()
            && !shared_node_modules.is_dir()
        {
            eprintln!(
                "skipping {label}: neither tsgo/tsc on PATH nor {}",
                shared_node_modules.display()
            );
            return;
        }
        let scratch = Scratch(
            std::env::temp_dir().join(format!("sace-layout-{label}-{}", std::process::id())),
        );
        let root = scratch.0.join("repo");
        let data = scratch.0.join("data");
        for &(path, bytes) in fixtures {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        git(&root, &["init", "-q"]);
        if adapter_spec == "typescript=builtin"
            && !has_ts_checker_on_path()
            && shared_node_modules.is_dir()
        {
            let exclude = root.join(".git/info/exclude");
            let mut body = fs::read_to_string(&exclude).unwrap_or_default();
            body.push_str("\nnode_modules/\n");
            fs::write(&exclude, body).unwrap();
            sace_host::link_any(&shared_node_modules, &root.join("node_modules")).unwrap();
        }
        git(&root, &["add", "--all"]);
        git(
            &root,
            &[
                "-c",
                "user.name=Corpus",
                "-c",
                "user.email=corpus@example.test",
                "commit",
                "-qm",
                "seed",
            ],
        );

        let original = fixtures.iter().find(|(path, _)| *path == target).unwrap().1;
        assert_eq!(original.matches(old).count(), 1);
        let expected = original.replacen(old, new, 1);
        let diff_args = ["diff", "--no-ext-diff", "--no-textconv", "--binary", "HEAD"];
        fs::write(root.join(target), &expected).unwrap();
        let expected_diff = git(&root, &diff_args);
        assert!(!expected_diff.is_empty());
        fs::write(root.join(target), original).unwrap();

        let registered: Value = serde_json::from_slice(&output(
            Command::new(env!("CARGO_BIN_EXE_sace-server"))
                .args(["repo", "register", "--id", "corpus", "--data-dir"])
                .arg(&data)
                .arg("--root")
                .arg(&root)
                .arg("--import")
                .arg("--adapter")
                .arg(adapter_spec),
        ))
        .unwrap();
        let base = registered["imported_commit_id"].as_str().unwrap();
        let mut config = RegistryConfig::new(data.clone());
        config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
        let auth = Arc::new(TokenStore::new());
        let token = auth
            .mint_token("corpus", Role::Admin, vec!["corpus".to_owned()])
            .unwrap()
            .token;
        let state = AppState::new(
            ServerConfig {
                data_dir: data,
                ..ServerConfig::default()
            },
            auth,
            Arc::new(registry),
            Arc::new(ServerMetrics::new()),
        );
        let mut mcp = Mcp {
            router: build_router(state),
            token,
            session: None,
        };
        let (headers, _) = mcp
            .post(json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                           "clientInfo": {"name": "layout-corpus", "version": "1"}}
            }))
            .await;
        mcp.session = Some(headers["mcp-session-id"].clone());

        let outline = mcp.call("read_container", json!({"path": target})).await;
        assert_eq!(outline["language"], "typescript", "{outline}");
        let mut symbol = None;
        for member in outline["outline"].as_array().unwrap() {
            let id = member["symbol_id"].as_str().unwrap();
            let read = mcp.call("read_symbol", json!({"symbol_id": id})).await;
            if read["symbol"]["body"].as_str().unwrap().contains(old) {
                assert!(symbol.replace(id).is_none(), "{outline}");
            }
        }
        let tx = mcp.call("begin_tx", json!({})).await["tx_id"]
            .as_u64()
            .unwrap();
        mcp.call(
            "replace_in_symbol",
            json!({"tx_id": tx, "symbol_id": symbol.unwrap(), "old": old, "new": new}),
        )
        .await;
        let preview = mcp.call("preview_tx", json!({"tx_id": tx})).await;
        assert_eq!(preview["would_commit"], true, "{preview}");
        mcp.call("commit", json!({"tx_id": tx, "message": "Update fixture"}))
            .await;
        let export = mcp
            .call(
                "export_git",
                json!({"out_dir": root, "base_ref": base, "surgical": true}),
            )
            .await;
        assert_eq!(export["files_written"], json!([target]), "{export}");
        if adapter_spec == "typescript=builtin" {
            // Built-in Oxc stores lossless trivia symbols, so full projection is already
            // byte-exact when surgical substring splicing cannot disambiguate whitespace trivia.
            assert!(
                export["spliced"] == json!([target])
                    || export["full_projection"] == json!([target]),
                "{export}"
            );
        } else {
            assert_eq!(export["spliced"], json!([target]), "{export}");
        }
        assert_eq!(git(&root, &diff_args), expected_diff);
        assert_eq!(
            git(
                &root,
                &["status", "--porcelain=v1", "--untracked-files=all"]
            ),
            format!(" M {target}\n").as_bytes()
        );
        for &(path, original) in fixtures {
            let bytes = if path == target {
                expected.as_str()
            } else {
                original
            };
            assert_eq!(
                fs::read(root.join(path)).unwrap(),
                bytes.as_bytes(),
                "{path}"
            );
        }
    }

    async fn round_trip_stdio(
        label: &str,
        fixtures: &[(&str, &str)],
        target: &str,
        old: &str,
        new: &str,
    ) {
        let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/ts/dist/index.js");
        if !adapter.is_file() {
            eprintln!(
                "skipping {label}: TypeScript adapter not built at {}",
                adapter.display()
            );
            return;
        }
        round_trip_with_adapter(
            label,
            &format!("typescript=node,{}", adapter.display()),
            fixtures,
            target,
            old,
            new,
        )
        .await;
    }

    const NESTED_TARGET: &str = "frontend/libs/a/src/math.ts";
    const NESTED_FIXTURES: &[(&str, &str)] = &[
        (
            "frontend/tsconfig.base.json",
            r#"{"compilerOptions":{"strict":true,"paths":{"@test/shim":["./tools/test-shim.d.ts"]}}}"#,
        ),
        (
            "frontend/tools/test-shim.d.ts",
            "export declare function identity(value: number): number;\n",
        ),
        (
            "frontend/libs/a/tsconfig.json",
            r#"{"extends":"../../tsconfig.base.json","include":["src"]}"#,
        ),
        (
            NESTED_TARGET,
            "import { identity } from '@test/shim';\n\nexport function total(): number {\n    return identity(2);\n}\n",
        ),
        (
            "frontend/libs/a/src/caller.ts",
            "import { total } from './math';\n\nexport function doubleTotal(): number {\n    return total() * 2;\n}\n",
        ),
    ];

    const MIXED_TARGET: &str = "packages/web/src/value.ts";
    const MIXED_FIXTURES: &[(&str, &str)] = &[
        (
            "packages/web/tsconfig.json",
            r#"{"compilerOptions":{"strict":true,"jsx":"preserve"},"include":["src"]}"#,
        ),
        (
            MIXED_TARGET,
            "export function value(): number {\n    return 2;\n}\n",
        ),
        (
            "packages/web/src/View.tsx",
            "import { value } from './value';\n\nexport function View() {\n    return <>{value()}</>;\n}\n",
        ),
        (
            "packages/legacy/tsconfig.json",
            r#"{"compilerOptions":{"allowJs":true,"checkJs":true,"jsx":"preserve"},"include":["src"]}"#,
        ),
        (
            "packages/legacy/src/label.js",
            "export function label() {\n    return 'legacy';\n}\n",
        ),
        (
            "packages/legacy/src/View.jsx",
            "import { label } from './label';\n\nexport function LegacyView() {\n    return <>{label()}</>;\n}\n",
        ),
    ];

    #[tokio::test]
    async fn nested_typescript_project_resolves_test_shim_builtin() {
        round_trip_with_adapter(
            "nested-builtin",
            "typescript=builtin",
            NESTED_FIXTURES,
            NESTED_TARGET,
            "identity(2)",
            "identity(7)",
        )
        .await;
    }

    #[tokio::test]
    async fn mixed_projects_keep_javascript_and_jsx_byte_exact_builtin() {
        round_trip_with_adapter(
            "mixed-builtin",
            "typescript=builtin",
            MIXED_FIXTURES,
            MIXED_TARGET,
            "return 2;",
            "return 7;",
        )
        .await;
    }

    #[tokio::test]
    async fn nested_typescript_project_resolves_test_shim() {
        round_trip_stdio(
            "nested",
            NESTED_FIXTURES,
            NESTED_TARGET,
            "identity(2)",
            "identity(7)",
        )
        .await;
    }

    #[tokio::test]
    async fn mixed_projects_keep_javascript_and_jsx_byte_exact() {
        round_trip_stdio(
            "mixed",
            MIXED_FIXTURES,
            MIXED_TARGET,
            "return 2;",
            "return 7;",
        )
        .await;
    }
}
