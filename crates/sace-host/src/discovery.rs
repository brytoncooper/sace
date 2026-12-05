//! ONE workspace discovery service for every adapter (#245, #235).
//!
//! Every adapter used to paste its own ~80-line copy of the same walk: `git ls-files` /
//! `git check-ignore` filtering, a non-Git fallback walk honouring the root `.gitignore`, symlink
//! and nested-repository rejection, non-UTF-8 handling and case-insensitive alias deduplication.
//! The copies drifted (the TypeScript adapter never rejected nested `.git` checkouts, the CSS and
//! HTML walks descended into them, ...). [`WorkspaceDiscovery`] is the single implementation; an
//! adapter only supplies WHICH files it owns (a path predicate, e.g. an extension test) and the
//! directories it never scans. No language knowledge lives here.
//!
//! - [`WorkspaceDiscovery::discover`]: every selected file under the root (Git's view of the work
//!   tree inside one, else a walk).
//! - [`WorkspaceDiscovery::check`]: the subset of explicit paths (an `import_files` request) that
//!   discovery could have listed.
//! - [`WorkspaceDiscovery::load`]: the UTF-8 contents of checked paths, with non-UTF-8 files and
//!   every rejected entry reported instead of silently dropped.

use crate::{command, spawn_in_group_with_stdin, wait_bounded};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// How long one `git ls-files` / `git check-ignore` may run before discovery gives up on Git
/// (the process tree is killed and the non-Git fallback applies).
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_mins(5);

/// Why a selected entry was left out.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rejection {
    /// Not a plain relative `/`-separated path: empty, absolute, `.` / `..` / empty segments, or a
    /// NUL, `\` or `:` (a Windows drive or alternate data stream).
    InvalidPath,
    /// A `.git` component (any case): Git metadata is never imported.
    GitMetadata,
    /// Lies under a directory the adapter never scans.
    SkippedDir,
    /// Hidden by Git's exclude rules (or, outside Git, the root `.gitignore`).
    Ignored,
    /// A symlink on the way (the file or one of its directories). A link may point outside the
    /// root, so links are never followed.
    Symlink,
    /// Inside a nested Git repository or submodule checkout (a directory holding `.git`).
    NestedRepository,
    /// Does not exist (any more).
    Missing,
    /// Exists but is not a regular file / directory where one is required.
    NotRegularFile,
    /// Larger than the configured byte cap.
    TooLarge,
    /// The same physical file as this (lexicographically earlier) spelling on a
    /// case-insensitive filesystem.
    CaseAlias(String),
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => f.write_str("not a plain relative path"),
            Self::GitMetadata => f.write_str("Git metadata"),
            Self::SkippedDir => f.write_str("under a skipped directory"),
            Self::Ignored => f.write_str("ignored by Git exclude rules"),
            Self::Symlink => f.write_str("symlink (never followed)"),
            Self::NestedRepository => f.write_str("inside a nested Git repository"),
            Self::Missing => f.write_str("missing"),
            Self::NotRegularFile => f.write_str("not a regular file"),
            Self::TooLarge => f.write_str("over the byte cap"),
            Self::CaseAlias(first) => write!(f, "case alias of {first:?}"),
        }
    }
}

/// Paths [`WorkspaceDiscovery::discover`] / [`WorkspaceDiscovery::check`] accept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Accepted repo-relative `/`-separated paths, sorted and unique.
    pub paths: Vec<String>,
    /// Entries skipped because their NAME is not UTF-8 (they cannot be a container path).
    pub non_utf8_names: usize,
    /// Selected entries left out for safety or integrity reasons (never [`Rejection::SkippedDir`]
    /// or [`Rejection::Ignored`], which are policy, not anomalies). A rejected directory is keyed
    /// by its path plus a trailing `/`.
    pub rejected: BTreeMap<String, Rejection>,
}

/// Contents [`WorkspaceDiscovery::load`] read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Loaded {
    /// `(path, contents)` of every accepted UTF-8 file, sorted by path.
    pub files: Vec<(String, String)>,
    /// Accepted files whose contents are not UTF-8 (they cannot round-trip through a `String`
    /// body), sorted.
    pub non_utf8: Vec<String>,
    /// See [`Listing::non_utf8_names`].
    pub non_utf8_names: usize,
    /// See [`Listing::rejected`].
    pub rejected: BTreeMap<String, Rejection>,
}

impl Loaded {
    /// Warn on stderr (prefixed with `label`, e.g. the adapter name) about the entries a user
    /// would otherwise lose without a trace: non-UTF-8 names and case aliases.
    pub fn report(&self, label: &str) {
        if self.non_utf8_names > 0 {
            eprintln!(
                "{label}: warning: skipped {} non-UTF-8 paths",
                self.non_utf8_names
            );
        }
        for (path, why) in &self.rejected {
            if let Rejection::CaseAlias(first) = why {
                eprintln!(
                    "{label}: warning: skipping case alias {path:?}; it resolves to the same file as {first:?}"
                );
            }
        }
    }
}

type PathPredicate<'a> = Box<dyn Fn(&str) -> bool + 'a>;
type DirPredicate<'a> = Box<dyn Fn(&Path, &str) -> bool + 'a>;

/// The shared discovery service (see the module docs). Build with [`WorkspaceDiscovery::new`]
/// and the builder methods; the defaults list every file, skip only `.git`, use Git, filter
/// explicit paths through Git's exclude rules and honour the root `.gitignore` outside Git.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent builder switches, each documented on its setter"
)]
pub struct WorkspaceDiscovery<'a> {
    root: PathBuf,
    select: PathPredicate<'a>,
    skip_dirs: Vec<String>,
    skip_dir_if: Option<DirPredicate<'a>>,
    skip_hidden_dirs: bool,
    git: bool,
    filter_ignored: bool,
    root_gitignore: bool,
    max_file_bytes: Option<u64>,
    git_timeout: Duration,
}

impl fmt::Debug for WorkspaceDiscovery<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceDiscovery")
            .field("root", &self.root)
            .field("skip_dirs", &self.skip_dirs)
            .field("skip_dir_if", &self.skip_dir_if.is_some())
            .field("skip_hidden_dirs", &self.skip_hidden_dirs)
            .field("git", &self.git)
            .field("filter_ignored", &self.filter_ignored)
            .field("root_gitignore", &self.root_gitignore)
            .field("max_file_bytes", &self.max_file_bytes)
            .field("git_timeout", &self.git_timeout)
            .finish_non_exhaustive()
    }
}

impl<'a> WorkspaceDiscovery<'a> {
    /// Discovery under `root` with the defaults (see the type docs).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            select: Box::new(|_| true),
            skip_dirs: Vec::new(),
            skip_dir_if: None,
            skip_hidden_dirs: false,
            git: true,
            filter_ignored: true,
            root_gitignore: true,
            max_file_bytes: None,
            git_timeout: DEFAULT_GIT_TIMEOUT,
        }
    }

    /// The files this adapter owns: `select(relative_path)`.
    pub fn select(mut self, select: impl Fn(&str) -> bool + 'a) -> Self {
        self.select = Box::new(select);
        self
    }

    /// Directories never scanned: a bare name matches at any depth, a `a/b` entry matches that
    /// trailing directory sequence (`bootstrap/cache`). `.git` is always skipped.
    pub fn skip_dirs<S: AsRef<str>>(mut self, dirs: &[S]) -> Self {
        self.skip_dirs = dirs.iter().map(|d| d.as_ref().to_string()).collect();
        self
    }

    /// Also skip a directory when `skip(absolute_path, relative_path)` holds (a check that needs
    /// to look inside it, e.g. whether a `target` directory is build output).
    pub fn skip_dir_if(mut self, skip: impl Fn(&Path, &str) -> bool + 'a) -> Self {
        self.skip_dir_if = Some(Box::new(skip));
        self
    }

    /// Skip every dot-directory (`.venv`, `.cache`, ...).
    pub fn skip_hidden_dirs(mut self, skip: bool) -> Self {
        self.skip_hidden_dirs = skip;
        self
    }

    /// Use Git (`ls-files` for [`Self::discover`], `check-ignore` for [`Self::check`]) when the
    /// root is inside a work tree.
    pub fn git(mut self, git: bool) -> Self {
        self.git = git;
        self
    }

    /// Drop explicit paths ([`Self::check`]) that Git's exclude rules hide (tracked files are
    /// never ignored) or, outside Git, that the root `.gitignore` matches.
    pub fn filter_ignored(mut self, filter: bool) -> Self {
        self.filter_ignored = filter;
        self
    }

    /// Outside a Git work tree, honour the simple patterns of the root `.gitignore`.
    pub fn root_gitignore(mut self, honour: bool) -> Self {
        self.root_gitignore = honour;
        self
    }

    /// Reject files larger than `max` bytes on [`Self::load`].
    pub fn max_file_bytes(mut self, max: u64) -> Self {
        self.max_file_bytes = Some(max);
        self
    }

    /// Bound each Git invocation (default [`DEFAULT_GIT_TIMEOUT`]).
    pub fn git_timeout(mut self, timeout: Duration) -> Self {
        self.git_timeout = timeout;
        self
    }

    /// The root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether the directory at repo-relative `rel` is never scanned.
    pub fn skips_dir(&self, rel: &str) -> bool {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        name.eq_ignore_ascii_case(".git")
            || (self.skip_hidden_dirs && name.starts_with('.'))
            || under_skip_entry(rel, &self.skip_dirs)
            || self
                .skip_dir_if
                .as_ref()
                .is_some_and(|skip| skip(&self.root.join(rel), rel))
    }

    /// Whether repo-relative file path `rel` could be imported: a plain relative path outside
    /// Git metadata and skipped directories whose directories are real (non-symlink) directories
    /// outside any nested repository and whose leaf is a regular (non-symlink) file.
    pub fn check_path(&self, rel: &str) -> Result<(), Rejection> {
        self.check_path_lexically(rel)?;
        let segments: Vec<&str> = rel.split('/').collect();
        let dirs = segments.len().saturating_sub(1);
        let mut path = self.root.clone();
        for (i, segment) in segments.iter().enumerate() {
            path.push(segment);
            let meta = std::fs::symlink_metadata(&path).map_err(|_| Rejection::Missing)?;
            if meta.file_type().is_symlink() {
                return Err(Rejection::Symlink);
            }
            if i < dirs {
                if !meta.is_dir() {
                    return Err(Rejection::NotRegularFile);
                }
                if is_nested_repository(&path) {
                    return Err(Rejection::NestedRepository);
                }
            } else if !meta.is_file() {
                return Err(Rejection::NotRegularFile);
            }
        }
        Ok(())
    }

    /// The part of [`Self::check_path`] that needs no file system: a plain relative path outside
    /// Git metadata and skipped directories.
    fn check_path_lexically(&self, rel: &str) -> Result<(), Rejection> {
        if !plain_relative(rel) {
            return Err(Rejection::InvalidPath);
        }
        let segments: Vec<&str> = rel.split('/').collect();
        if segments.iter().any(|s| s.eq_ignore_ascii_case(".git")) {
            return Err(Rejection::GitMetadata);
        }
        let mut prefix = String::new();
        let dirs = segments.len().saturating_sub(1);
        for segment in segments.iter().take(dirs) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            if self.skips_dir(&prefix) {
                return Err(Rejection::SkippedDir);
            }
        }
        Ok(())
    }

    /// Every selected file under the root: inside a Git work tree, Git's view of it (tracked and
    /// untracked files minus every exclude rule); else a walk honouring the root `.gitignore`
    /// (when enabled). Skipped directories, nested repositories and symlinks are never entered.
    pub fn discover(&self) -> Result<Listing, String> {
        if !self.root.is_dir() {
            return Err(format!(
                "import root `{}` is not a directory",
                self.root.display()
            ));
        }
        if self.git
            && let Some(listed) = git_ls_files(
                &self.root,
                &["--cached", "--others", "--exclude-standard", "--", "."],
                self.git_timeout,
            )
        {
            let mut listing = Listing {
                non_utf8_names: listed.non_utf8,
                ..Listing::default()
            };
            for rel in listed.paths.into_iter().filter(|rel| (self.select)(rel)) {
                match self.check_path(&rel) {
                    Ok(()) => listing.paths.push(rel),
                    Err(why) => record(&mut listing.rejected, rel, why),
                }
            }
            return Ok(listing);
        }
        self.walk()
    }

    fn walk(&self) -> Result<Listing, String> {
        let ignore = if self.root_gitignore {
            RootGitignore::load(&self.root)
        } else {
            RootGitignore::default()
        };
        let mut listing = Listing::default();
        let mut stack = vec![String::new()];
        while let Some(dir) = stack.pop() {
            let abs = self.root.join(&dir);
            let entries = std::fs::read_dir(&abs)
                .map_err(|e| format!("cannot read `{}`: {e}", abs.display()))?;
            for entry in entries {
                let entry = entry.map_err(|e| format!("cannot read `{}`: {e}", abs.display()))?;
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let Ok(name) = entry.file_name().into_string() else {
                    listing.non_utf8_names += 1;
                    continue;
                };
                if name.eq_ignore_ascii_case(".git") {
                    continue;
                }
                let rel = if dir.is_empty() {
                    name
                } else {
                    format!("{dir}/{name}")
                };
                if kind.is_dir() {
                    if self.skips_dir(&rel) || ignore.ignored(&rel, true) {
                        continue;
                    }
                    if is_nested_repository(&entry.path()) {
                        record(
                            &mut listing.rejected,
                            format!("{rel}/"),
                            Rejection::NestedRepository,
                        );
                        continue;
                    }
                    stack.push(rel);
                } else if (self.select)(&rel) && !ignore.ignored(&rel, false) {
                    if kind.is_symlink() {
                        record(&mut listing.rejected, rel, Rejection::Symlink);
                    } else if !plain_relative(&rel) {
                        record(&mut listing.rejected, rel, Rejection::InvalidPath);
                    } else if kind.is_file() {
                        listing.paths.push(rel);
                    }
                }
            }
        }
        listing.paths.sort();
        Ok(listing)
    }

    /// The explicit `paths` (normalised: `./` prefix dropped, `\` read as `/`) that
    /// [`Self::discover`] could list: selected, passing [`Self::check_path`] and, when
    /// [`Self::filter_ignored`] is on, not hidden by Git's exclude rules (outside Git: the root
    /// `.gitignore`, when enabled).
    pub fn check(&self, paths: &[String]) -> Listing {
        let mut listing = Listing::default();
        for rel in normalized(paths).filter(|rel| (self.select)(rel)) {
            match self.check_path(&rel) {
                Ok(()) => listing.paths.push(rel),
                Err(why) => record(&mut listing.rejected, rel, why),
            }
        }
        if self.filter_ignored {
            let git = if self.git {
                git_check_ignore(&self.root, &listing.paths, self.git_timeout)
            } else {
                None
            };
            if let Some(ignored) = git {
                listing.paths.retain(|path| !ignored.contains(path));
            } else if self.root_gitignore {
                let rules = RootGitignore::load(&self.root);
                listing.paths.retain(|path| !rules.ignores_path(path));
            }
        }
        listing
    }

    /// Read the selected `paths` (normalised as in [`Self::check`]; each re-checked with
    /// [`Self::check_path`], so a link swapped in after discovery is still refused). Files over
    /// the byte cap and case aliases of an earlier spelling are rejected; files whose bytes are
    /// not UTF-8 are reported in [`Loaded::non_utf8`]. Only a read failure of an accepted
    /// regular file is an error.
    pub fn load(&self, paths: &[String]) -> Result<Loaded, String> {
        let mut loaded = Loaded::default();
        let mut spellings: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for rel in normalized(paths).filter(|rel| (self.select)(rel)) {
            if let Err(why) = self.check_path(&rel) {
                record(&mut loaded.rejected, rel, why);
                continue;
            }
            let abs = self.root.join(&rel);
            if let Some(max) = self.max_file_bytes
                && std::fs::symlink_metadata(&abs).is_ok_and(|meta| meta.len() > max)
            {
                record(&mut loaded.rejected, rel, Rejection::TooLarge);
                continue;
            }
            let seen = spellings.entry(rel.to_ascii_lowercase()).or_default();
            if let Some(first) = seen
                .iter()
                .find(|first| same_physical_file(&self.root.join(first), &abs))
            {
                let first = first.clone();
                record(&mut loaded.rejected, rel, Rejection::CaseAlias(first));
                continue;
            }
            seen.push(rel.clone());
            let bytes = read_capped(&abs, self.max_file_bytes)
                .map_err(|e| format!("cannot read `{rel}`: {e}"))?;
            let Some(bytes) = bytes else {
                record(&mut loaded.rejected, rel, Rejection::TooLarge);
                continue;
            };
            match String::from_utf8(bytes) {
                Ok(text) => loaded.files.push((rel, text)),
                Err(_) => loaded.non_utf8.push(rel),
            }
        }
        Ok(loaded)
    }

    /// [`Self::discover`] then [`Self::load`] (an `import_repo`).
    pub fn load_repo(&self) -> Result<Loaded, String> {
        let listing = self.discover()?;
        let mut loaded = self.load(&listing.paths)?;
        merge(&mut loaded, listing);
        Ok(loaded)
    }

    /// [`Self::check`] then [`Self::load`] (an `import_files`).
    pub fn load_files(&self, paths: &[String]) -> Result<Loaded, String> {
        let listing = self.check(paths);
        let mut loaded = self.load(&listing.paths)?;
        merge(&mut loaded, listing);
        Ok(loaded)
    }
}

impl WorkspaceDiscovery<'_> {
    /// Exactly what [`Self::load_files`] returns for `[path]` under a fresh root (outside any
    /// Git work tree) holding only that file with `content`: an `import_files` of a file that
    /// lives in memory, with no file-system access. The root is never read (directory
    /// predicates see paths under it, which hold nothing but this file).
    pub fn load_in_memory(&self, path: &str, content: &str) -> Loaded {
        let mut loaded = Loaded::default();
        for rel in normalized(std::slice::from_ref(&path.to_string())) {
            if !(self.select)(&rel) {
                continue;
            }
            if let Err(why) = self.check_path_lexically(&rel) {
                record(&mut loaded.rejected, rel, why);
                continue;
            }
            // `check`: outside Git, the root `.gitignore` is the only exclude source, and it
            // exists only when it is the file itself.
            if self.filter_ignored
                && self.root_gitignore
                && rel == ".gitignore"
                && RootGitignore::parse(content).ignores_path(&rel)
            {
                continue;
            }
            let len = u64::try_from(content.len()).unwrap_or(u64::MAX);
            if self.max_file_bytes.is_some_and(|max| len > max) {
                record(&mut loaded.rejected, rel, Rejection::TooLarge);
                continue;
            }
            loaded.files.push((rel, content.to_string()));
        }
        loaded
    }
}

fn merge(loaded: &mut Loaded, listing: Listing) {
    loaded.non_utf8_names += listing.non_utf8_names;
    for (path, why) in listing.rejected {
        loaded.rejected.entry(path).or_insert(why);
    }
}

fn record(rejected: &mut BTreeMap<String, Rejection>, rel: String, why: Rejection) {
    if !matches!(why, Rejection::SkippedDir | Rejection::Ignored) {
        rejected.insert(rel, why);
    }
}

fn normalized(paths: &[String]) -> impl Iterator<Item = String> {
    paths
        .iter()
        .map(|p| p.trim_start_matches("./").replace('\\', "/"))
        .collect::<BTreeSet<_>>()
        .into_iter()
}

/// Whether `rel` is a plain relative `/`-separated path (see [`Rejection::InvalidPath`]).
fn plain_relative(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.contains(['\0', '\\', ':'])
        && !rel.starts_with('/')
        && rel.split('/').all(|s| !matches!(s, "" | "." | ".."))
}

/// Whether directory `rel` (or the trailing directories it ends with) is one of `entries`.
fn under_skip_entry(rel: &str, entries: &[String]) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    entries.iter().any(|entry| {
        if entry.contains('/') {
            rel == entry
                || rel
                    .strip_suffix(entry.as_str())
                    .is_some_and(|head| head.ends_with('/'))
        } else {
            name == entry
        }
    })
}

/// Whether any directory of repo-relative path `rel` is one of the `skip_dirs` (see
/// [`WorkspaceDiscovery::skip_dirs`]); `..` counts as skipped.
pub fn under_skipped_dir<S: AsRef<str>>(rel: &str, skip_dirs: &[S]) -> bool {
    let entries: Vec<String> = skip_dirs.iter().map(|d| d.as_ref().to_string()).collect();
    let mut prefix = String::new();
    let mut segments = rel.split('/').peekable();
    while let Some(segment) = segments.next() {
        if segments.peek().is_none() {
            break;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        if segment == ".." || under_skip_entry(&prefix, &entries) {
            return true;
        }
    }
    false
}

/// A directory holding `.git` (a directory, or a gitlink file of a submodule / worktree).
fn is_nested_repository(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".git")).is_ok()
}

/// `path`'s bytes, or `None` when it holds more than `max` bytes.
fn read_capped(path: &Path, max: Option<u64>) -> std::io::Result<Option<Vec<u8>>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max.map_or(u64::MAX, |max| max.saturating_add(1)))
        .read_to_end(&mut bytes)?;
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    Ok(max.is_none_or(|max| len <= max).then_some(bytes))
}

fn same_physical_file(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let (Ok(left), Ok(right)) = (
            std::fs::symlink_metadata(left),
            std::fs::symlink_metadata(right),
        ) else {
            return false;
        };
        (left.dev(), left.ino()) == (right.dev(), right.ino())
    }
    #[cfg(not(unix))]
    {
        let (Ok(left), Ok(right)) = (crate::canonical_plain(left), crate::canonical_plain(right))
        else {
            return false;
        };
        left == right
    }
}

/// `git ls-files -z <args>` output under a root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitListing {
    /// The UTF-8 paths, relative to the root, sorted and unique.
    pub paths: BTreeSet<String>,
    /// How many listed names were not UTF-8 (left out of [`Self::paths`]).
    pub non_utf8: usize,
}

impl GitListing {
    /// Partition the NUL-separated `raw` output of `git ls-files -z`.
    pub fn parse(raw: &[u8]) -> Self {
        let mut listing = Self::default();
        for name in raw.split(|b| *b == 0).filter(|name| !name.is_empty()) {
            match std::str::from_utf8(name) {
                Ok(path) => {
                    listing.paths.insert(path.to_owned());
                }
                Err(_) => listing.non_utf8 += 1,
            }
        }
        listing
    }
}

/// `git -C root ls-files -z <args>` within `timeout`; `None` outside a work tree, when Git is
/// missing or fails, or on timeout.
pub fn git_ls_files(root: &Path, args: &[&str], timeout: Duration) -> Option<GitListing> {
    let mut all = vec!["ls-files", "-z"];
    all.extend_from_slice(args);
    let (code, stdout) = run_git(root, &all, None, timeout)?;
    (code == Some(0)).then(|| GitListing::parse(&stdout))
}

/// The `paths` Git's exclude rules hide (nested `.gitignore` files with `!` negations,
/// `.git/info/exclude`, `core.excludesFile`), exactly as `git ls-files --exclude-standard` omits
/// them; tracked files are never ignored. `None` outside a usable work tree.
pub fn git_check_ignore(
    root: &Path,
    paths: &[String],
    timeout: Duration,
) -> Option<BTreeSet<String>> {
    if paths.is_empty() {
        return Some(BTreeSet::new());
    }
    let input: Vec<u8> = paths.iter().flat_map(|p| p.bytes().chain([0])).collect();
    let (code, stdout) = run_git(
        root,
        &["check-ignore", "-z", "--stdin"],
        Some(input),
        timeout,
    )?;
    // 0: some paths are ignored, 1: none are; anything else is not a usable work tree.
    matches!(code, Some(0 | 1)).then(|| GitListing::parse(&stdout).paths)
}

/// Run `git -C root <args>` (stdin fed from `input` on another thread so a large answer cannot
/// fill the pipe and deadlock, stdout drained on another thread) within `timeout`: its exit code
/// and stdout, or `None` when it cannot start, the input cannot be written, or it times out (its
/// whole process tree is killed).
fn run_git(
    root: &Path,
    args: &[&str],
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> Option<(Option<i32>, Vec<u8>)> {
    let mut git = command("git");
    git.arg("-C")
        .arg(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = spawn_in_group_with_stdin(&mut git, stdin).ok()?;
    let writer = input.and_then(|bytes| {
        child
            .stdin
            .take()
            .map(|mut stdin| std::thread::spawn(move || stdin.write_all(&bytes)))
    });
    let reader = child.stdout.take().map(|mut stdout| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            stdout.read_to_end(&mut out).map(|_| out)
        })
    });
    let exit = wait_bounded(&mut child, timeout).ok()?;
    let stdout = reader?.join().ok()?.ok()?;
    if let Some(writer) = writer {
        writer.join().ok()?.ok()?;
    }
    (!exit.timed_out).then_some((exit.status.code(), stdout))
}

/// The simple patterns of a root `.gitignore` (`*`, `**`, `?`, anchored and directory-only
/// rules), the non-Git fallback of [`WorkspaceDiscovery`]. Negations are never applied: they
/// must not hide a file by accident.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootGitignore {
    /// `(pattern, anchored, dir_only)`
    rules: Vec<(String, bool, bool)>,
}

impl RootGitignore {
    /// The rules of `root/.gitignore` (none when it is unreadable).
    pub fn load(root: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(root.join(".gitignore")) else {
            return Self::default();
        };
        Self::parse(&text)
    }

    /// The rules of a root `.gitignore` whose contents are `text`.
    pub fn parse(text: &str) -> Self {
        let mut rules = Vec::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            let dir_only = line.ends_with('/');
            let pat = line.trim_end_matches('/');
            let anchored = pat.starts_with('/') || pat.trim_start_matches('/').contains('/');
            let pat = pat.trim_start_matches('/').to_string();
            if !pat.is_empty() {
                rules.push((pat, anchored, dir_only));
            }
        }
        Self { rules }
    }

    /// Whether repo-relative `rel` itself (a directory when `is_dir`) is ignored.
    pub fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        self.rules.iter().any(|(pat, anchored, dir_only)| {
            if *dir_only && !is_dir {
                return false;
            }
            let subject = if *anchored {
                rel
            } else {
                rel.rsplit('/').next().unwrap_or(rel)
            };
            glob(pat.as_bytes(), subject.as_bytes())
        })
    }

    /// Whether file `rel` or one of its directories is ignored.
    pub fn ignores_path(&self, rel: &str) -> bool {
        let mut prefix = String::new();
        let mut parts = rel.split('/').peekable();
        while let Some(part) = parts.next() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if self.ignored(&prefix, parts.peek().is_some()) {
                return true;
            }
        }
        false
    }
}

/// `*` (within a segment), `**` (across segments; `**/` matches whole segments) and `?` glob
/// match of `p` against `s`.
fn glob(p: &[u8], s: &[u8]) -> bool {
    let Some((&first, rest)) = p.split_first() else {
        return s.is_empty();
    };
    let tail = |k: usize| s.get(k..).unwrap_or_default();
    match first {
        b'*' if rest.first() == Some(&b'*') => {
            let slash = rest.get(1) == Some(&b'/');
            let rest = rest.get(if slash { 2 } else { 1 }..).unwrap_or_default();
            (0..=s.len())
                .any(|k| (!slash || k == 0 || s.get(k - 1) == Some(&b'/')) && glob(rest, tail(k)))
        }
        b'*' => (0..=s.len())
            .take_while(|&k| k == 0 || s.get(k - 1) != Some(&b'/'))
            .any(|k| glob(rest, tail(k))),
        b'?' => s
            .split_first()
            .is_some_and(|(&c, tail)| c != b'/' && glob(rest, tail)),
        c => s
            .split_first()
            .is_some_and(|(&d, tail)| d == c && glob(rest, tail)),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GitListing, Rejection, RootGitignore, WorkspaceDiscovery, glob, under_skipped_dir,
    };
    use std::fs;
    use std::path::{Path, PathBuf};

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("sace-host-discovery-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, bytes: &[u8]) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        fn git(&self, args: &[&str]) {
            let status = crate::command("git")
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn txt(rel: &str) -> bool {
        Path::new(rel).extension().is_some_and(|e| e == "txt")
    }

    fn strings(paths: &[&str]) -> Vec<String> {
        paths.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn nested_repositories_are_rejected_in_every_mode() {
        let dir = Dir::new("nested");
        dir.write("a.txt", b"a");
        dir.write("sub/b.txt", b"b");
        dir.write("vendored/c.txt", b"c");
        fs::create_dir_all(dir.0.join("vendored/.git")).unwrap();
        let discovery = WorkspaceDiscovery::new(&dir.0).select(txt);
        // No work tree: the walk never enters the nested checkout and reports it.
        let listing = discovery.discover().unwrap();
        assert_eq!(listing.paths, ["a.txt", "sub/b.txt"]);
        assert_eq!(
            listing.rejected.get("vendored/"),
            Some(&Rejection::NestedRepository)
        );
        let explicit = strings(&["vendored/c.txt", "./sub/b.txt"]);
        let checked = discovery.check(&explicit);
        assert_eq!(checked.paths, ["sub/b.txt"]);
        assert_eq!(
            checked.rejected.get("vendored/c.txt"),
            Some(&Rejection::NestedRepository)
        );
        // A work tree (the nested `.git` is not a valid repository, so Git lists its files).
        dir.git(&["init", "-q"]);
        let listing = discovery.discover().unwrap();
        assert_eq!(listing.paths, ["a.txt", "sub/b.txt"]);
        assert_eq!(
            listing.rejected.get("vendored/c.txt"),
            Some(&Rejection::NestedRepository)
        );
        assert_eq!(discovery.check(&explicit).paths, ["sub/b.txt"]);
        // A submodule / worktree checkout holds a `.git` FILE (a gitlink).
        let gitlink = Dir::new("gitlink");
        gitlink.write("module/d.txt", b"d");
        gitlink.write("module/.git", b"gitdir: ../.git/modules/module\n");
        let discovery = WorkspaceDiscovery::new(&gitlink.0).select(txt);
        assert_eq!(
            discovery.check_path("module/d.txt"),
            Err(Rejection::NestedRepository)
        );
        assert!(discovery.discover().unwrap().paths.is_empty());
        assert_eq!(
            discovery.check_path(".GIT/config"),
            Err(Rejection::GitMetadata)
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_escaping_the_root_are_rejected() {
        let outside = Dir::new("outside");
        outside.write("secret.txt", b"secret");
        let dir = Dir::new("symlink");
        dir.write("real.txt", b"real");
        crate::link_any(&outside.0.join("secret.txt"), &dir.0.join("leak.txt")).unwrap();
        crate::link_any(&outside.0, &dir.0.join("linked")).unwrap();
        for git in [false, true] {
            if git {
                dir.git(&["init", "-q"]);
            }
            let discovery = WorkspaceDiscovery::new(&dir.0).select(txt);
            let listing = discovery.discover().unwrap();
            assert_eq!(listing.paths, ["real.txt"], "git={git}");
            assert_eq!(listing.rejected.get("leak.txt"), Some(&Rejection::Symlink));
            let loaded = discovery
                .load_files(&strings(&["leak.txt", "linked/secret.txt", "real.txt"]))
                .unwrap();
            assert_eq!(loaded.files, [("real.txt".to_string(), "real".to_string())]);
            assert_eq!(loaded.rejected.get("leak.txt"), Some(&Rejection::Symlink));
            assert_eq!(
                loaded.rejected.get("linked/secret.txt"),
                Some(&Rejection::Symlink)
            );
        }
    }

    #[test]
    fn gitignore_filtering_in_git_and_fallback_modes() {
        let dir = Dir::new("ignore");
        dir.write(".gitignore", b"tmp/\nskip.txt\n!keep.txt\n");
        dir.write("keep.txt", b"k");
        dir.write("skip.txt", b"s");
        dir.write("tmp/t.txt", b"t");
        dir.write("node_modules/x.txt", b"x");
        dir.write("bootstrap/cache/c.txt", b"c");
        let discovery = || {
            WorkspaceDiscovery::new(&dir.0)
                .select(txt)
                .skip_dirs(&["node_modules", "bootstrap/cache"])
        };
        // No work tree yet: the root `.gitignore` fallback.
        assert_eq!(discovery().discover().unwrap().paths, ["keep.txt"]);
        assert_eq!(
            discovery().root_gitignore(false).discover().unwrap().paths,
            ["keep.txt", "skip.txt", "tmp/t.txt"]
        );
        let explicit = strings(&["skip.txt", "keep.txt", "tmp/t.txt", "node_modules/x.txt"]);
        assert_eq!(discovery().check(&explicit).paths, ["keep.txt"]);
        // A work tree: nested `.gitignore` and `.git/info/exclude` apply too; tracked files stay.
        dir.git(&["init", "-q"]);
        dir.write("sub/.gitignore", b"hidden.txt\n");
        dir.write("sub/hidden.txt", b"h");
        dir.write("sub/shown.txt", b"s");
        dir.write("excluded.txt", b"e");
        fs::write(dir.0.join(".git/info/exclude"), "excluded.txt\n").unwrap();
        dir.git(&["add", "-f", "skip.txt"]);
        assert_eq!(
            discovery().discover().unwrap().paths,
            ["keep.txt", "skip.txt", "sub/shown.txt"]
        );
        let explicit = strings(&[
            "sub/hidden.txt",
            "excluded.txt",
            "skip.txt",
            "sub/shown.txt",
        ]);
        assert_eq!(
            discovery().check(&explicit).paths,
            ["skip.txt", "sub/shown.txt"]
        );
        assert_eq!(
            discovery().filter_ignored(false).check(&explicit).paths,
            [
                "excluded.txt",
                "skip.txt",
                "sub/hidden.txt",
                "sub/shown.txt"
            ]
        );
    }

    #[test]
    fn load_in_memory_matches_load_files_on_a_one_file_root() {
        let build = |root: &Path| {
            WorkspaceDiscovery::new(root)
                .select(|rel| txt(rel) || rel == ".gitignore")
                .skip_dirs(&["vendor"])
                .max_file_bytes(8)
        };
        for (n, (path, content)) in [
            ("sub/a.txt", "fine"),
            ("vendor/a.txt", "skipped"),
            ("./sub/b.txt", "dotted"),
            ("big.txt", "0123456789"),
            ("code.rs", "unselected"),
            (".gitignore", ".gitignore"),
            (".gitignore", "*.txt"),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = Dir::new(&format!("in-memory-{n}"));
            dir.write(path.trim_start_matches("./"), content.as_bytes());
            let on_disk = build(&dir.0).load_files(&strings(&[path])).unwrap();
            let in_memory = build(&dir.0).load_in_memory(path, content);
            assert_eq!(in_memory, on_disk, "{path}");
        }
        for invalid in ["../x.txt", "/abs.txt", "a/.git/x.txt", ""] {
            let dir = Dir::new("in-memory-invalid");
            let on_disk = build(&dir.0).load_files(&strings(&[invalid])).unwrap();
            assert_eq!(
                build(&dir.0).load_in_memory(invalid, "x"),
                on_disk,
                "{invalid}"
            );
        }
    }

    #[test]
    fn non_utf8_contents_and_names_are_reported_not_dropped() {
        let dir = Dir::new("utf8");
        dir.write("ok.txt", b"fine");
        dir.write("latin1.txt", b"caf\xe9");
        dir.write("big.txt", b"0123456789");
        let loaded = WorkspaceDiscovery::new(&dir.0)
            .select(txt)
            .max_file_bytes(5)
            .load_repo()
            .unwrap();
        assert_eq!(loaded.files, [("ok.txt".to_string(), "fine".to_string())]);
        assert_eq!(loaded.non_utf8, ["latin1.txt"]);
        assert_eq!(loaded.rejected.get("big.txt"), Some(&Rejection::TooLarge));
        let listing = GitListing::parse(b"ok.txt\0bad\xffname.txt\0also_ok.txt\0");
        assert_eq!(
            listing.paths.into_iter().collect::<Vec<_>>(),
            ["also_ok.txt", "ok.txt"]
        );
        assert_eq!(listing.non_utf8, 1);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let name = std::ffi::OsStr::from_bytes(b"bad\xffname.txt");
            fs::write(dir.0.join(name), b"x").unwrap();
            let listing = WorkspaceDiscovery::new(&dir.0)
                .select(txt)
                .discover()
                .unwrap();
            assert_eq!(listing.non_utf8_names, 1);
            assert_eq!(listing.paths, ["big.txt", "latin1.txt", "ok.txt"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn case_aliases_keep_the_first_spelling_and_distinct_files_stay() {
        let dir = Dir::new("case");
        dir.write("Notes.txt", b"one physical file");
        let alias = dir.0.join("notes.txt");
        if !alias.exists() {
            fs::hard_link(dir.0.join("Notes.txt"), &alias).unwrap();
        }
        let discovery = WorkspaceDiscovery::new(&dir.0).select(txt);
        let loaded = discovery
            .load(&strings(&["notes.txt", "Notes.txt"]))
            .unwrap();
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files[0].0, "Notes.txt");
        assert_eq!(
            loaded.rejected.get("notes.txt"),
            Some(&Rejection::CaseAlias("Notes.txt".into()))
        );
        let distinct = Dir::new("case-distinct");
        distinct.write("App.txt", b"upper");
        if distinct.0.join("app.txt").exists() {
            return;
        }
        distinct.write("app.txt", b"lower");
        let loaded = WorkspaceDiscovery::new(&distinct.0)
            .select(txt)
            .load_repo()
            .unwrap();
        assert_eq!(loaded.files.len(), 2);
        assert!(loaded.rejected.is_empty());
    }

    #[test]
    fn invalid_paths_and_skip_rules() {
        let dir = Dir::new("shape");
        dir.write("x/y.txt", b"y");
        let discovery = WorkspaceDiscovery::new(&dir.0).skip_dirs(&["vendor", "public/build"]);
        for bad in [
            "",
            "/abs.txt",
            "../up.txt",
            "a//b.txt",
            "./a.txt",
            "c:x.txt",
            "a\\b",
        ] {
            assert_eq!(
                discovery.check_path(bad),
                Err(Rejection::InvalidPath),
                "{bad}"
            );
        }
        assert_eq!(discovery.check_path("x/y.txt"), Ok(()));
        assert_eq!(
            discovery.check_path("x/missing.txt"),
            Err(Rejection::Missing)
        );
        assert_eq!(discovery.check_path("x"), Err(Rejection::NotRegularFile));
        assert_eq!(
            discovery.check_path("a/vendor/b.txt"),
            Err(Rejection::SkippedDir)
        );
        assert_eq!(
            discovery.check_path("app/public/build/b.txt"),
            Err(Rejection::SkippedDir)
        );
        assert!(under_skipped_dir("a/vendor/b.md", &["vendor"]));
        assert!(under_skipped_dir("../b.md", &["vendor"]));
        assert!(!under_skipped_dir("vendor", &["vendor"]));
        assert!(!under_skipped_dir("mybuild/b.md", &["public/build"]));
        let hidden = WorkspaceDiscovery::new(&dir.0).skip_hidden_dirs(true);
        assert!(hidden.skips_dir("a/.venv"));
        assert!(!WorkspaceDiscovery::new(&dir.0).skips_dir("a/.venv"));
        assert!(
            WorkspaceDiscovery::new(&dir.0)
                .skip_dir_if(|_, rel| rel.ends_with("target"))
                .skips_dir("a/target")
        );
        assert!(
            WorkspaceDiscovery::new(dir.0.join("x/y.txt"))
                .discover()
                .is_err()
        );
    }

    #[test]
    fn root_gitignore_globs() {
        assert!(glob(b"**/x/*.html", b"a/b/x/y.html"));
        assert!(glob(b"**/x/*.html", b"x/y.html"));
        assert!(!glob(b"**/x/*.html", b"ax/y.html"));
        assert!(!glob(b"*.html", b"a/y.html"));
        assert!(glob(b"docs/**", b"docs/a/b.md"));
        assert!(!glob(b"src/?.ts", b"src/ab.ts"));
        let rules = RootGitignore {
            rules: vec![("tmp".into(), false, true), ("a/b.txt".into(), true, false)],
        };
        assert!(rules.ignores_path("x/tmp/y.txt"));
        assert!(!rules.ignores_path("x/tmp"));
        assert!(rules.ignored("a/b.txt", false));
        // The patterns the Markdown adapter's matcher was tested with (moved here with it).
        let file = |pattern: &str, path: &str| {
            let rules = RootGitignore {
                rules: vec![(pattern.into(), pattern.contains('/'), false)],
            };
            rules.ignored(path, false)
        };
        assert!(file("crates/**/*.rs", "crates/a/src/lib.rs"));
        assert!(file("crates/**/*.rs", "crates/lib.rs"));
        assert!(!file("crates/*.rs", "crates/a/lib.rs"));
        assert!(file("*.php", "app/Http/Routes.php"));
        assert!(file("docs/**", "docs/a/b.md"));
        assert!(!file("src/?.ts", "src/ab.ts"));
        assert!(!rules.ignored("c/a/b.txt", false));
    }
}
