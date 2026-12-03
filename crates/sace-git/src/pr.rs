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

/// Run a Git command against a remote without exposing credentials in error output.
fn remote_git(dir: &Path, args: &[&str], operation: &str) -> Result<String, GitBridgeError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|error| GitBridgeError::Git(format!("{operation}: {error}")))?;
    if !output.status.success() {
        return Err(GitBridgeError::Git(format!(
            "{operation} failed ({})",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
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
    let path = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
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
    slug: &str,
    slice: &ExportedPr,
    title: &str,
    draft: bool,
    body_section: Option<&str>,
) -> Option<String> {
    let gh = |args: &[&str]| {
        let output = Command::new("gh")
            .current_dir(dir)
            .args(["pr"])
            .args(args)
            .args(["--repo", slug])
            .env("GH_PROMPT_DISABLED", "1")
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let existing = gh(&[
        "list",
        "--state",
        "open",
        "--head",
        &slice.branch,
        "--limit",
        "100",
        "--json",
        "number,url,baseRefName,isCrossRepository",
        "--jq",
        ".[] | select(.isCrossRepository == false) | [.number,.url,.baseRefName] | @tsv",
    ])?;
    if !existing.is_empty() {
        let mut fields = existing.lines().next()?.split('\t');
        let (number, url, base) = (fields.next()?, fields.next()?, fields.next()?);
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
        return Some(url.to_owned());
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
        &slice.branch,
        "--title",
        title,
        "--body",
        &body,
    ];
    if draft {
        args.push("--draft");
    }
    gh(&args).filter(|url| !url.is_empty())
}

fn push_pr_stack(dir: &Path, slices: &[ExportedPr], marker: &str) -> Result<(), GitBridgeError> {
    let mut args = vec!["push".to_owned(), "--atomic".to_owned()];
    let mut refspecs = Vec::new();
    for slice in slices {
        let branch = format!("refs/heads/{}", slice.branch);
        let advertised = remote_git(
            dir,
            &["ls-remote", "--refs", "origin", &branch],
            "read PR branch",
        )?;
        let existing = advertised.split_whitespace().next().unwrap_or_default();
        if !existing.is_empty() {
            let tracking = format!("refs/remotes/origin/{}", slice.branch);
            let refspec = format!("+{branch}:{tracking}");
            remote_git(
                dir,
                &["fetch", "--quiet", "origin", &refspec],
                "fetch PR branch",
            )?;
            let message = git(dir, &["show", "-s", "--format=%B", existing])?;
            if !message.lines().any(|line| line == marker) {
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
    remote_git(dir, &args, "push PR branches").map(|_| ())
}

/// Clone `repo` into a scratch workspace whose `origin` is `repo`'s `target.remote`, checked out
/// at the fetched `target.branch`. Only a remote `repo` already configures is used, never a URL
/// or path written into `[bridges.git]`.
fn prepare_pr_checkout(
    repo: &Path,
    target: &GitTarget,
) -> Result<(PrWorkspace, PathBuf, String, String), GitBridgeError> {
    let top = git(repo, &["rev-parse", "--show-toplevel"])?;
    let subdir = git(repo, &["rev-parse", "--show-prefix"])?;
    let url = git(repo, &["remote", "get-url", "--", &target.remote])?;
    let url = url.trim();
    let push_url = git(repo, &["remote", "get-url", "--push", "--", &target.remote])?;
    let scratch = scratch_dir("export-pr");
    fs::create_dir(&scratch)?;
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
    let base = format!("refs/remotes/origin/{}", target.branch);
    remote_git(
        &work,
        &[
            "fetch",
            "--quiet",
            "origin",
            &format!("+refs/heads/{}:{base}", target.branch),
        ],
        "fetch the base branch",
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
    Ok((workspace, work_root, base_git_sha, push_url))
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
    slug: Option<&str>,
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
        git(work, &["-c", "core.autocrlf=false", "add", "-A"])?;
        let message = format!("{title}\n\n{marker}");
        let identity = identity_args(work);
        let mut args: Vec<&str> = identity.iter().map(String::as_str).collect();
        args.extend([
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            &message,
        ]);
        git(work, &args)?;
        let git_sha = rev_parse_commit(work, "HEAD")?;
        let compare_url = slug.map(|slug| {
            format!("https://github.com/{slug}/compare/{base_branch}...{branch}?expand=1")
        });
        receipts.extend(export_receipts(&slice.snapshot, &report.files_written));
        slices.push(ExportedPr {
            branch: branch.clone(),
            base_branch,
            git_sha,
            symbols: slice.symbols.iter().cloned().collect(),
            files_written: report.files_written,
            files_deleted: report.files_deleted,
            compare_url,
            pr_url: None,
            instructions: None,
        });
        base_branch = branch;
        previous_snapshot = &slice.snapshot;
    }
    Ok((slices, receipts))
}

/// Keep a cloned checkout isolated even when the upstream tree contains symlinks.
fn check_pr_paths(
    work: &Path,
    base: &Snapshot,
    slice: &sace_engine::PrSlice,
) -> Result<(), GitBridgeError> {
    for id in &slice.containers {
        for container in [base.containers.get(id), slice.snapshot.containers.get(id)]
            .into_iter()
            .flatten()
        {
            let mut current = work.to_path_buf();
            for component in Path::new(&container.path_meta).components() {
                let std::path::Component::Normal(part) = component else {
                    return Err(GitBridgeError::Invalid(format!(
                        "invalid export path: {}",
                        container.path_meta
                    )));
                };
                if part.eq_ignore_ascii_case(".git") {
                    return Err(GitBridgeError::Invalid(format!(
                        "Git metadata cannot be exported: {}",
                        container.path_meta
                    )));
                }
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        return Err(GitBridgeError::Invalid(format!(
                            "export path contains a symlink: {}",
                            container.path_meta
                        )));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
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
    git_target.check(repo)?;
    let target_ref = request.target_ref.as_deref().unwrap_or("main");
    if git_target.tracking_ref == target_ref {
        return Err(GitBridgeError::Invalid(format!(
            "tracking_ref `{target_ref}` is the ref being exported"
        )));
    }
    let mode = if request.stack { "stack" } else { "pr" };
    let default_prefix = format!("sace/{mode}/{target_ref}");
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
    let target_commit_id = store.get_ref(target_ref)?;
    let (workspace, work_root, base_git_sha, push_url) = prepare_pr_checkout(repo, git_target)?;
    let work = workspace.0.join("repo");
    let local_head = rev_parse_commit(repo, "HEAD")?;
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
    let title = request.title.as_deref().unwrap_or(target_ref);
    let marker = format!("SACE-Export: {target_ref} {prefix}");
    let slug = github_slug(push_url.trim());
    let (mut slices, receipts) = write_pr_stack(
        adapter,
        &work_root,
        &base,
        &plan,
        (prefix, title, &marker),
        (request.stack, &git_target.branch),
        slug,
    )?;
    let (metadata, body_section) = prepare_metadata(
        store,
        PrExportRange {
            base_commit: &base_commit_id,
            head_commit: &target_commit_id,
            base: &base,
            head: &target,
        },
    )?;
    let mut receipts_recorded = 0;
    let mut pushed = false;
    if !request.dry_run && !slices.is_empty() {
        store.record_export_provenance(&receipts)?;
        receipts_recorded = receipts.len();
        if request.push {
            push_pr_stack(&work, &slices, &marker)?;
            pushed = true;
        } else {
            let refspecs: Vec<_> = slices
                .iter()
                .map(|slice| format!("refs/heads/{0}:refs/heads/{0}", slice.branch))
                .collect();
            let work_path = work.to_string_lossy();
            let mut args = vec![
                "fetch",
                "--atomic",
                "--no-write-fetch-head",
                "--no-tags",
                &work_path,
            ];
            args.extend(refspecs.iter().map(String::as_str));
            git(repo, &args)?;
        }
    }
    for slice in &mut slices {
        if pushed && request.open_pr {
            slice.pr_url = slug.and_then(|slug| {
                github_pr(
                    &work,
                    slug,
                    slice,
                    title,
                    request.draft,
                    body_section.as_deref(),
                )
            });
        }
        if slice.pr_url.is_none() {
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
