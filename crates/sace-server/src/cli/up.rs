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

pub(super) fn resolve_profile(explicit: Option<&str>) -> Result<sace_mcp::ToolProfile> {
    let env_profile = std::env::var(sace_mcp::tool_profiles::TOOL_PROFILE_ENV).ok();
    Ok(sace_mcp::ToolProfile::resolve(
        explicit,
        env_profile.as_deref(),
    )?)
}

pub(super) async fn up(home: &Path, args: &Options<'_>) -> Result<()> {
    let profile = resolve_profile(args.value("profile"))?;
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
    // #219: the checkout's `[bridges.git] remote` (`sace.toml` overlaid by `local.toml`), not
    // always `origin`.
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
        // Automatic sync fetches the remote `upstream_remote` resolves (#219): only it counts.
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
        daemon::request(&api, "/v1/repos", Some(&request)).await?;
        wait_import(&api, &repo).await?;
    }
    connect(home, &root, &repo, None, profile, !args.flag("no-agent-md"))?;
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

fn mcp_endpoint(
    bind: std::net::SocketAddr,
    repo: &str,
    profile: Option<sace_mcp::ToolProfile>,
) -> String {
    let mut url = format!("http://{bind}/v1/repos/{repo}/mcp");
    if let Some(profile) = profile {
        url.push_str("?profile=");
        url.push_str(profile.as_str());
    }
    url
}

pub(super) async fn mcp(
    home: &Path,
    repo: &str,
    profile: Option<sace_mcp::ToolProfile>,
) -> Result<()> {
    let token = std::fs::read_to_string(project_token(home, repo)?)?;
    crate::proxy::run_stdio_proxy(crate::proxy::ProxyConfig {
        endpoint_url: mcp_endpoint(daemon::bind()?, repo, profile),
        bearer_token: token,
        ca_pem: None,
        max_retries: 3,
    })
    .await?;
    Ok(())
}

pub(super) async fn connect_registered(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(args, &["no-agent-md"], &["repo", "profile"], 1)?;
    let profile = resolve_profile(options.value("profile"))?;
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
    connect(
        home,
        Path::new(root),
        repo,
        options.positional.first().copied(),
        profile,
        !options.flag("no-agent-md"),
    )
}

pub(super) fn connect(
    home: &Path,
    root: &Path,
    repo: &str,
    client: Option<&str>,
    profile: sace_mcp::ToolProfile,
    write_agent_md: bool,
) -> Result<()> {
    let path = project_token(home, repo)?;
    if !path.is_file() {
        let token = daemon::mint(home, "sace-local-agent", Role::Commit, repo)?;
        write_private(&path, token.as_bytes())?;
    }
    project::configure_with_options(
        root,
        &["mcp", "--repo", repo, "--profile", profile.as_str()],
        client,
        write_agent_md.then_some(profile),
    )
}

#[cfg(test)]
mod tests {
    use super::{Result, mcp_endpoint, resolve_profile};
    use sace_mcp::ToolProfile;

    #[test]
    fn explicit_profile_selects_mcp_endpoint() -> Result<()> {
        let bind = "127.0.0.1:8111".parse()?;
        for (profile, expected) in [("sgp", ToolProfile::Sgp), ("core", ToolProfile::Core)] {
            let resolved = resolve_profile(Some(profile))?;
            assert_eq!(resolved, expected);
            assert_eq!(
                mcp_endpoint(bind, "demo", Some(resolved)),
                format!("http://127.0.0.1:8111/v1/repos/demo/mcp?profile={profile}")
            );
        }
        assert_eq!(
            mcp_endpoint(bind, "demo", None),
            "http://127.0.0.1:8111/v1/repos/demo/mcp"
        );
        Ok(())
    }

    #[tokio::test]
    async fn invalid_profile_is_rejected_before_project_setup() -> Result<()> {
        let args = ["--no-agent-md", "--profile", "invalid"].map(str::to_owned);
        for command in ["up", "connect"] {
            let Err(error) = super::super::run(command, &args).await else {
                return Err("expected invalid --profile to fail".into());
            };
            assert!(error.to_string().contains("unknown tool profile `invalid`"));
        }
        Ok(())
    }
}
