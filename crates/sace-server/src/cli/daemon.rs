use super::client::{self, LocalDaemonClient};
use crate::auth::{Role, TokenStore};
use serde_json::Value;
use std::fs::{self, File};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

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

/// The local daemon's repository listing, or why it is not reachable.
pub(super) async fn status(home: &Path) -> super::Result<Value> {
    LocalDaemonClient::local(home)?.probe().await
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

/// The local daemon, started (with a freshly minted admin token on first use) if it is down.
pub(super) async fn start(home: &Path) -> super::Result<LocalDaemonClient> {
    let admin_file = client::admin_token_path(home);
    let token = match fs::read_to_string(&admin_file) {
        Ok(token) => token,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let token = mint(home, "sace-local", Role::Admin, "*")?;
            super::write_private(&admin_file, token.as_bytes())?;
            token
        }
        Err(error) => return Err(error.into()),
    };
    let api = LocalDaemonClient::local_with_token(&token, None)?;
    if api.is_live(Duration::from_secs(1)).await {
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
    let mut command = sace_host::command(std::env::current_exe()?);
    let bind = client::bind()?.to_string();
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
            if api.is_live(Duration::from_secs(1)).await {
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
