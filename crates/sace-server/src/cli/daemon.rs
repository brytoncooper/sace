use crate::auth::{Role, TokenStore};
use crate::proxy::{HttpMcpClient, ProxyConfig};
use serde_json::Value;
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const BIND: &str = "127.0.0.1:8442";

pub(super) fn local_client(token: String, repo: Option<&str>) -> super::Result<HttpMcpClient> {
    let path = repo.map_or_else(
        || "/v1/repos".into(),
        |repo| format!("/v1/repos/{repo}/mcp"),
    );
    Ok(HttpMcpClient::try_from(ProxyConfig {
        endpoint_url: format!("http://{}{path}", bind()?),
        bearer_token: token,
        ca_pem: None,
        max_retries: 0,
    })?)
}

pub(super) fn lock(home: &Path) -> super::Result<File> {
    fs::create_dir_all(home)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("control.lock"))?;
    file.lock()?;
    Ok(file)
}

pub(super) async fn request(
    client: &HttpMcpClient,
    path: &str,
    body: Option<&Value>,
) -> super::Result<Value> {
    let (status, response) = client.request_json(path, body).await?;
    if !status.is_success() {
        let message = response
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("request failed");
        return Err(format!("{status}: {message}").into());
    }
    Ok(response)
}

pub(super) fn read_admin_token(home: &Path) -> super::Result<String> {
    match fs::read_to_string(home.join("local-admin.token")) {
        Ok(token) => Ok(token),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err("not connected to SACE — run `sace up` in this repository first".into())
        }
        Err(error) => Err(error.into()),
    }
}

fn is_daemon_unreachable(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    matches!(
        error.downcast_ref::<crate::proxy::ProxyError>(),
        Some(crate::proxy::ProxyError::Transport(_))
    )
}

pub(super) async fn status(home: &Path) -> super::Result<Value> {
    let token = read_admin_token(home)?;
    let client = local_client(token, None)?;
    match tokio::time::timeout(Duration::from_secs(2), request(&client, "/v1/repos", None)).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) if is_daemon_unreachable(error.as_ref()) => Err(
            "not connected to SACE — local daemon is not running; run `sace up` in this repository first"
                .into(),
        ),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(
            "not connected to SACE — local daemon did not respond; run `sace up` in this repository first"
                .into(),
        ),
    }
}

pub(super) async fn down(home: &Path) -> super::Result<()> {
    let _lock = lock(home)?;
    status(home).await?;
    super::write_private(&home.join("stop"), b"stop")?;
    tokio::time::timeout(Duration::from_secs(35), async {
        while status(home).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?;
    Ok(())
}

pub(super) fn mint(home: &Path, agent: &str, role: Role, repo: &str) -> super::Result<String> {
    let data = home.join("data");
    fs::create_dir_all(&data)?;
    let path = data.join("tokens.json");
    let store = TokenStore::load_from_file(&path)?;
    let token = store.mint_token(agent, role, vec![repo.into()])?.token;
    store.save_to_file(&path)?;
    Ok(token)
}

pub(super) async fn start(home: &Path) -> super::Result<HttpMcpClient> {
    let admin_file = home.join("local-admin.token");
    let token = match fs::read_to_string(&admin_file) {
        Ok(token) => token,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let token = mint(home, "sace-local", Role::Admin, "*")?;
            super::write_private(&admin_file, token.as_bytes())?;
            token
        }
        Err(error) => return Err(error.into()),
    };
    let api = local_client(token, None)?;
    if tokio::time::timeout(Duration::from_secs(1), request(&api, "/v1/repos", None))
        .await
        .is_ok_and(|result| result.is_ok())
    {
        return Ok(api);
    }
    let stop = home.join("stop");
    match fs::remove_file(&stop) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let log = File::options()
        .create(true)
        .append(true)
        .open(home.join("daemon.log"))?;
    let mut command = Command::new(std::env::current_exe()?);
    let bind = bind()?.to_string();
    command
        .args([
            "server",
            "serve",
            "--insecure-http",
            "--bind",
            &bind,
            "--data-dir",
        ])
        .arg(home.join("data"))
        .env("SACE_MANAGED_STOP", stop)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0000_0008);
    }
    let mut child = command.spawn()?;
    let ready = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if child.try_wait()?.is_some() {
                return Err("the SACE daemon exited during startup".into());
            }
            let response =
                tokio::time::timeout(Duration::from_secs(1), request(&api, "/v1/repos", None))
                    .await;
            if response.is_ok_and(|result| result.is_ok()) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    match ready {
        Ok(Ok(())) => Ok(api),
        Ok(Err(error)) => Err(error),
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err("the SACE daemon did not become ready. Check ~/.sace/daemon.log".into())
        }
    }
}

pub(super) fn bind() -> super::Result<std::net::SocketAddr> {
    let addr = std::env::var("SACE_LOCAL_BIND").unwrap_or_else(|_| BIND.into());
    let addr: std::net::SocketAddr = addr.parse()?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err("SACE_LOCAL_BIND must be a loopback address and a nonzero port".into());
    }
    Ok(addr)
}
