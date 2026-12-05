use super::client::{self, LocalDaemonClient};
use super::{Options, Result, daemon, detection, git, project, write_private};
use crate::auth::Role;
use crate::proxy::ProxyConfig;
use serde_json::{Value, json};
use std::net::SocketAddr;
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
        api.post("/v1/repos", &request).await?;
        wait_import(&api, &repo).await?;
    }
    connect(home, &root, &repo, None, profile, !args.flag("no-agent-md"))?;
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

fn mcp_endpoint(bind: SocketAddr, repo: &str, profile: Option<sace_mcp::ToolProfile>) -> String {
    repo_mcp_url(&format!("http://{bind}"), repo, profile)
}

/// `<origin>/v1/repos/<repo>/mcp`, with `?profile=` when one is chosen.
fn repo_mcp_url(origin: &str, repo: &str, profile: Option<sace_mcp::ToolProfile>) -> String {
    let mut url = format!("{}/v1/repos/{repo}/mcp", origin.trim_end_matches('/'));
    if let Some(profile) = profile {
        url.push_str("?profile=");
        url.push_str(profile.as_str());
    }
    url
}

/// `sace mcp --repo <repo>`: start the local daemon if it is down, then bridge stdio to it.
pub(super) async fn mcp(
    home: &Path,
    repo: &str,
    profile: Option<sace_mcp::ToolProfile>,
) -> Result<()> {
    let token = std::fs::read_to_string(project_token(home, repo)?)?;
    daemon::ensure_local_started(home).await?;
    crate::proxy::run_stdio_proxy(ProxyConfig {
        endpoint_url: mcp_endpoint(client::bind()?, repo, profile),
        bearer_token: token,
        ca_pem: None,
        max_retries: 3,
    })
    .await?;
    Ok(())
}

/// What `sace-server proxy --auto-repo` connects to. Every field is optional: by default it
/// serves the registered checkout containing the current directory from the local daemon,
/// started on demand, with that project's token, so an MCP config needs no secrets.
#[derive(Debug, Clone, Copy, Default)]
pub struct AutoRepo<'a> {
    /// Server origin. Omitted, or the managed loopback bind, means the local daemon; any other
    /// URL is a remote server that is never auto-started and needs `token`.
    pub url: Option<&'a str>,
    /// Bearer token; else `$SACE_TOKEN`, else `~/.sace/projects/<repo>.token`, else
    /// `~/.sace/local-admin.token`.
    pub token: Option<&'a str>,
    /// CA bundle that verifies an HTTPS `url`.
    pub ca: Option<&'a Path>,
    /// Repository id; else the registered checkout containing `cwd`.
    pub repo: Option<&'a str>,
    /// Directory matched against registered checkouts; else the current directory.
    pub cwd: Option<&'a Path>,
    /// Tool profile (`sgp`, `core`, `graph` or `full`) requested as `?profile=`.
    pub profile: Option<&'a str>,
    /// Retries for transient HTTP failures.
    pub max_retries: u32,
}

/// The proxy configuration `sace-server proxy --auto-repo` runs with (see [`AutoRepo`]).
/// Diagnostics go to stderr only; stdout stays reserved for JSON-RPC frames.
pub async fn auto_repo_proxy_config(
    options: AutoRepo<'_>,
) -> std::result::Result<ProxyConfig, Box<dyn std::error::Error + Send + Sync>> {
    auto_repo_config_in(&super::home()?, client::bind()?, options).await
}

async fn auto_repo_config_in(
    home: &Path,
    bind: SocketAddr,
    options: AutoRepo<'_>,
) -> Result<ProxyConfig> {
    let profile = options
        .profile
        .map(str::parse::<sace_mcp::ToolProfile>)
        .transpose()?;
    if let Some(repo) = options.repo {
        crate::registry::validate_repo_id(repo)?;
    }
    let cwd = match options.cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let cwd = cwd
        .canonicalize()
        .map_err(|error| format!("cannot resolve the directory {}: {error}", cwd.display()))?;
    let token = options.token.map(str::to_string).or_else(|| {
        std::env::var(client::TOKEN_ENV)
            .ok()
            .filter(|token| !token.trim().is_empty())
    });
    let (origin, api) = match options.url {
        Some(url) if !daemon::is_local_managed_bind(url, bind) => {
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err("--url must start with http:// or https://".into());
            }
            let origin = url.trim_end_matches('/').to_string();
            let token = token
                .as_deref()
                .ok_or("a remote --url needs --token or SACE_TOKEN")?;
            let api = LocalDaemonClient::remote(
                &format!("{origin}/v1/repos"),
                token,
                options.ca.map(Path::to_path_buf),
            )?;
            (origin, api)
        }
        _ => (
            format!("http://{bind}"),
            daemon::ensure_local_started_at(home, bind).await?,
        ),
    };
    let listing = api.get("/v1/repos").await?;
    let repo = super::select_repo_in(&listing, options.repo, &cwd, false)?.to_string();
    let bearer_token = match token {
        Some(token) => token.trim().to_string(),
        None => local_token(home, &repo)?,
    };
    let endpoint_url = repo_mcp_url(&origin, &repo, profile);
    eprintln!("sace-server proxy: serving repository `{repo}` via {endpoint_url}");
    Ok(ProxyConfig {
        endpoint_url,
        bearer_token,
        ca_pem: options.ca.map(Path::to_path_buf),
        max_retries: options.max_retries,
    })
}

/// `~/.sace/projects/<repo>.token` (written by `sace up`), else the local admin token.
fn local_token(home: &Path, repo: &str) -> Result<String> {
    match std::fs::read_to_string(project_token(home, repo)?) {
        Ok(token) if !token.trim().is_empty() => Ok(token.trim().to_string()),
        Ok(_) => client::read_admin_token(home),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            client::read_admin_token(home)
        }
        Err(error) => Err(error.into()),
    }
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
    use super::{AutoRepo, Result, auto_repo_config_in, mcp_endpoint, resolve_profile};
    use axum::Json;
    use axum::Router;
    use axum::routing::get;
    use sace_mcp::ToolProfile;
    use serde_json::json;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};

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

    /// A scratch `~/.sace` with an admin token and a registered checkout `<home>/checkout`.
    fn auto_home(tag: &str) -> std::io::Result<(PathBuf, PathBuf)> {
        let home =
            std::env::temp_dir().join(format!("sace-auto-repo-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let checkout = home.join("checkout");
        std::fs::create_dir_all(checkout.join("src"))?;
        std::fs::write(home.join("local-admin.token"), "admin-tok\n")?;
        Ok((home, checkout.canonicalize()?))
    }

    /// A stub daemon listing `demo` at `checkout` and `other` elsewhere.
    async fn listing_daemon(checkout: &Path) -> std::io::Result<SocketAddr> {
        let listing = json!({ "repos": [
            { "repo_id": "demo", "repo_root": checkout },
            { "repo_id": "other", "repo_root": "/nonexistent/other" },
        ]});
        let app = Router::new().route(
            "/v1/repos",
            get(move || {
                let listing = listing.clone();
                async move { Json(listing) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(addr)
    }

    #[tokio::test]
    async fn auto_repo_matches_the_checkout_and_needs_no_secrets() -> Result<()> {
        if std::env::var_os(super::client::TOKEN_ENV).is_some() {
            return Ok(()); // An inherited $SACE_TOKEN would win over every token file.
        }
        let (home, checkout) = auto_home("local")?;
        let bind = listing_daemon(&checkout).await?;
        let nested = checkout.join("src");
        let options = AutoRepo {
            cwd: Some(&nested),
            profile: Some("sgp"),
            max_retries: 3,
            ..AutoRepo::default()
        };
        // Without a project token the local admin token is used.
        let config = auto_repo_config_in(&home, bind, options).await?;
        assert_eq!(
            config.endpoint_url,
            format!("http://{bind}/v1/repos/demo/mcp?profile=sgp")
        );
        assert_eq!(config.bearer_token, "admin-tok");
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.ca_pem, None);

        // `sace up`'s project token wins over the admin token; `--token` wins over both.
        std::fs::create_dir_all(home.join("projects"))?;
        std::fs::write(home.join("projects/demo.token"), "project-tok")?;
        let config = auto_repo_config_in(&home, bind, options).await?;
        assert_eq!(config.bearer_token, "project-tok");
        let explicit = AutoRepo {
            token: Some("flag-tok"),
            ..options
        };
        assert_eq!(
            auto_repo_config_in(&home, bind, explicit)
                .await?
                .bearer_token,
            "flag-tok"
        );

        // An explicit `--url` naming the managed bind is still the local daemon.
        let named_url = format!("http://localhost:{}/", bind.port());
        let named = AutoRepo {
            url: Some(&named_url),
            profile: None,
            ..options
        };
        let config = auto_repo_config_in(&home, bind, named).await?;
        assert_eq!(
            config.endpoint_url,
            format!("http://{bind}/v1/repos/demo/mcp")
        );

        // `--repo` selects another registered repository regardless of the directory.
        let other = AutoRepo {
            repo: Some("other"),
            ..options
        };
        let config = auto_repo_config_in(&home, bind, other).await?;
        assert_eq!(
            config.endpoint_url,
            format!("http://{bind}/v1/repos/other/mcp?profile=sgp")
        );
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }

    #[tokio::test]
    async fn auto_repo_explains_unregistered_directories_and_bad_input() -> Result<()> {
        let (home, checkout) = auto_home("unregistered")?;
        let bind = listing_daemon(&checkout).await?;
        let outside = home.clone();
        let error = auto_repo_config_in(
            &home,
            bind,
            AutoRepo {
                cwd: Some(&outside),
                ..AutoRepo::default()
            },
        )
        .await
        .err()
        .ok_or("expected an unregistered directory")?
        .to_string();
        assert!(
            error.contains("run `sace up` in this repository first"),
            "{error}"
        );
        let error = auto_repo_config_in(
            &home,
            bind,
            AutoRepo {
                cwd: Some(&checkout),
                repo: Some("missing"),
                ..AutoRepo::default()
            },
        )
        .await
        .err()
        .ok_or("expected an unknown repository")?
        .to_string();
        assert!(error.contains("`missing`"), "{error}");
        assert!(error.contains("run `sace up`"), "{error}");
        let error = auto_repo_config_in(
            &home,
            bind,
            AutoRepo {
                cwd: Some(&checkout),
                profile: Some("everything"),
                ..AutoRepo::default()
            },
        )
        .await
        .err()
        .ok_or("expected an invalid profile")?;
        assert!(
            error
                .to_string()
                .contains("unknown tool profile `everything`")
        );
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }

    #[tokio::test]
    async fn auto_repo_never_auto_starts_for_a_remote_url() -> Result<()> {
        if std::env::var_os(super::client::TOKEN_ENV).is_some() {
            return Ok(()); // An inherited $SACE_TOKEN would win over every token file.
        }
        let (home, checkout) = auto_home("remote")?;
        let remote = listing_daemon(&checkout).await?;
        // The managed bind is dead: reaching it (or spawning a daemon for it) would fail loudly.
        let bind: SocketAddr = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let url = format!("http://{remote}");
        let options = AutoRepo {
            url: Some(&url),
            cwd: Some(&checkout),
            ..AutoRepo::default()
        };
        let error = auto_repo_config_in(&home, bind, options)
            .await
            .err()
            .ok_or("expected a missing token")?;
        assert!(
            error.to_string().contains("--token or SACE_TOKEN"),
            "{error}"
        );
        let config = auto_repo_config_in(
            &home,
            bind,
            AutoRepo {
                token: Some("remote-tok"),
                ..options
            },
        )
        .await?;
        assert_eq!(config.endpoint_url, format!("{url}/v1/repos/demo/mcp"));
        assert_eq!(config.bearer_token, "remote-tok");
        assert!(!home.join("daemon.log").exists(), "no daemon was started");
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }
}
