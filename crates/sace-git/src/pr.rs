use crate::{
    GitBridgeError, SyncOptions, ensure_plan_valid, export_receipts, export_surgical, git, git_ok,
    identity_args, rev_parse_commit, scratch_dir, sync_from_git_with_options,
};
use sace_engine::merge::{MergeEngine, MergeOutcome};
use sace_engine::slice::{
    PrSelection, SlicePlan, changed_symbols, plan_single_pr, plan_slices, pr_commit_edits,
    pr_commits, select_pr_snapshot,
};
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_model::{Snapshot, SymbolId};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Options for an isolated Git export against the freshly fetched base branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "PR requests expose independent flags in the MCP and REST wire format"
)]
#[serde(default, deny_unknown_fields)]
pub struct ExportPrRequest {
    #[serde(rename = "ref")]
    pub target_ref: Option<String>,
    pub commits: Option<Vec<String>>,
    pub agent: Option<String>,
    /// Ownership supplied by an authenticated host, independent of the selection filter.
    #[serde(skip)]
    pub authenticated_exporter: Option<String>,
    pub stack: bool,
    pub groups: Option<Vec<Vec<String>>>,
    pub branch_prefix: Option<String>,
    pub title: Option<String>,
    pub draft: bool,
    pub dry_run: bool,
    pub push: bool,
    pub open_pr: bool,
}

/// Where a PR export fetches its base and pushes: the repo's `[bridges.git]` (built-in
/// `origin` / `main` / `origin-main` for fields it leaves out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitTarget {
    pub remote: String,
    pub branch: String,
    pub tracking_ref: String,
}

impl Default for GitTarget {
    fn default() -> Self {
        Self {
            remote: "origin".into(),
            branch: "main".into(),
            tracking_ref: "origin-main".into(),
        }
    }
}

impl GitTarget {
    /// Refuse a name that is not a plain remote / branch / ref before it reaches a refspec or ref
    /// lookup: `[bridges.git]` comes from the agent-editable `sace.toml`.
    fn check(&self, repo: &Path) -> Result<(), GitBridgeError> {
        let plain = is_plain_git_name;
        if !plain(&self.remote) {
            return Err(GitBridgeError::Invalid(format!(
                "invalid remote `{}`",
                self.remote
            )));
        }
        if !plain(&self.branch)
            || !git_ok(
                repo,
                &["check-ref-format", &format!("refs/heads/{}", self.branch)],
            )
        {
            return Err(GitBridgeError::Invalid(format!(
                "invalid branch `{}`",
                self.branch
            )));
        }
        if !plain(&self.tracking_ref) || self.tracking_ref == "main" {
            return Err(GitBridgeError::Invalid(format!(
                "invalid tracking_ref `{}`",
                self.tracking_ref
            )));
        }
        Ok(())
    }
}

/// The commits and compare targets prepared by an export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportPrReport {
    pub base_git_sha: String,
    pub base_commit_id: String,
    pub target_commit_id: String,
    pub dry_run: bool,
    pub pushed: bool,
    pub receipts_recorded: usize,
    pub slices: Vec<ExportedPr>,
}

/// A Git commit with the files and symbols introduced in this layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportedPr {
    pub branch: String,
    pub base_branch: String,
    pub git_sha: String,
    pub symbols: Vec<SymbolId>,
    pub files_written: Vec<String>,
    pub files_deleted: Vec<String>,
    pub compare_url: Option<String>,
    pub pr_url: Option<String>,
    pub instructions: Option<String>,
}

struct PrWorkspace(PathBuf);

impl Drop for PrWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Run a non-interactive Git command with a deadline and a credential-safe diagnostic.
fn remote_git(dir: &Path, args: &[&str], operation: &str) -> Result<String, GitBridgeError> {
    let mut command = transport_git(dir);
    command.args(args);
    run_bridge_command(command, operation)
}

/// Disable hooks and LFS smudging for the bridge's internal Git operations.
pub(crate) fn git_command(dir: &Path) -> Command {
    let mut command = checkout_command(dir);
    command
        .args(["-c", "core.hooksPath=/dev/null"])
        .env("GIT_LFS_SKIP_SMUDGE", "1");
    command
}

/// Keep Git's diagnostic while removing URL credentials and authorization headers.
pub(crate) fn scrub_git_error(stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let mut safe = Vec::new();
    for line in stderr
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(8)
    {
        let lower = line.to_ascii_lowercase();
        if lower.contains("authorization:") || lower.contains("extraheader=") {
            continue;
        }
        let words = line.split_whitespace().map(|word| {
            if let Some((scheme, rest)) = word.split_once("://") {
                let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
                if let Some((_, host)) = rest[..end].rsplit_once('@') {
                    return format!("{scheme}://{host}{}", &rest[end..]);
                }
            }
            word.to_owned()
        });
        safe.push(words.collect::<Vec<_>>().join(" "));
    }
    safe.reverse();
    safe.join("\n")
        .chars()
        .filter(|ch| !ch.is_control() || *ch == '\n')
        .take(4096)
        .collect()
}

/// Run a network Git or forge process with a wall-clock deadline. Capture to files so a
/// descendant holding a pipe open cannot keep the caller blocked after a timeout.
fn run_bridge_command(mut command: Command, operation: &str) -> Result<String, GitBridgeError> {
    use std::io::{Read, Seek, SeekFrom};
    use std::process::Stdio;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    const ERROR_BYTES: u64 = 8192;

    let timeout = std::env::var("SACE_GIT_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(60_000);
    let scratch = scratch_dir("git-output");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&scratch)?;
    let capture = PrWorkspace(scratch);
    let stdout = capture.0.join("stdout");
    let stderr = capture.0.join("stderr");
    command
        .stdin(Stdio::null())
        .stdout(fs::File::create_new(&stdout)?)
        .stderr(fs::File::create_new(&stderr)?);

    let (done, finished) = mpsc::channel::<()>();
    let (expired, timeout_signal) = mpsc::channel();
    let _timer = std::thread::Builder::new().spawn(move || {
        if let Err(RecvTimeoutError::Timeout) =
            finished.recv_timeout(Duration::from_millis(timeout))
        {
            let _ = expired.send(());
        }
    })?;
    let mut child = command
        .spawn()
        .map_err(|error| GitBridgeError::Git(format!("{operation}: {error}")))?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if timeout_signal.try_recv().is_err() => {
                std::thread::sleep(Duration::from_millis(10));
            }
            outcome => {
                let _ = child.kill();
                let _ = child.wait();
                let detail = outcome.err().map_or_else(
                    || format!("timed out after {timeout} ms"),
                    |error| format!("cannot wait for command: {error}"),
                );
                return Err(GitBridgeError::Git(format!("{operation}: {detail}")));
            }
        }
    };
    drop(done);
    if status.success() {
        return Ok(String::from_utf8_lossy(&fs::read(stdout)?).into_owned());
    }

    let mut stderr = fs::File::open(stderr)?;
    stderr.seek(SeekFrom::Start(
        stderr.metadata()?.len().saturating_sub(ERROR_BYTES),
    ))?;
    let mut bytes = Vec::new();
    stderr.take(ERROR_BYTES).read_to_end(&mut bytes)?;
    let mut detail = String::from_utf8_lossy(&bytes).into_owned();
    for (key, value) in command.get_envs() {
        if (key == "SACE_GIT_PASSWORD" || key == "GH_TOKEN" || key == "GITHUB_TOKEN")
            && let Some(secret) = value
                .and_then(std::ffi::OsStr::to_str)
                .filter(|s| !s.is_empty())
        {
            detail = detail.replace(secret, "***");
        }
    }
    let detail = scrub_git_error(detail.as_bytes());
    Err(GitBridgeError::Git(format!(
        "{operation} failed ({status}): {detail}"
    )))
}

fn refresh_pr_base(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    work_root: &Path,
    git_sha: &str,
    local_head: &str,
    target: &GitTarget,
) -> Result<String, GitBridgeError> {
    let tracking = target.tracking_ref.as_str();
    let (from_sha, parent) = match store.get_git_ref_cursor(tracking)? {
        Some(cursor) => cursor,
        None => match store.get_git_ref_cursor("main")? {
            Some(cursor) => cursor,
            None => (
                local_head.to_owned(),
                store.resolve_git_sha(local_head)?.ok_or_else(|| {
                    GitBridgeError::Invalid(
                        "import the Git base into SACE before exporting a PR".into(),
                    )
                })?,
            ),
        },
    };
    if !git_ok(
        work_root,
        &["merge-base", "--is-ancestor", &from_sha, git_sha],
    ) {
        return Err(GitBridgeError::Invalid(format!(
            "{}/{} no longer descends from the recorded Git base",
            target.remote, target.branch
        )));
    }
    match store.get_ref(tracking) {
        Ok(_) => {}
        Err(sace_engine::StoreError::RefNotFound(_)) => {
            store.cas_ref(tracking, None, parent)?;
        }
        Err(error) => return Err(error.into()),
    }
    let sync = sync_from_git_with_options(
        store,
        adapter,
        work_root,
        &from_sha,
        Some(git_sha),
        tracking,
        None,
        SyncOptions::default(),
    )?;
    let base = match sync.commit {
        Some(commit) => commit.commit_id,
        None => store.get_ref(tracking)?,
    };
    store.record_git_sha(git_sha, &base)?;
    store.record_git_ref_cursor(tracking, git_sha, &base)?;
    Ok(base)
}

fn pr_target(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base_commit: &str,
    target_commit: &str,
    base: &Snapshot,
) -> Result<Snapshot, GitBridgeError> {
    if store.ancestors(base_commit)?.contains(target_commit) {
        return Ok(base.clone());
    }
    if store.ancestors(target_commit)?.contains(base_commit) {
        return Ok(store.get_snapshot(&store.get_commit(target_commit)?.snapshot_id)?);
    }
    match MergeEngine::merge_commits(
        store,
        adapter,
        &[base_commit.to_owned(), target_commit.to_owned()],
    )? {
        MergeOutcome::Merged(snapshot) => Ok(snapshot),
        MergeOutcome::Conflicts(conflicts) => Err(GitBridgeError::Invalid(format!(
            "cannot combine PR target with the current base branch: {conflicts:?}"
        ))),
    }
}

fn stack_plan(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    commits: (&str, &str),
    base: &Snapshot,
    target: &Snapshot,
    groups: Option<&[Vec<String>]>,
) -> Result<SlicePlan, GitBridgeError> {
    let Some(groups) = groups else {
        if changed_symbols(base, target).is_empty() {
            return Ok(plan_single_pr(adapter, base, target));
        }
        return Ok(plan_slices(adapter, base, target, None)?);
    };
    let ahead = pr_commits(store, commits.0, commits.1)?;
    let edits = changed_symbols(base, target);
    let mut expanded = Vec::new();
    for group in groups {
        let mut names = Vec::new();
        for item in group {
            if ahead.contains(item) {
                let (symbols, _) = pr_commit_edits(store, item)?;
                names.extend(symbols.intersection(&edits).cloned());
            } else {
                names.push(item.clone());
            }
        }
        if !names.is_empty() {
            expanded.push(names);
        }
    }
    if edits.is_empty() && expanded.is_empty() {
        return Ok(plan_single_pr(adapter, base, target));
    }
    Ok(plan_slices(adapter, base, target, Some(&expanded))?)
}

/// Parse a GitHub remote into a repository slug without carrying any credentials.
fn github_slug(url: &str) -> Option<&str> {
    let (authority, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        rest.split_once('/')?
    } else {
        url.split_once(':')?
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if let Some((host, port)) = host.split_once(':') {
        if port.parse::<u16>().ok()? == 0 {
            return None;
        }
        host
    } else {
        host
    };
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    (valid(owner) && valid(repo)).then_some(path)
}

fn github_pr(
    dir: &Path,
    (slug, head, url): (&str, &str, &str),
    slice: &ExportedPr,
    title: &str,
    draft: bool,
    body_section: Option<&str>,
    configure: &impl Fn(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> (Option<String>, Option<String>) {
    let gh = |args: &[&str]| {
        let mut command = Command::new("gh");
        command
            .current_dir(dir)
            .args(["pr"])
            .args(args)
            .args(["--repo", slug])
            .env("GH_PROMPT_DISABLED", "1")
            .env_remove("GH_DEBUG");
        for name in ["GH_TOKEN", "GITHUB_TOKEN"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        configure(url, &mut command)?;
        run_bridge_command(command, "GitHub PR command").map(|output| output.trim().to_owned())
    };
    let owner = head.split_once(':').map_or_else(
        || slug.split('/').next().unwrap_or_default(),
        |(owner, _)| owner,
    );
    let filter = format!(
        ".[] | select((.headRepositoryOwner.login // \"\" | ascii_downcase) == \"{}\") | [.number,.url,.baseRefName] | @tsv",
        owner.to_ascii_lowercase()
    );
    let existing = match gh(&[
        "list",
        "--state",
        "open",
        "--head",
        &slice.branch,
        "--limit",
        "100",
        "--json",
        "number,url,baseRefName,headRepositoryOwner",
        "--jq",
        &filter,
    ]) {
        Ok(existing) => existing,
        Err(error) => return (None, Some(error.to_string())),
    };
    if let Some(line) = existing.lines().next() {
        let mut fields = line.split('\t');
        let (Some(number), Some(url), Some(base)) = (fields.next(), fields.next(), fields.next())
        else {
            return (
                None,
                Some("GitHub returned an invalid open PR entry.".into()),
            );
        };
        let update = || -> Result<(), GitBridgeError> {
            if base != slice.base_branch {
                gh(&["edit", number, "--base", &slice.base_branch])?;
            }
            if let Some(section) = body_section {
                let body = gh(&["view", number, "--json", "body", "--jq", ".body"])?;
                let updated = append_export_section(&body, section);
                if updated != body {
                    gh(&["edit", number, "--body", &updated])?;
                }
            }
            Ok(())
        };
        return (
            Some(url.to_owned()),
            update().err().map(|error| error.to_string()),
        );
    }
    let default_body = "Exported from SACE.";
    let body = body_section.map_or_else(
        || default_body.to_owned(),
        |section| append_export_section(default_body, section),
    );
    let mut args = vec![
        "create",
        "--base",
        &slice.base_branch,
        "--head",
        head,
        "--title",
        title,
        "--body",
        &body,
    ];
    if draft {
        args.push("--draft");
    }
    match gh(&args) {
        Ok(url) if !url.is_empty() => (Some(url), None),
        Ok(_) => (None, Some("GitHub did not return the new PR URL.".into())),
        Err(error) => (None, Some(error.to_string())),
    }
}

fn push_pr_stack(
    dir: &Path,
    slices: &[ExportedPr],
    marker: &str,
    configure: &impl Fn(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<(), GitBridgeError> {
    let push_url = git(dir, &["remote", "get-url", "--push", "origin"])?;
    let push_url = push_url.trim_end();
    let mut args = vec!["push".to_owned(), "--atomic".to_owned()];
    let mut refspecs = Vec::new();
    for slice in slices {
        let branch = format!("refs/heads/{}", slice.branch);
        let advertised = authenticated_git(
            dir,
            &["ls-remote", "--refs", "--", push_url, &branch],
            "read PR branch",
            push_url,
            configure,
        )?;
        let existing = advertised.split_whitespace().next().unwrap_or_default();
        if !existing.is_empty() {
            let tracking = format!("refs/remotes/origin/{}", slice.branch);
            let refspec = format!("+{branch}:{tracking}");
            authenticated_git(
                dir,
                &["fetch", "--quiet", "--no-tags", "--", push_url, &refspec],
                "fetch PR branch",
                push_url,
                configure,
            )?;
            let message = git(dir, &["show", "-s", "--format=%B", existing])?;
            if message.lines().rev().find(|line| !line.is_empty()) != Some(marker) {
                return Err(GitBridgeError::Invalid(format!(
                    "remote branch `{}` was not created by this SACE export",
                    slice.branch
                )));
            }
        }
        args.push(format!("--force-with-lease={branch}:{existing}"));
        refspecs.push(format!("{branch}:{branch}"));
    }
    args.push("origin".into());
    args.extend(refspecs);
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    authenticated_git(dir, &args, "push PR branches", push_url, configure).map(|_| ())
}

/// Copy the objects, then atomically update the source branches with their observed tips as leases.
fn retain_pr_stack(
    repo: &Path,
    work: &Path,
    slices: &[ExportedPr],
    marker: &str,
) -> Result<(), GitBridgeError> {
    let worktrees = git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    let mut updates = vec!["start".to_owned()];
    for slice in slices {
        let branch = format!("refs/heads/{}", slice.branch);
        if worktrees
            .split('\0')
            .any(|field| field.strip_prefix("branch ") == Some(&branch))
        {
            return Err(GitBridgeError::Invalid(format!(
                "local branch `{}` is checked out",
                slice.branch
            )));
        }
        if git_ok(repo, &["symbolic-ref", "--quiet", &branch]) {
            return Err(GitBridgeError::Invalid(format!(
                "local branch `{}` is symbolic",
                slice.branch
            )));
        }
        updates.push("option no-deref".into());
        if let Ok(existing) = rev_parse_commit(repo, &branch) {
            let message = git(repo, &["show", "-s", "--format=%B", &existing])?;
            if message.lines().rev().find(|line| !line.is_empty()) != Some(marker) {
                return Err(GitBridgeError::Invalid(format!(
                    "local branch `{}` was not created by this SACE export",
                    slice.branch
                )));
            }
            updates.push(format!("update {branch} {} {existing}", slice.git_sha));
        } else {
            updates.push(format!("create {branch} {}", slice.git_sha));
        }
    }
    let work_path = work.to_string_lossy();
    let mut fetch = vec![
        "fetch",
        "--no-write-fetch-head",
        "--no-tags",
        "--",
        &work_path,
    ];
    fetch.extend(slices.iter().map(|slice| slice.git_sha.as_str()));
    remote_git(repo, &fetch, "copy local PR objects")?;

    updates.extend(["prepare".into(), "commit".into(), String::new()]);
    let input = work.join(".git/sace-export-refs");
    fs::write(&input, updates.join("\n"))?;
    let output = git_command(repo)
        .args(["update-ref", "--stdin"])
        .stdin(fs::File::open(input)?)
        .output()?;
    if !output.status.success() {
        return Err(GitBridgeError::Git(format!(
            "retain local PR branches: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Clone `repo` into a scratch workspace whose `origin` is `repo`'s `target.remote`, checked out
/// at the fetched `target.branch`. Only a remote `repo` already configures is used, never a URL
/// or path written into `[bridges.git]`.
fn prepare_pr_checkout(
    repo: &Path,
    target: &GitTarget,
    configure: &impl Fn(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<(PrWorkspace, PathBuf, String, (String, String)), GitBridgeError> {
    let top = git(repo, &["rev-parse", "--show-toplevel"])?;
    let subdir = git(repo, &["rev-parse", "--show-prefix"])?;
    let url = git(repo, &["remote", "get-url", "--", &target.remote])?;
    let url = url.trim();
    let push_url = git(repo, &["remote", "get-url", "--push", "--", &target.remote])?;
    let scratch = scratch_dir("export-pr");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&scratch)?;
    let workspace = PrWorkspace(scratch);
    let work = workspace.0.join("repo");
    let work_path = work.to_string_lossy();
    remote_git(
        repo,
        &[
            "clone",
            "--quiet",
            "--no-hardlinks",
            "--no-checkout",
            "--",
            top.trim(),
            &work_path,
        ],
        "clone repository for PR export",
    )?;
    // Relative local origin URLs are relative to the original Git repository.
    let remote_url = |value: &str| {
        if value.contains(':') || Path::new(value).is_absolute() {
            value.to_owned()
        } else {
            Path::new(top.trim())
                .join(value)
                .to_string_lossy()
                .into_owned()
        }
    };
    remote_git(
        &work,
        &["remote", "set-url", "origin", &remote_url(url)],
        "configure origin",
    )?;
    remote_git(
        &work,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            &remote_url(push_url.trim()),
        ],
        "configure origin push URL",
    )?;
    copy_pr_config(repo, &work, &target.remote)?;
    let base = format!("refs/remotes/origin/{}", target.branch);
    authenticated_git(
        &work,
        &[
            "fetch",
            "--quiet",
            "origin",
            &format!("+refs/heads/{}:{base}", target.branch),
        ],
        "fetch the base branch",
        url,
        configure,
    )?;
    let base_git_sha = rev_parse_commit(&work, &base)?;
    git(
        &work,
        &[
            "-c",
            "core.autocrlf=false",
            "checkout",
            "--quiet",
            "--detach",
            &base_git_sha,
        ],
    )?;
    let work_root = fs::canonicalize(work.join(subdir.trim()))?;
    if !work_root.starts_with(fs::canonicalize(&work)?) {
        return Err(GitBridgeError::Invalid(
            "Git checkout root escapes the export workspace".into(),
        ));
    }
    Ok((
        workspace,
        work_root,
        base_git_sha,
        (url.to_owned(), push_url),
    ))
}

/// Keep source identity, signing and repository-specific transport settings in the private
/// scratch checkout. Write the config directly so sensitive header values stay out of process
/// arguments.
fn copy_pr_config(repo: &Path, work: &Path, remote: &str) -> Result<(), GitBridgeError> {
    use std::io::Write as _;

    let escaped = |text: &str| {
        text.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
            .replace('\u{8}', "\\b")
    };
    let mut config = String::new();
    let mut append = |key: &str, value: &str| {
        let Some((section, name)) = key.split_once('.') else {
            return;
        };
        config.push_str("\n[");
        config.push_str(section);
        let name = if let Some((subsection, name)) = name.rsplit_once('.') {
            config.push_str(" \"");
            config.push_str(&escaped(subsection));
            config.push('"');
            name
        } else {
            name
        };
        config.push_str("]\n\t");
        config.push_str(name);
        config.push_str(" = \"");
        config.push_str(&escaped(value));
        config.push_str("\"\n");
    };

    let resolved = git(repo, &["config", "--null", "--includes", "--list"])?;
    let identity = resolved
        .split('\0')
        .filter_map(|entry| entry.split_once('\n'))
        .filter(|(key, _)| {
            matches!(
                *key,
                "user.name"
                    | "user.email"
                    | "user.signingkey"
                    | "commit.gpgsign"
                    | "core.sshcommand"
            ) || key.starts_with("gpg.")
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    for (key, value) in identity {
        append(key, value);
    }

    let local = git(
        repo,
        &["config", "--local", "--includes", "--null", "--list"],
    )?;
    let remote_proxy = format!("remote.{remote}.proxy");
    for (key, value) in local.split('\0').filter_map(|entry| entry.split_once('\n')) {
        if key.starts_with("http.") || key.starts_with("credential.") {
            append(key, value);
        } else if key == remote_proxy {
            append("remote.origin.proxy", value);
        }
    }

    fs::OpenOptions::new()
        .append(true)
        .open(work.join(".git/config"))?
        .write_all(config.as_bytes())?;
    Ok(())
}

/// Fetch and sync `git_target`'s base branch, validate the selected work, and materialize an
/// isolated PR export. Without push, branches are transferred to the
/// source Git repository without a checkout. A dry run refreshes the SACE tracking ref but leaves
/// Git refs and receipts untouched.
pub fn export_pr(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    request: &ExportPrRequest,
    git_target: &GitTarget,
) -> Result<ExportPrReport, GitBridgeError> {
    export_pr_with_metadata(store, adapter, repo, request, git_target, |_, _| {
        Ok(((), None))
    })
    .map(|(report, ())| report)
}

type PrReceipt = (
    SymbolId,
    sace_model::VersionHash,
    sace_engine::ExportProvenance,
);

fn write_pr_stack(
    adapter: &dyn LanguageAdapter,
    work: &Path,
    base: &Snapshot,
    plan: &SlicePlan,
    (prefix, title, marker): (&str, &str, &str),
    (stack, base_branch): (bool, &str),
) -> Result<(Vec<ExportedPr>, Vec<PrReceipt>), GitBridgeError> {
    let mut slices = Vec::new();
    let mut receipts = Vec::new();
    let mut previous_snapshot = base;
    let mut base_branch = base_branch.to_owned();
    for slice in &plan.slices {
        check_pr_paths(work, previous_snapshot, slice)?;
        let branch = if stack {
            format!("{prefix}/{}", slice.index + 1)
        } else {
            prefix.into()
        };
        git(work, &["switch", "--quiet", "--create", &branch])?;
        let report = export_surgical(adapter, previous_snapshot, &slice.snapshot, work, work)?;
        git(work, &["-c", "core.autocrlf=false", "add", "-A", "--", "."])?;
        let staged = git(
            work,
            &["diff", "--cached", "--name-only", "--relative", "-z"],
        )?;
        let paths: std::collections::BTreeSet<_> = staged.split_terminator('\0').collect();
        if paths.is_empty() {
            previous_snapshot = &slice.snapshot;
            continue;
        }
        let files_written: Vec<_> = report
            .files_written
            .into_iter()
            .filter(|path| paths.contains(path.as_str()))
            .collect();
        let files_deleted = report
            .files_deleted
            .into_iter()
            .filter(|path| paths.contains(path.as_str()))
            .collect();
        let message = format!("{title}\n\n{marker}");
        let identity = identity_args(work);
        let mut args: Vec<&str> = identity.iter().map(String::as_str).collect();
        args.extend(["commit", "--quiet", "-m", &message]);
        remote_git(work, &args, "commit the PR slice")?;
        let git_sha = rev_parse_commit(work, "HEAD")?;
        receipts.extend(export_receipts(&slice.snapshot, &files_written));
        slices.push(ExportedPr {
            branch: branch.clone(),
            base_branch,
            git_sha,
            symbols: slice.symbols.iter().cloned().collect(),
            files_written,
            files_deleted,
            compare_url: None,
            pr_url: None,
            instructions: None,
        });
        base_branch = branch;
        previous_snapshot = &slice.snapshot;
    }
    Ok((slices, receipts))
}

/// Keep the cloned checkout isolated from symlinks in upstream trees.
fn check_pr_paths(
    work: &Path,
    base: &Snapshot,
    slice: &sace_engine::PrSlice,
) -> Result<(), GitBridgeError> {
    let links = gitlinks(work, None)?;
    for id in &slice.containers {
        for container in [base.containers.get(id), slice.snapshot.containers.get(id)]
            .into_iter()
            .flatten()
        {
            let path = Path::new(&container.path_meta);
            if links.iter().any(|link| path.starts_with(link)) {
                return Err(GitBridgeError::Invalid(format!(
                    "cannot export into a Git submodule: {}",
                    container.path_meta
                )));
            }
            super::checked_export_path(work, &container.path_meta)?;
        }
    }
    Ok(())
}

/// The fetched Git base and effective SACE snapshot selected for a PR export.
#[derive(Debug)]
pub struct PrExportRange<'a> {
    pub base_commit: &'a str,
    pub head_commit: &'a str,
    pub base: &'a Snapshot,
    pub head: &'a Snapshot,
}

/// Export a PR and prepare metadata from the exact selected snapshots before publishing.
pub fn export_pr_with_metadata<T>(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    request: &ExportPrRequest,
    git_target: &GitTarget,
    prepare_metadata: impl FnOnce(
        &dyn ObjectStore,
        PrExportRange<'_>,
    ) -> Result<(T, Option<String>), GitBridgeError>,
) -> Result<(ExportPrReport, T), GitBridgeError> {
    export_pr_with_owner(
        store,
        adapter,
        repo,
        request,
        git_target,
        None,
        prepare_metadata,
    )
}

/// Export a PR with the authenticated caller's ownership recorded in the export marker.
pub fn export_pr_with_owner<T>(
    mut store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    request: &ExportPrRequest,
    git_target: &GitTarget,
    exporter: Option<&str>,
    prepare_metadata: impl FnOnce(
        &dyn ObjectStore,
        PrExportRange<'_>,
    ) -> Result<(T, Option<String>), GitBridgeError>,
) -> Result<(ExportPrReport, T), GitBridgeError> {
    export_pr_with_host(
        &mut store,
        adapter,
        repo,
        request,
        git_target,
        exporter,
        prepare_metadata,
    )
}

fn append_export_section(body: &str, section: &str) -> String {
    const START: &str = "<!-- sace-export-metadata:start -->";
    const END: &str = "<!-- sace-export-metadata:end -->";
    let block = format!("{START}\n{section}\n{END}");
    if let Some((prefix, rest)) = body.split_once(START)
        && let Some((_, suffix)) = rest.split_once(END)
    {
        return format!("{prefix}{block}{suffix}");
    }
    if body.trim().is_empty() {
        block
    } else {
        format!("{}\n\n{block}", body.trim_end())
    }
}

fn transport_git(dir: &Path) -> Command {
    let mut command = git_command(dir);
    if std::env::var_os("GIT_SSH_COMMAND").is_none()
        && !git_ok(dir, &["config", "--get", "core.sshCommand"])
    {
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    command
}

/// Fetch a configured branch into SACE's private namespace and return its commit.
pub fn fetch_branch(
    repo: &Path,
    remote: &str,
    branch: &str,
    configure_auth: impl FnOnce(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<String, GitBridgeError> {
    let source_ref = format!("refs/heads/{branch}");
    let target_ref = format!("refs/sace/remotes/{remote}/{branch}");
    if !git_ok(repo, &["check-ref-format", &source_ref])
        || !git_ok(repo, &["check-ref-format", &target_ref])
    {
        return Err(GitBridgeError::Invalid(
            "invalid Git remote or branch name".into(),
        ));
    }

    let url = git(repo, &["remote", "get-url", "--", remote])?;
    let mut command = transport_git(repo);
    configure_auth(url.trim_end(), &mut command)?;
    let refspec = format!("+{source_ref}:{target_ref}");
    command.args([
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--refmap=",
        "--",
        remote,
        &refspec,
    ]);
    run_bridge_command(command, "fetch the configured Git branch")?;
    rev_parse_commit(repo, &target_ref)
}

/// Gitlinks are commit pointers. The bridge must never read or overwrite their checkout paths.
pub(crate) fn gitlinks(
    repo: &Path,
    tree: Option<&str>,
) -> Result<std::collections::BTreeSet<String>, GitBridgeError> {
    let entries = match tree {
        Some(tree) => git(repo, &["ls-tree", "-r", "-z", tree, "--", "."])?,
        None => git(repo, &["ls-files", "--stage", "-z", "--", "."])?,
    };
    Ok(entries
        .split('\0')
        .filter_map(|entry| {
            let (mode_and_object, path) = entry.split_once('\t')?;
            mode_and_object
                .starts_with("160000 ")
                .then(|| path.to_owned())
        })
        .collect())
}

/// Host operations needed to keep network transport outside the graph writer.
pub trait PrExportHost {
    /// Access the object store for one synchronous phase.
    fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R;

    /// Supply credentials for a single remote command.
    fn configure_git(&self, _url: &str, _command: &mut Command) -> Result<(), GitBridgeError> {
        Ok(())
    }
}

impl PrExportHost for &mut (dyn ObjectStore + '_) {
    fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R {
        operation(*self)
    }
}

fn authenticated_git(
    dir: &Path,
    args: &[&str],
    operation: &str,
    url: &str,
    configure: &impl Fn(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<String, GitBridgeError> {
    let mut command = transport_git(dir);
    configure(url, &mut command)?;
    command.args(args);
    run_bridge_command(command, operation)
}

/// Export through a host that can release the graph writer while Git and GitHub run.
pub fn export_pr_with_host<T>(
    host: &mut impl PrExportHost,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    request: &ExportPrRequest,
    git_target: &GitTarget,
    exporter: Option<&str>,
    prepare_metadata: impl FnOnce(
        &dyn ObjectStore,
        PrExportRange<'_>,
    ) -> Result<(T, Option<String>), GitBridgeError>,
) -> Result<(ExportPrReport, T), GitBridgeError> {
    git_target.check(repo)?;
    let target_ref = request.target_ref.as_deref().unwrap_or("main");
    if git_target.tracking_ref == target_ref {
        return Err(GitBridgeError::Invalid(format!(
            "tracking_ref `{target_ref}` is the ref being exported"
        )));
    }
    let mode = if request.stack { "stack" } else { "pr" };
    let target_commit_id = host.with_store(|store| store.get_ref(target_ref))?;
    let exporter = exporter.or(request.agent.as_deref()).unwrap_or("local");
    let workspace_path = fs::canonicalize(repo)?;
    let mut owner_bytes = workspace_path.as_os_str().as_encoded_bytes().to_vec();
    owner_bytes.push(0);
    owner_bytes.extend_from_slice(exporter.as_bytes());
    let owner_hash = sace_model::sha256_hex(&owner_bytes);
    let owner = &owner_hash[..20];
    let selection = match (&request.commits, &request.agent) {
        (Some(commits), _) => format!("commits:{commits:?}"),
        (_, Some(agent)) => format!("agent:{agent:?}"),
        (None, None) => format!("head:{target_commit_id}"),
    };
    let selection_hash = sace_model::sha256_hex(
        format!("{selection}:{:?}:{:?}", git_target, request.groups).as_bytes(),
    );
    let default_prefix = format!("sace/{mode}/{target_ref}-{owner}-{}", &selection_hash[..20]);
    let prefix = request.branch_prefix.as_deref().unwrap_or(&default_prefix);
    if prefix == "main"
        || prefix == git_target.branch
        || prefix.starts_with('-')
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
        || !git_ok(repo, &["check-ref-format", &format!("refs/heads/{prefix}")])
    {
        return Err(GitBridgeError::Invalid(format!(
            "invalid PR branch prefix `{prefix}`"
        )));
    }
    if request.groups.is_some() && !request.stack {
        return Err(GitBridgeError::Invalid("groups require stack".into()));
    }
    if request.open_pr && !request.push && !request.dry_run {
        return Err(GitBridgeError::Invalid("open_pr requires push".into()));
    }
    let selection = match (&request.commits, &request.agent) {
        (Some(ids), None) => Some(PrSelection::Commits(ids)),
        (None, Some(agent)) => Some(PrSelection::Agent(agent)),
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(GitBridgeError::Invalid(
                "commits and agent are mutually exclusive".into(),
            ));
        }
    };
    let (workspace, work_root, base_git_sha, (fetch_url, push_url)) =
        prepare_pr_checkout(repo, git_target, &|url, command| {
            host.configure_git(url, command)
        })?;
    let work = workspace.0.join("repo");
    let local_head = rev_parse_commit(repo, "HEAD")?;
    let (base_commit_id, base, target, plan) = host.with_store(|store| {
        let base_commit_id = refresh_pr_base(
            store,
            adapter,
            &work_root,
            &base_git_sha,
            &local_head,
            git_target,
        )?;
        let base = store.get_snapshot(&store.get_commit(&base_commit_id)?.snapshot_id)?;
        let target = pr_target(store, adapter, &base_commit_id, &target_commit_id, &base)?;
        let target = match selection {
            Some(selection) => select_pr_snapshot(
                store,
                &base_commit_id,
                &target_commit_id,
                &base,
                &target,
                selection,
            )?,
            None => target,
        };
        let plan = if request.stack {
            stack_plan(
                store,
                adapter,
                (&base_commit_id, &target_commit_id),
                &base,
                &target,
                request.groups.as_deref(),
            )?
        } else {
            plan_single_pr(adapter, &base, &target)
        };
        ensure_plan_valid(&plan)?;
        Ok::<_, GitBridgeError>((base_commit_id, base, target, plan))
    })?;
    let title = request.title.as_deref().unwrap_or(target_ref);
    let marker = format!("SACE-Export: {owner} {target_ref} {prefix}");
    let upstream_slug = github_slug(fetch_url.trim());
    let push_slug = github_slug(push_url.trim());
    let (mut slices, receipts) = write_pr_stack(
        adapter,
        &work_root,
        &base,
        &plan,
        (prefix, title, &marker),
        (request.stack, &git_target.branch),
    )?;
    let (metadata, body_section) = host.with_store(|store| {
        prepare_metadata(
            store,
            PrExportRange {
                base_commit: &base_commit_id,
                head_commit: &target_commit_id,
                base: &base,
                head: &target,
            },
        )
    })?;
    let mut receipts_recorded = 0;
    let mut pushed = false;
    if !request.dry_run && !slices.is_empty() {
        if request.push {
            push_pr_stack(&work, &slices, &marker, &|url, command| {
                host.configure_git(url, command)
            })?;
            pushed = true;
        } else {
            retain_pr_stack(repo, &work, &slices, &marker)?;
        }
        host.with_store(|store| store.record_export_provenance(&receipts))?;
        receipts_recorded = receipts.len();
    }
    for slice in &mut slices {
        let base_slug = if slice.base_branch == git_target.branch {
            upstream_slug
        } else {
            push_slug.or(upstream_slug)
        };
        let head_owner = push_slug
            .filter(|push| base_slug.is_some_and(|base| !push.eq_ignore_ascii_case(base)))
            .and_then(|push| push.split_once('/').map(|(owner, _)| owner));
        let head = head_owner.map_or_else(
            || slice.branch.clone(),
            |owner| format!("{owner}:{}", slice.branch),
        );
        if let Some(slug) = base_slug {
            slice.compare_url = Some(format!(
                "https://github.com/{slug}/compare/{}...{head}?expand=1",
                slice.base_branch
            ));
            if pushed && request.open_pr {
                (slice.pr_url, slice.instructions) = github_pr(
                    &work,
                    (
                        slug,
                        &head,
                        if base_slug == upstream_slug {
                            fetch_url.trim_end()
                        } else {
                            push_url.trim_end()
                        },
                    ),
                    slice,
                    title,
                    request.draft,
                    body_section.as_deref(),
                    &|url, command| host.configure_git(url, command),
                );
            }
        }
        if slice.pr_url.is_none() && slice.instructions.is_none() {
            slice.instructions = Some(if request.dry_run {
                "Dry run. Rerun without dry_run to retain or push the listed branches.".into()
            } else if pushed {
                format!(
                    "Open a PR from {} into {} on {}.",
                    slice.branch, slice.base_branch, git_target.remote
                )
            } else {
                format!(
                    "git push {} {}; then open a PR into {}.",
                    git_target.remote, slice.branch, slice.base_branch
                )
            });
        }
    }
    Ok((
        ExportPrReport {
            base_git_sha,
            base_commit_id,
            target_commit_id,
            dry_run: request.dry_run,
            pushed,
            receipts_recorded,
            slices,
        },
        metadata,
    ))
}

fn apply_pulled_tip(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    opts: &crate::PullOptions<'_>,
    tip: &str,
) -> Result<crate::PullReport, GitBridgeError> {
    let from_rev = match opts.from {
        Some(f) => f.to_string(),
        None => store
            .get_git_ref_cursor(opts.tracking_ref)?
            .map(|(sha, _)| sha)
            .ok_or_else(|| {
                GitBridgeError::Invalid(format!(
                    "no Git cursor recorded for tracking ref `{}`; pass `from` (the Git commit \
                     the SACE graph was imported / last synced from)",
                    opts.tracking_ref
                ))
            })?,
    };
    let from_sha = rev_parse_commit(repo, &from_rev)?;
    let tip = rev_parse_commit(repo, tip)?;
    if opts.from.is_none()
        && tip != from_sha
        && git_ok(repo, &["merge-base", "--is-ancestor", &tip, &from_sha])
    {
        return Err(GitBridgeError::Invalid(format!(
            "Git tip {tip} is older than the cursor {from_sha} for `{}`; fetch again",
            opts.tracking_ref
        )));
    }
    if store.get_ref(opts.tracking_ref).is_err() {
        let base = match store.resolve_git_sha(&from_sha)? {
            Some(cid) => cid,
            None => store
                .get_git_ref_cursor(opts.tracking_ref)?
                .filter(|(sha, _)| *sha == from_sha)
                .map(|(_, cid)| cid)
                .ok_or_else(|| {
                    GitBridgeError::Invalid(format!(
                        "tracking ref `{}` does not exist and no SACE commit is recorded for Git \
                         {from_sha}; sync it once with sync_from_git (parent_ref) first",
                        opts.tracking_ref
                    ))
                })?,
        };
        store.cas_ref(opts.tracking_ref, None, base)?;
    }
    let sync = sync_from_git_with_options(
        store,
        adapter,
        repo,
        &from_sha,
        Some(&tip),
        opts.tracking_ref,
        None,
        SyncOptions::default(),
    )?;
    let tracking_commit_id = match &sync.commit {
        Some(c) => c.commit_id.clone(),
        None => store.get_ref(opts.tracking_ref)?,
    };
    store.record_git_sha(&sync.git_to, &tracking_commit_id)?;
    store.record_git_ref_cursor(opts.tracking_ref, &sync.git_to, &tracking_commit_id)?;

    let mut report = crate::PullReport {
        fetched: opts.fetch,
        tracking_ref: opts.tracking_ref.to_string(),
        target_ref: opts.target_ref.to_string(),
        sync,
        tracking_commit_id: tracking_commit_id.clone(),
        merged: false,
        outcome: crate::PullOutcome::Conflicted,
        merge_commit: None,
        conflicts: Vec::new(),
        cas_retries: 0,
        worktree: None,
    };
    loop {
        match crate::merge_tracking_once(store, adapter, opts, &tracking_commit_id, &mut report) {
            Err(GitBridgeError::Store(sace_engine::StoreError::CasFailed { .. }))
                if report.cas_retries < opts.max_cas_retries =>
            {
                report.cas_retries += 1;
            }
            other => return other.map(|()| report),
        }
    }
}

/// Apply a previously resolved Git tip under the host's writer. Advancing the checkout happens
/// after the store update and only when it backs the target SACE ref.
pub fn apply_fetched_branch(
    host: &mut impl PrExportHost,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    opts: &crate::PullOptions<'_>,
    tip: &str,
    backed_ref: Option<&str>,
) -> Result<crate::PullReport, GitBridgeError> {
    let mut report = host.with_store(|store| apply_pulled_tip(store, adapter, repo, opts, tip))?;
    if let Some(backed_ref) = backed_ref {
        let worktree = match (report.merged, opts.target_ref == backed_ref) {
            (true, true) => {
                crate::advance_worktree(repo, &report.sync.git_to, opts.remote, opts.remote_branch)
            }
            (true, false) => crate::WorktreeSync::Skipped {
                reason: format!(
                    "pulled into `{}`, not `{backed_ref}` (the ref this checkout backs)",
                    opts.target_ref
                ),
            },
            (false, _) => crate::WorktreeSync::Skipped {
                reason: format!(
                    "the merge into `{}` conflicted; the checkout stays at its commit",
                    opts.target_ref
                ),
            },
        };
        report.worktree = Some(worktree);
    }
    Ok(report)
}

/// Fetch outside the host's writer and then apply the fetched revision.
pub fn pull_with_host(
    host: &mut impl PrExportHost,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    opts: &crate::PullOptions<'_>,
    backed_ref: Option<&str>,
) -> Result<crate::PullReport, GitBridgeError> {
    let repo = fs::canonicalize(repo)?;
    check_pull_target(&repo, opts)?;
    let tip = if opts.fetch {
        fetch_branch(&repo, opts.remote, opts.remote_branch, |url, command| {
            host.configure_git(url, command)
        })?
    } else {
        rev_parse_commit(
            &repo,
            &format!("refs/remotes/{}/{}", opts.remote, opts.remote_branch),
        )?
    };
    apply_fetched_branch(host, adapter, &repo, opts, &tip, backed_ref)
}

pub(crate) fn checkout_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(["-c", "protocol.ext.allow=never"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_CURL_VERBOSE")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(std::process::Stdio::null());
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_TRACE") {
            command.env_remove(name);
        }
    }
    command
}

/// Whether `name` is a plain Git remote / branch / ref name (#223): non-empty ASCII letters,
/// digits, `.`, `_`, `/` and `-`, never starting with `-`. Such a name can never be read by `git`
/// as an option (`--upload-pack=...`), a URL (`ext::...`, `host:path`) or a revision expression
/// (`main^{tree}`, `@{-1}`).
#[must_use]
pub fn is_plain_git_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

/// Refuse `opts`' remote, branch and tracking ref before any of them reaches `git` (#223): each
/// must be a plain name ([`is_plain_git_name`], the same check as an `export_pr` target) and
/// `remote` must be one the checkout already configures (`git remote`), so neither a caller nor
/// an agent-edited `[bridges.git]` can smuggle an option, a URL or a path into `git fetch`.
pub(crate) fn check_pull_target(
    repo: &Path,
    opts: &crate::PullOptions<'_>,
) -> Result<(), GitBridgeError> {
    GitTarget {
        remote: opts.remote.to_string(),
        branch: opts.remote_branch.to_string(),
        tracking_ref: opts.tracking_ref.to_string(),
    }
    .check(repo)?;
    if git(repo, &["remote"])?
        .lines()
        .any(|name| name == opts.remote)
    {
        Ok(())
    } else {
        Err(GitBridgeError::Invalid(format!(
            "remote `{}` is not configured in this checkout (`git remote`)",
            opts.remote
        )))
    }
}
