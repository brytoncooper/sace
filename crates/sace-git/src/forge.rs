//! Forge port (#219 finding 17): one interface over GitHub (GitHub Enterprise included), GitLab,
//! Bitbucket, `Azure DevOps` and "no forge". [`parse_forge_remote`] turns a Git remote into a
//! [`ForgeRepo`]; a [`ForgePort`] builds the compare / create-PR URL and finds, opens, retargets,
//! updates or closes pull requests through the forge's CLI (`gh`, `glab`) behind a
//! [`CommandRunner`], so every invocation is unit-testable without the network. Forges without a
//! supported CLI return [`ForgeError::Unsupported`] carrying manual instructions.

use crate::pr::is_plain_git_name;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::iter::Peekable;
use std::process::{Command, Stdio};
use std::str::Chars;
use thiserror::Error;

/// The kind of forge hosting the remote (`[bridges.git] forge` in `sace.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForgeKind {
    Github,
    Gitlab,
    Bitbucket,
    AzureDevops,
    None,
}

impl ForgeKind {
    /// Every kind, in `sace.toml` spelling order.
    pub const ALL: [Self; 5] = [
        Self::Github,
        Self::Gitlab,
        Self::Bitbucket,
        Self::AzureDevops,
        Self::None,
    ];

    /// The `sace.toml` spelling: `github`, `gitlab`, `bitbucket`, `azure-devops` or `none`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Gitlab => "gitlab",
            Self::Bitbucket => "bitbucket",
            Self::AzureDevops => "azure-devops",
            Self::None => "none",
        }
    }

    /// Parses the `sace.toml` spelling (see [`ForgeKind::as_str`]); anything else is `None`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

impl fmt::Display for ForgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A Git remote resolved to its forge: credentials stripped, host lower-cased.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeRepo {
    pub kind: ForgeKind,
    /// Host name without port or credentials (`github.com`, `ghe.corp.internal`, ...).
    pub host: String,
    /// GitHub owner, GitLab `group/subgroup`, Bitbucket workspace or project key, or the
    /// `org/project` of an `Azure DevOps` repository.
    pub owner_path: String,
    pub repo: String,
    /// Web URL of the repository; compare and pull request URLs hang off it.
    pub base_url: String,
}

/// Why a forge operation did not happen.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ForgeError {
    /// A branch, PR id or title was refused before it reached a command or URL.
    #[error("invalid forge input: {0}")]
    Invalid(String),
    /// The forge CLI could not start or exited non-zero (`message` is its stderr).
    #[error("`{program}` failed: {message}")]
    Command { program: String, message: String },
    /// The forge CLI succeeded but printed something this port cannot read.
    #[error("unexpected `{program}` output: {output}")]
    Parse { program: String, output: String },
    /// The forge has no supported CLI; `manual` says what to do by hand.
    #[error("no supported CLI for forge `{kind}`: {manual}")]
    Unsupported { kind: ForgeKind, manual: String },
}

/// An open pull request (merge request) found for a head branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingPr {
    /// Forge-local number (`gh` PR number, `glab` MR iid).
    pub id: String,
    pub url: String,
    pub base_branch: String,
}

/// What [`ForgePort::open_pr`] opens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenPrRequest {
    pub base_branch: String,
    pub head_branch: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// A pull request [`ForgePort::open_pr`] opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenedPr {
    pub id: String,
    pub url: String,
}

/// Runs a forge CLI. Production uses [`SystemRunner`]; tests inject a recording mock.
pub trait CommandRunner {
    /// Runs `program` with `args` (no shell) and returns its trimmed stdout.
    fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError>;
}

/// Runs the CLI as a child process with prompts disabled and stdin closed.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError> {
        let failed = |message: String| ForgeError::Command {
            program: program.to_owned(),
            message,
        };
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_PROMPT", "1")
            .output()
            .map_err(|error| failed(error.to_string()))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            Err(failed(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ))
        }
    }
}

/// One forge, whatever its kind: URLs, instructions and pull request operations.
pub trait ForgePort {
    fn kind(&self) -> ForgeKind;

    /// The page that opens a pull request from `head_branch` into `base_branch` (`None` when
    /// there is no forge).
    fn compare_url(&self, base_branch: &str, head_branch: &str) -> Option<String>;

    /// What a human does to open the pull request by hand.
    fn manual_instructions(&self, base_branch: &str, head_branch: &str) -> String;

    /// The open pull request from `head_branch` (same repository), preferring one into
    /// `base_branch`.
    fn find_pr(
        &self,
        head_branch: &str,
        base_branch: &str,
    ) -> Result<Option<ExistingPr>, ForgeError>;

    fn open_pr(&self, req: &OpenPrRequest) -> Result<OpenedPr, ForgeError>;

    fn retarget_pr(&self, pr_id: &str, new_base: &str) -> Result<(), ForgeError>;

    /// The pull request's current description.
    fn pr_body(&self, pr_id: &str) -> Result<String, ForgeError>;

    fn update_pr_body(&self, pr_id: &str, body: &str) -> Result<(), ForgeError>;

    /// Closes the pull request, leaving `reason` as a comment when it is not blank.
    fn close_pr(&self, pr_id: &str, reason: &str) -> Result<(), ForgeError>;
}

/// The [`ForgePort`] for every kind: `gh` for GitHub, `glab` for GitLab, and
/// [`ForgeError::Unsupported`] with manual instructions for the rest.
pub struct CliForge<'r> {
    repo: ForgeRepo,
    runner: Box<dyn CommandRunner + 'r>,
}

impl<'r> CliForge<'r> {
    /// A forge port for `repo` that runs its CLI through `runner`.
    #[must_use]
    pub fn new(repo: ForgeRepo, runner: Box<dyn CommandRunner + 'r>) -> Self {
        Self { repo, runner }
    }

    /// The remote this port talks to.
    #[must_use]
    pub fn repo(&self) -> &ForgeRepo {
        &self.repo
    }

    /// The `--repo` value: `host/owner/repo` for `gh` (so GitHub Enterprise hosts work), the
    /// repository URL for `glab` (unambiguous with nested groups).
    fn repo_arg(&self) -> String {
        if self.repo.kind == ForgeKind::Github {
            format!(
                "{}/{}/{}",
                self.repo.host, self.repo.owner_path, self.repo.repo
            )
        } else {
            self.repo.base_url.clone()
        }
    }

    fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError> {
        self.runner.run(program, args)
    }

    fn unsupported(&self, action: &str) -> ForgeError {
        ForgeError::Unsupported {
            kind: self.repo.kind,
            manual: format!("{action} in the web UI at {}", self.repo.base_url),
        }
    }
}

impl ForgePort for CliForge<'_> {
    fn kind(&self) -> ForgeKind {
        self.repo.kind
    }

    fn compare_url(&self, base_branch: &str, head_branch: &str) -> Option<String> {
        compare_url_for(&self.repo, base_branch, head_branch)
    }

    fn manual_instructions(&self, base_branch: &str, head_branch: &str) -> String {
        manual_instructions_for(&self.repo, base_branch, head_branch)
    }

    fn find_pr(
        &self,
        head_branch: &str,
        base_branch: &str,
    ) -> Result<Option<ExistingPr>, ForgeError> {
        check_branch(head_branch)?;
        check_branch(base_branch)?;
        let repo = self.repo_arg();
        let candidates = match self.repo.kind {
            ForgeKind::Github => {
                let args = owned(&[
                    "pr",
                    "list",
                    "--repo",
                    &repo,
                    "--state",
                    "open",
                    "--head",
                    head_branch,
                    "--limit",
                    "100",
                    "--json",
                    "number,url,baseRefName,isCrossRepository",
                    "--jq",
                    GH_FIND_JQ,
                ]);
                parse_gh_pr_list(&self.run("gh", &args)?)?
            }
            ForgeKind::Gitlab => {
                let args = owned(&[
                    "mr",
                    "list",
                    "--repo",
                    &repo,
                    "--source-branch",
                    head_branch,
                    "--output",
                    "json",
                ]);
                parse_glab_mr_list(&self.run("glab", &args)?, &self.repo.base_url)?
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(self.unsupported(&format!(
                    "look for an open pull request from `{head_branch}`"
                )));
            }
        };
        Ok(pick_existing(candidates, base_branch))
    }

    fn open_pr(&self, req: &OpenPrRequest) -> Result<OpenedPr, ForgeError> {
        check_branch(&req.base_branch)?;
        check_branch(&req.head_branch)?;
        if req.title.trim().is_empty() {
            return Err(ForgeError::Invalid("pull request title is empty".into()));
        }
        let repo = self.repo_arg();
        let (program, url_marker, args) = match self.repo.kind {
            ForgeKind::Github => {
                let mut args = owned(&[
                    "pr",
                    "create",
                    "--repo",
                    &repo,
                    "--base",
                    &req.base_branch,
                    "--head",
                    &req.head_branch,
                ]);
                args.push(format!("--title={}", req.title));
                args.push(format!("--body={}", req.body));
                if req.draft {
                    args.push("--draft".to_owned());
                }
                ("gh", "/pull/", args)
            }
            ForgeKind::Gitlab => {
                let mut args = owned(&[
                    "mr",
                    "create",
                    "--repo",
                    &repo,
                    "--source-branch",
                    &req.head_branch,
                    "--target-branch",
                    &req.base_branch,
                ]);
                args.push(format!("--title={}", req.title));
                args.push(format!("--description={}", req.body));
                if req.draft {
                    args.push("--draft".to_owned());
                }
                args.push("--yes".to_owned());
                ("glab", "/-/merge_requests/", args)
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(ForgeError::Unsupported {
                    kind: self.repo.kind,
                    manual: self.manual_instructions(&req.base_branch, &req.head_branch),
                });
            }
        };
        let output = self.run(program, &args)?;
        opened_from_output(program, &output, url_marker)
    }

    fn retarget_pr(&self, pr_id: &str, new_base: &str) -> Result<(), ForgeError> {
        check_pr_id(pr_id)?;
        check_branch(new_base)?;
        let repo = self.repo_arg();
        match self.repo.kind {
            ForgeKind::Github => {
                let args = owned(&["pr", "edit", pr_id, "--repo", &repo, "--base", new_base]);
                self.run("gh", &args)?;
            }
            ForgeKind::Gitlab => {
                let args = owned(&[
                    "mr",
                    "update",
                    pr_id,
                    "--repo",
                    &repo,
                    "--target-branch",
                    new_base,
                ]);
                self.run("glab", &args)?;
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(self.unsupported(&format!(
                    "change the target branch of pull request {pr_id} to `{new_base}`"
                )));
            }
        }
        Ok(())
    }

    fn pr_body(&self, pr_id: &str) -> Result<String, ForgeError> {
        check_pr_id(pr_id)?;
        let repo = self.repo_arg();
        match self.repo.kind {
            ForgeKind::Github => {
                let args = owned(&[
                    "pr", "view", pr_id, "--repo", &repo, "--json", "body", "--jq", ".body",
                ]);
                self.run("gh", &args)
            }
            ForgeKind::Gitlab => {
                let args = owned(&["mr", "view", pr_id, "--repo", &repo, "--output", "json"]);
                let output = self.run("glab", &args)?;
                // `glab mr view --output json` prints one object; read it as a one-element array.
                json_array_of_objects(&format!("[{output}]"))
                    .and_then(|mut objects| objects.pop())
                    .and_then(|mut fields| fields.remove("description"))
                    .map(|body| if body == "null" { String::new() } else { body })
                    .ok_or_else(|| parse_error("glab", &output))
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                Err(self.unsupported(&format!("read the description of pull request {pr_id}")))
            }
        }
    }

    fn update_pr_body(&self, pr_id: &str, body: &str) -> Result<(), ForgeError> {
        check_pr_id(pr_id)?;
        let repo = self.repo_arg();
        match self.repo.kind {
            ForgeKind::Github => {
                let mut args = owned(&["pr", "edit", pr_id, "--repo", &repo]);
                args.push(format!("--body={body}"));
                self.run("gh", &args)?;
            }
            ForgeKind::Gitlab => {
                let mut args = owned(&["mr", "update", pr_id, "--repo", &repo]);
                args.push(format!("--description={body}"));
                self.run("glab", &args)?;
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(
                    self.unsupported(&format!("replace the description of pull request {pr_id}"))
                );
            }
        }
        Ok(())
    }

    fn close_pr(&self, pr_id: &str, reason: &str) -> Result<(), ForgeError> {
        check_pr_id(pr_id)?;
        let repo = self.repo_arg();
        let reason = reason.trim();
        match self.repo.kind {
            ForgeKind::Github => {
                let mut args = owned(&["pr", "close", pr_id, "--repo", &repo]);
                if !reason.is_empty() {
                    args.push(format!("--comment={reason}"));
                }
                self.run("gh", &args)?;
            }
            ForgeKind::Gitlab => {
                if !reason.is_empty() {
                    let mut note = owned(&["mr", "note", "create", pr_id, "--repo", &repo]);
                    note.push(format!("--message={reason}"));
                    self.run("glab", &note)?;
                }
                self.run("glab", &owned(&["mr", "close", pr_id, "--repo", &repo]))?;
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(
                    self.unsupported(&format!("close pull request {pr_id} (reason: {reason})"))
                );
            }
        }
        Ok(())
    }
}

impl fmt::Debug for CliForge<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CliForge")
            .field("repo", &self.repo)
            .finish_non_exhaustive()
    }
}

/// The forge port for `repo`, running its CLI as a child process.
#[must_use]
pub fn forge_for(repo: ForgeRepo) -> Box<dyn ForgePort> {
    forge_with_runner(repo, Box::new(SystemRunner))
}

/// The forge port for `repo`, running its CLI through `runner` (tests pass a mock).
#[must_use]
pub fn forge_with_runner<'r>(
    repo: ForgeRepo,
    runner: Box<dyn CommandRunner + 'r>,
) -> Box<dyn ForgePort + 'r> {
    Box::new(CliForge::new(repo, runner))
}

/// Parses a Git remote (`https://`, `http://`, `ssh://` or SCP-style `[user@]host:path`) into
/// its forge repository. Embedded credentials are dropped and never echoed in errors.
/// `explicit_kind` (`[bridges.git] forge`) overrides host-based detection, which only knows
/// `github.*`, `gitlab.*`, `bitbucket.*`, `dev.azure.com` and `*.visualstudio.com` and falls back
/// to [`ForgeKind::None`]. `explicit_host` (`[bridges.git] forge_host`, `host[:port]`) replaces
/// the web host, for example when the SSH host differs from the web UI host.
pub fn parse_forge_remote(
    remote_url: &str,
    explicit_kind: Option<ForgeKind>,
    explicit_host: Option<&str>,
) -> Result<ForgeRepo, String> {
    let remote = split_remote(remote_url.trim())?;
    let (host, web_root) = if let Some(value) = explicit_host {
        let (host, port) = parse_forge_host(value)?;
        let root = web_root("https", &host, port.as_deref());
        (host, root)
    } else {
        let host = web_host(&remote.host);
        let root = web_root(remote.web_scheme, &host, remote.web_port.as_deref());
        (host, root)
    };
    let kind = explicit_kind.unwrap_or_else(|| detect_kind(&host));
    let (owner_path, repo, base_url) = match kind {
        ForgeKind::Github => match remote.segments.as_slice() {
            [owner, repo] => (
                owner.clone(),
                repo.clone(),
                format!("{web_root}/{owner}/{repo}"),
            ),
            _ => return Err("a GitHub remote path must be `owner/repo`".into()),
        },
        ForgeKind::Gitlab | ForgeKind::None => {
            let Some((repo, owners)) = remote.segments.split_last() else {
                return Err("remote path is empty".into());
            };
            if kind == ForgeKind::Gitlab && owners.is_empty() {
                return Err("a GitLab remote path must be `group[/subgroup...]/repo`".into());
            }
            let base_url = format!("{web_root}/{}", remote.segments.join("/"));
            (owners.join("/"), repo.clone(), base_url)
        }
        ForgeKind::Bitbucket => bitbucket_parts(&host, &web_root, &remote.segments)?,
        ForgeKind::AzureDevops => azure_parts(&web_root, &remote.segments)?,
    };
    Ok(ForgeRepo {
        kind,
        host,
        owner_path,
        repo,
        base_url,
    })
}

/// Validates `[bridges.git] forge_host`: a plain host name with an optional `:port`, so no
/// scheme, credentials, path, option or whitespace reaches a URL or `--repo` argument.
pub fn parse_forge_host(value: &str) -> Result<(String, Option<String>), String> {
    let (host, port) = value
        .rsplit_once(':')
        .map_or((value, None), |(host, port)| (host, Some(port)));
    let host = host.to_ascii_lowercase();
    if !is_plain_host(&host) || port.is_some_and(|port| !is_port(port)) {
        return Err(format!(
            "forge host `{value}` must be a plain host name with an optional `:port` (no \
             scheme, credentials, path or whitespace)"
        ));
    }
    Ok((host, port.map(str::to_owned)))
}

/// The `gh pr list --jq` filter: same-repository PRs as `number<TAB>url<TAB>base` lines.
const GH_FIND_JQ: &str =
    ".[] | select(.isCrossRepository == false) | [.number,.url,.baseRefName] | @tsv";

const BITBUCKET_CLOUD: &str = "bitbucket.org";
const AZURE_DEVOPS: &str = "dev.azure.com";

/// A remote split into host, web scheme / port and plain path segments.
struct ParsedRemote {
    host: String,
    web_scheme: &'static str,
    web_port: Option<String>,
    segments: Vec<String>,
}

fn split_remote(url: &str) -> Result<ParsedRemote, String> {
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("remote URL must be non-empty with no whitespace or control characters".into());
    }
    let (scheme, authority, path) = if let Some((scheme, rest)) = url.split_once("://") {
        let (authority, path) = rest
            .split_once('/')
            .ok_or("remote URL has no repository path")?;
        (scheme.to_ascii_lowercase(), authority, path)
    } else {
        let (authority, path) = url
            .split_once(':')
            .filter(|(authority, _)| !authority.contains('/'))
            .ok_or("remote is neither a URL nor SCP-style `host:path`")?;
        ("scp".to_owned(), authority, path)
    };
    // Credentials (`user:token@`) are dropped here and never echoed.
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) if scheme != "scp" => (host, Some(port)),
        _ => (host_port, None),
    };
    let host = host.to_ascii_lowercase();
    if !is_plain_host(&host) {
        return Err(format!("remote host `{host}` is not a plain host name"));
    }
    if port.is_some_and(|port| !is_port(port)) {
        return Err("remote port is not a number from 1 to 65535".into());
    }
    let (web_scheme, web_port) = match scheme.as_str() {
        "https" => ("https", port),
        "http" => ("http", port),
        "ssh" | "git+ssh" | "ssh+git" | "scp" => ("https", None),
        other => {
            return Err(format!(
                "unsupported remote scheme `{other}` (use https, http, ssh or `host:path`)"
            ));
        }
    };
    Ok(ParsedRemote {
        host,
        web_scheme,
        web_port: web_port.map(str::to_owned),
        segments: path_segments(path)?,
    })
}

fn path_segments(path: &str) -> Result<Vec<String>, String> {
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let segments: Vec<String> = path.split('/').map(str::to_owned).collect();
    if path.is_empty() || !segments.iter().all(|segment| is_plain_segment(segment)) {
        return Err(
            "remote path must be `/`-separated plain names (letters, digits, `.`, `_`, `-`, \
             `~`, `%`) with no empty, `.` or `..` segment and none starting with `-`"
                .into(),
        );
    }
    Ok(segments)
}

fn is_plain_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('-')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-~%".contains(&b))
}

fn is_plain_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['-', '.'])
        && !host.ends_with(['-', '.'])
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

fn is_port(port: &str) -> bool {
    port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|n| n > 0)
}

/// The web host for an SSH-only host name.
fn web_host(host: &str) -> String {
    match host {
        "ssh.github.com" => "github.com",
        "ssh.dev.azure.com" | "vs-ssh.visualstudio.com" => AZURE_DEVOPS,
        other => other,
    }
    .to_owned()
}

fn web_root(scheme: &str, host: &str, port: Option<&str>) -> String {
    port.map_or_else(
        || format!("{scheme}://{host}"),
        |port| format!("{scheme}://{host}:{port}"),
    )
}

fn detect_kind(host: &str) -> ForgeKind {
    if host.starts_with("github.") {
        ForgeKind::Github
    } else if host.starts_with("gitlab.") {
        ForgeKind::Gitlab
    } else if host.starts_with("bitbucket.") {
        ForgeKind::Bitbucket
    } else if host == AZURE_DEVOPS || host.ends_with(".visualstudio.com") {
        ForgeKind::AzureDevops
    } else {
        ForgeKind::None
    }
}

/// Bitbucket Cloud is `workspace/repo`; Bitbucket Server / Data Center clones from
/// `[context/]scm/KEY/repo` (HTTP) or `KEY/repo` (SSH) and browses `projects/KEY/repos/repo`
/// (`users/name/repos/repo` for a `~name` personal project).
fn bitbucket_parts(
    host: &str,
    web_root: &str,
    segments: &[String],
) -> Result<(String, String, String), String> {
    if host == BITBUCKET_CLOUD {
        return match segments {
            [workspace, repo] => Ok((
                workspace.clone(),
                repo.clone(),
                format!("{web_root}/{workspace}/{repo}"),
            )),
            _ => Err("a Bitbucket Cloud remote path must be `workspace/repo`".into()),
        };
    }
    let (context, rest) = match segments.iter().position(|segment| segment == "scm") {
        Some(index) => (&segments[..index], &segments[index + 1..]),
        None => (&segments[..0], segments),
    };
    let [key, repo] = rest else {
        return Err("a Bitbucket Server remote path must be `[scm/]PROJECT/repo`".into());
    };
    let mut root = web_root.to_owned();
    for part in context {
        root.push('/');
        root.push_str(part);
    }
    let owner = key
        .strip_prefix('~')
        .map_or_else(|| format!("projects/{key}"), |user| format!("users/{user}"));
    Ok((
        key.clone(),
        repo.clone(),
        format!("{root}/{owner}/repos/{repo}"),
    ))
}

/// `Azure DevOps` clones from `org/project/_git/repo` (HTTPS; on-premises collections add
/// segments before `_git`) or `v3/org/project/repo` (SSH).
fn azure_parts(web_root: &str, segments: &[String]) -> Result<(String, String, String), String> {
    if let [v3, org, project, repo] = segments
        && v3 == "v3"
    {
        return Ok((
            format!("{org}/{project}"),
            repo.clone(),
            format!("{web_root}/{org}/{project}/_git/{repo}"),
        ));
    }
    match segments.iter().position(|segment| segment == "_git") {
        Some(index) if index > 0 && index + 2 == segments.len() => {
            let owner = segments[..index].join("/");
            let repo = segments[index + 1].clone();
            let base_url = format!("{web_root}/{owner}/_git/{repo}");
            Ok((owner, repo, base_url))
        }
        _ => Err(
            "an Azure DevOps remote path must be `org/project/_git/repo` (HTTPS) or \
             `v3/org/project/repo` (SSH)"
                .into(),
        ),
    }
}

fn compare_url_for(repo: &ForgeRepo, base_branch: &str, head_branch: &str) -> Option<String> {
    let url = &repo.base_url;
    let base = percent_encode(base_branch, false);
    let head = percent_encode(head_branch, false);
    match repo.kind {
        ForgeKind::Github => Some(format!(
            "{url}/compare/{}...{}?expand=1",
            percent_encode(base_branch, true),
            percent_encode(head_branch, true)
        )),
        ForgeKind::Gitlab => Some(format!(
            "{url}/-/merge_requests/new?merge_request%5Bsource_branch%5D={head}\
             &merge_request%5Btarget_branch%5D={base}"
        )),
        ForgeKind::Bitbucket if repo.host == BITBUCKET_CLOUD => {
            Some(format!("{url}/pull-requests/new?source={head}&dest={base}"))
        }
        ForgeKind::Bitbucket => Some(format!(
            "{url}/pull-requests?create&sourceBranch=refs%2Fheads%2F{head}\
             &targetBranch=refs%2Fheads%2F{base}"
        )),
        ForgeKind::AzureDevops => Some(format!(
            "{url}/pullrequestcreate?sourceRef={head}&targetRef={base}"
        )),
        ForgeKind::None => None,
    }
}

fn manual_instructions_for(repo: &ForgeRepo, base_branch: &str, head_branch: &str) -> String {
    if let Some(url) = compare_url_for(repo, base_branch, head_branch) {
        format!(
            "Push `{head_branch}` to the remote, then open a pull request from `{head_branch}` \
             into `{base_branch}`: {url}"
        )
    } else {
        format!(
            "No forge is configured for {}: push `{head_branch}` and open a pull request (or \
             send the patch) from `{head_branch}` into `{base_branch}` by hand. Set \
             `[bridges.git] forge` in sace.toml for compare links and pull request automation.",
            repo.base_url
        )
    }
}

/// Percent-encodes everything but RFC 3986 unreserved bytes (and `/` when `keep_slash`).
fn percent_encode(text: &str, keep_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) || (keep_slash && byte == b'/') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    out
}

fn check_branch(name: &str) -> Result<(), ForgeError> {
    if is_plain_git_name(name) {
        Ok(())
    } else {
        Err(ForgeError::Invalid(format!("invalid branch name `{name}`")))
    }
}

fn is_pr_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

fn check_pr_id(id: &str) -> Result<(), ForgeError> {
    if is_pr_id(id) {
        Ok(())
    } else {
        Err(ForgeError::Invalid(format!(
            "pull request id `{id}` is not a number"
        )))
    }
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| String::from(*arg)).collect()
}

fn parse_error(program: &str, output: &str) -> ForgeError {
    ForgeError::Parse {
        program: program.to_owned(),
        output: output.chars().take(200).collect(),
    }
}

/// The candidate into `base_branch`, else the first one.
fn pick_existing(candidates: Vec<ExistingPr>, base_branch: &str) -> Option<ExistingPr> {
    let mut candidates = candidates.into_iter();
    let first = candidates.next()?;
    if first.base_branch == base_branch {
        return Some(first);
    }
    Some(
        candidates
            .find(|pr| pr.base_branch == base_branch)
            .unwrap_or(first),
    )
}

/// Reads `gh pr list ... --jq GH_FIND_JQ` output.
fn parse_gh_pr_list(output: &str) -> Result<Vec<ExistingPr>, ForgeError> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut fields = line.split('\t');
            match (fields.next(), fields.next(), fields.next(), fields.next()) {
                (Some(id), Some(url), Some(base), None) if is_pr_id(id) => Ok(ExistingPr {
                    id: id.to_owned(),
                    url: url.to_owned(),
                    base_branch: base.to_owned(),
                }),
                _ => Err(parse_error("gh", line)),
            }
        })
        .collect()
}

/// Reads `glab mr list --output json`: the top-level `iid`, `target_branch` and `web_url` of
/// each merge request (nested `author` / `assignee` objects carry their own `web_url`), skipping
/// merge requests from a fork.
fn parse_glab_mr_list(output: &str, base_url: &str) -> Result<Vec<ExistingPr>, ForgeError> {
    if output.trim().is_empty() {
        return Ok(Vec::new());
    }
    let objects = json_array_of_objects(output).ok_or_else(|| parse_error("glab", output))?;
    let mut found = Vec::new();
    for fields in objects {
        if let (Some(source), Some(target)) = (
            fields.get("source_project_id"),
            fields.get("target_project_id"),
        ) && source != target
        {
            continue;
        }
        let (Some(id), Some(base)) = (fields.get("iid"), fields.get("target_branch")) else {
            return Err(parse_error("glab", output));
        };
        if !is_pr_id(id) {
            return Err(parse_error("glab", output));
        }
        let url = fields
            .get("web_url")
            .cloned()
            .unwrap_or_else(|| format!("{base_url}/-/merge_requests/{id}"));
        found.push(ExistingPr {
            id: id.clone(),
            url,
            base_branch: base.clone(),
        });
    }
    Ok(found)
}

/// The pull request URL `gh pr create` / `glab mr create` printed (the last token containing
/// `url_marker`) and the number it ends with.
fn opened_from_output(
    program: &str,
    output: &str,
    url_marker: &str,
) -> Result<OpenedPr, ForgeError> {
    output
        .split_whitespace()
        .rev()
        .find(|token| token.contains(url_marker))
        .and_then(|url| {
            let id = url.trim_end_matches('/').rsplit('/').next()?;
            is_pr_id(id).then(|| OpenedPr {
                id: id.to_owned(),
                url: url.to_owned(),
            })
        })
        .ok_or_else(|| parse_error(program, output))
}

/// The top-level scalar fields of each object in a JSON array (`[{"k": v, ...}, ...]`): strings
/// unescaped, numbers / booleans / `null` verbatim, nested objects and arrays skipped. `None`
/// when the text is not such an array. Enough to read CLI output without a JSON dependency.
fn json_array_of_objects(text: &str) -> Option<Vec<BTreeMap<String, String>>> {
    let mut scan = JsonScan {
        chars: text.chars().peekable(),
    };
    let mut objects = Vec::new();
    scan.eat('[')?;
    if scan.eat(']').is_none() {
        loop {
            objects.push(scan.object()?);
            if scan.eat(',').is_some() {
                continue;
            }
            scan.eat(']')?;
            break;
        }
    }
    scan.skip_whitespace();
    scan.chars.peek().is_none().then_some(objects)
}

struct JsonScan<'a> {
    chars: Peekable<Chars<'a>>,
}

impl JsonScan<'_> {
    fn skip_whitespace(&mut self) {
        while self.chars.next_if(|c| c.is_whitespace()).is_some() {}
    }

    fn eat(&mut self, want: char) -> Option<()> {
        self.skip_whitespace();
        self.chars.next_if_eq(&want).map(|_| ())
    }

    fn object(&mut self) -> Option<BTreeMap<String, String>> {
        self.eat('{')?;
        let mut fields = BTreeMap::new();
        if self.eat('}').is_some() {
            return Some(fields);
        }
        loop {
            let key = self.string()?;
            self.eat(':')?;
            self.skip_whitespace();
            match self.chars.peek().copied()? {
                '"' => {
                    fields.insert(key, self.string()?);
                }
                '{' | '[' => self.skip_nested()?,
                _ => {
                    fields.insert(key, self.scalar()?);
                }
            }
            if self.eat(',').is_some() {
                continue;
            }
            self.eat('}')?;
            return Some(fields);
        }
    }

    fn string(&mut self) -> Option<String> {
        self.eat('"')?;
        let mut out = String::new();
        loop {
            match self.chars.next()? {
                '"' => return Some(out),
                '\\' => match self.chars.next()? {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'u' => {
                        let hex: String =
                            (0..4).map(|_| self.chars.next()).collect::<Option<_>>()?;
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                    }
                    escaped => out.push(escaped),
                },
                c => out.push(c),
            }
        }
    }

    fn scalar(&mut self) -> Option<String> {
        let mut out = String::new();
        while let Some(c) = self
            .chars
            .next_if(|c| !c.is_whitespace() && !matches!(c, ',' | '}' | ']'))
        {
            out.push(c);
        }
        (!out.is_empty()).then_some(out)
    }

    /// Skips one object or array (the next char is `{` or `[`), strings included.
    fn skip_nested(&mut self) -> Option<()> {
        let mut depth = 0_usize;
        loop {
            let c = self.chars.peek().copied()?;
            if c == '"' {
                self.string()?;
                continue;
            }
            self.chars.next();
            if c == '{' || c == '[' {
                depth += 1;
            } else if c == '}' || c == ']' {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CommandRunner, ExistingPr, ForgeError, ForgeKind, ForgePort, ForgeRepo, OpenPrRequest,
        OpenedPr, forge_with_runner, json_array_of_objects, parse_forge_host, parse_forge_remote,
    };
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    type Calls = Arc<Mutex<Vec<Vec<String>>>>;
    type Reply = Result<String, ForgeError>;

    /// Records every invocation and answers with queued replies (empty stdout once drained).
    struct MockRunner {
        calls: Calls,
        replies: Mutex<VecDeque<Reply>>,
    }

    impl CommandRunner for MockRunner {
        fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError> {
            let mut call = vec![program.to_owned()];
            call.extend(args.iter().cloned());
            self.calls.lock().unwrap().push(call);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(String::new()))
        }
    }

    fn mock_forge(
        remote: &str,
        kind: Option<ForgeKind>,
        replies: Vec<Reply>,
    ) -> (Box<dyn ForgePort>, Calls) {
        let calls = Calls::default();
        let runner = MockRunner {
            calls: Arc::clone(&calls),
            replies: Mutex::new(replies.into()),
        };
        let repo = parse_forge_remote(remote, kind, None).unwrap();
        (forge_with_runner(repo, Box::new(runner)), calls)
    }

    fn replies(texts: &[&str]) -> Vec<Reply> {
        texts.iter().map(|text| Ok(String::from(*text))).collect()
    }

    fn argv(call: &[&str]) -> Vec<String> {
        call.iter().map(|arg| String::from(*arg)).collect()
    }

    fn parsed(remote: &str, kind: Option<ForgeKind>) -> ForgeRepo {
        parse_forge_remote(remote, kind, None).unwrap()
    }

    fn request(title: &str, body: &str, draft: bool) -> OpenPrRequest {
        OpenPrRequest {
            base_branch: "main".into(),
            head_branch: "feature/x".into(),
            title: title.into(),
            body: body.into(),
            draft,
        }
    }

    #[test]
    fn forge_kind_round_trips_its_config_spelling() {
        for kind in ForgeKind::ALL {
            assert_eq!(ForgeKind::parse(kind.as_str()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(
            ForgeKind::parse("azure-devops"),
            Some(ForgeKind::AzureDevops)
        );
        assert_eq!(ForgeKind::parse("GitHub"), None);
    }

    #[test]
    fn parses_github_remotes_in_every_url_form_and_strips_credentials() {
        let expected = ForgeRepo {
            kind: ForgeKind::Github,
            host: "github.com".into(),
            owner_path: "acme".into(),
            repo: "widgets".into(),
            base_url: "https://github.com/acme/widgets".into(),
        };
        for remote in [
            "https://github.com/acme/widgets.git",
            "https://github.com/acme/widgets/",
            "git@github.com:acme/widgets.git",
            "ssh://git@github.com/acme/widgets.git",
            "ssh://git@ssh.github.com:443/acme/widgets.git",
            "https://x-access-token:ghp_SECRET123@github.com/acme/widgets.git",
            "  HTTPS://GitHub.com/acme/widgets.git  ",
        ] {
            let repo = parsed(remote, None);
            assert_eq!(repo, expected, "{remote}");
            assert!(!format!("{repo:?}").contains("SECRET"), "{remote}");
        }
    }

    #[test]
    fn github_enterprise_is_explicit_and_keeps_its_own_host_and_port() {
        let remote = "git@ghe.corp.internal:platform/api.git";
        assert_eq!(parsed(remote, None).kind, ForgeKind::None);
        let ghe = parsed(remote, Some(ForgeKind::Github));
        assert_eq!(
            (
                ghe.host.as_str(),
                ghe.owner_path.as_str(),
                ghe.repo.as_str()
            ),
            ("ghe.corp.internal", "platform", "api")
        );
        assert_eq!(ghe.base_url, "https://ghe.corp.internal/platform/api");
        let port = parsed(
            "https://ghe.corp.internal:8443/platform/api.git",
            Some(ForgeKind::Github),
        );
        assert_eq!(port.host, "ghe.corp.internal");
        assert_eq!(port.base_url, "https://ghe.corp.internal:8443/platform/api");
        let pinned = parse_forge_remote(
            "git@ssh-git.corp.internal:platform/api.git",
            Some(ForgeKind::Github),
            Some("GHE.corp.internal:8443"),
        )
        .unwrap();
        assert_eq!(pinned.host, "ghe.corp.internal");
        assert_eq!(
            pinned.base_url,
            "https://ghe.corp.internal:8443/platform/api"
        );
        assert_eq!(
            parsed("https://github.example.com/a/b", None).kind,
            ForgeKind::Github
        );
    }

    #[test]
    fn gitlab_keeps_nested_subgroups_in_the_owner_path() {
        assert_eq!(
            parsed("git@gitlab.com:org/sub/repo.git", None),
            ForgeRepo {
                kind: ForgeKind::Gitlab,
                host: "gitlab.com".into(),
                owner_path: "org/sub".into(),
                repo: "repo".into(),
                base_url: "https://gitlab.com/org/sub/repo".into(),
            }
        );
        let hosted = parsed("https://gitlab.corp.internal/a/b/c/svc.git", None);
        assert_eq!(
            (hosted.kind, hosted.owner_path.as_str()),
            (ForgeKind::Gitlab, "a/b/c")
        );
        let explicit = parsed(
            "ssh://git@code.corp.internal:2222/team/svc.git",
            Some(ForgeKind::Gitlab),
        );
        assert_eq!(explicit.base_url, "https://code.corp.internal/team/svc");
        assert!(parse_forge_remote("https://gitlab.com/solo", None, None).is_err());
    }

    #[test]
    fn bitbucket_cloud_and_server_remotes_map_to_their_web_urls() {
        let cloud = parsed("git@bitbucket.org:team/app.git", None);
        assert_eq!(
            (
                cloud.kind,
                cloud.owner_path.as_str(),
                cloud.base_url.as_str()
            ),
            (
                ForgeKind::Bitbucket,
                "team",
                "https://bitbucket.org/team/app"
            )
        );
        let server = parsed(
            "https://bb.corp.internal/scm/PROJ/app.git",
            Some(ForgeKind::Bitbucket),
        );
        assert_eq!(server.owner_path, "PROJ");
        assert_eq!(
            server.base_url,
            "https://bb.corp.internal/projects/PROJ/repos/app"
        );
        let ssh = parsed(
            "ssh://git@bb.corp.internal:7999/proj/app.git",
            Some(ForgeKind::Bitbucket),
        );
        assert_eq!(ssh.host, "bb.corp.internal");
        assert_eq!(
            ssh.base_url,
            "https://bb.corp.internal/projects/proj/repos/app"
        );
        let personal = parsed(
            "https://bb.corp.internal/context/scm/~alice/app.git",
            Some(ForgeKind::Bitbucket),
        );
        assert_eq!(
            personal.base_url,
            "https://bb.corp.internal/context/users/alice/repos/app"
        );
    }

    #[test]
    fn azure_devops_https_and_ssh_v3_remotes_agree() {
        let expected = ForgeRepo {
            kind: ForgeKind::AzureDevops,
            host: "dev.azure.com".into(),
            owner_path: "acme/Platform".into(),
            repo: "api".into(),
            base_url: "https://dev.azure.com/acme/Platform/_git/api".into(),
        };
        for remote in [
            "https://acme@dev.azure.com/acme/Platform/_git/api",
            "https://dev.azure.com/acme/Platform/_git/api",
            "git@ssh.dev.azure.com:v3/acme/Platform/api",
        ] {
            assert_eq!(parsed(remote, None), expected, "{remote}");
        }
        let legacy = parsed("https://acme.visualstudio.com/Platform/_git/api", None);
        assert_eq!(
            (legacy.kind, legacy.base_url.as_str()),
            (
                ForgeKind::AzureDevops,
                "https://acme.visualstudio.com/Platform/_git/api"
            )
        );
        assert!(parse_forge_remote("https://dev.azure.com/acme/Platform/api", None, None).is_err());
    }

    #[test]
    fn hostile_remotes_and_hosts_are_refused_without_echoing_credentials() {
        for remote in [
            "",
            "   ",
            "ext::sh -c id",
            "file:///tmp/repo.git",
            "https://-evil.example/a/b",
            "https://github.com/acme/../b",
            "https://github.com/acme/-b",
            "https://github.com/acme",
            "https://[::1]/a/b",
            "https://github.com:x/a/b",
            "github.com/acme/widgets",
        ] {
            assert!(parse_forge_remote(remote, None, None).is_err(), "{remote}");
        }
        let err =
            parse_forge_remote("https://user:hunter2@github.com/acme", None, None).unwrap_err();
        assert!(!err.contains("hunter2"), "{err}");
        for host in [
            "",
            "evil.example/path",
            "https://ghe.example",
            "-x",
            "a b",
            "user@ghe.example",
            "ghe.example:0",
            "ghe.example:99999",
        ] {
            assert!(parse_forge_host(host).is_err(), "{host}");
            let remote = "git@ghe.example:a/b.git";
            assert!(
                parse_forge_remote(remote, Some(ForgeKind::Github), Some(host)).is_err(),
                "{host}"
            );
        }
    }

    #[test]
    fn compare_urls_cover_every_forge_and_encode_branch_names() {
        let cases = [
            (
                "https://github.com/acme/widgets.git",
                None,
                Some("https://github.com/acme/widgets/compare/main...feature/x%2By?expand=1"),
            ),
            (
                "git@ghe.corp.internal:platform/api.git",
                Some(ForgeKind::Github),
                Some(
                    "https://ghe.corp.internal/platform/api/compare/main...feature/x%2By?expand=1",
                ),
            ),
            (
                "git@gitlab.com:org/sub/repo.git",
                None,
                Some(
                    "https://gitlab.com/org/sub/repo/-/merge_requests/new?merge_request%5Bsource_branch%5D=feature%2Fx%2By&merge_request%5Btarget_branch%5D=main",
                ),
            ),
            (
                "git@bitbucket.org:team/app.git",
                None,
                Some(
                    "https://bitbucket.org/team/app/pull-requests/new?source=feature%2Fx%2By&dest=main",
                ),
            ),
            (
                "https://bb.corp.internal/scm/PROJ/app.git",
                Some(ForgeKind::Bitbucket),
                Some(
                    "https://bb.corp.internal/projects/PROJ/repos/app/pull-requests?create&sourceBranch=refs%2Fheads%2Ffeature%2Fx%2By&targetBranch=refs%2Fheads%2Fmain",
                ),
            ),
            (
                "git@ssh.dev.azure.com:v3/acme/Platform/api",
                None,
                Some(
                    "https://dev.azure.com/acme/Platform/_git/api/pullrequestcreate?sourceRef=feature%2Fx%2By&targetRef=main",
                ),
            ),
            ("https://code.example.org/team/app.git", None, None),
        ];
        for (remote, kind, expected) in cases {
            let (forge, calls) = mock_forge(remote, kind, Vec::new());
            assert_eq!(
                forge.compare_url("main", "feature/x+y").as_deref(),
                expected,
                "{remote}"
            );
            let manual = forge.manual_instructions("main", "feature/x+y");
            assert!(
                manual.contains("`feature/x+y`") && manual.contains("`main`"),
                "{manual}"
            );
            if let Some(url) = expected {
                assert!(manual.contains(url), "{manual}");
            } else {
                assert_eq!(forge.kind(), ForgeKind::None);
                assert!(manual.contains("[bridges.git] forge"), "{manual}");
            }
            assert!(calls.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn github_and_enterprise_drive_gh_with_a_host_qualified_repo() {
        let list = "12\thttps://ghe.corp.internal/platform/api/pull/12\tdev\n\
                    13\thttps://ghe.corp.internal/platform/api/pull/13\tmain\n";
        let created = "Creating pull request\nhttps://ghe.corp.internal/platform/api/pull/42\n";
        let (forge, calls) = mock_forge(
            "git@ghe.corp.internal:platform/api.git",
            Some(ForgeKind::Github),
            replies(&[list, "", created]),
        );
        assert_eq!(
            forge.find_pr("feature/x", "main").unwrap(),
            Some(ExistingPr {
                id: "13".into(),
                url: "https://ghe.corp.internal/platform/api/pull/13".into(),
                base_branch: "main".into(),
            })
        );
        assert_eq!(forge.find_pr("feature/x", "main").unwrap(), None);
        let opened = forge
            .open_pr(&request("Add x", "--body that looks like a flag", true))
            .unwrap();
        assert_eq!(
            opened,
            OpenedPr {
                id: "42".into(),
                url: "https://ghe.corp.internal/platform/api/pull/42".into(),
            }
        );
        forge.retarget_pr("42", "release/1").unwrap();
        forge.update_pr_body("42", "new body").unwrap();
        forge.close_pr("42", "superseded by #43").unwrap();
        forge.close_pr("42", "  ").unwrap();
        let repo = "ghe.corp.internal/platform/api";
        let find = argv(&[
            "gh",
            "pr",
            "list",
            "--repo",
            repo,
            "--state",
            "open",
            "--head",
            "feature/x",
            "--limit",
            "100",
            "--json",
            "number,url,baseRefName,isCrossRepository",
            "--jq",
            ".[] | select(.isCrossRepository == false) | [.number,.url,.baseRefName] | @tsv",
        ]);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                find.clone(),
                find,
                argv(&[
                    "gh",
                    "pr",
                    "create",
                    "--repo",
                    repo,
                    "--base",
                    "main",
                    "--head",
                    "feature/x",
                    "--title=Add x",
                    "--body=--body that looks like a flag",
                    "--draft",
                ]),
                argv(&[
                    "gh",
                    "pr",
                    "edit",
                    "42",
                    "--repo",
                    repo,
                    "--base",
                    "release/1"
                ]),
                argv(&["gh", "pr", "edit", "42", "--repo", repo, "--body=new body"]),
                argv(&[
                    "gh",
                    "pr",
                    "close",
                    "42",
                    "--repo",
                    repo,
                    "--comment=superseded by #43",
                ]),
                argv(&["gh", "pr", "close", "42", "--repo", repo]),
            ]
        );

        let (dotcom, calls) = mock_forge("https://github.com/acme/widgets.git", None, Vec::new());
        assert_eq!(dotcom.find_pr("feature/x", "main").unwrap(), None);
        assert_eq!(calls.lock().unwrap()[0][4], "github.com/acme/widgets");
    }

    #[test]
    fn gitlab_drives_glab_with_the_repository_url_and_reads_top_level_mr_fields() {
        let list = r#"[{"id":901,"iid":7,"source_project_id":5,"target_project_id":5,
            "author":{"id":3,"username":"bot","web_url":"https://gitlab.com/bot"},
            "title":"Fix \"quoted\" } ] { [","labels":["a","b"],"target_branch":"dev",
            "web_url":"https://gitlab.com/org/sub/repo/-/merge_requests/7"},
          {"iid":8,"source_project_id":6,"target_project_id":5,"target_branch":"main",
            "web_url":"https://gitlab.com/fork/repo/-/merge_requests/8"},
          {"iid":9,"source_project_id":5,"target_project_id":5,"target_branch":"main",
            "description":null,"draft":false}]"#;
        let objects = json_array_of_objects(list).unwrap();
        assert_eq!(
            objects[0].get("web_url").map(String::as_str),
            Some("https://gitlab.com/org/sub/repo/-/merge_requests/7")
        );
        assert_eq!(
            objects[0].get("title").map(String::as_str),
            Some("Fix \"quoted\" } ] { [")
        );
        assert!(!objects[0].contains_key("username"));
        assert_eq!(
            objects[2].get("description").map(String::as_str),
            Some("null")
        );
        for broken in ["[{\"iid\":1", "{}", "[1]", "[{}] trailing"] {
            assert_eq!(json_array_of_objects(broken), None, "{broken}");
        }

        let created = "Creating merge request for feature/x into main in org/sub/repo\n\n\
                       !10 Add x (feature/x)\n https://gitlab.com/org/sub/repo/-/merge_requests/10\n";
        let (forge, calls) = mock_forge(
            "git@gitlab.com:org/sub/repo.git",
            None,
            replies(&[list, "[]", created]),
        );
        assert_eq!(
            forge.find_pr("feature/x", "main").unwrap(),
            Some(ExistingPr {
                id: "9".into(),
                url: "https://gitlab.com/org/sub/repo/-/merge_requests/9".into(),
                base_branch: "main".into(),
            })
        );
        assert_eq!(forge.find_pr("feature/x", "main").unwrap(), None);
        let opened = forge.open_pr(&request("Add x", "Body", false)).unwrap();
        assert_eq!(opened.id, "10");
        assert_eq!(
            opened.url,
            "https://gitlab.com/org/sub/repo/-/merge_requests/10"
        );
        forge.retarget_pr("10", "release/1").unwrap();
        forge.update_pr_body("10", "-new body").unwrap();
        forge.close_pr("10", "superseded").unwrap();
        let repo = "https://gitlab.com/org/sub/repo";
        let find = argv(&[
            "glab",
            "mr",
            "list",
            "--repo",
            repo,
            "--source-branch",
            "feature/x",
            "--output",
            "json",
        ]);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                find.clone(),
                find,
                argv(&[
                    "glab",
                    "mr",
                    "create",
                    "--repo",
                    repo,
                    "--source-branch",
                    "feature/x",
                    "--target-branch",
                    "main",
                    "--title=Add x",
                    "--description=Body",
                    "--yes",
                ]),
                argv(&[
                    "glab",
                    "mr",
                    "update",
                    "10",
                    "--repo",
                    repo,
                    "--target-branch",
                    "release/1",
                ]),
                argv(&[
                    "glab",
                    "mr",
                    "update",
                    "10",
                    "--repo",
                    repo,
                    "--description=-new body"
                ]),
                argv(&[
                    "glab",
                    "mr",
                    "note",
                    "create",
                    "10",
                    "--repo",
                    repo,
                    "--message=superseded",
                ]),
                argv(&["glab", "mr", "close", "10", "--repo", repo]),
            ]
        );
    }

    #[test]
    fn forges_without_a_cli_return_manual_instructions_and_never_run_a_command() {
        for (remote, kind, needle) in [
            (
                "git@bitbucket.org:team/app.git",
                None,
                "https://bitbucket.org/team/app/pull-requests/new?source=feature%2Fx&dest=main",
            ),
            (
                "https://dev.azure.com/acme/Platform/_git/api",
                None,
                "https://dev.azure.com/acme/Platform/_git/api/pullrequestcreate?sourceRef=feature%2Fx&targetRef=main",
            ),
            (
                "https://code.example.org/team/app.git",
                Some(ForgeKind::None),
                "No forge is configured",
            ),
        ] {
            let (forge, calls) = mock_forge(remote, kind, Vec::new());
            match forge.open_pr(&request("T", "", false)) {
                Err(ForgeError::Unsupported {
                    kind: reported,
                    manual,
                }) => {
                    assert_eq!(reported, forge.kind());
                    assert!(manual.contains(needle), "{manual}");
                }
                other => panic!("{remote}: {other:?}"),
            }
            for result in [
                forge.find_pr("feature/x", "main").map(|_| ()),
                forge.retarget_pr("1", "main"),
                forge.update_pr_body("1", "b"),
                forge.close_pr("1", "r"),
            ] {
                assert!(
                    matches!(result, Err(ForgeError::Unsupported { .. })),
                    "{remote}: {result:?}"
                );
            }
            assert!(calls.lock().unwrap().is_empty(), "{remote}");
        }
    }

    #[test]
    fn option_like_branches_and_non_numeric_ids_are_refused_before_any_command_runs() {
        let denied = ForgeError::Command {
            program: "gh".into(),
            message: "HTTP 401".into(),
        };
        let (forge, calls) = mock_forge(
            "https://github.com/acme/widgets",
            None,
            vec![Err(denied.clone()), Ok("not a url".into())],
        );
        let invalid =
            |result: Result<(), ForgeError>| matches!(result, Err(ForgeError::Invalid(_)));
        assert!(invalid(
            forge.find_pr("--upload-pack=x", "main").map(|_| ())
        ));
        assert!(invalid(forge.retarget_pr("12; rm -rf /", "main")));
        assert!(invalid(forge.retarget_pr("12", "-main")));
        assert!(invalid(forge.update_pr_body("", "b")));
        assert!(invalid(forge.open_pr(&request(" ", "", false)).map(|_| ())));
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(forge.close_pr("12", ""), Err(denied));
        assert!(matches!(
            forge.open_pr(&request("T", "", false)),
            Err(ForgeError::Parse { .. })
        ));
    }
}
