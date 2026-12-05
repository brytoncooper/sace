//! Deterministic post-wave consolidation signals for `diff_refs(seam_signals: true)` (#185).
//!
//! A wave is the set of commits reachable from `to` but not from `from` (bounded walk). Four cheap,
//! pure checks over the `from..to` symbol diff tell a post-wave Consolidator where parallel agents'
//! seams may need merging, so a clean wave costs nothing and a messy one gets surgical targets:
//! containers changed by several agents, overlapping new callables, thin forwarding wrappers and
//! newly introduced runtime glue. Callers in the target snapshot are looked up for thin wrappers
//! and for overlapping names across package boundaries.

use sace_engine::{LanguageAdapter, ObjectStore};
use sace_model::{Commit, EdgeKind, Snapshot, SymbolVersion};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Most commits walked back from `to` (and from `from` when its history must be excluded).
const MAX_WAVE_COMMITS: usize = 200;

/// Most signals returned, after the deterministic severity sort.
const MAX_SIGNALS: usize = 25;

/// Most new callables grouped for overlapping names.
const MAX_NEW_CALLABLES: usize = 500;

/// A thin wrapper has at most this many non-blank lines, signature and braces included.
const MAX_WRAPPER_LINES: usize = 4;

/// Name tokens too generic to make two new callables overlap on their own.
const GENERIC_STEMS: &[&str] = &[
    "all", "and", "args", "async", "by", "data", "for", "from", "id", "ids", "impl", "info",
    "item", "items", "list", "name", "new", "of", "options", "opts", "result", "str", "string",
    "the", "to", "type", "value", "with",
];

/// Browser-runtime patching patterns, spelled in parts so this file never matches itself.
const DOM_GLUE_PATTERNS: &[&str] = &[
    concat!("Mutation", "Observer"),
    concat!("window", ".__"),
    concat!("globalThis", "."),
];

/// Runtime patching helpers in any language, spelled in two parts so this file never matches.
const PATCH_GLUE_PATTERNS: &[&str] = &[concat!("monkey", "_patch"), concat!("monkey", "patch")];

/// What a [`SeamSignal`] points at, declared in severity order (most severe first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SeamSignalKind {
    /// Two or more agents changed symbols of one container in the wave.
    MultiAgentContainer,
    /// New callables in different containers (or by different agents) share a verb and a stem.
    OverlappingNewSymbols,
    /// A new callable of a few lines only forwards to another symbol changed in the wave.
    ThinForwardingWrapper,
    /// A changed symbol newly patches the runtime (DOM observers, window or global shims, ...).
    RuntimeGlueSmell,
}

/// One deterministic post-wave consolidation target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SeamSignal {
    pub(crate) kind: SeamSignalKind,
    pub(crate) summary: String,
    pub(crate) container_paths: Vec<String>,
    pub(crate) symbol_ids: Vec<String>,
    pub(crate) agents: Vec<String>,
}

/// The pure input of [`analyze`]: both sides of the diff plus the wave's commits.
pub(crate) struct Wave<'a> {
    pub(crate) before: &'a Snapshot,
    pub(crate) after: &'a Snapshot,
    pub(crate) commits: &'a [Commit],
    pub(crate) path_prefix: &'a str,
    /// Recognizes test code by its language's syntax ([`LanguageAdapter::is_test`]).
    pub(crate) adapter: &'a dyn LanguageAdapter,
}

impl std::fmt::Debug for Wave<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wave")
            .field("before", &self.before)
            .field("after", &self.after)
            .field("commits", &self.commits)
            .field("path_prefix", &self.path_prefix)
            .field("adapter", &self.adapter.language())
            .finish()
    }
}

/// How a symbol differs between the two sides of the wave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Created,
    Modified,
    Deleted,
}

/// One symbol whose body or contract differs across the wave.
#[derive(Debug, Clone, Copy)]
struct Changed<'a> {
    id: &'a str,
    old: Option<&'a SymbolVersion>,
    new: Option<&'a SymbolVersion>,
    change: Change,
    /// Container path (the container id when the container is not loaded).
    path: &'a str,
    /// The new side is test code ([`is_test_symbol`]): never a consolidation target.
    test: bool,
}

/// [`analyze`] over the `base..target` wave of `store`, using callers in `target`.
pub(crate) fn collect(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base: Option<&Commit>,
    target: &Commit,
    before: &Snapshot,
    after: &Snapshot,
    path_prefix: &str,
) -> Result<Vec<SeamSignal>, String> {
    let commits = wave_commits(store, base, target)?;
    let wave = Wave {
        before,
        after,
        commits: &commits,
        path_prefix,
        adapter,
    };
    analyze(&wave, &mut |symbol_id| {
        store
            .reverse_callers_in_snapshot(&target.snapshot_id, symbol_id)
            .map_err(|err| err.to_string())
    })
}

/// Every seam signal of `wave`, most severe first, at most [`MAX_SIGNALS`]. `callers` looks up
/// symbols referencing a candidate in the full target snapshot.
pub(crate) fn analyze(
    wave: &Wave<'_>,
    callers: &mut dyn FnMut(&str) -> Result<BTreeSet<String>, String>,
) -> Result<Vec<SeamSignal>, String> {
    let changed = changed_symbols(wave);
    let agents = symbol_agents(wave.commits);
    let mut signals = multi_agent_containers(&changed, &agents);
    signals.extend(overlapping_new_symbols(&changed, &agents, callers)?);
    signals.extend(thin_forwarding_wrappers(&changed, &agents, &mut |id| {
        callers(id).map(|ids| ids.len())
    })?);
    signals.extend(runtime_glue_smells(&changed, &agents));
    signals.sort_by(|a, b| {
        (a.kind, &a.container_paths, &a.symbol_ids, &a.summary).cmp(&(
            b.kind,
            &b.container_paths,
            &b.symbol_ids,
            &b.summary,
        ))
    });
    signals.truncate(MAX_SIGNALS);
    Ok(signals)
}

/// Most seam signals listed in an `export_pr` reply's advisory `consolidation` field.
const MAX_EXPORT_SIGNALS: usize = 10;

/// Advisory post-wave summary of the `base_commit_id..target_commit_id` wave for `export_pr` and
/// `slice_pr`: `needs_consolidation`, `signal_count` (before this cap, after [`MAX_SIGNALS`]), at
/// most [`MAX_EXPORT_SIGNALS`] seam signals, and optional `bloat_signals` when `sace.toml`
/// `[policy]` enables bloat guardrails.
/// `None` when either commit is missing or the analysis fails, so the advisory never blocks an
/// export and never reports a clean wave it could not check.
pub(crate) fn export_consolidation(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base_commit_id: &str,
    target_commit_id: &str,
) -> Option<serde_json::Value> {
    let base = store.get_commit(base_commit_id).ok()?;
    let target = store.get_commit(target_commit_id).ok()?;
    let (before, after) = crate::diff_refs::diff_snapshots(store, Some(&base), &target).ok()?;
    let mut signals = collect(store, adapter, Some(&base), &target, &before, &after, "").ok()?;
    let signal_count = signals.len();
    signals.truncate(MAX_EXPORT_SIGNALS);
    let seam_signals = serde_json::to_value(&signals).ok()?;
    let bloat =
        crate::bloat_audit::diff_bloat_advisory(store, adapter, None, &before, &after, "", None)
            .ok()
            .flatten();
    let bloat_has_signals = bloat
        .as_ref()
        .and_then(|b| b.get("signals"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|list| !list.is_empty());
    let mut obj = serde_json::Map::new();
    obj.insert(
        "needs_consolidation".into(),
        serde_json::Value::Bool(signal_count > 0 || bloat_has_signals),
    );
    obj.insert("signal_count".into(), serde_json::json!(signal_count));
    obj.insert("seam_signals".into(), seam_signals);
    if let Some(bloat) = bloat {
        obj.insert("bloat_signals".into(), bloat);
    }
    Some(serde_json::Value::Object(obj))
}

/// The wave's commits: reachable from `target` without passing `base`, breadth-first, at most
/// [`MAX_WAVE_COMMITS`]. When the walk never reaches `base` (diverged refs) or crosses a merge,
/// commits that are also in `base`'s own bounded history are dropped.
pub(crate) fn wave_commits(
    store: &dyn ObjectStore,
    base: Option<&Commit>,
    target: &Commit,
) -> Result<Vec<Commit>, String> {
    let stop = base.map(|commit| commit.commit_id.as_str());
    let mut seen = BTreeSet::from([target.commit_id.clone()]);
    let mut queue = VecDeque::from([target.commit_id.clone()]);
    let mut wave = Vec::new();
    let mut reached_base = false;
    let mut saw_merge = false;
    while let Some(id) = queue.pop_front() {
        if Some(id.as_str()) == stop {
            reached_base = true;
            continue;
        }
        if wave.len() >= MAX_WAVE_COMMITS {
            break;
        }
        let commit = if id == target.commit_id {
            target.clone()
        } else {
            store.get_commit(&id).map_err(|err| err.to_string())?
        };
        saw_merge |= commit.parents.len() > 1;
        for parent in &commit.parents {
            if seen.insert(parent.clone()) {
                queue.push_back(parent.clone());
            }
        }
        wave.push(commit);
    }
    if let Some(base) = base.filter(|_| saw_merge || !reached_base) {
        let history = bounded_history(store, base)?;
        wave.retain(|commit| !history.contains(&commit.commit_id));
    }
    Ok(wave)
}

/// `base` and its ancestors, breadth-first, at most [`MAX_WAVE_COMMITS`] commit ids.
fn bounded_history(store: &dyn ObjectStore, base: &Commit) -> Result<BTreeSet<String>, String> {
    let mut history = BTreeSet::from([base.commit_id.clone()]);
    let mut queue = VecDeque::from([base.clone()]);
    while let Some(commit) = queue.pop_front() {
        for parent in &commit.parents {
            if history.len() >= MAX_WAVE_COMMITS {
                return Ok(history);
            }
            if history.insert(parent.clone()) {
                queue.push_back(store.get_commit(parent).map_err(|err| err.to_string())?);
            }
        }
    }
    Ok(history)
}

/// Every symbol whose body or contract differs across the wave under its path prefix, by id.
fn changed_symbols<'a>(wave: &Wave<'a>) -> Vec<Changed<'a>> {
    let ids: BTreeSet<&'a String> = wave
        .before
        .symbols
        .keys()
        .chain(wave.after.symbols.keys())
        .collect();
    ids.into_iter()
        .filter_map(|id| {
            let old = wave.before.symbols.get(id).filter(|symbol| symbol.alive);
            let new = wave.after.symbols.get(id).filter(|symbol| symbol.alive);
            let change = match (old, new) {
                (None, None) => return None,
                (None, Some(_)) => Change::Created,
                (Some(_), None) => Change::Deleted,
                (Some(old), Some(new)) => {
                    if old.body == new.body
                        && old.contract.contract_hash == new.contract.contract_hash
                    {
                        return None;
                    }
                    Change::Modified
                }
            };
            let path = container_path(wave, new, old);
            path.starts_with(wave.path_prefix).then(|| Changed {
                id: id.as_str(),
                old,
                new,
                change,
                path,
                test: new.is_some_and(|version| is_test_symbol(wave.adapter, version, path)),
            })
        })
        .collect()
}

/// The container path of a changed symbol (new side first), else its container id.
fn container_path<'a>(
    wave: &Wave<'a>,
    new: Option<&'a SymbolVersion>,
    old: Option<&'a SymbolVersion>,
) -> &'a str {
    let after = new.map(|symbol| (wave.after, symbol));
    let before = old.map(|symbol| (wave.before, symbol));
    after
        .into_iter()
        .chain(before)
        .find_map(|(snapshot, symbol)| {
            snapshot
                .containers
                .get(&symbol.container_id)
                .map(|container| container.path_meta.as_str())
        })
        .or_else(|| new.or(old).map(|symbol| symbol.container_id.as_str()))
        .unwrap_or_default()
}

/// `git-sync:<sha>` commits are Git imports, never an agent at work.
fn is_git_sync(agent: &str) -> bool {
    agent.starts_with("git-sync:")
}

/// The agents (Git imports excluded) whose wave commits wrote each symbol.
fn symbol_agents(commits: &[Commit]) -> BTreeMap<&str, BTreeSet<&str>> {
    let mut agents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for commit in commits
        .iter()
        .filter(|commit| !is_git_sync(&commit.agent_id))
    {
        for symbol_id in &commit.written_symbols {
            agents
                .entry(symbol_id.as_str())
                .or_default()
                .insert(commit.agent_id.as_str());
        }
    }
    agents
}

/// Owned copies of `items`, in iteration order.
fn owned<'a>(items: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    items.into_iter().map(str::to_owned).collect()
}

/// The display name of a changed symbol (its id when it has no live side).
fn display<'a>(changed: &Changed<'a>) -> &'a str {
    changed
        .new
        .or(changed.old)
        .map_or(changed.id, |symbol| symbol.display_name.as_str())
}

/// Signal 1: containers whose changed symbols were written by two or more agents.
fn multi_agent_containers(
    changed: &[Changed<'_>],
    agents: &BTreeMap<&str, BTreeSet<&str>>,
) -> Vec<SeamSignal> {
    let mut by_container: BTreeMap<&str, (BTreeSet<&str>, BTreeSet<&str>)> = BTreeMap::new();
    for symbol in changed {
        let Some(writers) = agents.get(symbol.id) else {
            continue;
        };
        let (who, ids) = by_container.entry(symbol.path).or_default();
        who.extend(writers.iter().copied());
        ids.insert(symbol.id);
    }
    by_container
        .into_iter()
        .filter(|(_, (who, _))| who.len() >= 2)
        .map(|(path, (who, ids))| SeamSignal {
            kind: SeamSignalKind::MultiAgentContainer,
            summary: format!(
                "{path} was changed by {} agents ({}) across {} symbols",
                who.len(),
                owned(who.iter().copied()).join(", "),
                ids.len()
            ),
            container_paths: vec![path.to_owned()],
            symbol_ids: owned(ids),
            agents: owned(who),
        })
        .collect()
}

/// The bare name of a possibly qualified display name (`Repo::open` -> `open`).
fn base_name(name: &str) -> &str {
    name.rsplit([':', '.']).next().unwrap_or(name)
}

/// Lowercase `camelCase` / `snake_case` / acronym tokens of a name: `openGitCommit` and
/// `open_git_commit` give `open`, `git`, `commit`; `HTTPServer` gives `http`, `server`.
fn name_tokens(name: &str) -> Vec<String> {
    let chars: Vec<char> = base_name(name).chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    for (index, &ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            flush_token(&mut tokens, &mut current);
            continue;
        }
        let prev = index.checked_sub(1).and_then(|at| chars.get(at)).copied();
        let next = chars.get(index + 1).copied();
        let boundary = ch.is_uppercase()
            && prev.is_some_and(|prev| {
                prev.is_lowercase()
                    || prev.is_ascii_digit()
                    || (prev.is_uppercase() && next.is_some_and(char::is_lowercase))
            });
        if boundary {
            flush_token(&mut tokens, &mut current);
        }
        current.extend(ch.to_lowercase());
    }
    flush_token(&mut tokens, &mut current);
    tokens
}

/// Move a non-empty `current` token into `tokens`.
fn flush_token(tokens: &mut Vec<String>, current: &mut String) {
    if !current.is_empty() {
        tokens.push(std::mem::take(current));
    }
}

/// Test-function names: `test`, `tests`, `test_*`, `testFoo`, `TestFoo`.
fn is_test_name(name: &str) -> bool {
    let name = base_name(name);
    name == "tests"
        || ["test", "Test"].into_iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with('_') || rest.starts_with(char::is_uppercase)
            })
        })
}

/// Test files: under a `test(s)` / `__tests__` / `spec(s)` directory, `*.test.*`, `*.spec.*`,
/// `test_*`, `*_test(s)` or `conftest`.
fn is_test_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let mut parts = path.rsplit('/');
    let file = parts.next().unwrap_or_default();
    let in_test_dir =
        parts.any(|dir| matches!(dir, "test" | "tests" | "__tests__" | "spec" | "specs"));
    let stem = file.split('.').next().unwrap_or_default();
    in_test_dir
        || file.contains(".test.")
        || file.contains(".spec.")
        || stem.starts_with("test_")
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
        || stem == "conftest"
}

/// Test code by name, file, or the adapter's own syntax rules ([`LanguageAdapter::is_test`],
/// e.g. a test attribute): never a consolidation target.
fn is_test_symbol(adapter: &dyn LanguageAdapter, symbol: &SymbolVersion, path: &str) -> bool {
    is_test_name(&symbol.display_name) || is_test_path(path) || adapter.is_test(symbol)
}

/// Functions and methods.
fn is_callable(kind: &str) -> bool {
    matches!(kind, "fn" | "function" | "method")
}

/// Package collection and package name, or the first directory for other workspace paths.
fn package_scope(path: &str) -> (&str, Option<&str>) {
    let Some((root, rest)) = path.trim_start_matches("./").split_once('/') else {
        return ("", None);
    };
    let package = match root {
        "crates" | "packages" | "adapters" | "apps" | "services" => {
            rest.split_once('/').map(|(name, _)| name)
        }
        _ => None,
    };
    (root, package)
}

/// Partition each name group by package, then add groups supported by target-snapshot edges.
fn scoped_overlap_groups<'a>(
    callables: &[(&Changed<'_>, &SymbolVersion)],
    groups: &'a BTreeMap<String, BTreeSet<usize>>,
    callers: &mut dyn FnMut(&str) -> Result<BTreeSet<String>, String>,
) -> Result<BTreeMap<BTreeSet<usize>, &'a str>, String> {
    let scopes: Vec<_> = callables
        .iter()
        .map(|(symbol, _)| package_scope(symbol.path))
        .collect();
    let mut unique = BTreeMap::new();
    let mut caller_cache = BTreeMap::new();
    for (key, members) in groups.iter().filter(|(_, members)| members.len() >= 2) {
        let mut by_scope = BTreeMap::<_, BTreeSet<_>>::new();
        for &index in members {
            by_scope.entry(scopes[index]).or_default().insert(index);
        }
        let spans_packages = by_scope.len() > 1;
        for group in by_scope.into_values().filter(|group| group.len() >= 2) {
            unique.entry(group).or_insert(key.as_str());
        }
        if !spans_packages {
            continue;
        }

        for &index in members {
            if let std::collections::btree_map::Entry::Vacant(entry) = caller_cache.entry(index) {
                entry.insert(callers(callables[index].0.id)?);
            }
        }
        let mut by_caller = BTreeMap::<_, BTreeSet<_>>::new();
        let by_id: BTreeMap<_, _> = members
            .iter()
            .map(|&index| (callables[index].0.id, index))
            .collect();
        for &index in members {
            for caller in &caller_cache[&index] {
                by_caller.entry(caller).or_default().insert(index);
            }
            for edge in &callables[index].1.refs {
                if edge.kind != EdgeKind::Unresolved
                    && let Some(&target) = by_id.get(edge.to.as_str())
                    && scopes[index] != scopes[target]
                {
                    unique
                        .entry(BTreeSet::from([index, target]))
                        .or_insert(key.as_str());
                }
            }
        }
        // Each of these groups has one caller in common, even when their scopes differ.
        for group in by_caller.into_values().filter(|group| group.len() >= 2) {
            unique.entry(group).or_insert(key.as_str());
        }
    }
    Ok(unique)
}

/// Signal 2: groups of new callables (tests excluded) sharing an identical normalized name or a
/// verb plus a non-generic stem token, spread over two or more containers or agents.
/// Cross-package groups also require a common caller or a direct reference.
fn overlapping_new_symbols(
    changed: &[Changed<'_>],
    agents: &BTreeMap<&str, BTreeSet<&str>>,
    callers: &mut dyn FnMut(&str) -> Result<BTreeSet<String>, String>,
) -> Result<Vec<SeamSignal>, String> {
    let callables: Vec<(&Changed<'_>, &SymbolVersion)> = changed
        .iter()
        .filter(|symbol| symbol.change == Change::Created)
        .filter_map(|symbol| symbol.new.map(|version| (symbol, version)))
        .filter(|(symbol, version)| is_callable(&version.kind) && !symbol.test)
        .take(MAX_NEW_CALLABLES)
        .collect();
    let mut groups: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for (index, (_, version)) in callables.iter().enumerate() {
        let tokens = name_tokens(&version.display_name);
        let Some((verb, stems)) = tokens.split_first() else {
            continue;
        };
        if stems.is_empty() {
            continue;
        }
        let name = tokens.join("_");
        groups
            .entry(format!("the name `{name}`"))
            .or_default()
            .insert(index);
        for stem in stems
            .iter()
            .filter(|stem| stem.len() >= 2 && !GENERIC_STEMS.contains(&stem.as_str()))
        {
            groups
                .entry(format!("verb `{verb}` + stem `{stem}`"))
                .or_default()
                .insert(index);
        }
    }
    // Each member set once (its first key wins), then only sets not inside a larger one.
    let unique = scoped_overlap_groups(&callables, &groups, callers)?;
    let larger: Vec<_> = unique.keys().filter(|group| group.len() > 2).collect();
    let mut signals = Vec::new();
    for (members, key) in &unique {
        let contained = larger
            .iter()
            .any(|other| other.len() > members.len() && members.is_subset(other));
        if !contained {
            signals.extend(overlap_signal(&callables, members, key, agents));
        }
    }
    Ok(signals)
}

/// The signal of one overlapping group, when it spans two containers or two agents.
fn overlap_signal(
    callables: &[(&Changed<'_>, &SymbolVersion)],
    members: &BTreeSet<usize>,
    key: &str,
    agents: &BTreeMap<&str, BTreeSet<&str>>,
) -> Option<SeamSignal> {
    let group: Vec<&Changed<'_>> = members
        .iter()
        .filter_map(|&index| callables.get(index).map(|(symbol, _)| *symbol))
        .collect();
    let paths: BTreeSet<&str> = group.iter().map(|symbol| symbol.path).collect();
    let who: BTreeSet<&str> = group
        .iter()
        .filter_map(|symbol| agents.get(symbol.id))
        .flatten()
        .copied()
        .collect();
    if paths.len() < 2 && who.len() < 2 {
        return None;
    }
    let names: Vec<String> = group
        .iter()
        .map(|symbol| format!("{} ({})", display(symbol), symbol.path))
        .collect();
    Some(SeamSignal {
        kind: SeamSignalKind::OverlappingNewSymbols,
        summary: format!(
            "{} new callables share {key}: {}",
            group.len(),
            names.join(", ")
        ),
        container_paths: owned(paths),
        symbol_ids: owned(group.iter().map(|symbol| symbol.id)),
        agents: owned(who),
    })
}

/// Signal 3: new callables (tests excluded) of at most [`MAX_WRAPPER_LINES`] non-blank lines that
/// forward to another symbol created or modified in the wave and have at most one caller.
fn thin_forwarding_wrappers(
    changed: &[Changed<'_>],
    agents: &BTreeMap<&str, BTreeSet<&str>>,
    caller_count: &mut dyn FnMut(&str) -> Result<usize, String>,
) -> Result<Vec<SeamSignal>, String> {
    let live: BTreeMap<&str, &Changed<'_>> = changed
        .iter()
        .filter(|symbol| symbol.new.is_some())
        .map(|symbol| (symbol.id, symbol))
        .collect();
    let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for symbol in live.values() {
        if let Some(version) = symbol.new.filter(|version| is_callable(&version.kind)) {
            by_name
                .entry(base_name(&version.display_name))
                .or_default()
                .push(symbol.id);
        }
    }
    let mut signals = Vec::new();
    for symbol in changed
        .iter()
        .filter(|symbol| symbol.change == Change::Created)
    {
        let Some(version) = symbol.new else {
            continue;
        };
        if !is_callable(&version.kind) || symbol.test {
            continue;
        }
        let lines = version
            .body
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        if lines > MAX_WRAPPER_LINES {
            continue;
        }
        let Some(target) = forward_target(version, &live, &by_name) else {
            continue;
        };
        let callers = caller_count(symbol.id)?;
        if callers <= 1 {
            signals.push(wrapper_signal(symbol, target, lines, callers, agents));
        }
    }
    Ok(signals)
}

/// The wave symbol `version` forwards to: its first `Calls` edge to a callable changed in the
/// wave, else the first (by name) uniquely named wave callable its body calls as `name(`.
fn forward_target<'c, 'a>(
    version: &SymbolVersion,
    live: &BTreeMap<&'a str, &'c Changed<'a>>,
    by_name: &BTreeMap<&'a str, Vec<&'a str>>,
) -> Option<&'c Changed<'a>> {
    let by_edge = version
        .refs
        .iter()
        .filter(|edge| edge.kind == EdgeKind::Calls && edge.to != version.symbol_id)
        .filter_map(|edge| live.get(edge.to.as_str()).copied())
        .find(|target| target.new.is_some_and(|callee| is_callable(&callee.kind)));
    by_edge.or_else(|| {
        let own = base_name(&version.display_name);
        by_name
            .iter()
            .filter(|(name, ids)| **name != own && name.len() >= 3 && ids.len() == 1)
            .filter(|(name, _)| calls_name(&version.body, name))
            .find_map(|(_, ids)| ids.first().and_then(|id| live.get(id).copied()))
    })
}

/// Whether `body` calls `name(` as a whole identifier (`name(` or `x.name(`, not `rename(`).
fn calls_name(body: &str, name: &str) -> bool {
    body.match_indices(name).any(|(start, _)| {
        let before = body.get(..start).and_then(|head| head.chars().next_back());
        let after = body
            .get(start + name.len()..)
            .and_then(|tail| tail.chars().next());
        after == Some('(') && !before.is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
    })
}

/// The signal of one thin forwarding wrapper.
fn wrapper_signal(
    wrapper: &Changed<'_>,
    target: &Changed<'_>,
    lines: usize,
    callers: usize,
    agents: &BTreeMap<&str, BTreeSet<&str>>,
) -> SeamSignal {
    let paths: BTreeSet<&str> = [wrapper.path, target.path].into_iter().collect();
    let ids: BTreeSet<&str> = [wrapper.id, target.id].into_iter().collect();
    let who: BTreeSet<&str> = ids
        .iter()
        .filter_map(|id| agents.get(id))
        .flatten()
        .copied()
        .collect();
    SeamSignal {
        kind: SeamSignalKind::ThinForwardingWrapper,
        summary: format!(
            "{} ({}) is a {lines}-line wrapper with {callers} caller(s) forwarding to {} ({})",
            display(wrapper),
            wrapper.path,
            display(target),
            target.path
        ),
        container_paths: owned(paths),
        symbol_ids: owned(ids),
        agents: owned(who),
    }
}

/// Signal 4: created or modified symbols (tests excluded) whose body newly introduces runtime
/// patching glue.
fn runtime_glue_smells(
    changed: &[Changed<'_>],
    agents: &BTreeMap<&str, BTreeSet<&str>>,
) -> Vec<SeamSignal> {
    changed
        .iter()
        .filter_map(|symbol| {
            let version = symbol.new?;
            if symbol.test {
                return None;
            }
            let old_body = symbol.old.map_or("", |old| old.body.as_str());
            let hits = new_glue(old_body, &version.body);
            if hits.is_empty() {
                return None;
            }
            Some(SeamSignal {
                kind: SeamSignalKind::RuntimeGlueSmell,
                summary: format!(
                    "{} ({}) introduces runtime glue: {}",
                    display(symbol),
                    symbol.path,
                    hits.join(", ")
                ),
                container_paths: vec![symbol.path.to_owned()],
                symbol_ids: vec![symbol.id.to_owned()],
                agents: owned(agents.get(symbol.id).into_iter().flatten().copied()),
            })
        })
        .collect()
}

/// Glue patterns that `new` has more often than `old` (a pre-existing shim is not re-flagged).
/// Every language is checked: browser code also lives in other files (e.g. Rust string consts).
fn new_glue(old: &str, new: &str) -> Vec<&'static str> {
    let introduced = |pattern: &str| new.matches(pattern).count() > old.matches(pattern).count();
    let mut hits: Vec<&'static str> = PATCH_GLUE_PATTERNS
        .iter()
        .chain(DOM_GLUE_PATTERNS)
        .copied()
        .filter(|pattern| introduced(pattern))
        .collect();
    let dom_timer = |body: &str| {
        body.contains(concat!("set", "Interval("))
            && (body.contains("document.") || body.contains("querySelector"))
    };
    if dom_timer(new) && !dom_timer(old) {
        hits.push("setInterval DOM patching");
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::{
        SeamSignal, SeamSignalKind, Wave, analyze, is_test_path, name_tokens, new_glue,
        wave_commits,
    };
    use crate::{McpServer, ToolRequest};
    use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ObjectStore as _, SoundnessMode};
    use sace_model::{
        Commit, Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind,
        ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
    };
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};

    /// A live TypeScript `function` `name` in container `ctr_<file>` (path `src/<file>.ts`).
    fn sym(id: &str, name: &str, file: &str, body: &str) -> SymbolVersion {
        let mut symbol = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "typescript".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: format!("ctr_{file}"),
            parent_id: None,
            visibility: "exported".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("typescript", format!("function {name}()")),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        symbol.rehash();
        symbol
    }

    /// A six-line body that is never a thin wrapper and carries no glue.
    fn long_body(name: &str) -> String {
        format!(
            "function {name}(input) {{\n  const value = input.trim();\n  if (!value) {{\n    return null;\n  }}\n  return value;\n}}"
        )
    }

    /// One container per id. `./` marks workspace-relative fixture paths.
    fn snapshot(symbols: &[SymbolVersion]) -> Snapshot {
        let mut containers: BTreeMap<String, Container> = BTreeMap::new();
        for symbol in symbols {
            let id = symbol.container_id.clone();
            let file = id.trim_start_matches("ctr_");
            let path = if let Some(path) = file.strip_prefix("./") {
                path.to_owned()
            } else if file.contains('.') {
                format!("src/{file}")
            } else {
                format!("src/{file}.ts")
            };
            let container = containers
                .entry(id.clone())
                .or_insert_with(|| Container::new(id, "typescript", "module", path, false));
            container.members.push(symbol.symbol_id.clone());
            container.rehash();
        }
        let symbols = symbols
            .iter()
            .map(|symbol| (symbol.symbol_id.clone(), symbol.clone()))
            .collect();
        Snapshot::from_maps(symbols, containers)
    }

    fn commit(agent: &str, written: &[&str]) -> Commit {
        let written = written.iter().map(|id| (*id).to_owned()).collect();
        Commit::new(Vec::new(), "snap".into(), agent, 1, written)
    }

    /// The signals of the `before -> after` wave, every candidate having `callers` callers.
    fn signals(
        before: &[SymbolVersion],
        after: &[SymbolVersion],
        commits: &[Commit],
        callers: usize,
    ) -> Vec<SeamSignal> {
        let (before, after) = (snapshot(before), snapshot(after));
        let wave = Wave {
            before: &before,
            after: &after,
            commits,
            path_prefix: "",
            adapter: &OpenAdapter,
        };
        analyze(&wave, &mut |_| {
            Ok((0..callers).map(|id| id.to_string()).collect())
        })
        .expect("analyze")
    }

    fn kinds(signals: &[SeamSignal]) -> Vec<SeamSignalKind> {
        signals.iter().map(|signal| signal.kind).collect()
    }

    #[test]
    fn clean_single_agent_wave_has_no_signals() {
        let before = [sym("s_load", "loadUser", "users", &long_body("loadUser"))];
        let edited = long_body("loadUser").replace("trim()", "trimEnd()");
        let after = [
            sym("s_load", "loadUser", "users", &edited),
            sym("s_save", "saveUser", "users", &long_body("saveUser")),
        ];
        let commits = [commit("alice", &["s_load", "s_save"])];
        assert_eq!(
            signals(&before, &after, &commits, 0),
            Vec::<SeamSignal>::new()
        );
    }

    #[test]
    fn multi_agent_container_flags_two_agents_in_one_file() {
        let before = [
            sym("s_load", "loadUser", "users", &long_body("loadUser")),
            sym("s_save", "saveUser", "users", &long_body("saveUser")),
            sym("s_keep", "keepUser", "users", &long_body("keepUser")),
        ];
        let edit = |name: &str| long_body(name).replace("trim()", "trimStart()");
        let after = [
            sym("s_load", "loadUser", "users", &edit("loadUser")),
            sym("s_save", "saveUser", "users", &edit("saveUser")),
            sym("s_keep", "keepUser", "users", &long_body("keepUser")),
        ];
        // carol's write left `s_keep` unchanged and git-sync is an import: neither counts.
        let commits = [
            commit("alice", &["s_load"]),
            commit("bob", &["s_save"]),
            commit("carol", &["s_keep"]),
            commit("git-sync:abc123", &["s_load"]),
        ];
        let found = signals(&before, &after, &commits, 0);
        assert_eq!(
            kinds(&found),
            [SeamSignalKind::MultiAgentContainer],
            "{found:?}"
        );
        assert_eq!(found[0].agents, ["alice", "bob"]);
        assert_eq!(found[0].symbol_ids, ["s_load", "s_save"]);
        assert_eq!(found[0].container_paths, ["src/users.ts"]);
        assert!(
            found[0].summary.contains("2 agents"),
            "{}",
            found[0].summary
        );

        let solo = [
            commit("alice", &["s_load"]),
            commit("git-sync:abc123", &["s_save"]),
        ];
        assert_eq!(signals(&before, &after, &solo, 0), Vec::<SeamSignal>::new());
    }

    #[test]
    fn name_tokens_split_camel_snake_and_acronyms() {
        assert_eq!(name_tokens("openGitCommit"), ["open", "git", "commit"]);
        assert_eq!(name_tokens("open_git_commit"), ["open", "git", "commit"]);
        assert_eq!(name_tokens("HTTPServerStart"), ["http", "server", "start"]);
        assert_eq!(name_tokens("Repo::openEntry"), ["open", "entry"]);
        assert_eq!(name_tokens("parseV2"), ["parse", "v2"]);
    }

    #[test]
    fn overlapping_new_symbols_across_files_are_flagged_and_tests_ignored() {
        let after = [
            sym("s_oc", "openCommit", "git_a", &long_body("openCommit")),
            sym(
                "s_ogc",
                "openGitCommit",
                "git_b",
                &long_body("openGitCommit"),
            ),
            sym("s_oe", "openEntry", "entries", &long_body("openEntry")),
            sym(
                "s_t1",
                "test_open_commit",
                "t1",
                &long_body("test_open_commit"),
            ),
            sym(
                "s_t2",
                "test_open_commit",
                "t2",
                &long_body("test_open_commit"),
            ),
            sym(
                "s_spec",
                "openCommit",
                "__tests__/git",
                &long_body("openCommit"),
            ),
        ];
        let ids = ["s_oc", "s_ogc", "s_oe", "s_t1", "s_t2", "s_spec"];
        let found = signals(&[], &after, &[commit("alice", &ids)], 0);
        assert_eq!(
            kinds(&found),
            [SeamSignalKind::OverlappingNewSymbols],
            "{found:?}"
        );
        assert_eq!(found[0].symbol_ids, ["s_oc", "s_ogc"]);
        assert_eq!(found[0].container_paths, ["src/git_a.ts", "src/git_b.ts"]);
        assert!(
            found[0].summary.contains("verb `open` + stem `commit`"),
            "{}",
            found[0].summary
        );
    }

    fn source_type(id: &str, file: &str) -> SymbolVersion {
        sym(id, "source_type", file, &long_body("source_type"))
    }

    #[test]
    fn unrelated_cross_package_helpers_do_not_need_consolidation() {
        for (left, right) in [
            (
                "./crates/sace-adapter-ts/src/lib.rs",
                "./crates/sace-adapter-sfc/src/lib.rs",
            ),
            ("./packages/ui/src/index.ts", "./packages/api/src/index.ts"),
            ("./adapters/ts/src/index.ts", "./adapters/sfc/src/index.ts"),
            ("./apps/web/src/index.ts", "./apps/worker/src/index.ts"),
            (
                "./services/api/src/index.ts",
                "./services/auth/src/index.ts",
            ),
            ("./frontend/src/index.ts", "./backend/src/index.ts"),
            (
                "./crates/shared/src/lib.rs",
                "./packages/shared/src/index.ts",
            ),
        ] {
            let (mut store, root) = MemoryStore::init_with_root(snapshot(&[]), "main");
            let helpers = [source_type("left", left), source_type("right", right)];
            let target = land(&mut store, &root, "alice", &helpers, &["left", "right"]);
            let mut server = McpServer::new(2, 10);
            let reply = diff_refs(
                &mut server,
                &mut store,
                json!({ "commit_id": target, "seam_signals": true }),
            );
            assert_eq!(reply["seam_signals"], json!([]), "{reply}");
            assert_eq!(reply["needs_consolidation"], json!(false), "{reply}");
        }
    }

    #[test]
    fn same_crate_helpers_in_different_files_overlap() {
        let after = [
            source_type("left", "./crates/adapter/src/lib.rs"),
            source_type("right", "./crates/adapter/src/helpers.rs"),
        ];
        let found = signals(&[], &after, &[commit("alice", &["left", "right"])], 0);
        assert_eq!(kinds(&found), [SeamSignalKind::OverlappingNewSymbols]);
        assert_eq!(found[0].symbol_ids, ["left", "right"]);
    }

    #[test]
    fn cross_crate_helpers_with_an_unchanged_shared_caller_overlap() {
        let mut caller = sym("caller", "run", "engine", &long_body("run"));
        caller
            .refs
            .extend(["left", "right"].map(|id| DependencyEdge {
                to: id.into(),
                kind: EdgeKind::Calls,
            }));
        let (mut store, root) =
            MemoryStore::init_with_root(snapshot(std::slice::from_ref(&caller)), "main");
        let after = [
            caller,
            source_type("left", "./crates/left/src/lib.rs"),
            source_type("right", "./crates/right/src/lib.rs"),
            source_type("unrelated", "./crates/unrelated/src/lib.rs"),
        ];
        let target = land(
            &mut store,
            &root,
            "alice",
            &after,
            &["left", "right", "unrelated"],
        );
        let mut server = McpServer::new(2, 10);
        let reply = diff_refs(
            &mut server,
            &mut store,
            json!({ "commit_id": target, "seam_signals": true }),
        );
        assert_eq!(reply["needs_consolidation"], json!(true), "{reply}");
        assert_eq!(
            reply["seam_signals"].as_array().map(Vec::len),
            Some(1),
            "{reply}"
        );
        assert_eq!(reply["seam_signals"][0]["kind"], "overlapping_new_symbols");
        assert_eq!(
            reply["seam_signals"][0]["symbol_ids"],
            json!(["left", "right"])
        );
    }

    #[test]
    fn cross_crate_helpers_with_a_direct_reference_overlap() {
        let mut left = source_type("left", "./crates/left/src/lib.rs");
        left.refs.insert(DependencyEdge {
            to: "right".into(),
            kind: EdgeKind::References,
        });
        let (mut store, root) = MemoryStore::init_with_root(snapshot(&[]), "main");
        let after = [left, source_type("right", "./crates/right/src/lib.rs")];
        let target = land(&mut store, &root, "alice", &after, &["left", "right"]);
        let mut server = McpServer::new(2, 10);
        let reply = diff_refs(
            &mut server,
            &mut store,
            json!({ "commit_id": target, "seam_signals": true }),
        );
        assert_eq!(
            reply["seam_signals"].as_array().map(Vec::len),
            Some(1),
            "{reply}"
        );
        assert_eq!(reply["seam_signals"][0]["kind"], "overlapping_new_symbols");
        assert_eq!(
            reply["seam_signals"][0]["symbol_ids"],
            json!(["left", "right"])
        );
    }

    #[test]
    fn overlapping_new_symbols_in_one_file_need_two_agents() {
        let after = [
            sym("s_oc", "openCommit", "git", &long_body("openCommit")),
            sym(
                "s_ogc",
                "open_git_commit",
                "git",
                &long_body("open_git_commit"),
            ),
        ];
        let solo = [commit("alice", &["s_oc", "s_ogc"])];
        assert_eq!(signals(&[], &after, &solo, 0), Vec::<SeamSignal>::new());
        let pair = [commit("alice", &["s_oc"]), commit("bob", &["s_ogc"])];
        let found = signals(&[], &after, &pair, 0);
        assert_eq!(
            kinds(&found),
            [
                SeamSignalKind::MultiAgentContainer,
                SeamSignalKind::OverlappingNewSymbols
            ],
            "{found:?}"
        );
        assert_eq!(found[1].agents, ["alice", "bob"]);
    }

    #[test]
    fn thin_forwarding_wrapper_into_the_wave_is_flagged() {
        let unchanged = sym(
            "s_parse",
            "parseConfig",
            "config",
            &long_body("parseConfig"),
        );
        let wrapper = "function fetchWrapper(path) {\n  return loadManifest(path);\n}";
        let stale = "function readWrapper(path) {\n  return parseConfig(path);\n}";
        let mut by_edge = sym(
            "s_edge",
            "viaEdge",
            "edge",
            "function viaEdge() {\n  return registry.run();\n}",
        );
        by_edge.refs.insert(DependencyEdge {
            to: "s_manifest".into(),
            kind: EdgeKind::Calls,
        });
        // A short function whose only edge is a type reference to a new class is no wrapper.
        let mut settings = sym(
            "s_settings",
            "AppSettings",
            "settings",
            "class AppSettings {}",
        );
        settings.kind = "class".into();
        settings.rehash();
        let mut typed = sym(
            "s_typed",
            "typedHelper",
            "typed",
            "function typedHelper() {\n  return 1;\n}",
        );
        typed.refs.insert(DependencyEdge {
            to: "s_settings".into(),
            kind: EdgeKind::TypeRef,
        });
        let after = [
            unchanged.clone(),
            settings,
            typed,
            sym(
                "s_manifest",
                "loadManifest",
                "manifest",
                &long_body("loadManifest"),
            ),
            sym("s_wrap", "fetchWrapper", "wrap", wrapper),
            sym("s_stale", "readWrapper", "wrap", stale),
            by_edge,
        ];
        let ids = [
            "s_manifest",
            "s_wrap",
            "s_stale",
            "s_edge",
            "s_settings",
            "s_typed",
        ];
        let commits = [commit("alice", &ids)];
        let found = signals(std::slice::from_ref(&unchanged), &after, &commits, 0);
        assert_eq!(
            kinds(&found),
            [
                SeamSignalKind::ThinForwardingWrapper,
                SeamSignalKind::ThinForwardingWrapper
            ],
            "{found:?}"
        );
        let targets: Vec<_> = found
            .iter()
            .map(|signal| signal.symbol_ids.clone())
            .collect();
        assert_eq!(
            targets,
            [["s_edge", "s_manifest"], ["s_manifest", "s_wrap"]]
        );
        assert!(
            found[1].summary.contains("3-line wrapper"),
            "{}",
            found[1].summary
        );
        // A wrapper that already has several callers is a real API, not a seam.
        assert_eq!(
            signals(&[unchanged], &after, &commits, 2),
            Vec::<SeamSignal>::new()
        );
    }

    #[test]
    fn runtime_glue_smell_flags_new_shims_only() {
        let old = "function installHooks() {\n  return globalThis.hooks;\n}";
        let new = "function installHooks() {\n  const seen = new MutationObserver(sync);\n  window.__sace = seen;\n  return globalThis.hooks;\n}";
        let test_glue = "function test_observer() {\n  return new MutationObserver(sync);\n}";
        let mut rust = sym(
            "s_rs",
            "bridge",
            "bridge.rs",
            "fn bridge() { let _ = \"window.__x\"; }",
        );
        rust.language = "rust".into();
        rust.rehash();
        let before = [sym("s_hooks", "installHooks", "hooks", old)];
        let after = [
            sym("s_hooks", "installHooks", "hooks", new),
            sym("s_test", "test_observer", "hooks", test_glue),
            rust,
        ];
        let commits = [commit("alice", &["s_hooks", "s_test", "s_rs"])];
        let found = signals(&before, &after, &commits, 0);
        // Browser code embedded in a Rust string const is runtime glue too.
        assert_eq!(
            kinds(&found),
            [
                SeamSignalKind::RuntimeGlueSmell,
                SeamSignalKind::RuntimeGlueSmell
            ],
            "{found:?}"
        );
        assert_eq!(found[0].symbol_ids, ["s_rs"]);
        assert_eq!(found[1].symbol_ids, ["s_hooks"]);
        let summary = &found[1].summary;
        assert!(summary.contains("MutationObserver"), "{summary}");
        assert!(summary.contains("window.__"), "{summary}");
        assert!(!summary.contains("globalThis"), "{summary}");

        let patch = concat!("monkey", "_patch(target)");
        assert_eq!(new_glue("", patch), [concat!("monkey", "_patch")]);
        let timer = "setInterval(() => document.body.classList.add(\"x\"), 10)";
        assert_eq!(new_glue("", timer), ["setInterval DOM patching"]);
        assert_eq!(new_glue(timer, timer), Vec::<&str>::new());
    }

    /// Test code recognized only by the adapter's syntax rules (no test name, no test path) is
    /// never a consolidation target: the seam detector asks [`LanguageAdapter::is_test`].
    #[test]
    fn adapter_recognized_tests_are_never_flagged() {
        /// Accept-everything adapter whose language marks tests with a leading `@@check`.
        struct Checked;
        impl LanguageAdapter for Checked {
            fn language(&self) -> &'static str {
                "typescript"
            }
            fn soundness_mode(&self) -> SoundnessMode {
                OpenAdapter.soundness_mode()
            }
            fn compute_derived_writes(
                &self,
                snapshot: &Snapshot,
                writes: &BTreeMap<SymbolId, SymbolVersion>,
            ) -> BTreeMap<SymbolId, SymbolVersion> {
                OpenAdapter.compute_derived_writes(snapshot, writes)
            }
            fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
                OpenAdapter.classify_compat(old, new)
            }
            fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
                OpenAdapter.impacted(snapshot, target)
            }
            fn validate_scoped(
                &self,
                snapshot: &Snapshot,
                to_check: &BTreeSet<SymbolId>,
            ) -> Result<(), Vec<Diagnostic>> {
                OpenAdapter.validate_scoped(snapshot, to_check)
            }
            fn project_container(
                &self,
                snapshot: &Snapshot,
                id: &ContainerId,
            ) -> Result<ProjectedContainer, String> {
                OpenAdapter.project_container(snapshot, id)
            }
            fn is_test(&self, symbol: &SymbolVersion) -> bool {
                symbol.body.trim_start().starts_with("@@check")
            }
        }

        let glue = "@@check\nfunction observeHooks() {\n  return new MutationObserver(sync);\n}";
        let after = [sym("s_glue", "observeHooks", "hooks", glue)];
        let commits = [commit("alice", &["s_glue"])];
        let (before, after) = (snapshot(&[]), snapshot(&after));
        let wave = |adapter: &'static dyn LanguageAdapter| {
            let wave = Wave {
                before: &before,
                after: &after,
                commits: &commits,
                path_prefix: "",
                adapter,
            };
            analyze(&wave, &mut |_| Ok(BTreeSet::new())).expect("analyze")
        };
        assert_eq!(
            kinds(&wave(&OpenAdapter)),
            [SeamSignalKind::RuntimeGlueSmell]
        );
        assert!(wave(&Checked).is_empty());
    }

    #[test]
    fn test_paths_are_recognized() {
        for path in [
            "src/__tests__/a.ts",
            "pkg/foo_test.go",
            "crates/x/tests/it.rs",
            "src/app.spec.ts",
            "web/a.test.tsx",
            "conftest.py",
            "test_api.py",
        ] {
            assert!(is_test_path(path), "{path}");
        }
        for path in ["src/attest.ts", "src/latest/x.ts", "src/contest.rs"] {
            assert!(!is_test_path(path), "{path}");
        }
    }

    /// Accept-everything adapter: `diff_refs` never consults it.
    #[derive(Debug)]
    struct OpenAdapter;

    impl LanguageAdapter for OpenAdapter {
        fn language(&self) -> &'static str {
            "typescript"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::StaticSound
        }
        fn compute_derived_writes(
            &self,
            _snapshot: &Snapshot,
            _writes: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
            CompatClass::Compatible
        }
        fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            _snapshot: &Snapshot,
            _to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
        }
        fn project_container(
            &self,
            _snapshot: &Snapshot,
            _container_id: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err("projection not needed".into())
        }
    }

    /// Commit `symbols` as `agent` on top of `parent` and advance `main`; the new commit id.
    fn land(
        store: &mut MemoryStore,
        parent: &str,
        agent: &str,
        symbols: &[SymbolVersion],
        written: &[&str],
    ) -> String {
        let snapshot_id = store.put_snapshot(snapshot(symbols)).expect("snapshot");
        let written = written.iter().map(|id| (*id).to_owned()).collect();
        // `seq` must increase along every parent edge (commit generation, #26).
        let seq = store.get_commit(parent).map_or(1, |p| p.seq + 1);
        let next = Commit::new(vec![parent.to_owned()], snapshot_id, agent, seq, written);
        let id = store.put_commit(next).expect("commit");
        store
            .cas_ref("main", Some(parent), id.clone())
            .expect("advance main");
        id
    }

    fn diff_refs(server: &mut McpServer, store: &mut MemoryStore, params: Value) -> Value {
        let req = ToolRequest {
            session_id: "s".into(),
            tool: "diff_refs".into(),
            params,
        };
        let resp = server.handle(store, &OpenAdapter, &req);
        assert!(resp.ok, "{}", resp.result);
        resp.result
    }

    #[test]
    fn diff_refs_reports_seam_signals_only_when_asked() {
        let load = sym("s_load", "loadUser", "users", &long_body("loadUser"));
        let save = sym("s_save", "saveUser", "users", &long_body("saveUser"));
        let (mut store, root) =
            MemoryStore::init_with_root(snapshot(&[load.clone(), save.clone()]), "main");
        store
            .cas_ref("origin-main", None, root.clone())
            .expect("origin-main");
        let edit = |symbol: &SymbolVersion| {
            let mut next = symbol.clone();
            next.body = next.body.replace("trim()", "trimEnd()");
            next.rehash();
            next
        };
        let (load2, save2) = (edit(&load), edit(&save));
        let first = land(
            &mut store,
            &root,
            "alice",
            &[load2.clone(), save.clone()],
            &["s_load"],
        );
        land(&mut store, &first, "bob", &[load2, save2], &["s_save"]);
        let mut server = McpServer::new(2, 10);

        let plain = diff_refs(&mut server, &mut store, json!({}));
        assert!(plain.get("seam_signals").is_none(), "{plain}");
        assert!(plain.get("needs_consolidation").is_none(), "{plain}");
        let off = diff_refs(&mut server, &mut store, json!({ "seam_signals": false }));
        assert_eq!(off, plain);

        let on = diff_refs(&mut server, &mut store, json!({ "seam_signals": true }));
        assert_eq!(on["needs_consolidation"], json!(true), "{on}");
        assert_eq!(on["seam_signals"][0]["kind"], "multi_agent_container");
        assert_eq!(on["seam_signals"][0]["agents"], json!(["alice", "bob"]));
        assert_eq!(
            on["seam_signals"][0]["container_paths"],
            json!(["src/users.ts"])
        );
        let mut stripped = on.clone();
        if let Some(object) = stripped.as_object_mut() {
            object.remove("seam_signals");
            object.remove("needs_consolidation");
        }
        assert_eq!(stripped, plain);

        // Signals come from the whole diff, not from the byte-trimmed symbol list.
        let tiny = json!({ "seam_signals": true, "max_bytes": 0 });
        let tiny = diff_refs(&mut server, &mut store, tiny);
        assert_eq!(tiny["symbols"], json!([]), "{tiny}");
        assert_eq!(tiny["needs_consolidation"], json!(true), "{tiny}");

        // A squeezed reply loses listed symbols before it loses the signals.
        let cap = 1024;
        assert!(on.to_string().len() > cap, "{on}");
        let capped = json!({ "seam_signals": true, "max_bytes": cap });
        let capped = diff_refs(&mut server, &mut store, capped);
        assert!(capped.to_string().len() <= cap, "{capped}");
        // The budget wraps a reply that has its own `truncated` key in a `value` envelope.
        let body = capped.get("value").unwrap_or(&capped);
        assert_eq!(body["needs_consolidation"], json!(true), "{capped}");
        assert_eq!(
            body["seam_signals"][0]["kind"], "multi_agent_container",
            "{capped}"
        );

        // alice's commit alone is a clean single-agent wave.
        let clean = json!({ "commit_id": first, "seam_signals": true });
        let clean = diff_refs(&mut server, &mut store, clean);
        assert_eq!(clean["seam_signals"], json!([]), "{clean}");
        assert_eq!(clean["needs_consolidation"], json!(false), "{clean}");

        let schema = McpServer::diff_refs_tool_schema();
        let flag = &schema["inputSchema"]["properties"]["seam_signals"];
        assert_eq!(flag["type"], "boolean");
    }

    /// An `export_pr` report over `base..target`; only the commit ids matter to the advisory.
    fn export_report(base: &str, target: &str) -> sace_git::pr::ExportPrReport {
        sace_git::pr::ExportPrReport {
            base_git_sha: "0".repeat(40),
            base_commit_id: base.to_owned(),
            target_commit_id: target.to_owned(),
            dry_run: true,
            pushed: false,
            receipts_recorded: 0,
            slices: Vec::new(),
        }
    }

    /// `symbol` with `trim()` edited to `trimEnd()`.
    fn edited(symbol: &SymbolVersion) -> SymbolVersion {
        let mut next = symbol.clone();
        next.body = next.body.replace("trim()", "trimEnd()");
        next.rehash();
        next
    }

    #[test]
    fn export_pr_reply_attaches_the_consolidation_advisory() {
        let load = sym("s_load", "loadUser", "users", &long_body("loadUser"));
        let save = sym("s_save", "saveUser", "users", &long_body("saveUser"));
        let (mut store, root) =
            MemoryStore::init_with_root(snapshot(&[load.clone(), save.clone()]), "main");
        let (load2, save2) = (edited(&load), edited(&save));
        let first = land(
            &mut store,
            &root,
            "alice",
            &[load2.clone(), save],
            &["s_load"],
        );
        let second = land(&mut store, &first, "bob", &[load2, save2], &["s_save"]);

        // alice and bob both changed `src/users.ts`: one multi-agent seam.
        let messy = crate::export_pr_reply(&store, &OpenAdapter, export_report(&root, &second))
            .expect("reply");
        let advisory = &messy["consolidation"];
        assert_eq!(advisory["needs_consolidation"], json!(true), "{messy}");
        assert_eq!(advisory["signal_count"], json!(1), "{messy}");
        assert_eq!(
            advisory["seam_signals"][0]["kind"], "multi_agent_container",
            "{messy}"
        );
        assert_eq!(
            advisory["seam_signals"][0]["agents"],
            json!(["alice", "bob"]),
            "{messy}"
        );
        assert_eq!(messy["target_commit_id"], json!(second), "{messy}");

        // alice's commit alone is a clean single-agent wave.
        let clean = crate::export_pr_reply(&store, &OpenAdapter, export_report(&root, &first))
            .expect("reply");
        assert_eq!(
            clean["consolidation"],
            json!({ "needs_consolidation": false, "signal_count": 0, "seam_signals": [] }),
            "{clean}"
        );

        // Fail-open: an unknown base omits the advisory instead of failing the export or
        // claiming a clean wave it never checked.
        let unknown =
            crate::export_pr_reply(&store, &OpenAdapter, export_report("missing", &second))
                .expect("reply");
        assert!(unknown.get("consolidation").is_none(), "{unknown}");
        assert_eq!(unknown["base_commit_id"], "missing", "{unknown}");
    }

    #[test]
    fn export_consolidation_counts_every_signal_but_lists_at_most_ten() {
        let original: Vec<SymbolVersion> = (0..12)
            .flat_map(|i| {
                let file = format!("mod{i}");
                [
                    sym(
                        &format!("s_load{i}"),
                        &format!("load{i}"),
                        &file,
                        &long_body("load"),
                    ),
                    sym(
                        &format!("s_save{i}"),
                        &format!("save{i}"),
                        &file,
                        &long_body("save"),
                    ),
                ]
            })
            .collect();
        let (mut store, root) = MemoryStore::init_with_root(snapshot(&original), "main");
        let loads: Vec<String> = (0..12).map(|i| format!("s_load{i}")).collect();
        let saves: Vec<String> = (0..12).map(|i| format!("s_save{i}")).collect();
        let alice_state: Vec<SymbolVersion> = original
            .iter()
            .map(|symbol| {
                if loads.contains(&symbol.symbol_id) {
                    edited(symbol)
                } else {
                    symbol.clone()
                }
            })
            .collect();
        let all_edited: Vec<SymbolVersion> = original.iter().map(edited).collect();
        let loads: Vec<&str> = loads.iter().map(String::as_str).collect();
        let saves: Vec<&str> = saves.iter().map(String::as_str).collect();
        let first = land(&mut store, &root, "alice", &alice_state, &loads);
        let second = land(&mut store, &first, "bob", &all_edited, &saves);

        let advisory =
            super::export_consolidation(&store, &OpenAdapter, &root, &second).expect("advisory");
        assert_eq!(advisory["needs_consolidation"], json!(true), "{advisory}");
        assert_eq!(advisory["signal_count"], json!(12), "{advisory}");
        assert_eq!(
            advisory["seam_signals"].as_array().map(Vec::len),
            Some(10),
            "{advisory}"
        );
    }

    #[test]
    fn wave_walk_stops_at_base_and_drops_diverged_history() {
        let base_symbols = [sym("s_load", "loadUser", "users", &long_body("loadUser"))];
        let (mut store, root) = MemoryStore::init_with_root(snapshot(&base_symbols), "main");
        let first = land(&mut store, &root, "alice", &base_symbols, &["s_load"]);
        let second = land(&mut store, &first, "bob", &base_symbols, &["s_load"]);
        let side_snapshot = store
            .put_snapshot(snapshot(&base_symbols))
            .expect("snapshot");
        let side = Commit::new(
            vec![root.clone()],
            side_snapshot,
            "carol",
            1,
            BTreeSet::new(),
        );
        let side_id = store.put_commit(side).expect("commit");
        let commit_of = |id: &str| store.get_commit(id).expect("commit");
        let agents = |wave: &[Commit]| -> Vec<String> {
            wave.iter().map(|commit| commit.agent_id.clone()).collect()
        };

        let from_root = wave_commits(&store, Some(&commit_of(&root)), &commit_of(&second));
        assert_eq!(agents(&from_root.expect("walk")), ["bob", "alice"]);
        let from_first = wave_commits(&store, Some(&commit_of(&first)), &commit_of(&second));
        assert_eq!(agents(&from_first.expect("walk")), ["bob"]);

        // `from` on a side branch: the shared root is not part of the wave.
        let diverged = wave_commits(&store, Some(&commit_of(&side_id)), &commit_of(&second));
        assert_eq!(agents(&diverged.expect("walk")), ["bob", "alice"]);
    }
}
