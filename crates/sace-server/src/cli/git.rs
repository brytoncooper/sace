use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Deserialize, Serialize)]
struct Credential {
    username: String,
    password: String,
}

pub(super) fn checkout(
    target: &str,
    repo: Option<&str>,
    home: &Path,
) -> super::Result<(String, PathBuf)> {
    if Path::new(target).exists() {
        let output = Command::new("git")
            .current_dir(target)
            .args(["rev-parse", "--show-toplevel"])
            .output()?;
        if !output.status.success() {
            return Err("the selected path is not a Git checkout".into());
        }
        let root = PathBuf::from(String::from_utf8(output.stdout)?.trim_end()).canonicalize()?;
        return Ok((
            repo_id(repo, root.file_name().and_then(|name| name.to_str()))?,
            root,
        ));
    }
    let (authority, name) = match target.split_once("://") {
        Some((scheme @ ("https" | "http" | "ssh" | "git" | "file"), rest)) => {
            let (authority, name) = rest
                .rsplit_once('/')
                .ok_or("Git URL must include the repository path")?;
            if matches!(scheme, "https" | "http")
                && authority
                    .split('/')
                    .next()
                    .is_some_and(|host| host.contains('@'))
            {
                return Err(
                    "use --token-env or Git credential helpers for HTTP credentials".into(),
                );
            }
            (authority, name)
        }
        _ if !target.contains("::") => target
            .split_once(':')
            .map(|(host, path)| (host, path.rsplit('/').next().unwrap_or(path)))
            .ok_or("the Git checkout does not exist and the target is not a Git URL")?,
        _ => return Err("unsupported Git URL protocol".into()),
    };
    if (authority.is_empty() && !target.starts_with("file://"))
        || target.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalid Git URL".into());
    }
    let repo = repo_id(repo, Some(name.strip_suffix(".git").unwrap_or(name)))?;
    let clones = home.join("repos");
    fs::create_dir_all(&clones)?;
    let root = clones.join(&repo);
    if root.exists() {
        let origin = origin_url(&root, "origin")?;
        if origin != target {
            return Err("another clone already uses this repo id. Choose --repo <id>".into());
        }
    } else {
        let mut command = Command::new("git");
        command
            .args([
                "-c",
                "protocol.ext.allow=never",
                "clone",
                "--quiet",
                "--",
                target,
            ])
            .arg(&root);
        configure_auth(home, target, &mut command)?;
        if !command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success()
        {
            return Err("Git clone failed. Check Git access and the remote URL".into());
        }
    }
    Ok((repo, root.canonicalize()?))
}

fn repo_id(explicit: Option<&str>, fallback: Option<&str>) -> super::Result<String> {
    let id = explicit
        .or(fallback)
        .ok_or("choose a repository id with --repo <id>")?;
    crate::registry::validate_repo_id(id)?;
    Ok(id.into())
}

pub(crate) fn origin_url(root: &Path, remote: &str) -> super::Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(["config", "--get", &format!("remote.{remote}.url")])
        .output()?;
    if !output.status.success() {
        return Err("the checkout has no configured Git remote".into());
    }
    Ok(String::from_utf8(output.stdout)?.trim_end().into())
}

fn credentials(home: &Path) -> super::Result<BTreeMap<String, Credential>> {
    match fs::read(home.join("credentials.json")) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| "invalid SACE Git credential store".into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn save_credential(
    home: &Path,
    url: &str,
    token: Option<String>,
    prompt: bool,
    username: Option<&str>,
) -> super::Result<()> {
    if token.is_none() && !prompt {
        return Ok(());
    }
    let authority = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .filter(|host| !host.is_empty() && !host.contains('@'));
    if authority.is_none() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(
            "explicit Git credentials require an HTTPS URL without embedded credentials".into(),
        );
    }
    let credential = if let Some(password) = token {
        Credential {
            username: username.unwrap_or("oauth2").into(),
            password,
        }
    } else {
        prompt_credential(url, username)?
    };
    if [&credential.username, &credential.password]
        .into_iter()
        .any(|value| value.is_empty() || value.chars().any(char::is_control))
    {
        return Err("Git credentials must be nonempty and contain no control characters".into());
    }
    let mut saved = credentials(home)?;
    saved.insert(url.into(), credential);
    super::write_private(&home.join("credentials.json"), &serde_json::to_vec(&saved)?)
}

fn prompt_credential(url: &str, username: Option<&str>) -> super::Result<Credential> {
    if username.is_some_and(|name| name.chars().any(char::is_control)) {
        return Err("Git username contains a control character".into());
    }
    let mut child = Command::new("git")
        .args(["credential", "fill"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .ok_or("cannot send URL to git credential fill")?;
    writeln!(input, "url={url}")?;
    if let Some(username) = username {
        writeln!(input, "username={username}")?;
    }
    writeln!(input)?;
    drop(input);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err("Git credential prompt failed".into());
    }
    let result = String::from_utf8(output.stdout).map_err(|_| "invalid Git credential response")?;
    let mut lines = result.lines();
    let username = lines
        .find_map(|line| line.strip_prefix("username="))
        .ok_or("Git did not return a username")?;
    let password = result
        .lines()
        .find_map(|line| line.strip_prefix("password="))
        .ok_or("Git did not return a password")?;
    Ok(Credential {
        username: username.into(),
        password: password.into(),
    })
}

pub(crate) fn configure_auth(home: &Path, url: &str, command: &mut Command) -> super::Result<()> {
    // Git executes this helper under its own shell on every platform. Values
    // go through the child's environment, separate from the command and config.
    const HELPER: &str = "!f() { if test \"$1\" = get; then printf '%s\\n' \"username=$SACE_GIT_USERNAME\" \"password=$SACE_GIT_PASSWORD\"; fi; }; f";

    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_CURL_VERBOSE");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_TRACE") {
            command.env_remove(name);
        }
    }
    if let Some(credential) = credentials(home)?.get(url) {
        if command.get_program() == "gh" {
            let github = url
                .strip_prefix("https://")
                .and_then(|url| url.split(['/', ':']).next())
                .is_some_and(|host| host.eq_ignore_ascii_case("github.com"));
            if github
                && std::env::var_os("GH_TOKEN").is_none()
                && std::env::var_os("GITHUB_TOKEN").is_none()
            {
                command.env("GH_TOKEN", &credential.password);
            }
            return Ok(());
        }
        let slot = std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0);
        let count = slot.checked_add(3).ok_or("too many Git config entries")?;
        let helper_key = format!("credential.{url}.helper");
        command
            .env("GIT_CONFIG_COUNT", count.to_string())
            .env(format!("GIT_CONFIG_KEY_{slot}"), &helper_key)
            .env(format!("GIT_CONFIG_VALUE_{slot}"), "")
            .env(format!("GIT_CONFIG_KEY_{}", slot + 1), &helper_key)
            .env(format!("GIT_CONFIG_VALUE_{}", slot + 1), HELPER)
            .env(
                format!("GIT_CONFIG_KEY_{}", slot + 2),
                format!("http.{url}.followRedirects"),
            )
            .env(format!("GIT_CONFIG_VALUE_{}", slot + 2), "false")
            .env("SACE_GIT_USERNAME", &credential.username)
            .env("SACE_GIT_PASSWORD", &credential.password);
    }
    Ok(())
}

/// Apply credentials saved by the managed daemon's CLI to one network command.
pub(crate) fn configure_daemon_git(
    url: &str,
    command: &mut Command,
) -> Result<(), sace_git::GitBridgeError> {
    let stop = std::env::var_os("SACE_MANAGED_STOP").map(PathBuf::from);
    if let Some(home) = stop.as_deref().and_then(Path::parent) {
        configure_auth(home, url, command).map_err(|error| {
            sace_git::GitBridgeError::Git(format!("configure saved Git credentials: {error}"))
        })?;
    }
    Ok(())
}

pub(crate) struct RepoGitHost<'a>(pub &'a crate::registry::RepoHandle);

impl sace_git::pr::PrExportHost for RepoGitHost<'_> {
    fn with_store<R>(
        &mut self,
        operation: impl FnOnce(&mut dyn sace_engine::ObjectStore) -> R,
    ) -> R {
        self.0.mcp().with_writer_store(|store| operation(store))
    }

    fn configure_git(
        &self,
        url: &str,
        command: &mut Command,
    ) -> Result<(), sace_git::GitBridgeError> {
        configure_daemon_git(url, command)
    }
}

#[cfg(test)]
mod tests {
    use super::{configure_auth, save_credential};
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_saved_token_overrides_git_helpers_for_its_url() -> super::super::Result<()> {
        let dir = Scratch(
            std::env::temp_dir().join(format!("sace-credential-test-{}", std::process::id())),
        );
        fs::create_dir_all(&dir.0)?;
        let config = dir.0.join("gitconfig");
        fs::write(
            &config,
            "[credential]\nhelper = \"!printf 'username=old\\\\npassword=old\\\\n'\"\n",
        )?;
        let url = "https://sace.example.invalid/team/project.git";
        save_credential(
            &dir.0,
            url,
            Some("fixture-token".into()),
            false,
            Some("fixture-user"),
        )?;
        let mut git = Command::new("git");
        git.args(["credential", "fill"])
            .current_dir(&dir.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure_auth(&dir.0, url, &mut git)?;
        assert!(git.get_args().all(|arg| arg != "fixture-token"));
        let mut child = git.spawn()?;
        let mut input = child
            .stdin
            .take()
            .ok_or("missing credential helper input")?;
        writeln!(input, "url={url}\n")?;
        drop(input);
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout)?;
        assert!(text.lines().any(|line| line == "username=fixture-user"));
        assert!(text.lines().any(|line| line == "password=fixture-token"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = fs::metadata(dir.0.join("credentials.json"))?.permissions();
            assert_eq!(permissions.mode() & 0o777, 0o600);
        }
        Ok(())
    }
}
