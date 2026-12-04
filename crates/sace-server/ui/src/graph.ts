import { authHeaders, byId, intFmt, serverNow } from "./core.js";
import { openBranchDiff, openEntry, renderFeed } from "./inspector.js";
import type { BranchInfo, CommitEntry, HistorySource, LiveCommitEvent, MergedBranch, RepoStatus } from "./types.js";

type HistoryKind = "sace" | "git";

type GraphMode = "active" | "all";

/** A commit row from `/commits` (SACE DAG view or legacy `log_commits`), before normalization. */
interface RawSaceCommit extends Partial<CommitEntry> {
  id?: string;
  written_symbols?: number | unknown[];
}

type RawParent = string | { sha?: string; id?: string } | null;

type RawRef = string | { name?: string; sha?: string; commit_id?: string; target?: string; oid?: string } | null;

/** A commit row from `/git/commits`, before normalization (several Git-log field spellings). */
interface RawGitCommit {
  sha?: string;
  oid?: string;
  commit_id?: string;
  id?: string;
  hash?: string;
  parents?: RawParent[];
  parent_shas?: RawParent[];
  parent_ids?: RawParent[];
  author_name?: string;
  author?: string | { name?: string };
  committer_name?: string;
  files_changed?: number;
  changed_files?: number;
  message?: string;
  summary?: string;
  subject?: string;
  refs?: RawRef[];
  branches?: RawRef[];
  ref?: RawRef;
  timestamp_ms?: number | string;
  committed_at_ms?: number | string;
  author_time_ms?: number | string;
  time_ms?: number | string;
  timestamp?: number | string;
  time?: number | string;
  committed_at?: number | string;
  author_time?: number | string;
  date?: number | string;
}

/** One page of `/commits` or `/git/commits`, after unwrapping `result`. */
interface HistoryPage {
  commits?: unknown[];
  items?: unknown[];
  has_git?: boolean;
  branches?: RawRef[] | Record<string, string>;
  default_branch?: string;
  head_branch?: string;
  head?: string;
  merged_branches?: MergedBranch[];
  total?: number;
  total_count?: number;
  total_commits?: number;
  next_cursor?: string | number | null;
  cursor?: string | number | null;
  has_more?: boolean;
  truncated?: boolean;
  result?: unknown;
}

interface PageState {
  commits: Map<string, CommitEntry>;
  cursor: string | null;
  done: boolean;
  loading: boolean;
  unavailable: boolean;
  failed: boolean;
  total: number | null;
  widen: boolean;
  requested: boolean;
  noGit?: boolean;
}

interface SaceHistory extends PageState {
  merged: Map<string, MergedBranch>;
}

interface GitHistory extends PageState {
  branches: Map<string, string>;
  defaultBranch: string | null;
}

interface RepoHistory {
  sace: SaceHistory;
  git: GitHistory;
}

interface HistoryStats {
  loaded: number;
  total: number;
  exact: boolean;
  more: boolean;
  loading: boolean;
  failed: boolean;
  gitMode: boolean;
}

interface GraphBranch extends BranchInfo {
  git?: boolean;
}

interface Lane {
  branch: GraphBranch;
  merged: boolean;
  mergedInto: string | null | undefined;
  color: string;
  y: number;
}

interface GraphNode {
  commit: CommitEntry;
  lane: Lane;
  x: number;
  git: boolean;
}

interface GitZone {
  bridgeX: number;
  count: number;
  lane: Lane;
  syncNode: GraphNode | undefined;
  saceNode: GraphNode | null;
}

interface Layout {
  activeCount: number;
  allCount: number;
  gitMode: boolean;
  height: number;
  lanes: Lane[];
  mainAncestors: Set<string>;
  mainLane: Lane;
  mainAhead: number | null;
  nodes: GraphNode[];
  pinnedHeight: number;
  now: number;
  points: Map<string, GraphNode>;
  stubX: number;
  zone: GitZone | null;
  width: number;
}

interface Tick {
  x: number;
  label: string;
}

interface MergeInfo {
  kind: "plain" | "main" | "cross";
  total: number;
  label?: string;
}

interface Box {
  x1: number;
  x2: number;
  y1: number;
  y2: number;
}

const svgNS = "http://www.w3.org/2000/svg";

const LANE_H = 78;

const PINNED_H = 64;

const STEP_X = 64;

const GIT_STEP_X = 30;

const START_X = 30;

const END_PAD = 96;

const BRIDGE_GAP = 36;

const PAGE_SIZE = 100;

const WIDEN_MAX = 500;

const MAX_SIDE_LANES = 6;

const PILL_H = 14;

const RECENT_MS = 24 * 60 * 60 * 1000;

const FOLLOW_SLACK_PX = 24;

const SOURCES: ReadonlyArray<readonly [HistorySource, string]> = [["combined", "Combined"], ["sace", "SACE only"], ["git", "Git log"]];

const TIME_MS_KEYS = ["timestamp_ms", "committed_at_ms", "author_time_ms", "time_ms"] as const;

const TIME_KEYS = ["timestamp", "time", "committed_at", "author_time", "date"] as const;

const motion = window.matchMedia("(prefers-reduced-motion: reduce)");

const pending = new Map<string, Set<string>>();

const histories = new Map<string, RepoHistory>();

let graphMode: GraphMode = "active";

let source: HistorySource = "combined";

let showMerged = true;

let historyVersion = 0;

let anchorRight = false;

// followLatest keeps the viewport pinned to the newest (rightmost) commits until the user scrolls away.
let followLatest = true;

// Scroll events before this timestamp come from our own scrolls and must not pause following.
let programmaticScrollUntil = 0;

let pinFrame = 0;

let graphRepo: RepoStatus | undefined;

let currentLayout: Layout | undefined;

let currentSignature: string | undefined;

let wired = false;

let feedMore: HTMLButtonElement | undefined;

function html<K extends keyof HTMLElementTagNameMap>(tag: K, className: string, label?: string): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.className = className;
  node.textContent = label ?? "";
  return node;
}

function svg(tag: string, attributes: Record<string, string | number>): SVGElement {
  const node = document.createElementNS(svgNS, tag);
  for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, String(value));
  return node;
}

function svgById(id: string): SVGSVGElement | null {
  const node = document.getElementById(id);
  return node instanceof SVGSVGElement ? node : null;
}

function shortSha(id: string | null | undefined): string {
  return String(id || "").slice(0, 8);
}

function fmtCount(value: number): string {
  return intFmt.format(value);
}

function ageLabel(timestamp: number | null | undefined, now = Date.now()): string {
  if (!timestamp) return "";
  const minutes = Math.floor(Math.max(0, now - timestamp) / 60000);
  if (minutes < 1) return "Now";
  if (minutes < 60) return minutes + "m ago";
  const hours = Math.floor(minutes / 60);
  return hours < 24 ? hours + "h ago" : Math.floor(hours / 24) + "d ago";
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

// ---- Full-history pagination (SACE log + Git log) -------------------------------------

function emptyPage(): PageState {
  return { commits: new Map(), cursor: null, done: false, loading: false,
    unavailable: false, failed: false, total: null, widen: false, requested: false };
}

function historyFor(repoId: string): RepoHistory {
  let history = histories.get(repoId);
  if (!history) {
    history = { sace: { ...emptyPage(), merged: new Map() }, git: { ...emptyPage(), branches: new Map(), defaultBranch: null } };
    histories.set(repoId, history);
  }
  return history;
}

function payloadOf(body: unknown): HistoryPage {
  if (Array.isArray(body)) return { commits: body };
  if (!isRecord(body)) return {};
  const page = body as HistoryPage;
  const result = page.result;
  if (Array.isArray(result)) return { ...page, commits: result };
  return isRecord(result) ? { ...page, ...(result as HistoryPage) } : page;
}

function normalizeSace(value: unknown): CommitEntry | null {
  const raw = isRecord(value) ? value as RawSaceCommit : null;
  const id = raw?.commit_id || raw?.id;
  if (!raw || !id) return null;
  const parents = Array.isArray(raw.parents) ? raw.parents.filter(Boolean) : [];
  const written = typeof raw.written_symbols === "number" ? raw.written_symbols
    : Array.isArray(raw.written_symbols) ? raw.written_symbols.length : 0;
  const commit: CommitEntry = { ...raw, commit_id: id, parents, changed_symbols: raw.changed_symbols ?? written,
    is_merge: raw.is_merge ?? parents.length > 1 };
  if (raw.timestamp_ms == null) delete commit.timestamp_ms;
  return commit;
}

function gitTime(raw: RawGitCommit): number | undefined {
  for (const key of TIME_MS_KEYS) {
    const value = raw[key];
    if (typeof value === "number" && Number.isFinite(value)) return value;
  }
  for (const key of TIME_KEYS) {
    const value = raw[key];
    if (typeof value === "number" && Number.isFinite(value)) return value < 1e12 ? value * 1000 : value;
    if (typeof value === "string") {
      const parsed = Date.parse(value);
      if (Number.isFinite(parsed)) return parsed;
    }
  }
  return undefined;
}

function refName(ref: RawRef | undefined): string {
  return String(typeof ref === "string" ? ref : ref?.name || "")
    .replace(/^HEAD -> /, "").replace(/^refs\/(heads|remotes)\//, "").trim();
}

function refNames(raw: RawGitCommit): string[] {
  return [...(raw.refs || []), ...(raw.branches || []), ...(raw.ref ? [raw.ref] : [])]
    .map(refName).filter(name => name && name !== "HEAD" && !name.startsWith("tag:"));
}

function normalizeGit(value: unknown): CommitEntry | null {
  const raw = isRecord(value) ? value as RawGitCommit : null;
  const sha = raw?.sha || raw?.oid || raw?.commit_id || raw?.id || raw?.hash;
  if (!raw || !sha) return null;
  const parents = (raw.parents || raw.parent_shas || raw.parent_ids || [])
    .map(parent => typeof parent === "string" ? parent : parent?.sha || parent?.id)
    .filter((parent): parent is string => !!parent);
  const author = raw.author_name || (typeof raw.author === "string" ? raw.author : raw.author?.name)
    || raw.committer_name || "git";
  const files = raw.files_changed ?? raw.changed_files;
  const commit: CommitEntry = {
    commit_id: sha, sha, parents, git: true, kind: "git", agent_id: author, author,
    message: raw.message || raw.summary || raw.subject || "",
    changed_symbols: Number(files) || 0, refs: refNames(raw), is_merge: parents.length > 1
  };
  const timestamp = gitTime(raw);
  if (timestamp !== undefined) commit.timestamp_ms = timestamp;
  if (files !== undefined) commit.files_changed = files;
  return commit;
}

async function requestJson(url: string): Promise<{ status: number; ok: boolean; body: unknown }> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 15000);
  try {
    const response = await fetch(url, {
      headers: { ...authHeaders(), Accept: "application/json" },
      signal: controller.signal, cache: "no-store", redirect: "error"
    });
    let body: unknown = null;
    try { body = await response.json(); } catch { body = null; }
    return { status: response.status, ok: response.ok, body };
  } finally {
    clearTimeout(timer);
  }
}

function pageUrl(repoId: string, kind: HistoryKind, state: PageState): string {
  const base = "/v1/repos/" + encodeURIComponent(repoId) + (kind === "git" ? "/git/commits" : "/commits");
  const params = new URLSearchParams();
  if (state.widen) {
    // Older servers reject `cursor`; re-read a longer window instead.
    params.set("limit", String(Math.min(WIDEN_MAX, state.commits.size + PAGE_SIZE)));
  } else {
    params.set("limit", String(PAGE_SIZE));
    // `include_merged` selects the full SACE DAG view (total_commits, next_cursor, has_more,
    // merged_branches); without it the server answers with the legacy `log_commits` reply.
    if (kind === "sace") params.set("include_merged", "true");
    if (state.cursor) params.set("cursor", state.cursor);
  }
  return base + "?" + params;
}

function absorbGitRefs(state: GitHistory, data: HistoryPage, added: readonly CommitEntry[]): void {
  const branches = data.branches;
  const entries: Array<[string, unknown]> = Array.isArray(branches)
    ? branches.map(branch => [refName(branch),
      typeof branch === "object" && branch ? branch.sha || branch.commit_id || branch.target || branch.oid : undefined])
    : branches && typeof branches === "object" ? Object.entries(branches) : [];
  for (const [name, sha] of entries) {
    if (name && sha && !state.branches.has(name)) state.branches.set(name, String(sha));
  }
  for (const commit of added) {
    for (const name of commit.refs || []) if (!state.branches.has(name)) state.branches.set(name, commit.commit_id);
  }
  const head = data.default_branch || data.head_branch || data.head;
  if (typeof head === "string" && head && !state.defaultBranch) state.defaultBranch = refName(head);
}

// `merged_branches` of the DAG view: branches merged into main whose ref is gone.
function absorbMerged(state: SaceHistory, data: HistoryPage): void {
  for (const merged of Array.isArray(data.merged_branches) ? data.merged_branches : []) {
    const name = merged?.name || merged?.branch;
    if (name && state.merged && !state.merged.has(name)) state.merged.set(name, merged);
  }
}

function absorb(state: SaceHistory | GitHistory, kind: HistoryKind, body: unknown): void {
  const data = payloadOf(body);
  if (data.has_git === false) {
    state.unavailable = true;
    state.noGit = true;
    return;
  }
  const list = Array.isArray(data.commits) ? data.commits : Array.isArray(data.items) ? data.items : [];
  const before = state.commits.size;
  const added: CommitEntry[] = [];
  for (const raw of list) {
    const commit = kind === "git" ? normalizeGit(raw) : normalizeSace(raw);
    if (!commit || state.commits.has(commit.commit_id)) continue;
    state.commits.set(commit.commit_id, commit);
    added.push(commit);
  }
  if ("branches" in state) absorbGitRefs(state, data, added);
  else absorbMerged(state, data);
  const total = data.total ?? data.total_count ?? data.total_commits;
  if (typeof total === "number" && Number.isFinite(total)) state.total = total;
  const next = data.next_cursor ?? data.cursor ?? null;
  const more = data.has_more ?? data.truncated ?? next != null;
  if (!more || !list.length || (!added.length && before > 0)) state.done = true;
  else if (next != null) state.cursor = String(next);
  else if (kind === "git") state.cursor = list.length ? added.at(-1)?.commit_id ?? null : null;
  else state.widen = true;
  if (state.widen && state.commits.size >= WIDEN_MAX) state.done = true;
  if (state.total != null && state.commits.size >= state.total) state.done = true;
}

async function loadPage(repoId: string, kind: HistoryKind): Promise<void> {
  if (!repoId) return;
  const state = historyFor(repoId)[kind];
  if (state.loading || state.done || state.unavailable) return;
  state.loading = true;
  state.failed = false;
  state.requested = true;
  refreshHistoryUi();
  try {
    let reply = await requestJson(pageUrl(repoId, kind, state));
    if (reply.status === 400 && !state.widen && kind === "sace") {
      state.widen = true;
      reply = await requestJson(pageUrl(repoId, kind, state));
    }
    if ([404, 405, 501].includes(reply.status)) state.unavailable = true;
    else if (reply.ok) absorb(state, kind, reply.body);
    else if (reply.status === 400 && state.widen) state.done = true;
    else state.failed = true;
  } catch {
    state.failed = true;
  } finally {
    state.loading = false;
    historyVersion++;
    if (repoId === graphRepo?.repo_id) {
      anchorRight = true;
      rerender();
    }
  }
}

function kindsFor(repo: RepoStatus): HistoryKind[] {
  const state = historyFor(repo.repo_id);
  if (source === "sace") return ["sace"];
  if (source === "git") return state.git.unavailable && !state.git.commits.size ? ["sace"] : ["git"];
  return ["sace", "git"];
}

function ensureHistory(repo: RepoStatus): void {
  const state = historyFor(repo.repo_id);
  for (const kind of kindsFor(repo)) {
    if (!state[kind].requested) void loadPage(repo.repo_id, kind);
  }
}

function loadOlder(): void {
  const repo = graphRepo;
  if (!repo) return;
  for (const kind of kindsFor(repo)) void loadPage(repo.repo_id, kind);
}

function historyCommits(repo: RepoStatus): { gitMode: boolean; sace: CommitEntry[]; git: CommitEntry[] } {
  const state = historyFor(repo.repo_id);
  const gitReady = state.git.commits.size > 0;
  const gitMode = source === "git" && gitReady;
  const sace = new Map<string, CommitEntry>();
  if (!gitMode) {
    for (const commit of state.sace.commits.values()) sace.set(commit.commit_id, commit);
    for (const commit of repo.recent_commits || []) {
      if (commit?.commit_id) sace.set(commit.commit_id, { ...sace.get(commit.commit_id), ...commit });
    }
  }
  const git = gitMode || (source === "combined" && gitReady) ? Array.from(state.git.commits.values()) : [];
  return { gitMode, sace: Array.from(sace.values()), git };
}

function historyStats(repo: RepoStatus): HistoryStats {
  const state = historyFor(repo.repo_id);
  const { gitMode, sace, git } = historyCommits(repo);
  const kinds: HistoryKind[] = gitMode ? ["git"] : source === "combined" ? ["sace", "git"] : ["sace"];
  const stats: HistoryStats = { loaded: 0, total: 0, exact: true, more: false, loading: false, failed: false, gitMode };
  for (const kind of kinds) {
    const page = state[kind];
    const loaded = kind === "git" ? git.length : sace.length;
    stats.loading ||= page.loading;
    stats.failed ||= page.failed;
    if (kind === "git" && !loaded) continue;
    const canMore = !page.done && !page.unavailable;
    stats.loaded += loaded;
    stats.more ||= canMore;
    if (page.total != null) stats.total += Math.max(page.total, loaded);
    else {
      stats.total += loaded;
      if (canMore) stats.exact = false;
    }
  }
  return stats;
}

// ---- Layout -----------------------------------------------------------------------------

function ancestry(commits: ReadonlyMap<string, CommitEntry>, start: string | undefined, firstParentOnly: boolean): Set<string> {
  const seen = new Set<string>();
  const queue = [start];
  while (queue.length) {
    const id = queue.pop();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    const parents = commits.get(id)?.parents || [];
    queue.push(...(firstParentOnly ? parents.slice(0, 1) : parents));
  }
  return seen;
}

function topoOrder(list: readonly CommitEntry[]): CommitEntry[] {
  const byCommit = new Map(list.map(commit => [commit.commit_id, commit]));
  const ordered: CommitEntry[] = [];
  const visited = new Set<string>();
  const oldestFirst = list.slice().sort((left, right) => (left.timestamp_ms || 0) - (right.timestamp_ms || 0));
  for (const start of oldestFirst) {
    if (visited.has(start.commit_id)) continue;
    visited.add(start.commit_id);
    const stack: Array<{ commit: CommitEntry; next: number }> = [{ commit: start, next: 0 }];
    for (let frame = stack.at(-1); frame; frame = stack.at(-1)) {
      const parents = frame.commit.parents || [];
      if (frame.next < parents.length) {
        const parentId = parents[frame.next++];
        const next = parentId === undefined ? undefined : byCommit.get(parentId);
        if (next && !visited.has(next.commit_id)) {
          visited.add(next.commit_id);
          stack.push({ commit: next, next: 0 });
        }
      } else {
        ordered.push(frame.commit);
        stack.pop();
      }
    }
  }
  return ordered;
}

function mergeSourceName(commit: CommitEntry): string {
  const message = String(commit.message || "");
  const match = /Merge (?:remote-tracking )?branch(?:es)? '([^']+)'/.exec(message)
    || /Merge pull request \S+ from (\S+)/.exec(message)
    || /^Merge (\S+) into /.exec(message);
  return match?.[1] ? match[1].replace(/^origin\//, "").replace(/['".,]+$/, "") : "";
}

function saceBranches(repo: RepoStatus): GraphBranch[] {
  const branches: GraphBranch[] = (repo.branches || []).slice();
  const names = new Set(branches.map(branch => branch.name));
  const pageMerged = historyFor(repo.repo_id).sace.merged?.values() || [];
  for (const merged of [...(repo.merged_branches || []), ...pageMerged]) {
    const name = merged?.name || merged?.branch;
    const commitId = merged?.commit_id || merged?.source_tip || merged?.tip || merged?.head_commit_id;
    if (!name || !commitId || names.has(name)) continue;
    names.add(name);
    branches.push({ ...merged, name, commit_id: commitId, merged: true,
      merged_into: merged.merged_into || merged.target_branch || merged.into || "main" });
  }
  return branches;
}

/** The repo's resolved `[bridges.git]` target from `/v1/status` (issue 194); empty strings when the
 *  server reports none, so no remote or branch name is ever assumed. */
function gitTarget(repo: RepoStatus | undefined): { remote: string; branch: string; trackingRef: string; remoteRef: string } {
  const sync = repo?.git_sync;
  const remote = sync?.remote || "";
  const branch = sync?.branch || "";
  return { remote, branch, trackingRef: sync?.tracking_ref || "", remoteRef: remote && branch ? remote + "/" + branch : "" };
}

function gitBranches(repo: RepoStatus, history: readonly CommitEntry[]): { branches: GraphBranch[]; mainName: string } {
  const state = historyFor(repo.repo_id).git;
  const branches: GraphBranch[] = Array.from(state.branches, ([name, commitId]) => ({ name, commit_id: commitId, git: true }));
  const names = new Set(branches.map(branch => branch.name));
  const target = gitTarget(repo);
  const mainName = [state.defaultBranch, target.branch, target.remoteRef, "main", "master"]
    .find((name): name is string => !!name && names.has(name)) || state.defaultBranch || "main";
  if (!names.has(mainName)) {
    const head: GraphBranch = { name: mainName, git: true };
    const commitId = history[0]?.commit_id;
    if (commitId) head.commit_id = commitId;
    branches.unshift(head);
  }
  return { branches, mainName };
}

function firstParent(commits: ReadonlyMap<string, CommitEntry>, id: string): string | undefined {
  return commits.get(id)?.parents?.[0];
}

function mainAheadOfGit(
  repo: RepoStatus, commits: ReadonlyMap<string, CommitEntry>, mainHead: string | undefined,
  trackingHead: string | undefined, mainAncestors: ReadonlySet<string>,
): number | null {
  const reported = repo.git_sync?.ahead;
  if (reported != null) return reported;
  if (!mainHead || !trackingHead) return null;
  if (mainHead === trackingHead) return 0;
  const trackingAncestors = ancestry(commits, trackingHead, false);
  let ahead = 0;
  for (const id of trackingAncestors) if (!commits.has(id)) return null;
  for (const id of mainAncestors) {
    if (!commits.has(id)) return null;
    if (!trackingAncestors.has(id)) ahead++;
  }
  return ahead;
}

function buildLayout(repo: RepoStatus, viewportWidth: number, query: string): Layout {
  const matches = (branch: GraphBranch): boolean => !query || branch.name.toLowerCase().includes(query)
    || [branch.commit_id, branch.sha, branch.oid, branch.target].some(id => id?.toLowerCase().startsWith(query));
  const { gitMode, sace, git } = historyCommits(repo);
  const history = gitMode ? git : sace;
  const commits = new Map(history.map(commit => [commit.commit_id, commit]));
  const { branches, mainName } = gitMode ? gitBranches(repo, history) : { branches: saceBranches(repo), mainName: "main" };
  const fallbackHead = gitMode ? history[0]?.commit_id : repo.last_commit?.commit_id;
  const main: GraphBranch = branches.find(branch => branch.name === mainName)
    || { name: mainName, ...(fallbackHead ? { commit_id: fallbackHead } : {}), git: gitMode };
  const pinGit = source === "combined";
  const target = gitTarget(repo);
  const tracking = (target.trackingRef ? branches.find(branch => branch.name === target.trackingRef) : undefined)
    || branches.find(branch => isGitTracking(branch, repo));
  const others = branches.filter(branch => branch.name !== main.name && !(pinGit && isGitTracking(branch, repo)));
  const gitRefs = historyFor(repo.repo_id).git.branches;
  const originSha = (target.remoteRef ? gitRefs.get(target.remoteRef) : undefined)
    || (target.trackingRef ? gitRefs.get(target.trackingRef) : undefined) || repo.git_sync?.last_synced_git_sha;
  const gitCommits = new Map(git.map(commit => [commit.commit_id, commit]));
  const originHistory = ancestry(gitCommits, originSha ?? undefined, false);
  const zoneCommits = pinGit ? git.filter(commit => originHistory.has(commit.commit_id) && !commits.has(commit.commit_id)) : [];
  const origin: GraphBranch = { name: tracking?.name || target.trackingRef || target.remoteRef || "Git", git: true,
    ...(originSha || tracking?.commit_id ? { commit_id: originSha || tracking?.commit_id } : {}) };
  const gitLane: Lane | null = pinGit && matches(origin) ? {
    branch: origin,
    color: "var(--sace-accent-secondary)", merged: false, mergedInto: null, y: 0
  } : null;
  const now = serverNow();
  const mainAncestors = ancestry(commits, main.commit_id, false);
  const mainLine = ancestry(commits, main.commit_id, true);
  const isMerged = (branch: GraphBranch): boolean => Boolean(branch.merged || branch.merged_into)
    || (Boolean(branch.commit_id) && branch.commit_id !== main.commit_id
      && mainAncestors.has(branch.commit_id ?? "") && !mainLine.has(branch.commit_id ?? ""));
  const active = gitMode ? others.slice() : others.filter(branch => {
    const timestamp = branch.last_commit_ms ?? commits.get(branch.commit_id ?? "")?.timestamp_ms;
    return timestamp ? now - timestamp <= RECENT_MS : commits.has(branch.commit_id ?? "");
  });
  let visible = gitMode || graphMode === "all" ? others.slice() : others.filter(branch => active.includes(branch)
    || (showMerged && isMerged(branch)));
  if (!showMerged) visible = visible.filter(branch => !isMerged(branch));
  if (query) visible = others.filter(matches);
  const newestVisible = new Map<string, number>();
  for (const branch of visible) {
    let id = branch.commit_id;
    const seen = new Set<string>();
    for (let commit = id ? commits.get(id) : undefined; id && commit && !seen.has(id); commit = id ? commits.get(id) : undefined) {
      seen.add(id);
      const timestamp = Math.max(newestVisible.get(branch.name) ?? 0, commit.timestamp_ms ?? 0);
      newestVisible.set(branch.name, timestamp);
      id = commit.parents?.[0];
    }
  }
  visible.sort((left, right) =>
    Number(isGitTracking(left, repo) && !gitMode) - Number(isGitTracking(right, repo) && !gitMode)
    || Number(newestVisible.has(right.name)) - Number(newestVisible.has(left.name))
    || (newestVisible.get(right.name) ?? 0) - (newestVisible.get(left.name) ?? 0)
    || (right.last_commit_ms ?? 0) - (left.last_commit_ms ?? 0)
    || left.name.localeCompare(right.name));
  const colors = new Map(others.map((branch, index) => [branch.name, (index % 4) + 1]));
  const laneFor = (branch: GraphBranch): Lane => ({
    branch,
    merged: branch !== main && isMerged(branch),
    mergedInto: branch.merged_into || (mainAncestors.has(branch.commit_id ?? "") ? main.name : null),
    color: "var(--lane-" + (colors.get(branch.name) ?? 0) + ")",
    y: 0
  });
  const named = [main, ...visible].map(laneFor);
  const mainLane = named[0] ?? laneFor(main);

  // Walk first parents from each ref, reserving main's ancestry and assigning shared commits once.
  const owners = new Map<string, Lane>();
  const claim = (start: string | undefined, lane: Lane, stop: ReadonlySet<string>): void => {
    let id = start;
    while (id && commits.has(id) && !owners.has(id) && !stop.has(id)) {
      owners.set(id, lane);
      id = firstParent(commits, id);
    }
  };
  const none = new Set<string>();
  for (const lane of named) claim(lane.branch.commit_id, lane, none);
  const hidden = new Set<string>();
  const hideChain = (start: string | undefined): void => {
    let id = start;
    while (id && commits.has(id) && !owners.has(id) && !hidden.has(id)) {
      hidden.add(id);
      id = firstParent(commits, id);
    }
  };
  for (const branch of branches) {
    if (branch.name === main.name || visible.includes(branch)) continue;
    hideChain(branch.commit_id);
  }

  // Second-parent chains nobody owns are merged-away branches: give them their own lane.
  const side: Lane[] = [];
  const newestFirst = history.slice().sort((left, right) => (right.timestamp_ms || 0) - (left.timestamp_ms || 0));
  for (const commit of query ? [] : newestFirst) {
    const parents = commit.parents || [];
    if (parents.length < 2 || hidden.has(commit.commit_id)) continue;
    for (const parentId of parents.slice(1)) {
      if (!commits.has(parentId) || owners.has(parentId) || hidden.has(parentId)) continue;
      if (!showMerged) {
        hideChain(parentId);
        continue;
      }
      if (side.length >= MAX_SIDE_LANES) continue;
      const into = owners.get(commit.commit_id)?.branch.name || main.name;
      const lane: Lane = {
        branch: { name: mergeSourceName(commit) || "merged-" + shortSha(parentId), commit_id: parentId,
          merged: true, synthetic: true, merged_into: into, git: gitMode },
        merged: true,
        mergedInto: into,
        color: "var(--lane-" + (((others.length + side.length) % 4) + 1) + ")",
        y: 0
      };
      side.push(lane);
      claim(parentId, lane, hidden);
    }
  }

  const trackingLanes = gitMode ? [] : named.slice(1).filter(lane => isGitTracking(lane.branch, repo));
  const pinned = [gitLane, matches(main) ? mainLane : null].filter((lane): lane is Lane => lane !== null);
  const pinnedHeight = pinned.length * PINNED_H;
  const lanes = [...pinned, ...named.slice(1).filter(lane => !trackingLanes.includes(lane)), ...side, ...trackingLanes];
  lanes.forEach((lane, index) => {
    lane.y = index < pinned.length
      ? PINNED_H * (index + 0.5)
      : pinnedHeight + LANE_H * (index - pinned.length + 0.5);
  });

  // Ensure parents appear to the left even if commit clocks disagree.
  const displayed = new Set(lanes);
  const shown = topoOrder(history).filter(commit => !hidden.has(commit.commit_id)
    && (!query || displayed.has(owners.get(commit.commit_id) || mainLane)));
  const zoneShown = gitLane ? topoOrder(zoneCommits) : [];
  const lastGitX = START_X + Math.max(0, zoneShown.length - 1) * GIT_STEP_X;
  const bridgeX = zoneShown.length ? lastGitX + BRIDGE_GAP : 0;
  const startX = zoneShown.length ? bridgeX + BRIDGE_GAP + 12 : START_X;
  const columns = Math.max(1, shown.length - 1);
  const step = Math.max(STEP_X, (viewportWidth - startX - END_PAD) / columns);
  const zoneNodes = gitLane ? zoneShown.map((commit, index): GraphNode => ({
    commit, lane: gitLane, x: START_X + index * GIT_STEP_X, git: true
  })) : [];
  const saceNodes = shown.map((commit, index): GraphNode => ({
    commit,
    lane: owners.get(commit.commit_id) || mainLane,
    x: startX + index * step,
    git: gitMode
  }));
  const nodes = [...zoneNodes, ...saceNodes];
  const points = new Map(nodes.map(node => [node.commit.commit_id, node]));

  let zone: GitZone | null = null;
  if (gitLane && zoneNodes.length) {
    const syncSha = repo.git_sync?.last_synced_git_sha;
    const syncNode = syncSha ? zoneNodes.find(node => node.commit.commit_id === syncSha) : undefined;
    const mainNodes = saceNodes.filter(node => node.lane === mainLane);
    const saceNode = mainNodes.find(node => /sync/i.test(node.commit.agent_id || ""))
      || mainNodes[0] || saceNodes[0] || null;
    zone = { bridgeX, count: zoneNodes.length, lane: gitLane, syncNode, saceNode };
  }

  return {
    activeCount: active.length + 1,
    allCount: others.length + 1,
    gitMode,
    height: Math.max(1, lanes.length - pinned.length) * LANE_H,
    lanes,
    mainAncestors,
    mainLane,
    mainAhead: gitMode ? null : mainAheadOfGit(repo, commits, main.commit_id, tracking?.commit_id, mainAncestors),
    nodes,
    pinnedHeight,
    now,
    points,
    stubX: zone ? bridgeX : 0,
    zone,
    width: Math.ceil(Math.max(viewportWidth, startX + Math.max(0, shown.length - 1) * step + END_PAD))
  };
}

function isGitTracking(branch: GraphBranch | undefined, repo: RepoStatus | undefined): boolean {
  if (!branch) return false;
  const tracking = gitTarget(repo).trackingRef;
  return Boolean(branch.is_tracking || (tracking && branch.name === tracking));
}

function renderRails(layout: Layout): void {
  const pinnedCount = layout.pinnedHeight / PINNED_H;
  byId("graph-viewport")?.style.setProperty("--graph-pinned-height", layout.pinnedHeight + "px");
  const rows = layout.lanes.map(({ branch, color, merged, mergedInto }, index) => {
    const pinned = index < pinnedCount;
    const interactive = !pinned && !branch.synthetic && !layout.gitMode;
    const gitLane = Boolean(branch.git);
    const isGit = gitLane || isGitTracking(branch, graphRepo);
    const row = html(interactive ? "button" : "div", gitLane ? "rail-lane rail-lane-git" : "rail-lane");
    row.style.height = (pinned ? PINNED_H : LANE_H) + "px";
    row.style.setProperty("--lane-color", color);
    const nameWrap = html("span", "rail-name");
    nameWrap.append(html("span", "rail-name-text", branch.name));
    if (isGit) nameWrap.append(html("span", "rail-git-badge", "Git"));
    if (merged) nameWrap.append(html("span", "rail-merged-badge", "Merged"));
    row.append(nameWrap);
    let subtitle: string;
    if (pinned && gitLane) {
      subtitle = layout.gitMode ? "Git default branch" : "Remote history";
    } else if (pinned) {
      const { mainAhead } = layout;
      const target = gitTarget(graphRepo);
      subtitle = "tracks " + (target.remoteRef || target.trackingRef || "Git");
      if (mainAhead != null) {
        const badge = mainAhead > 0 ? "+" + fmtCount(mainAhead) + " ahead of Git" : "in sync with Git";
        row.append(html("span", "rail-stat rail-sync-badge", badge));
      }
    } else {
      if (row instanceof HTMLButtonElement) {
        row.type = "button";
        row.addEventListener("click", () => void openBranchDiff(branch.name));
      }
      const ahead = branch.commits_ahead || 0;
      const added = branch.symbols_added || 0;
      const modified = branch.symbols_modified || 0;
      if (merged) {
        subtitle = "merged → " + (mergedInto || layout.mainLane.branch.name);
        row.append(html("span", "rail-stat", "merged"));
      } else if (layout.gitMode) {
        subtitle = "Git branch";
        row.append(html("span", "rail-stat", "branch"));
      } else if (isGit) {
        subtitle = "Git remote mirror";
        row.append(html("span", "rail-stat", ahead > 0 ? ahead + " ahead" : "mirror"));
      } else {
        subtitle = ahead > 0 ? ahead + " ahead"
          : layout.mainAncestors.has(branch.commit_id ?? "") ? "up to date" : "active";
        row.append(html("span", "rail-stat",
          (added || modified) ? "+" + added + " ~" + modified : "—"));
      }
    }
    row.append(html("span", "rail-subtitle", subtitle));
    return row;
  });
  byId("graph-rail-main")?.replaceChildren(...rows.slice(0, pinnedCount));
  byId("graph-rail-lanes")?.replaceChildren(...rows.slice(pinnedCount));
}

function renderAxis(layout: Layout): Tick[] {
  const axis = byId("graph-time-axis");
  const track = html("div", "graph-time-track");
  Object.assign(track.style, { position: "relative", width: layout.width + "px", height: "100%" });
  const ticks: Tick[] = [];
  let previousX = -Infinity;
  let previousLabel = "";
  const nowX = layout.width - 38;
  for (const node of layout.nodes) {
    const label = ageLabel(node.commit.timestamp_ms, layout.now);
    if (!label || label === "Now" || label === previousLabel
      || node.x - previousX < 108 || nowX - node.x < 108) continue;
    ticks.push({ x: node.x, label });
    previousX = node.x;
    previousLabel = label;
  }
  ticks.push({ x: nowX, label: "Now" });
  for (const tick of ticks) {
    const label = html("span", "graph-time-label mono", tick.label);
    Object.assign(label.style, { position: "absolute", left: tick.x + "px", top: "50%",
      transform: "translate(-50%, -50%)", whiteSpace: "nowrap" });
    track.append(label);
  }
  axis?.replaceChildren(track);
  return ticks;
}

function inspect(commit: CommitEntry): void {
  openEntry(commit);
}

function showTooltip(event: Event, node: GraphNode): void {
  const tooltip = byId("dag-tooltip");
  const anchor = event.currentTarget;
  if (!tooltip || !(anchor instanceof Element)) return;
  const commit = node.commit;
  const target = anchor.getBoundingClientRect();
  const hosts = graphRepo?.agent_hosts || {};
  const agent = commit.agent_id ?? "";
  const host = !commit.git && Object.hasOwn(hosts, agent) ? hosts[agent] : null;
  const summary = [commit.git ? "Git" : null, shortSha(commit.commit_id), commit.agent_id, host,
    ageLabel(commit.timestamp_ms)].filter(Boolean).join(" · ");
  const parents = (commit.parents || []).length;
  const detail = commit.git
    ? (commit.files_changed != null ? commit.files_changed + " files changed" : "Git commit")
    : (commit.changed_symbols || 0) + " changed";
  tooltip.replaceChildren(
    html("div", "tip-head mono", summary),
    html("div", "tip-msg", commit.message || "No commit message"),
    html("div", "tip-sub", parents > 1 ? detail + " · merge of " + parents + " parents" : detail)
  );
  tooltip.hidden = false;

  tooltip.style.left = Math.max(8, Math.min(target.left, window.innerWidth - tooltip.offsetWidth - 8)) + "px";
  const below = target.bottom + 8;
  tooltip.style.top = (below + tooltip.offsetHeight > window.innerHeight
    ? Math.max(8, target.top - tooltip.offsetHeight - 8) : below) + "px";
}

function hideTooltip(): void {
  const tooltip = byId("dag-tooltip");
  if (tooltip) tooltip.hidden = true;
}

function mergeInfo(node: GraphNode, layout: Layout): MergeInfo | null {
  const parents = node.commit.parents || [];
  if (parents.length < 2 && !node.commit.is_merge) return null;
  const total = Math.max(2, parents.length);
  if (node.git && !layout.gitMode) return { kind: "plain", total };
  const { mainLane } = layout;
  if (node.lane === mainLane) {
    return { kind: "main", total, label: "Merged → " + mainLane.branch.name };
  }
  const other = parents[1] === undefined ? undefined : layout.points.get(parents[1]);
  if (other && other.lane !== node.lane) return { kind: "cross", total, label: "Cross-merge · " + total + "p" };
  return { kind: "plain", total };
}

function commitMarker(node: GraphNode, y: number, tips: readonly Lane[], merge: MergeInfo | null): SVGElement {
  const { commit, lane, x } = node;
  const marker = svg("g", {
    class: "dag-node" + (node.git ? " dag-node-git" : ""), role: "button", tabindex: "0",
    "aria-label": "Inspect " + (node.git ? "Git" : "SACE") + " commit " + shortSha(commit.commit_id),
    transform: "translate(" + x + " " + y + ")", color: lane.color
  });
  marker.append(svg("circle", { r: 16, fill: "transparent" }));
  if (tips.length) {
    marker.append(
      svg("circle", { r: 14, class: "dag-tip-halo", fill: "currentColor", opacity: 0.15 }),
      svg("circle", { r: 10, class: "dag-tip-ring", fill: "none", stroke: "currentColor" })
    );
  }
  if (node.git) {
    const style = { class: "dag-commit dag-commit-git", stroke: "currentColor" };
    marker.append(merge ? svg("polygon", { ...style, points: "0,-8 8,0 0,8 -8,0" })
      : svg("rect", { ...style, x: -5, y: -5, width: 10, height: 10 }));
  } else if (merge) {
    marker.append(
      svg("circle", { r: 8.5, class: "dag-merge dag-merge-outer", stroke: "currentColor" }),
      svg("circle", { r: 4, class: "dag-merge-inner", stroke: "currentColor" })
    );
  } else {
    marker.append(svg("circle", { r: 5.5, class: "dag-commit", fill: "currentColor" }));
  }
  if (tips.length) {
    const label = svg("text", { x: 0, y: 26, "text-anchor": "middle", class: "dag-sha", fill: "currentColor" });
    label.textContent = shortSha(commit.commit_id);
    marker.append(label);
  }
  marker.addEventListener("pointerenter", event => showTooltip(event, node));
  marker.addEventListener("pointerleave", hideTooltip);
  marker.addEventListener("focus", event => showTooltip(event, node));
  marker.addEventListener("blur", hideTooltip);
  marker.addEventListener("click", () => inspect(commit));
  marker.addEventListener("keydown", event => {
    if (event.key === "Escape") hideTooltip();
    if (event.key !== "Enter" && event.key !== " ") return;
    event.preventDefault();
    inspect(commit);
  });
  return marker;
}

function overlaps(box: Box, placed: readonly Box[]): boolean {
  return placed.some(other => box.x1 < other.x2 + 4 && other.x1 < box.x2 + 4
    && box.y1 < other.y2 + 2 && other.y1 < box.y2 + 2);
}

function mergePill(
  merge: MergeInfo | null, x: number, y: number, isTip: boolean, height: number, placed: Box[], color: string,
): SVGElement | null {
  if (!merge?.label) return null;
  const width = Math.round(merge.label.length * 5.8 + 14);
  const candidates = [y - 24, isTip ? y + 42 : y + 24];
  for (const centerY of candidates) {
    const box = { x1: x - width / 2, x2: x + width / 2, y1: centerY - PILL_H / 2, y2: centerY + PILL_H / 2 };
    if (box.y1 < 1 || box.y2 > height - 1 || overlaps(box, placed)) continue;
    placed.push(box);
    const pill = svg("g", { class: "dag-pill dag-pill-" + merge.kind, "pointer-events": "none",
      transform: "translate(" + x + " " + centerY + ")", color });
    pill.append(
      svg("rect", { x: -width / 2, y: -PILL_H / 2, width, height: PILL_H, rx: PILL_H / 2, class: "dag-pill-bg" })
    );
    const text = svg("text", { x: 0, y: 3.4, "text-anchor": "middle", class: "dag-pill-text" });
    text.textContent = merge.label;
    pill.append(text);
    return pill;
  }
  return null;
}

function edgePath(fromX: number, fromY: number, x: number, y: number, sameLaneMerge: boolean): string {
  if (sameLaneMerge) {
    const dip = 22;
    return "M " + fromX + " " + fromY + " C " + fromX + " " + (fromY + dip)
      + " " + x + " " + (y + dip) + " " + x + " " + y;
  }
  const midX = (fromX + x) / 2;
  return "M " + fromX + " " + fromY + " C " + midX + " " + fromY
    + " " + midX + " " + y + " " + x + " " + y;
}

function renderGitZone(layout: Layout, offset: number, height: number, pinned: boolean, grid: SVGElement, edges: SVGElement): void {
  const zone = layout.zone;
  if (!zone) return;
  grid.append(svg("rect", { x: 0, y: 0, width: zone.bridgeX, height, class: "dag-git-zone" }));
  if (pinned) {
    const label = svg("text", { x: 10, y: 13, class: "dag-git-zone-label" });
    label.textContent = "GIT HISTORY (" + fmtCount(zone.count) + " commits · ← older)";
    grid.append(label);
  }
  const from = zone.syncNode;
  const to = zone.saceNode;
  if (!from) return;
  const bx = zone.bridgeX;
  const gy = from.lane.y - offset;
  const my = (to?.lane || layout.mainLane).y - offset;
  const tx = to ? to.x : bx + BRIDGE_GAP;
  let d;
  if (Math.abs(gy - my) < 1) {
    d = "M " + from.x + " " + gy + " L " + tx + " " + my;
  } else {
    const s = my < gy ? -1 : 1;
    const r = Math.min(14, Math.abs(gy - my) / 2);
    d = "M " + from.x + " " + gy + " L " + (bx - r) + " " + gy + " Q " + bx + " " + gy + " " + bx + " " + (gy + s * r)
      + " L " + bx + " " + (my - s * r) + " Q " + bx + " " + my + " " + (bx + r) + " " + my
      + " L " + tx + " " + my;
  }
  edges.append(svg("path", { d, class: "dag-git-bridge" }));
  const midY = Math.abs(gy - my) < 1 ? gy - 8 : (gy + my) / 2;
  if (midY > 8 && midY < height - 4) {
    const label = svg("text", { x: bx + 6, y: midY, class: "dag-git-bridge-label" });
    label.textContent = "git-sync";
    edges.append(label);
  }
}

function renderCanvas(
  canvas: SVGSVGElement | null, layout: Layout, ticks: readonly Tick[], pinned: boolean, animations: ReadonlySet<string>,
): void {
  if (!canvas) return;
  const offset = pinned ? 0 : layout.pinnedHeight;
  const height = pinned ? layout.pinnedHeight : layout.height;
  canvas.setAttribute("width", String(layout.width));
  canvas.setAttribute("height", String(height));
  canvas.setAttribute("viewBox", "0 0 " + layout.width + " " + height);
  canvas.style.width = layout.width + "px";
  canvas.style.height = height + "px";
  canvas.style.overflow = "hidden";
  const grid = svg("g", { "aria-hidden": "true" });
  const edges = svg("g", { "aria-hidden": "true" });
  const markers = svg("g", {});
  const labels = svg("g", { "aria-hidden": "true" });
  const effects = svg("g", { "pointer-events": "none", "aria-hidden": "true" });
  const { mainLane } = layout;

  renderGitZone(layout, offset, height, pinned, grid, edges);
  for (const lane of layout.lanes) {
    const y = lane.y - offset;
    if (y < 0 || y > height) continue;
    const railClass = lane.branch.git ? "dag-rail dag-rail-git" : "dag-rail";
    grid.append(svg("line", { x1: 0, x2: layout.width, y1: y, y2: y, class: railClass }));
  }
  for (const { x } of ticks) {
    grid.append(svg("line", { x1: x, x2: x, y1: 0, y2: height, class: "dag-rail dag-gridline" }));
  }

  const laneTips = new Map(layout.lanes.map(lane =>
    [lane, lane.branch.commit_id ? layout.points.get(lane.branch.commit_id) : undefined]));
  const placed: Box[] = [];
  for (const [lane, tip] of laneTips) {
    const y = lane.y - offset;
    if (!tip || tip.lane !== lane || y < 0 || y > height) continue;
    placed.push({ x1: tip.x - 28, x2: tip.x + 28, y1: y + 17, y2: y + 30 });
  }
  for (const node of layout.nodes) {
    const { commit, lane, x } = node;
    const y = lane.y - offset;
    for (const [index, parentId] of (commit.parents || []).entries()) {
      const parent = layout.points.get(parentId);
      if (!parent && index > 0) continue;
      const fromLane = parent?.lane || (node.git ? lane : mainLane);
      const fromY = fromLane.y - offset;
      if ((Math.max(y, fromY) < 0) || (Math.min(y, fromY) > height)) continue;
      const fromX = parent?.x ?? (node.git && !layout.gitMode ? 0 : layout.stubX);
      const d = edgePath(fromX, fromY, x, y, index > 0 && fromLane === lane);
      const color = index > 0 ? fromLane.color : lane.color;
      const kind = index > 0 ? (lane === mainLane ? " dag-edge-merge dag-edge-merge-main" : " dag-edge-merge")
        : fromLane !== lane ? " dag-edge-branch" : "";
      const extra = (node.git ? " dag-edge-git" : "") + kind;
      const dash: Record<string, string> = parent ? {} : { "stroke-dasharray": "6 7" };
      const glow = svg("path", { d, class: "dag-edge-glow" + extra, stroke: color, ...dash });
      const path = svg("path", { d, class: (parent ? "dag-edge" : "dag-edge dag-edge-stub") + extra, stroke: color, ...dash });
      edges.append(glow, path);
      if (animations.has(commit.commit_id) && path instanceof SVGPathElement) animateTraveler(path, effects, color);
    }

    if (y < 0 || y > height) continue;
    const isTip = laneTips.get(lane) === node;
    const merge = mergeInfo(node, layout);
    markers.append(commitMarker(node, y, isTip ? [lane] : [], merge));
    const secondParent = commit.parents?.[1];
    const pill = mergePill(merge, x, y, isTip, height, placed, merge?.kind === "main" ? lane.color
      : (secondParent === undefined ? undefined : layout.points.get(secondParent))?.lane.color || lane.color);
    if (pill) labels.append(pill);
    if (animations.has(commit.commit_id)) animateRipple(effects, x, y, lane.color);
  }

  // Keep shared and out-of-window tips visible in their own rows.
  for (const [lane, tip] of laneTips) {
    const tipId = lane.branch.commit_id;
    if (!tipId || tip?.lane === lane) continue;
    const y = lane.y - offset;
    if (y < 0 || y > height) continue;
    const git = Boolean(lane.branch.git);
    const commit: CommitEntry = tip?.git === git ? tip.commit
      : { commit_id: tipId, ...(git ? { git: true, sha: tipId } : {}) };
    if (!tip && lane.branch.last_commit_ms !== undefined) commit.timestamp_ms = lane.branch.last_commit_ms;
    const x = tip?.x ?? (git && !layout.gitMode ? layout.zone?.bridgeX ?? START_X : layout.width - END_PAD / 2);
    if (tip) {
      const fromY = tip.lane.y - offset;
      const d = "M " + x + " " + fromY + " C " + (x - 20) + " " + fromY
        + " " + (x - 20) + " " + y + " " + x + " " + y;
      edges.append(svg("path", { d, class: "dag-edge dag-edge-stub", fill: "none",
        stroke: lane.color, "stroke-dasharray": "5 6", "stroke-width": 2 }));
    } else if (!git || layout.gitMode) {
      edges.append(svg("line", { x1: layout.stubX, x2: layout.width, y1: y, y2: y,
        class: "dag-edge dag-edge-stub", stroke: lane.color, "stroke-dasharray": "5 6" }));
    }
    markers.append(commitMarker({ commit, lane, x, git }, y, [lane], null));
  }
  canvas.replaceChildren(grid, edges, markers, labels, effects);
}

function animateTraveler(path: SVGPathElement, effects: SVGElement, color: string): void {
  if (motion.matches) return;
  const dot = svg("circle", { r: 7.5, class: "dag-traveler", fill: color });
  dot.style.filter = "drop-shadow(0 0 7px " + color + ")";
  const started = performance.now();
  let length: number | undefined;
  function frame(now: number): void {
    if (!path.isConnected) return;
    length ??= path.getTotalLength();
    const progress = Math.min(1, (now - started) / 650);
    const point = path.getPointAtLength(length * (1 - (1 - progress) ** 3));
    dot.setAttribute("cx", String(point.x));
    dot.setAttribute("cy", String(point.y));
    if (!dot.isConnected) effects.append(dot);
    if (progress < 1) requestAnimationFrame(frame);
    else dot.remove();
  }
  requestAnimationFrame(frame);
}

function animateRipple(effects: SVGElement, x: number, y: number, color: string): void {
  if (motion.matches) return;
  const ring = svg("circle", { cx: x, cy: y, r: 8, fill: "none", stroke: color, "stroke-width": 2 });
  const started = performance.now() + 650;
  function frame(now: number): void {
    if (!effects.isConnected) return;
    const progress = Math.max(0, Math.min(1, (now - started) / 360));
    if (now >= started) {
      ring.setAttribute("r", String(8 + 18 * progress));
      ring.setAttribute("opacity", String(1 - progress));
      if (!ring.isConnected) effects.append(ring);
    }
    if (progress < 1) requestAnimationFrame(frame);
    else ring.remove();
  }
  requestAnimationFrame(frame);
}

function renderMinimap(layout: Layout): void {
  const ticks = byId("minimap-ticks");
  if (!ticks) return;
  ticks.replaceChildren(...layout.nodes.map(node => {
    const tick = html("span", "minimap-tick");
    Object.assign(tick.style, {
      position: "absolute", left: 100 * node.x / layout.width + "%",
      top: "20%", height: "60%", width: "2px", background: node.lane.color
    });
    return tick;
  }));
}

function maxScrollLeft(body: HTMLElement): number {
  return Math.max(0, body.scrollWidth - body.clientWidth);
}

function distanceFromRight(body: HTMLElement): number {
  return Math.max(0, maxScrollLeft(body) - body.scrollLeft);
}

function guardProgrammaticScroll(durationMs: number): void {
  programmaticScrollUntil = Math.max(programmaticScrollUntil, performance.now() + durationMs);
}

function pinToLatest(smooth = false): void {
  const body = byId("graph-scroll-body");
  if (!body) return;
  followLatest = true;
  const target = maxScrollLeft(body);
  if (smooth && !motion.matches && Math.abs(target - body.scrollLeft) > 1) {
    guardProgrammaticScroll(1000);
    body.scrollTo({ left: target, behavior: "smooth" });
  } else {
    guardProgrammaticScroll(150);
    body.scrollLeft = target;
  }
  syncScroll();
}

// Re-pin after the browser finishes layout so the first paint lands on the newest commits.
function schedulePinToLatest(): void {
  if (pinFrame) return;
  pinFrame = requestAnimationFrame(() => {
    pinFrame = 0;
    if (followLatest) pinToLatest();
  });
}

function onBodyScroll(): void {
  const body = byId("graph-scroll-body");
  if (!body) return;
  if (distanceFromRight(body) <= FOLLOW_SLACK_PX) followLatest = true;
  else if (performance.now() >= programmaticScrollUntil) followLatest = false;
  syncScroll();
}

function onBodyScrollEnd(): void {
  programmaticScrollUntil = 0;
  onBodyScroll();
}

// Direct user input (wheel, drag, keys, minimap) always wins over a programmatic scroll in flight.
function noteUserScrollIntent(): void {
  programmaticScrollUntil = 0;
}

function applyUserScroll(): void {
  const body = byId("graph-scroll-body");
  if (!body) return;
  noteUserScrollIntent();
  followLatest = distanceFromRight(body) <= FOLLOW_SLACK_PX;
  syncScroll();
}

function syncScroll(): void {
  const body = byId("graph-scroll-body");
  if (!body) return;
  const rail = byId("graph-rail-lanes");
  if (rail) {
    rail.style.paddingBottom = Math.max(0, body.offsetHeight - body.clientHeight) + "px";
    rail.scrollTop = body.scrollTop;
  }
  for (const id of ["graph-time-axis", "graph-main-sticky"]) {
    const strip = byId(id);
    if (!strip) continue;
    strip.style.width = body.clientWidth + "px";
    strip.scrollLeft = body.scrollLeft;
  }
  const viewport = byId("graph-viewport");
  if (viewport) {
    viewport.dataset.scrolledX = String(body.scrollLeft > 8);
    viewport.dataset.atLatest = String(followLatest);
  }
  const atLatest = followLatest || distanceFromRight(body) <= FOLLOW_SLACK_PX;
  const jump = byId("graph-jump-latest");
  if (jump) jump.hidden = atLatest;
  const left = body.scrollWidth ? Math.round(100 * body.scrollLeft / body.scrollWidth) : 0;
  const right = body.scrollWidth ? Math.min(100, Math.round(100 * (body.scrollLeft + body.clientWidth) / body.scrollWidth)) : 100;
  const badge = byId("graph-scroll-badge");
  const windowLabel = left + "–" + right + "% of history";
  if (badge) {
    badge.hidden = atLatest;
    badge.textContent = windowLabel;
  }
  const label = byId("minimap-label");
  if (label) label.textContent = windowLabel;
  const indicator = byId("minimap-window");
  if (indicator) {
    const width = body.scrollWidth || body.clientWidth || 1;
    indicator.style.left = 100 * body.scrollLeft / width + "%";
    indicator.style.width = 100 * Math.min(1, body.clientWidth / width) + "%";
  }
  hideTooltip();
}

// ---- History toolbar, pager and Recent commits integration --------------------------------

function setSource(name: HistorySource): void {
  if (source === name || !SOURCES.some(([key]) => key === name)) return;
  source = name;
  followLatest = true;
  if (graphRepo) ensureHistory(graphRepo);
  rerender();
}

function buildHistoryBar(): void {
  const head = byId("graph-title")?.closest(".card-head");
  if (!head || byId("graph-history-bar")) return;
  const bar = html("div", "graph-history-bar");
  bar.id = "graph-history-bar";
  bar.setAttribute("role", "toolbar");
  bar.setAttribute("aria-label", "Commit history");
  const toggle = html("div", "seg-toggle history-source-toggle");
  toggle.setAttribute("role", "group");
  toggle.setAttribute("aria-label", "History source");
  for (const [name, label] of SOURCES) {
    const button = html("button", "history-source-btn", label);
    button.id = "graph-source-" + name;
    button.type = "button";
    button.addEventListener("click", () => setSource(name));
    toggle.append(button);
  }
  const merged = html("button", "history-merged-toggle");
  merged.id = "graph-show-merged";
  merged.type = "button";
  merged.setAttribute("role", "switch");
  const knob = html("span", "history-switch");
  knob.setAttribute("aria-hidden", "true");
  merged.append(knob, html("span", "history-switch-label", "Show merged"));
  merged.addEventListener("click", () => {
    showMerged = !showMerged;
    rerender();
  });
  const total = html("span", "history-count-pill");
  total.id = "graph-history-count";
  const note = html("span", "history-note");
  note.id = "graph-history-note";
  note.setAttribute("role", "status");
  note.hidden = true;
  bar.append(toggle, merged, total, note);
  head.after(bar);
}

function buildFooterPager(): void {
  const footer = byId("minimap-track")?.closest(".graph-footer");
  if (!footer || byId("graph-history-range")) return;
  const pager = html("span", "graph-history-pager");
  const range = html("span", "graph-range history-range");
  range.id = "graph-history-range";
  const more = html("button", "history-load-older", "Load older ▾");
  more.id = "graph-load-older";
  more.type = "button";
  more.addEventListener("click", loadOlder);
  pager.append(range, more);
  footer.append(pager);
}

function loadLabel(stats: HistoryStats): string {
  if (stats.loading) return "Loading…";
  return stats.failed ? "Retry older ▾" : "Load older ▾";
}

function refreshHistoryUi(): void {
  if (!graphRepo) return;
  const stats = historyStats(graphRepo);
  const state = historyFor(graphRepo.repo_id);
  for (const [name] of SOURCES) {
    const button = byId("graph-source-" + name);
    if (!button) continue;
    button.setAttribute("aria-pressed", String(source === name));
    button.classList.toggle("active", source === name);
  }
  const merged = byId("graph-show-merged");
  if (merged) {
    merged.setAttribute("aria-checked", String(showMerged));
    merged.classList.toggle("on", showMerged);
  }
  const totalLabel = fmtCount(stats.total) + (stats.exact ? "" : "+");
  const total = byId("graph-history-count");
  if (total) total.textContent = "Full History (" + totalLabel + " commits)";
  const note = byId("graph-history-note");
  if (note) {
    let text = "";
    if (source !== "sace" && state.git.loading && !state.git.commits.size) text = "Loading Git history…";
    else if (source !== "sace" && state.git.unavailable && !state.git.commits.size) {
      text = state.git.noGit ? "No Git history" : "Git log unavailable";
      if (source === "git") text += " · showing SACE";
    }
    note.textContent = text;
    note.hidden = !text;
  }
  const canLoad = stats.more || stats.failed;
  const range = byId("graph-history-range");
  if (range) {
    range.textContent = stats.loaded
      ? "Showing 1–" + fmtCount(stats.loaded) + " of " + totalLabel + (canLoad ? " ·" : " · start of history")
      : "No history yet";
  }
  for (const button of [byId<HTMLButtonElement>("graph-load-older"), feedMore]) {
    if (!button) continue;
    button.hidden = !canLoad;
    button.disabled = stats.loading;
    button.textContent = button === feedMore
      ? (stats.loading ? "Loading older commits…" : "Load older commits") : loadLabel(stats);
  }
}

function feedHistory(repo: RepoStatus): CommitEntry[] | undefined {
  if (!repo?.repo_id) return undefined;
  const { gitMode, sace, git } = historyCommits(repo);
  const list = gitMode ? git : sace.concat(git);
  return list.length ? list : undefined;
}

function feedFooter(): HTMLElement {
  if (!feedMore) {
    feedMore = html("button", "btn feed-load-older-btn", "Load older commits");
    feedMore.id = "feed-load-older-btn";
    feedMore.type = "button";
    feedMore.addEventListener("click", loadOlder);
  }
  let item = feedMore.parentElement;
  if (!item) {
    item = html("li", "feed-load-older");
    item.append(feedMore);
  }
  return item;
}

// The sidebar feed shows the same paged SACE + Git history as the graph, with a "load older" footer.
export function renderHistoryFeed(repo: RepoStatus | undefined): void {
  const target = repo ?? graphRepo;
  renderFeed(target, target ? feedHistory(target) : undefined, feedFooter());
  refreshHistoryUi();
}

function rerender(): void {
  refreshHistoryUi();
  if (!graphRepo) return;
  currentSignature = undefined;
  renderGraph(graphRepo);
  renderHistoryFeed(graphRepo);
}

function minimapKeyOffset(key: string, body: HTMLElement): number | undefined {
  switch (key) {
    case "Home": return 0;
    case "End": return body.scrollWidth - body.clientWidth;
    case "ArrowLeft": return body.scrollLeft - STEP_X;
    case "ArrowRight": return body.scrollLeft + STEP_X;
    default: return undefined;
  }
}

function wireControls(body: HTMLElement): void {
  if (wired) return;
  wired = true;
  const tooltip = byId("dag-tooltip");
  if (tooltip) {
    Object.assign(tooltip.style, {
      position: "fixed", zIndex: "10", pointerEvents: "none", maxWidth: "min(280px, calc(100vw - 16px))",
      padding: "8px 10px", border: "1px solid var(--sace-border-strong)",
      borderRadius: "var(--sace-radius-sm)", background: "var(--sace-bg-elevated)",
      color: "var(--sace-fg-primary)", font: "var(--sace-text-xs)/1.5 var(--sace-font-sans)",
      overflowWrap: "anywhere"
    });
  }
  buildHistoryBar();
  buildFooterPager();
  body.addEventListener("scroll", onBodyScroll, { passive: true });
  body.addEventListener("scrollend", onBodyScrollEnd, { passive: true });
  for (const type of ["wheel", "pointerdown", "touchstart", "keydown"]) {
    body.addEventListener(type, noteUserScrollIntent, { passive: true });
  }
  byId("graph-jump-latest")?.addEventListener("click", () => pinToLatest(true));
  byId("graph-branch-filter")?.addEventListener("input", () => renderGraph(graphRepo));
  for (const name of ["active", "all"] as const) {
    byId("graph-mode-" + name)?.addEventListener("click", () => {
      if (graphMode === name) return;
      graphMode = name;
      renderGraph(graphRepo);
    });
  }
  const track = byId("minimap-track");
  if (track) {
    track.style.touchAction = "none";
    const scrub = (event: PointerEvent): void => {
      const bounds = track.getBoundingClientRect();
      if (!bounds.width) return;
      const fraction = (event.clientX - bounds.left) / bounds.width;
      body.scrollLeft = fraction * body.scrollWidth - body.clientWidth / 2;
      applyUserScroll();
    };
    track.addEventListener("pointerdown", event => {
      if (event.button !== 0) return;
      track.setPointerCapture(event.pointerId);
      scrub(event);
    });
    track.addEventListener("pointermove", event => {
      if (track.hasPointerCapture(event.pointerId)) scrub(event);
    });
    track.addEventListener("keydown", event => {
      const offset = minimapKeyOffset(event.key, body);
      if (offset === undefined) return;
      event.preventDefault();
      body.scrollLeft = offset;
      applyUserScroll();
    });
    track.tabIndex = 0;
    track.setAttribute("aria-label", "Scrub commit history");
  }
  new ResizeObserver(() => renderGraph(graphRepo)).observe(body);
}

export function renderGraph(repo: RepoStatus | undefined): void {
  const body = byId("graph-scroll-body");
  if (!repo || !body) return;
  wireControls(body);
  const sameRepo = graphRepo && graphRepo.repo_id === repo.repo_id;
  if (!sameRepo) followLatest = true;
  const rightGap = body.scrollWidth - body.scrollLeft;
  const keepRight = anchorRight && sameRepo && !followLatest;
  anchorRight = false;
  graphRepo = repo;
  ensureHistory(repo);
  refreshHistoryUi();
  const query = byId<HTMLInputElement>("graph-branch-filter")?.value.trim().toLowerCase() ?? "";
  const signature = JSON.stringify([query, repo.repo_id, repo.branches, repo.recent_commits, repo.merged_branches,
    repo.git_sync?.tracking_ref, repo.git_sync?.ahead, repo.git_sync?.last_synced_git_sha,
    repo.last_commit?.commit_id, body.clientWidth, graphMode, source,
    showMerged, historyVersion, Math.floor(Date.now() / 60000)]);
  if (signature === currentSignature) {
    playVisibleEvents();
    return;
  }
  currentSignature = signature;
  const layout = buildLayout(repo, body.clientWidth, query);
  currentLayout = layout;
  const modes = [["active", "Active", layout.activeCount], ["all", "All", layout.allCount]] as const;
  for (const [name, label, total] of modes) {
    const button = byId("graph-mode-" + name);
    if (!button) continue;
    button.textContent = label + " " + total;
    button.setAttribute("aria-pressed", String(graphMode === name));
    button.classList.toggle("active", graphMode === name);
  }
  const branchButton = byId("branches-open-btn");
  if (branchButton && !layout.gitMode) branchButton.textContent = "Branches (" + layout.allCount + ")";
  renderRails(layout);
  renderMinimap(layout);
  const empty = byId("dag-empty");
  if (empty) empty.hidden = Boolean(layout.nodes.length);
  drawGraph(layout);
  if (!sameRepo) body.scrollTop = 0;
  if (followLatest) {
    pinToLatest();
    schedulePinToLatest();
    return;
  }
  if (keepRight) {
    guardProgrammaticScroll(150);
    body.scrollLeft = body.scrollWidth - rightGap;
  }
  syncScroll();
}

function drawGraph(layout: Layout, animations: ReadonlySet<string> = takeVisibleEvents(layout)): void {
  const ticks = renderAxis(layout);
  renderCanvas(svgById("graph-main-svg"), layout, ticks, true, animations);
  renderCanvas(svgById("graph-svg"), layout, ticks, false, animations);
}

function takeVisibleEvents(layout: Layout): Set<string> {
  const visible = new Set<string>();
  const repoId = graphRepo?.repo_id;
  const events = repoId === undefined ? undefined : pending.get(repoId);
  if (!repoId || !events) return visible;
  for (const id of events) {
    if (!layout.points.has(id)) continue;
    visible.add(id);
    events.delete(id);
  }
  if (!events.size) pending.delete(repoId);
  return visible;
}

function playVisibleEvents(): void {
  if (!currentLayout) return;
  const visible = takeVisibleEvents(currentLayout);
  if (visible.size) drawGraph(currentLayout, visible);
}

export function onLiveCommit(event: LiveCommitEvent | CommitEntry, repo: RepoStatus | undefined): void {
  if (!event?.commit_id) return;
  const repoId = event.repo_id ?? repo?.repo_id ?? graphRepo?.repo_id;
  if (!repoId) return;
  let events = pending.get(repoId);
  if (!events) {
    events = new Set();
    pending.set(repoId, events);
  }
  events.add(event.commit_id);
  const oldest = events.values().next().value;
  if (events.size > 128 && oldest !== undefined) events.delete(oldest);
  // The poll provides the authoritative parent list, including every parent of a merge.
  if (currentLayout && repoId === graphRepo?.repo_id) {
    playVisibleEvents();
    if (followLatest) schedulePinToLatest();
  }
}

