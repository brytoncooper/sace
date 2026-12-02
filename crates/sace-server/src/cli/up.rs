use super::{Options, Result, daemon, detection, git, project, write_private};
use crate::auth::Role;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) fn project_token(home: &Path, repo: &str) -> Result<PathBuf> {
    crate::registry::validate_repo_id(repo)?;
    Ok(home.join("projects").join(format!("{repo}.token")))
}

async fn wait_import(api: &crate::proxy::HttpMcpClient, repo: &str) -> Result<()> {
    let url = format!("/v1/repos/{repo}/import-status");
    tokio::time::timeout(Duration::from_mins(30), async {
        loop {
            let status = daemon::request(api, &url, None).await?;
            match status.pointer("/import/state").and_then(Value::as_str) {
                Some("succeeded") => return Ok(()),
                Some("failed") => {
                    let message = status
                        .pointer("/import/error")
                        .and_then(Value::as_str)
                        .unwrap_or("import failed");
                    return Err(message.to_string().into());
                }
                Some("running") => tokio::time::sleep(Duration::from_millis(200)).await,
                _ => return Err("unexpected import status".into()),
            }
        }
    })
    .await?
}

pub(super) async fn up(home: &Path, args: &Options<'_>) -> Result<()> {
    let _lock = daemon::lock(home)?;
    let target = args.positional.first().copied().unwrap_or(".");
    let repo = args.value("repo");
    let token = args.value("token").map(ToString::to_string);
    let token_env = args.value("token-env").map(std::env::var).transpose()?;
    let prompt = args.flag("prompt");
    if usize::from(token.is_some()) + usize::from(token_env.is_some()) + usize::from(prompt) > 1 {
        return Err("choose one of --token, --token-env, or --prompt".into());
    }
    let token = token.or(token_env);
    let (repo, root) = if Path::new(target).exists() {
        let (repo, root) = git::checkout(target, repo, home)?;
        if token.is_some() || prompt {
            git::save_credential(
                home,
                &git::origin_url(&root, "origin")?,
                token,
                prompt,
                args.value("username"),
            )?;
        }
        (repo, root)
    } else {
        git::save_credential(home, target, token, prompt, args.value("username"))?;
        git::checkout(target, repo, home)?
    };
    let api = daemon::start(home).await?;
    let count = daemon::request(&api, "/v1/repos", None).await?;
    let found = count["repos"].as_array().and_then(|rows| {
        rows.iter().find(|row| {
            row["repo_id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(&repo))
        })
    });
    if let Some(found) = found {
        if found["repo_id"].as_str() != Some(&repo)
            || found["repo_root"].as_str().map(Path::new) != Some(root.as_path())
        {
            return Err(
                "that repository id is registered for another checkout. Choose --repo <id>".into(),
            );
        }
    } else {
        let report = detection::detect(&root, home)?;
        report.show_missing();
        let seconds = args
            .value("auto-sync-secs")
            .map_or(Ok(30), str::parse::<u64>)?;
        if seconds > 86400 {
            return Err("--auto-sync-secs must be between 0 and 86400".into());
        }
        let auto_sync_secs = (seconds > 0
            && git::origin_url(&root, "origin").is_ok()
            && sace_git::clean_head_sha(&root).is_some())
        .then_some(seconds);
        let request = json!({
            "repo_id": repo,
            "repo_root": root,
            "adapters": report.adapters(),
            "import": true,
            "async_import": true,
            "auto_sync_secs": auto_sync_secs,
        });
        daemon::request(&api, "/v1/repos", Some(&request)).await?;
        wait_import(&api, &repo).await?;
    }
    connect(home, &root, &repo, None)?;
    if args.flag("json") {
        println!("{}", json!({ "repo_id": repo, "repo_root": root }));
    } else {
        println!(
            "SACE is serving {repo} from {} (run `sace ui` to open the dashboard)",
            root.display()
        );
    }
    Ok(())
}

pub(super) async fn mcp(home: &Path, repo: &str) -> Result<()> {
    let token = std::fs::read_to_string(project_token(home, repo)?)?;
    crate::proxy::run_stdio_proxy(crate::proxy::ProxyConfig {
        endpoint_url: format!("http://{}/v1/repos/{repo}/mcp", daemon::bind()?),
        bearer_token: token,
        ca_pem: None,
        max_retries: 3,
    })
    .await?;
    Ok(())
}

pub(super) fn connect(home: &Path, root: &Path, repo: &str, client: Option<&str>) -> Result<()> {
    let path = project_token(home, repo)?;
    if !path.is_file() {
        let token = daemon::mint(home, "sace-local-agent", Role::Commit, repo)?;
        write_private(&path, token.as_bytes())?;
    }
    project::configure(root, &["mcp", "--repo", repo], client)
}
