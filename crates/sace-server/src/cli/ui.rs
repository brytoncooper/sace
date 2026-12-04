use super::client::{self, BIND_ENV, TOKEN_ENV};
use super::{Options, Result, write_private};
use crate::auth::{ALL_REPOS, Role, TokenStore};
use crate::git_client::encode_component;
use serde_json::json;
use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const UI_AGENT_ID: &str = "sace-ui";
const UI_TOKEN_FILE: &str = "ui-read.token";
const DEFAULT_SERVICE_PORT: u16 = 8443;
const DEFAULT_MANAGED_PORT: u16 = 8442;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedToken {
    token: String,
    read_only: bool,
    source: &'static str,
}

pub(super) async fn ui(home: &Path, options: &Options<'_>) -> Result<()> {
    let base_url = resolve_base_url(options.value("url")).await?;
    let data_dir = options
        .value("data-dir")
        .map_or_else(|| home.join("data"), PathBuf::from);
    let resolved = resolve_ui_token(home, &data_dir, options.value("token"))?;
    let ui_url = format!("{base_url}/ui");
    let full_url = match resolved.as_ref() {
        Some(item) => build_dashboard_url(&base_url, Some(&item.token))?,
        None => build_dashboard_url(&base_url, None)?,
    };

    let mut copied = false;
    if options.flag("copy") {
        let Some(item) = resolved.as_ref() else {
            return Err(
                "no token available to copy; pass --token or run against a local data-dir".into(),
            );
        };
        copy_to_clipboard(&item.token)?;
        copied = true;
    }

    let no_open = options.flag("no-open");
    let mut opened = false;
    if !no_open {
        open_browser(&full_url)?;
        opened = true;
    }

    if options.flag("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "url": full_url,
                "base_url": base_url,
                "ui_url": ui_url,
                "authenticated": resolved.is_some(),
                "role": resolved.as_ref().map(|item| if item.read_only { "read" } else { "custom" }),
                "token_source": resolved.as_ref().map(|item| item.source),
                "token": resolved.as_ref().map(|item| item.token.as_str()),
                "opened": opened,
                "copied": copied,
            }))?
        );
    } else if no_open {
        println!("{full_url}");
        if resolved.is_none() {
            eprintln!(
                "hint: no local tokens.json found; pass --token <tok> or paste a token in the UI."
            );
        }
    } else {
        let session_label = match resolved.as_ref() {
            Some(item) if item.read_only => "authenticated read-only session",
            Some(_) => "authenticated session",
            None => "unauthenticated; paste a Bearer token in the UI if required",
        };
        if copied {
            println!("Opening {ui_url} ({session_label}; token copied to clipboard)");
        } else {
            println!("Opening {ui_url} ({session_label})");
        }
    }
    Ok(())
}

fn validate_no_control_chars(input: &str, label: &str) -> Result<()> {
    if input
        .bytes()
        .any(|b| b == 0 || b == b'\r' || b == b'\n' || b < 0x20 || b == 0x7f)
    {
        return Err(format!("{label} must not contain control characters or newlines").into());
    }
    Ok(())
}

pub(crate) fn validate_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".into());
    }
    validate_no_control_chars(trimmed, "URL")?;
    if trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err("URL must not contain whitespace".into());
    }
    let (scheme, rest) = if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https://", rest)
    } else {
        return Err("URL must start with http:// or https://".into());
    };
    if rest.is_empty() || rest.starts_with('/') {
        return Err("URL must include a host".into());
    }
    if rest.contains('#') || rest.contains('?') {
        return Err("base URL must not include a query string or fragment".into());
    }
    let normalized = format!("{scheme}{rest}");
    let normalized = normalized.trim_end_matches('/');
    let normalized = normalized.strip_suffix("/ui").unwrap_or(normalized);
    Ok(normalized.to_owned())
}

pub(crate) fn build_dashboard_url(base_url: &str, token: Option<&str>) -> Result<String> {
    let base = validate_base_url(base_url)?;
    let url = match token {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("token must not be empty".into());
            }
            validate_no_control_chars(trimmed, "token")?;
            if trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
                return Err("token must not contain whitespace".into());
            }
            format!("{base}/ui#token={}", encode_component(trimmed))
        }
        None => format!("{base}/ui"),
    };
    validate_no_control_chars(&url, "dashboard URL")?;
    Ok(url)
}

async fn resolve_base_url(explicit: Option<&str>) -> Result<String> {
    if let Some(url) = explicit {
        return validate_base_url(url);
    }
    let mut candidates = Vec::<SocketAddr>::new();
    let has_env_bind = std::env::var_os(BIND_ENV).is_some();
    if has_env_bind && let Ok(addr) = client::bind() {
        candidates.push(addr);
    }
    let default_service = SocketAddr::from(([127, 0, 0, 1], DEFAULT_SERVICE_PORT));
    let default_managed = SocketAddr::from(([127, 0, 0, 1], DEFAULT_MANAGED_PORT));
    for addr in [default_service, default_managed] {
        if !candidates.contains(&addr) {
            candidates.push(addr);
        }
    }
    for addr in &candidates {
        if probe_tcp(*addr).await {
            return Ok(format!("http://{addr}"));
        }
    }
    let fallback = candidates.first().copied().unwrap_or(default_service);
    Ok(format!("http://{fallback}"))
}

async fn probe_tcp(addr: SocketAddr) -> bool {
    tokio::time::timeout(
        Duration::from_millis(250),
        tokio::net::TcpStream::connect(addr),
    )
    .await
    .is_ok_and(|res| res.is_ok())
}

fn resolve_ui_token(
    home: &Path,
    data_dir: &Path,
    explicit: Option<&str>,
) -> Result<Option<ResolvedToken>> {
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("--token must not be empty".into());
        }
        validate_no_control_chars(trimmed, "token")?;
        return Ok(Some(ResolvedToken {
            token: trimmed.to_owned(),
            read_only: false,
            source: "flag",
        }));
    }
    if let Ok(env_tok) = std::env::var(TOKEN_ENV) {
        let trimmed = env_tok.trim();
        if !trimmed.is_empty() {
            validate_no_control_chars(trimmed, TOKEN_ENV)?;
            return Ok(Some(ResolvedToken {
                token: trimmed.to_owned(),
                read_only: false,
                source: "env",
            }));
        }
    }

    let tokens_path = data_dir.join("tokens.json");
    if tokens_path.is_file() {
        let minted = load_or_mint_read_token(home, &tokens_path)?;
        return Ok(Some(minted));
    }

    let fallback_path = home.join("token");
    if let Ok(raw) = fs::read_to_string(&fallback_path) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && validate_no_control_chars(trimmed, "token").is_ok() {
            return Ok(Some(ResolvedToken {
                token: trimmed.to_owned(),
                read_only: false,
                source: "home_token",
            }));
        }
    }

    Ok(None)
}

fn load_or_mint_read_token(home: &Path, tokens_path: &Path) -> Result<ResolvedToken> {
    let store = TokenStore::load_from_file(tokens_path)?;
    let cache_path = home.join(UI_TOKEN_FILE);
    if let Ok(raw) = fs::read_to_string(&cache_path) {
        let cached = raw.trim();
        if !cached.is_empty()
            && let Ok(claims) = store.verify_bearer(cached)
            && claims.role == Role::Read
            && claims.repos.iter().any(|repo| repo == ALL_REPOS)
        {
            return Ok(ResolvedToken {
                token: cached.to_owned(),
                read_only: true,
                source: "cached_read_token",
            });
        }
    }

    let minted = store.mint_token(UI_AGENT_ID, Role::Read, vec![ALL_REPOS.to_owned()])?;
    store.save_to_file(tokens_path)?;
    write_private(&cache_path, minted.token.as_bytes())?;
    Ok(ResolvedToken {
        token: minted.token,
        read_only: true,
        source: "minted_read_token",
    })
}

fn open_browser(url: &str) -> Result<()> {
    validate_no_control_chars(url, "dashboard URL")?;
    let status = if cfg!(target_os = "macos") {
        sace_host::command("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
    } else if cfg!(windows) {
        sace_host::command("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
    } else {
        sace_host::command("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
    };
    if !status.success() {
        return Err(format!("browser launcher exited with {status}").into());
    }
    Ok(())
}

fn copy_to_clipboard(secret: &str) -> Result<()> {
    validate_no_control_chars(secret, "token")?;
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    for (program, args) in candidates {
        let Ok(mut child) = sace_host::command(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(secret.as_bytes())?;
        }
        let status = child.wait()?;
        if status.success() {
            return Ok(());
        }
    }
    Err("could not copy token to clipboard (no supported clipboard tool succeeded)".into())
}

#[cfg(test)]
mod tests {
    use super::{UI_TOKEN_FILE, build_dashboard_url, load_or_mint_read_token, validate_base_url};
    use crate::auth::{ALL_REPOS, Role, TokenStore};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(label: &str) -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sace-ui-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn validate_base_url_accepts_http_https_and_rejects_bad_schemes() {
        assert_eq!(
            validate_base_url("http://127.0.0.1:8443/").unwrap(),
            "http://127.0.0.1:8443"
        );
        assert_eq!(
            validate_base_url("https://sace.example.test:8443/ui").unwrap(),
            "https://sace.example.test:8443"
        );
        assert!(validate_base_url("javascript:alert(1)").is_err());
        assert!(validate_base_url("file:///etc/passwd").is_err());
        assert!(validate_base_url("http://127.0.0.1:8443\nopen").is_err());
        assert!(validate_base_url("http://127.0.0.1:8443#frag").is_err());
        assert!(validate_base_url("http://127.0.0.1:8443?q=1").is_err());
        assert!(validate_base_url("http://").is_err());
    }

    #[test]
    fn build_dashboard_url_encodes_token_in_fragment() {
        assert_eq!(
            build_dashboard_url("http://127.0.0.1:8443/", None).unwrap(),
            "http://127.0.0.1:8443/ui"
        );
        assert_eq!(
            build_dashboard_url("http://127.0.0.1:8443", Some("sace_tok_abc123")).unwrap(),
            "http://127.0.0.1:8443/ui#token=sace_tok_abc123"
        );
        assert!(build_dashboard_url("http://127.0.0.1:8443", Some("bad\ntok")).is_err());
        assert!(build_dashboard_url("http://127.0.0.1:8443", Some("   ")).is_err());
    }

    #[test]
    fn load_or_mint_read_token_mints_least_privilege_and_caches_privately() {
        let dir = temp_dir("mint");
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        let tokens_path = data.join("tokens.json");
        let initial = TokenStore::new();
        let admin = initial
            .mint_token("admin", Role::Admin, vec![ALL_REPOS.to_owned()])
            .unwrap();
        initial.save_to_file(&tokens_path).unwrap();

        let first = load_or_mint_read_token(&dir, &tokens_path).unwrap();
        assert!(first.read_only);
        assert_eq!(first.source, "minted_read_token");
        assert_ne!(first.token, admin.token);

        let reloaded = TokenStore::load_from_file(&tokens_path).unwrap();
        let claims = reloaded.verify_bearer(&first.token).unwrap();
        assert_eq!(claims.role, Role::Read);
        assert_eq!(claims.agent_id, "sace-ui");
        assert_eq!(claims.repos, vec![ALL_REPOS]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(UI_TOKEN_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Second call reuses the verified cached read-only token instead of minting another.
        let second = load_or_mint_read_token(&dir, &tokens_path).unwrap();
        assert_eq!(second.token, first.token);
        assert_eq!(second.source, "cached_read_token");
        assert_eq!(reloaded.token_count(), 2);

        // If the cached file holds an admin token, refuse to reuse it and mint a read-only token.
        fs::write(dir.join(UI_TOKEN_FILE), &admin.token).unwrap();
        let third = load_or_mint_read_token(&dir, &tokens_path).unwrap();
        assert_ne!(third.token, admin.token);
        assert_eq!(third.source, "minted_read_token");
        assert!(third.read_only);

        let _ = fs::remove_dir_all(&dir);
    }
}
