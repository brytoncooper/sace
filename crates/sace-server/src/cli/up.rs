use super::client::LocalDaemonClient;
use super::{Options, Result, daemon, detection, git, project, write_private};
use crate::auth::Role;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) fn project_token(home: &Path, repo: &str) -> Result<PathBuf> {
    crate::registry::validate_repo_id(repo)?;
    Ok(home.join("projects").join(format!("{repo}.token")))
}

async fn wait_import(api: &LocalDaemonClient, repo: &str) -> Result<()> {
    let url = format!("/v1/repos/{repo}/import-status");
    tokio::time::timeout(Duration::from_mins(30), async {
        loop {
            let status = api.get(&url).await?;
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
    let data_dir = home.join("data");
    let (repo, root, bridge_remote) = if Path::new(target).exists() {
        let (repo, root) = git::checkout(target, repo, home)?;
        let bridge_remote = git::configured_remote(&root, &data_dir, &repo)?;
        if token.is_some() || prompt {
            let remote = git::upstream_remote(&root, bridge_remote.as_deref())?;
            git::save_credential(
                home,
                &git::origin_url(&root, &remote)?,
                token,
                prompt,
                args.value("username"),
            )?;
        }
        (repo, root, bridge_remote)
    } else {
        git::save_credential(home, target, token, prompt, args.value("username"))?;
        let (repo, root) = git::checkout(target, repo, home)?;
        let bridge_remote = git::configured_remote(&root, &data_dir, &repo)?;
        (repo, root, bridge_remote)
    };
    let api = daemon::start(home).await?;
    let count = api.get("/v1/repos").await?;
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
            && git::upstream_remote(&root, bridge_remote.as_deref()).is_ok()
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
        api.post("/v1/repos", &request).await?;
        wait_import(&api, &repo).await?;
    }
    connect(home, &root, &repo, !args.flag("no-agent-md"))?;
    if args.flag("json") {
        println!("{}", json!({ "repo_id": repo, "repo_root": root }));
    } else {
        #[cfg(feature = "experimental-ui")]
        println!(
            "SACE is serving {repo} from {} (run `sace ui` to open the dashboard)",
            root.display()
        );
        #[cfg(not(feature = "experimental-ui"))]
        println!(
            "SACE is serving {repo} from {} (run `sace status` to inspect the daemon)",
            root.display()
        );
    }
    Ok(())
}

pub(super) async fn connect_registered(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(args, &["no-agent-md"], &["repo"], 1)?;
    let _lock = daemon::lock(home)?;
    let status = daemon::status(home).await?;
    let repo = super::select_repo(&status, options.value("repo"))?;
    let root = status["repos"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["repo_id"].as_str() == Some(repo))
        })
        .and_then(|row| row["repo_root"].as_str())
        .ok_or("registered repo has no checkout")?;
    connect(home, Path::new(root), repo, !options.flag("no-agent-md"))
}

pub(super) fn connect(home: &Path, root: &Path, repo: &str, write_agent_md: bool) -> Result<()> {
    let path = project_token(home, repo)?;
    if !path.is_file() {
        let token = daemon::mint(home, "sace-local-agent", Role::Commit, repo)?;
        write_private(&path, token.as_bytes())?;
    }
    project::configure(root, write_agent_md)
}
