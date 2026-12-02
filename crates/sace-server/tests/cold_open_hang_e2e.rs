#![allow(clippy::unwrap_used)]

use axum::Router;
use axum::body::Body;
use http::{Request, Response, StatusCode};
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::{AppState, ServerConfig, auth, build_router, metrics};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;
use tower::ServiceExt as _;

const ADAPTER: &str = r"
import json
import sys
import time

with open(sys.argv[1], 'a', encoding='utf-8') as log:
    log.write('started\n')
time.sleep(0.4)
for line in sys.stdin:
    request = json.loads(line)
    print(json.dumps({'id': request['id'], 'ok': True, 'result': []}), flush=True)
";

struct Fixture {
    dir: PathBuf,
    startups: PathBuf,
    registry: Arc<RepoRegistry>,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sace-cold-open-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let startups = dir.join("startups");
        let mut config = RegistryConfig::new(dir.clone());
        config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
        let adapter = vec![
            "python3".to_string(),
            "-u".to_string(),
            "-c".to_string(),
            ADAPTER.to_string(),
            startups.to_str().unwrap().to_string(),
        ];
        let repos = [
            ("repo-a", vec![("python".to_string(), adapter)]),
            ("repo-b", vec![]),
        ];
        for (id, adapters) in repos {
            let entry = registry.new_entry(id, None, adapters).unwrap();
            registry.register_repo(entry).unwrap();
        }
        Self {
            dir,
            startups,
            registry: Arc::new(registry),
        }
    }

    fn router(&self) -> (Router, String) {
        let auth = Arc::new(auth::TokenStore::new());
        let token = auth
            .mint_token(
                "reader",
                auth::Role::Read,
                vec![auth::ALL_REPOS.to_string()],
            )
            .unwrap()
            .token;
        let state = AppState::new(
            ServerConfig {
                data_dir: self.dir.clone(),
                ..ServerConfig::default()
            },
            auth,
            Arc::clone(&self.registry),
            Arc::new(metrics::ServerMetrics::new()),
        );
        (build_router(state), token)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for id in ["repo-a", "repo-b"] {
            let _ = self.registry.unregister_repo(id);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn concurrent_cold_open_starts_one_adapter_pool() {
    let fixture = Fixture::new();
    let start = Barrier::new(8);
    let handles = thread::scope(|scope| {
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    fixture.registry.open_or_get("repo-a").unwrap()
                })
            })
            .collect();
        tasks
            .into_iter()
            .map(|task| task.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(
        handles
            .iter()
            .all(|handle| Arc::ptr_eq(handle, &handles[0]))
    );
    // A single pool starts one guard, one fast slot, and the one configured worker.
    let startups = fs::read_to_string(&fixture.startups).unwrap();
    assert_eq!(startups.lines().count(), 3);
}

async fn initialize(router: Router, repo: &str, token: &str) -> Response<Body> {
    let message = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-03-26", "capabilities": {} },
    });
    router
        .oneshot(
            Request::post(format!("/v1/repos/{repo}/mcp"))
                .header("authorization", format!("Bearer {token}"))
                .header("accept", "application/json")
                .header("content-type", "application/json")
                .body(Body::from(message.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_cold_open_leaves_tokio_workers_available_for_another_repo() {
    let fixture = Fixture::new();
    let (router, token) = fixture.router();
    // Ensure both request tasks are on separate workers before starting either request.
    let start = Arc::new(Barrier::new(3));
    let slow: Vec<_> = (0..2)
        .map(|_| {
            let (router, token, start) = (router.clone(), token.clone(), Arc::clone(&start));
            tokio::spawn(async move {
                start.wait();
                initialize(router, "repo-a", &token).await.status()
            })
        })
        .collect();

    start.wait();
    for _ in 0..500 {
        if fixture.startups.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(fixture.startups.exists(), "slow adapter never started");

    // The test thread's deadline still runs if all Tokio workers are blocked.
    let (completed, result) = std::sync::mpsc::sync_channel(1);
    let fast = tokio::spawn(async move {
        let status = initialize(router, "repo-b", &token).await.status();
        let _ = completed.send(status);
    });
    let status = result.recv_timeout(Duration::from_millis(200));
    for request in slow {
        assert_eq!(request.await.unwrap(), StatusCode::OK);
    }
    fast.await.unwrap();
    assert_eq!(status.unwrap(), StatusCode::OK);
}
