import { agentColor, authHeaders, byId, currentRepo, liveEventsByRepo, relTime } from "./core.js";
import type {
  CallerRef, ChangeCategory, CommitEntry, DiffEntry, DiffFile, DiffPayload, DiffSource, ImpactSummary, MoveInfo,
  RawDiffLine, RawRange, Refactors, RepoStatus, TopologyFile,
} from "./types.js";

type FilterKey = "all" | Exclude<ChangeCategory, "adapted">;

type DiffMode = "unified" | "split";

type Grouping = "file" | "impact";

type RowType = "add" | "del" | "ctx" | "gap";

type Highlight = [number, number];

type SymbolStatus = "added" | "deleted" | "modified";

/** A normalized diff row rendered by `renderLines`. */
interface DiffRow {
  type: RowType;
  text: string;
  old?: number | undefined;
  new?: number | undefined;
  count?: number | undefined;
  highlights: Highlight[];
}

/** What the drawer header shows: a SACE commit, a Git commit or a branch-vs-main diff. */
interface InspectorSubject {
  commit_id?: string;
  message?: string;
  parents?: string[];
  timestamp_ms?: number | undefined;
  agent_id?: string | undefined;
  agent?: string | undefined;
  host?: string;
  machine?: string;
  hostname?: string;
  branch?: string;
  branch_name?: string;
}

interface Fold {
  node: HTMLElement;
  body: HTMLElement;
  set: (open: boolean) => void;
  setLabel: (label: string | Node) => void;
}

interface RelocateCard {
  node: HTMLElement;
  add: (entry: DiffEntry, group: HTMLElement) => void;
}

type OutlineEntry = Pick<DiffEntry, "ui_cat" | "path" | "name" | "kind" | "move_info" | "move" | "move_kind" | "refactor_kind">;

const TAXONOMY: ReadonlyArray<readonly [ChangeCategory, string, string, string]> = [
  ["api", "PUBLIC API (EXTERNAL)", "Public API", "API"],
  ["contract", "INTERNAL CONTRACTS", "Internal Contract", "Contract"],
  ["moves", "MOVES & REFACTORS", "Moved", "Move"],
  ["adapted", "ADAPTED CALLERS", "Adapted caller", "Adapted"],
  ["logic", "LOGIC", "Logic", "Logic"],
  ["ui", "UI", "UI", "UI"],
  ["tests", "TESTS", "Test", "Test"],
  ["chores", "CHORES", "Chore", "import"],
];

const CAT_LABEL = new Map(TAXONOMY.map(([key, , label]) => [key, label]));

const CAT_SHORT = new Map(TAXONOMY.map(([key, , , short]) => [key, short]));

const FILTERS: ReadonlyArray<readonly [FilterKey, string]> = [
  ["all", "All"], ["api", "API"], ["contract", "Contract"], ["moves", "Moves"],
  ["logic", "Logic"], ["ui", "UI"], ["tests", "Tests"], ["chores", "Chores"],
];

const MOVE_LABEL: Readonly<Record<string, string>> = {
  file_relocated: "relocated", symbol_renamed: "renamed", extracted_helper: "extracted",
  inlined_helper: "inlined", scope_moved: "scope", pure_move: "moved", reordered: "reordered",
  moved_edited: "moved+edited",
};

let repo: RepoStatus | undefined;

let commits: CommitEntry[] = [];

let selected = "";

let entries: DiffEntry[] = [];

let refactors: Refactors = {};

let rowCache = new Map<object, DiffRow[]>();

let activeCard: { item: HTMLElement; card: HTMLElement } | null = null;

let filter: FilterKey = "all";

let diffMode: DiffMode = "unified";

let grouping: Grouping = "file";

let truncated = false;

let gitCommit: { repoId: string | undefined; sha: string } | null = null;

let inflight: AbortController | undefined;

let returnFocus: HTMLElement | null = null;

let loading = false;

// Fold bodies that `reveal` can open when the outline jumps to a card inside them.
const foldOpeners = new WeakMap<Element, () => void>();

function elem<K extends keyof HTMLElementTagNameMap>(
  tag: K, className: string, text?: string | number | null,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.className = className;
  if (text != null) node.textContent = String(text);
  return node;
}

function bind(id: string, handler: (() => void) | null): void {
  const control = byId(id);
  if (control) control.onclick = handler;
}

function list<T>(value: T[] | null | undefined): T[] {
  return Array.isArray(value) ? value : [];
}

function pluralize(count: number, word: string): string {
  return count + " " + word + (count === 1 ? "" : "s");
}

function messageParts(message: string | null | undefined, fallback = "No commit message"): [string, string] {
  const lines = (message || "").trim().split(/\r?\n/)
    .filter(line => !/^\s*co-authored-by:/i.test(line));
  const headline = lines.shift()?.trim() || fallback;
  return [headline, lines.join("\n").trim()];
}

function age(timestamp: number | null | undefined): string {
  return relTime(timestamp);
}

function branchFor(commit: InspectorSubject): string | undefined {
  const branches = repo?.branches || [];
  return commit.branch || commit.branch_name
    || branches.find(branch => branch.commit_id === commit.commit_id)?.name;
}

function pill(text: string, kind: string): HTMLElement {
  return elem("span", "pill " + kind, text);
}

function agentPill(commit: InspectorSubject): HTMLElement {
  const agent = commit.agent_id || commit.agent || "Unknown agent";
  const host = commit.host || commit.machine || commit.hostname;
  const badge = pill(host ? agent + " · " + host : agent, "pill-agent feed-agent");
  const swatch = elem("span", "agent-swatch");
  swatch.style.backgroundColor = agentColor(agent) || "var(--sace-accent-secondary)";
  Object.assign(swatch.style, { display: "inline-block", width: "0.55em", height: "0.55em",
    borderRadius: "50%", marginInlineEnd: "0.45em" });
  badge.prepend(swatch);
  return badge;
}

function feedRows(): HTMLElement[] {
  return Array.from(byId("feed")?.querySelectorAll<HTMLElement>(".feed-row") ?? []);
}

function focusFeedRow(commitId: string | undefined): void {
  feedRows().find(row => row.dataset.commitId === commitId)?.querySelector("button")
    ?.focus({ preventScroll: true });
}

function markFeed(): void {
  for (const row of feedRows()) {
    const active = row.dataset.commitId === selected;
    row.classList.toggle("selected", active);
    if (active) row.dataset.selected = "true";
    else delete row.dataset.selected;
  }
}

function isGitEntry(commit: CommitEntry): boolean {
  return commit.git === true || commit.kind === "git";
}

function feedBadges(commit: CommitEntry): HTMLElement[] {
  const badges: HTMLElement[] = [];
  if (isGitEntry(commit)) badges.push(elem("span", "feed-badge feed-badge-git", "Git"));
  const parents = (commit.parents || []).length;
  if (parents > 1 || commit.is_merge) {
    badges.push(elem("span", "feed-badge feed-badge-merge", "Merge · " + Math.max(2, parents) + "p"));
  }
  return badges;
}

function feedMeta(commit: CommitEntry): string {
  if (isGitEntry(commit)) {
    return [commit.files_changed != null ? commit.files_changed + " files" : "Git", age(commit.timestamp_ms)]
      .join(" · ");
  }
  const changed = commit.changed_symbols ?? commit.symbol_count ?? 0;
  return changed + (changed === 1 ? " symbol · " : " symbols · ") + age(commit.timestamp_ms);
}

function feedRow(commit: CommitEntry): HTMLElement {
  const row = elem("li", "feed-row");
  row.dataset.commitId = commit.commit_id;
  if (isGitEntry(commit)) row.dataset.git = "true";
  const button = elem("button", "feed-open");
  button.type = "button";
  Object.assign(button.style, { display: "block", width: "100%", border: "0", padding: "0",
    background: "transparent", color: "inherit", font: "inherit", textAlign: "start", cursor: "pointer" });
  const top = elem("span", "feed-top");
  top.append(agentPill(commit), elem("span", "feed-sha mono", commit.commit_id.slice(0, 8)), ...feedBadges(commit),
    elem("span", "feed-meta", feedMeta(commit)));
  const message = elem("span", "feed-bottom");
  const branch = branchFor(commit);
  if (branch) message.append(pill(branch, "pill-branch feed-branch"));
  const [headline] = messageParts(commit.message);
  const title = elem("span", "feed-msg", headline);
  title.title = headline;
  message.append(title);
  button.append(top, message);
  button.onclick = () => openEntry(commit);
  row.append(button);
  return row;
}

/**
 * Renders the sidebar commit feed. `history` is the paged SACE + Git history for `target`; live SSE
 * commits are merged on top. `footer` (the "load older" control) is kept as the last list item.
 */
export function renderFeed(target: RepoStatus | undefined, history?: CommitEntry[], footer?: HTMLElement): void {
  const feed = byId("feed");
  if (!feed) return;
  if (selected && repo?.repo_id !== target?.repo_id) closeInspector();
  repo = target;
  const live = (repo && liveEventsByRepo.get(repo.repo_id)) || [];
  const merged = new Map<string, CommitEntry>();
  for (const commit of [...live, ...(history || repo?.recent_commits || repo?.commits || [])]) {
    merged.set(commit.commit_id, { ...merged.get(commit.commit_id), ...commit });
  }
  commits = Array.from(merged.values()).sort((a, b) => (b.timestamp_ms || 0) - (a.timestamp_ms || 0));
  const empty = byId("feed-empty");
  if (empty) empty.hidden = commits.length > 0;
  const count = byId("feed-count");
  if (count) count.textContent = String(commits.length);
  const fragment = document.createDocumentFragment();
  for (const commit of commits) fragment.append(feedRow(commit));
  if (footer) fragment.append(footer);
  const active = document.activeElement;
  const focusId = active && feed.contains(active)
    ? active.closest<HTMLElement>(".feed-row")?.dataset.commitId : undefined;
  feed.replaceChildren(fragment);
  if (focusId) focusFeedRow(focusId);
  markFeed();
  updateStepper();
}

/* ---------- Change taxonomy ---------- */

function idOf(item: CallerRef | null | undefined): string {
  if (typeof item === "string") return item;
  return item?.symbol_id || item?.id || item?.name || "";
}

function nameOf(item: CallerRef | DiffEntry | OutlineEntry | null | undefined, fallback = "Imports"): string {
  if (typeof item === "string") return item;
  if (!item) return fallback;
  if ("display_name" in item || "symbol_id" in item || "id" in item) {
    return item.name || item.display_name || item.symbol_id || item.id || fallback;
  }
  return item.name || fallback;
}

function moveInfo(entry: OutlineEntry | null | undefined): MoveInfo {
  return entry?.move_info || entry?.move || {};
}

function moveKindOf(entry: OutlineEntry | null | undefined): string {
  return String(moveInfo(entry).kind || entry?.move_kind || entry?.refactor_kind || "");
}

function fromPath(entry: DiffEntry): string {
  const info = moveInfo(entry);
  return info.from_path || info.old_path || info.from_container || info.from || entry.old_path || "";
}

function toPath(entry: DiffEntry): string {
  const info = moveInfo(entry);
  return info.to_path || info.new_path || info.to_container || info.to || entry.path || "";
}

function isPublic(entry: DiffEntry): boolean {
  const visibility = String(entry.visibility || entry.new_visibility || "").toLowerCase();
  const signature = String(entry.new_signature || entry.old_signature || "");
  return entry.public_api === true || entry.is_public === true || /^(pub|public|export)$/.test(visibility)
    || /^\s*(export\s|pub\s|public\s)/.test(signature);
}

function classify(entry: DiffEntry, adapted: ReadonlySet<string>): ChangeCategory {
  const value = String(entry.category || entry.change_category || "").toLowerCase();
  const path = entry.path || "";
  if (/public|external/.test(value)) return "api";
  if (/internal/.test(value)) return "contract";
  if (/contract|api/.test(value)) return isPublic(entry) ? "api" : "contract";
  if (/test|verif|spec/.test(value)) return "tests";
  if (/chore|import|boilerplate|config|deps|format/.test(value)
      || ["imports", "import", "use"].includes(entry.kind ?? "") || (!entry.kind && !entry.name)) return "chores";
  if (/^ui$|view|style|component|markup|css|html/.test(value)) return "ui";
  if (/move|refactor|rename/.test(value) || moveKindOf(entry)) return "moves";
  if (adapted.has(entry.symbol_id ?? "") || adapted.has(entry.name ?? "") || /adapt|caller/.test(value)) return "adapted";
  if (!value && entry.contract_changed) return isPublic(entry) ? "api" : "contract";
  if (value === "logic") return "logic";
  if (!value && (/(^|[/_.-])(tests?|spec|benches|verification)([/_.-]|$)/i.test(path)
      || /^test_/.test(entry.name || ""))) return "tests";
  if (/\.(css|scss|html|tsx|jsx|vue|svelte)$|(^|\/)(ui|ui_v3|components|views|styles)\/|_(css|html|js)\.rs$/i
      .test(path)) return "ui";
  return "logic";
}

function category(entry: OutlineEntry): ChangeCategory {
  return entry.ui_cat || "logic";
}

function filterKey(cat: ChangeCategory): FilterKey {
  return cat === "adapted" ? "contract" : cat;
}

function statusFor(entry: DiffEntry): SymbolStatus {
  if (entry.status === "created" || entry.status === "added") return "added";
  if (entry.status === "deleted" || entry.status === "removed") return "deleted";
  return "modified";
}

function fileEntries(files: DiffFile[] | undefined): DiffEntry[] {
  return list(files).flatMap((file): DiffEntry[] => {
    const path = file.path || file.new_path || file.old_path || "";
    const symbols = list(file.symbols);
    if (symbols.length) return symbols.map(symbol => ({ path, ...symbol }));
    const oldPath = file.old_path || file.previous_path;
    const relocated = oldPath && oldPath !== path;
    const entry: DiffEntry = {
      kind: "file", name: path.split("/").pop() || path, path,
    };
    if (file.status !== undefined) entry.status = file.status;
    if (file.category !== undefined) entry.category = file.category;
    const lines = file.diff_lines || file.lines;
    if (lines) entry.diff_lines = lines;
    const diff = file.patch || file.diff;
    if (diff !== undefined) entry.diff = diff;
    if (file.old_source !== undefined) entry.old_source = file.old_source;
    if (file.new_source !== undefined) entry.new_source = file.new_source;
    if (oldPath) entry.old_path = oldPath;
    const move = file.move_info || (relocated ? { kind: "file_relocated", from_path: oldPath, to_path: path } : undefined);
    if (move) entry.move_info = move;
    return [entry];
  });
}

// A paired cross-file move is a removed row plus an added row whose `move_info` point at each
// other: keep the target-side row (it renders `from_path → to_path`), hide the tombstone.
function collapseMovePairs(all: DiffEntry[]): DiffEntry[] {
  const bySymbol = new Map(all.filter(entry => entry.symbol_id).map(entry => [entry.symbol_id, entry]));
  return all.filter(entry => {
    const partnerId = moveInfo(entry).related_symbol_id;
    if (!partnerId || statusFor(entry) !== "deleted") return true;
    const partner = bySymbol.get(partnerId);
    if (!partner || partner === entry || statusFor(partner) === "deleted") return true;
    if (moveInfo(partner).related_symbol_id !== entry.symbol_id) return true;
    partner.paired_symbol_id ||= entry.symbol_id;
    return false;
  });
}

function prepare(data: DiffPayload): DiffEntry[] {
  let symbols = data.changes || data.symbols;
  if (!list(symbols).length && list(data.files).length) symbols = fileEntries(data.files);
  const imports = list(data.imports).map((item): DiffEntry => ({ kind: "imports", category: "chore", ...item }));
  const all = [...list(symbols), ...imports];
  const adapted = new Set<string>();
  for (const entry of all) {
    for (const caller of list(entry.adapted_callers)) {
      const keys = typeof caller === "string" ? [caller] : [caller?.symbol_id, caller?.id, caller?.name];
      for (const key of keys) {
        if (key) adapted.add(key);
      }
    }
  }
  const shown = collapseMovePairs(all);
  for (const entry of shown) entry.ui_cat = classify(entry, adapted);
  return shown;
}

/* ---------- Diff lines ---------- */

function lineKind(value: string | undefined): RowType {
  const kind = String(value || "").toLowerCase();
  if (/^(add|insert|plus|new|\+)/.test(kind)) return "add";
  if (/^(del|remove|minus|old|-)/.test(kind)) return "del";
  if (/^(gap|skip|fold|hunk|sep)/.test(kind)) return "gap";
  return "ctx";
}

function ranges(value: RawRange[] | undefined): Highlight[] {
  return list(value).map((range): [number | undefined, number | undefined] =>
    Array.isArray(range) ? [range[0], range[1]] : [range?.start, range?.end])
    .filter((pair): pair is Highlight => {
      const [start, end] = pair;
      return Number.isFinite(start) && Number.isFinite(end) && (end ?? 0) > (start ?? 0);
    });
}

function normLine(line: RawDiffLine): DiffRow {
  if (typeof line === "string") {
    const sign = line[0];
    const type = sign === "+" ? "add" : sign === "-" ? "del" : "ctx";
    return { type, text: type === "ctx" && sign !== " " ? line : line.slice(1), highlights: [] };
  }
  return {
    type: lineKind(line?.type || line?.kind || line?.op || line?.tag),
    text: String(line?.text ?? line?.content ?? line?.line ?? ""),
    old: line?.old ?? line?.old_line ?? line?.old_no ?? line?.old_lineno,
    new: line?.new ?? line?.new_line ?? line?.new_no ?? line?.new_lineno,
    count: line?.count ?? line?.skipped ?? line?.lines,
    highlights: ranges(line?.highlights || line?.hl),
  };
}

function parseDiff(diff: string): DiffRow[] {
  const rows: DiffRow[] = [];
  let oldLine = 0;
  let newLine = 0;
  let inHunk = false;
  for (const line of diff.replace(/\r?\n$/, "").split(/\r?\n/)) {
    const hunk = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(line);
    if (hunk) {
      const nextOld = Number(hunk[1]);
      const nextNew = Number(hunk[2]);
      if (inHunk || nextOld > 1 || nextNew > 1) rows.push({ type: "gap", text: "", highlights: [] });
      oldLine = nextOld;
      newLine = nextNew;
      inHunk = true;
    } else if (inHunk) {
      switch (line[0]) {
        case " ": rows.push({ type: "ctx", old: oldLine++, new: newLine++, text: line.slice(1), highlights: [] }); break;
        case "-": rows.push({ type: "del", old: oldLine++, text: line.slice(1), highlights: [] }); break;
        case "+": rows.push({ type: "add", new: newLine++, text: line.slice(1), highlights: [] }); break;
        default: break;
      }
    }
  }
  return rows;
}

function splitLines(source: string | undefined): string[] {
  return typeof source === "string" && source ? source.replace(/\r?\n$/, "").split(/\r?\n/) : [];
}

function trimContext(rows: DiffRow[], keep: number): DiffRow[] {
  const changed = rows.map(row => row.type === "add" || row.type === "del");
  if (!changed.includes(true)) return rows;
  const visible = rows.map((row, index) => row.type !== "ctx"
    || changed.slice(Math.max(0, index - keep), index + keep + 1).includes(true));
  const out: DiffRow[] = [];
  let skipped = 0;
  rows.forEach((row, index) => {
    if (visible[index]) {
      if (skipped) out.push({ type: "gap", count: skipped, text: "", highlights: [] });
      skipped = 0;
      out.push(row);
    } else skipped++;
  });
  if (skipped) out.push({ type: "gap", count: skipped, text: "", highlights: [] });
  return out;
}

function lcsRows(before: string | undefined, after: string | undefined): DiffRow[] {
  const a = splitLines(before);
  const b = splitLines(after);
  if (!a.length && !b.length) return [];
  const ops: Array<[RowType, number | null, number | null]> = [];
  let start = 0;
  while (start < a.length && start < b.length && a[start] === b[start]) start++;
  let endA = a.length;
  let endB = b.length;
  while (endA > start && endB > start && a[endA - 1] === b[endB - 1]) { endA--; endB--; }
  for (let index = 0; index < start; index++) ops.push(["ctx", index, index]);
  const midA = a.slice(start, endA);
  const midB = b.slice(start, endB);
  const n = midA.length;
  const m = midB.length;
  if (n && m && n * m <= 250000) {
    const dp = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
    const at = (i: number, j: number): number => dp[i]?.[j] ?? 0;
    for (let i = n - 1; i >= 0; i--) {
      const rowI = dp[i];
      if (!rowI) continue;
      for (let j = m - 1; j >= 0; j--) {
        rowI[j] = midA[i] === midB[j] ? at(i + 1, j + 1) + 1 : Math.max(at(i + 1, j), at(i, j + 1));
      }
    }
    let i = 0;
    let j = 0;
    while (i < n && j < m) {
      if (midA[i] === midB[j]) ops.push(["ctx", start + i++, start + j++]);
      else if (at(i + 1, j) >= at(i, j + 1)) ops.push(["del", start + i++, null]);
      else ops.push(["add", null, start + j++]);
    }
    while (i < n) ops.push(["del", start + i++, null]);
    while (j < m) ops.push(["add", null, start + j++]);
  } else {
    for (let i = 0; i < n; i++) ops.push(["del", start + i, null]);
    for (let j = 0; j < m; j++) ops.push(["add", null, start + j]);
  }
  for (let k = 0; endA + k < a.length; k++) ops.push(["ctx", endA + k, endB + k]);
  const rows = ops.map(([type, i, j]): DiffRow => ({
    type, old: i == null ? undefined : i + 1, new: j == null ? undefined : j + 1,
    text: (i == null ? b[j ?? -1] : a[i]) ?? "", highlights: [],
  }));
  return trimContext(rows, 3);
}

function tokenRanges(before: string, after: string): [Highlight[], Highlight[]] {
  const ta = before.match(/\w+|\s+|[^\w\s]/g) || [];
  const tb = after.match(/\w+|\s+|[^\w\s]/g) || [];
  let prefix = 0;
  while (prefix < ta.length && prefix < tb.length && ta[prefix] === tb[prefix]) prefix++;
  let suffix = 0;
  while (suffix < ta.length - prefix && suffix < tb.length - prefix
      && ta[ta.length - 1 - suffix] === tb[tb.length - 1 - suffix]) suffix++;
  const shared = ta.slice(0, prefix).join("") + ta.slice(ta.length - suffix).join("");
  if (!shared.trim()) return [[], []];
  const span = (text: string, tokens: string[]): Highlight[] => {
    const head = tokens.slice(0, prefix).join("").length;
    const tail = text.length - tokens.slice(tokens.length - suffix).join("").length;
    return tail > head ? [[head, tail]] : [];
  };
  return [span(before, ta), span(after, tb)];
}

function withHighlights(rows: DiffRow[]): DiffRow[] {
  for (let index = 0; index < rows.length;) {
    if (rows[index]?.type !== "del") { index++; continue; }
    const removed: DiffRow[] = [];
    const added: DiffRow[] = [];
    for (let row = rows[index]; row?.type === "del"; row = rows[++index]) removed.push(row);
    for (let row = rows[index]; row?.type === "add"; row = rows[++index]) added.push(row);
    for (let pair = 0; pair < Math.min(removed.length, added.length); pair++) {
      const left = removed[pair];
      const right = added[pair];
      if (!left || !right || left.highlights.length || right.highlights.length) continue;
      [left.highlights, right.highlights] = tokenRanges(left.text, right.text);
    }
  }
  return rows;
}

function rowsFor(item: DiffSource | null | undefined): DiffRow[] {
  if (!item || typeof item !== "object") return [];
  const cached = rowCache.get(item);
  if (cached) return cached;
  let rows: DiffRow[];
  const raw = item.diff_lines || item.lines;
  if (raw && raw.length) rows = raw.map(normLine);
  else if (typeof item.diff === "string" && item.diff) rows = parseDiff(item.diff);
  else rows = lcsRows(item.old_source ?? item.before, item.new_source ?? item.after);
  rows = withHighlights(rows);
  rowCache.set(item, rows);
  return rows;
}

function stats(rows: readonly DiffRow[]): { add: number; del: number } {
  let add = 0;
  let del = 0;
  for (const row of rows) {
    if (row.type === "add") add++;
    if (row.type === "del") del++;
  }
  return { add, del };
}

function gutter(number: number | undefined, side: "old" | "new"): HTMLElement {
  const cell = elem("td", "diff-ln-" + side, number);
  cell.setAttribute("aria-hidden", "true");
  return cell;
}

function marked(text: string, marks: readonly Highlight[], kind: string): HTMLElement {
  const code = elem("code", "");
  let cursor = 0;
  for (const [start, end] of [...marks].sort((x, y) => x[0] - y[0])) {
    const from = Math.max(cursor, Math.min(start, text.length));
    const to = Math.min(end, text.length);
    if (to <= from) continue;
    if (from > cursor) code.append(text.slice(cursor, from));
    code.append(elem("mark", "tok tok-" + kind, text.slice(from, to)));
    cursor = to;
  }
  if (cursor < text.length) code.append(text.slice(cursor));
  return code;
}

function lineCode(row: DiffRow | undefined): HTMLElement {
  if (!row) return elem("td", "diff-line-code dl-empty");
  const cell = elem("td", "diff-line-code dl-" + row.type);
  const sign = row.type === "add" ? "+" : row.type === "del" ? "−" : " ";
  const code = marked(row.text, row.highlights || [], row.type);
  code.prepend(elem("span", "dl-sign", sign));
  cell.append(code);
  return cell;
}

function gapText(row: DiffRow): string {
  return row.text || (row.count ? "⋯ " + pluralize(row.count, "unchanged line") + " ⋯" : "⋯");
}

function renderLines(rows: readonly DiffRow[]): HTMLElement {
  if (!rows.length) return elem("p", "diff-note", "No line changes.");
  const table = elem("table", "diff-table diff-" + diffMode);
  table.setAttribute("aria-label", diffMode === "split" ? "Split code diff" : "Unified code diff");
  const body = elem("tbody", "");
  table.append(body);
  for (let index = 0; index < rows.length;) {
    const row = rows[index++];
    if (!row) break;
    if (row.type === "gap") {
      const line = elem("tr", "dl-gap-row");
      const cell = elem("td", "diff-line-code dl-gap", gapText(row));
      cell.colSpan = diffMode === "split" ? 4 : 3;
      line.append(cell);
      body.append(line);
    } else if (diffMode === "unified") {
      const line = elem("tr", "dl-row-" + row.type);
      line.append(gutter(row.old, "old"), gutter(row.new, "new"), lineCode(row));
      body.append(line);
    } else if (row.type === "ctx") {
      const line = elem("tr", "dl-row-ctx");
      line.append(gutter(row.old, "old"), lineCode(row), gutter(row.new, "new"), lineCode(row));
      body.append(line);
    } else {
      const removed: DiffRow[] = [];
      const added: DiffRow[] = [];
      let change: DiffRow | undefined = row;
      while (change?.type === "del" || change?.type === "add") {
        (change.type === "del" ? removed : added).push(change);
        change = rows[index++];
      }
      if (change) index--;
      for (let pair = 0; pair < Math.max(removed.length, added.length); pair++) {
        const left = removed[pair];
        const right = added[pair];
        const line = elem("tr", "dl-row-change");
        line.append(gutter(left?.old, "old"), lineCode(left), gutter(right?.new, "new"), lineCode(right));
        body.append(line);
      }
    }
  }
  return table;
}

/* ---------- Building blocks ---------- */

function catPill(text: string, cat: string, className = ""): HTMLElement {
  const badge = elem("span", "cat-pill " + className, text);
  badge.dataset.cat = cat;
  return badge;
}

function fold(className: string, label: string | Node, hints: readonly [string, string] = ["Expand", "Collapse"], open = false): Fold {
  const node = elem("div", "fold " + className);
  const toggle = elem("button", "fold-toggle");
  toggle.type = "button";
  const caret = elem("span", "fold-caret");
  const text = elem("span", "fold-label");
  const hint = elem("span", "fold-hint");
  toggle.append(caret, text, hint);
  const body = elem("div", "fold-body");
  const set = (value: boolean): void => {
    body.hidden = !value;
    caret.textContent = value ? "▾" : "▸";
    hint.textContent = value ? hints[1] : hints[0];
    toggle.setAttribute("aria-expanded", String(value));
  };
  const setLabel = (value: string | Node): void => {
    if (typeof value === "string") text.textContent = value;
    else text.replaceChildren(value);
  };
  toggle.onclick = () => set(Boolean(body.hidden));
  foldOpeners.set(body, () => set(true));
  setLabel(label);
  set(open);
  node.append(toggle, body);
  return { node, body, set, setLabel };
}

const CONFIG_KINDS = new Set(["key", "section", "table"]);

const KIND_NAMES = new Map([
  ["fn", "function"], ["function", "function"], ["method", "method"], ["struct", "struct"],
  ["enum", "enum"], ["trait", "trait"], ["impl", "impl"], ["const", "const"], ["class", "class"],
  ["interface", "interface"], ["type", "type"], ["mod", "module"], ["module", "module"],
  ["file", "file"], ["document", "document"],
]);

// Human-friendly kind badge: config keys read as the thing they are (a CI job, a TOML table,
// a YAML/JSON section) instead of the adapter's generic `key`.
function humanKindLabel(kind: string | undefined, path: string | undefined): string {
  const value = String(kind || "").toLowerCase();
  const file = String(path || "");
  if (CONFIG_KINDS.has(value)) {
    if (/(^|\/)\.github\/workflows\//.test(file)) return "job";
    if (/\.toml$/i.test(file)) return "table";
    return "section";
  }
  return KIND_NAMES.get(value) || value.replace(/_/g, " ");
}

function kindLabel(entry: DiffEntry): string {
  if (!entry.kind) return "imports";
  return humanKindLabel(entry.kind, entry.path) || "imports";
}

// Config, data and prose files are made of sections, not code.
function isSectionFile(entry: DiffEntry): boolean {
  const kind = String(entry?.kind || "").toLowerCase();
  return CONFIG_KINDS.has(kind) || kind === "document"
    || /\.(ya?ml|toml|json5?|jsonc|ini|cfg|conf|md|mdx|markdown|rst|adoc|txt)$/i.test(String(entry?.path || ""));
}

function pathFlow(from: string | undefined, to: string | undefined, className = "path-move"): HTMLElement {
  const flow = elem("span", className);
  flow.append(elem("code", "", from || "—"), elem("span", "flow-arrow", "→"), elem("code", "", to || "—"));
  return flow;
}

function signatureBox(entry: DiffEntry): HTMLElement {
  const before = String(entry.old_signature);
  const after = String(entry.new_signature);
  const [left, right] = tokenRanges(before, after);
  const box = elem("div", "sig-diff");
  box.dataset.cat = category(entry) === "api" ? "api" : "contract";
  box.append(elem("div", "sym-impact-label", "CONTRACT SIGNATURE DIFF"));
  const sides = [["−", before, left, "del"], ["+", after, right, "add"]] as const;
  for (const [sign, text, marks, kind] of sides) {
    const line = elem("div", "sig-line");
    line.dataset.kind = kind;
    line.append(elem("span", "dl-sign", sign), marked(text, marks, kind));
    box.append(line);
  }
  return box;
}

function callerRows(caller: CallerRef): DiffRow[] {
  const source: DiffCallerSource = typeof caller === "object" && caller ? caller : { name: caller };
  let rows = rowsFor(source);
  if (!rows.length) {
    const key = idOf(source);
    const match = entries.find(entry => entry.symbol_id === key || entry.name === key);
    rows = match ? rowsFor(match) : [];
  }
  return rows.length ? trimContext(rows, 1) : rows;
}

type DiffCallerSource = Exclude<CallerRef, string>;

function callerPath(caller: CallerRef): string | undefined {
  return typeof caller === "object" && caller ? caller.path : undefined;
}

function callerList(callers: readonly CallerRef[], container: HTMLElement): void {
  callers.forEach((caller, index) => {
    const item = elem("div", "caller-item");
    const name = nameOf(caller, "caller");
    const label = elem("span", "caller-name");
    label.append(elem("code", "", name));
    const path = callerPath(caller);
    if (path) label.append(elem("span", "caller-path", path));
    const section = fold("caller-fold", label, ["", ""], index === 0);
    const rows = callerRows(caller);
    section.body.append(rows.length ? renderLines(rows) : elem("p", "diff-note", "Call site updated in this commit."));
    item.append(section.node);
    container.append(item);
  });
}

function callerImpact(entry: DiffEntry): HTMLElement | null {
  const adapted = list(entry.adapted_callers);
  const untouched = list(entry.unchanged_callers || entry.untouched_callers);
  const legacy = adapted.length || untouched.length ? [] : list(entry.callers);
  if (!adapted.length && !untouched.length && !legacy.length) return null;
  const box = elem("div", "caller-impact");
  box.append(elem("div", "sym-impact-label", "CALLER IMPACT"));
  if (adapted.length) {
    const column = elem("div", "caller-col caller-adapted");
    column.dataset.cat = "adapted";
    column.append(elem("div", "caller-col-head", "✓ " + adapted.length + " Adapted in commit"));
    callerList(adapted, column);
    box.append(column);
  }
  if (untouched.length || legacy.length) {
    const column = elem("div", "caller-col caller-untouched sym-callers");
    column.dataset.cat = "untouched";
    const total = legacy.length ? entry.caller_count ?? legacy.length : untouched.length;
    column.append(elem("div", "caller-col-head", legacy.length ? "CALLERS (" + total + ")" : total + " Untouched"));
    const chips = elem("div", "caller-chips");
    for (const caller of untouched.length ? untouched : legacy) {
      const chip = pill(nameOf(caller, "caller"), "caller-chip");
      const path = callerPath(caller);
      if (path) chip.title = path;
      chips.append(chip);
    }
    column.append(chips);
    box.append(column);
  }
  return box;
}

function moveDetails(entry: DiffEntry): HTMLElement | null {
  const kind = moveKindOf(entry);
  const info = moveInfo(entry);
  const box = elem("div", "move-detail");
  box.dataset.cat = kind === "moved_edited" ? "contract" : "moves";
  if (kind === "moved_edited" || kind === "file_relocated") {
    box.append(pathFlow(fromPath(entry), toPath(entry)));
  } else if (kind === "symbol_renamed") {
    const badge = elem("span", "rename-badge");
    badge.append(elem("code", "", info.old_name || info.from_name || info.from || "?"),
      elem("span", "flow-arrow", "→"), elem("code", "", info.new_name || info.to_name || nameOf(entry)));
    box.append(badge);
    const callers = list(entry.adapted_callers);
    if (callers.length) {
      const section = fold("rename-callers", "✓ " + pluralize(callers.length, "caller") + " updated", ["Show", "Hide"]);
      callerList(callers, section.body);
      box.append(section.node);
    }
  } else if (kind === "extracted_helper" || kind === "inlined_helper") {
    const rows = stats(rowsFor(entry));
    const removed = info.lines_removed ?? info.removed ?? info.caller_delta ?? rows.del;
    const added = info.lines_added ?? info.added ?? info.helper_delta ?? rows.add;
    const caller = info.caller || info.source_symbol || info.from_symbol || "caller";
    const helper = info.helper || info.target_symbol || info.to_symbol || nameOf(entry);
    const extract = kind === "extracted_helper";
    const flow = elem("span", "extract-flow");
    flow.append(elem("code", "", "fn " + (extract ? caller : helper)), elem("span", "delta-del", "(−" + Math.abs(removed) + ")"),
      elem("span", "flow-arrow", extract ? "──extract──▶" : "──inline──▶"),
      elem("code", "", "fn " + (extract ? helper : caller)), elem("span", "delta-add", "(+" + Math.abs(added) + ")"));
    const net = Math.abs(added) - Math.abs(removed);
    box.append(flow, elem("span", "net-delta", "net " + (net > 0 ? "+" : net < 0 ? "−" : "±") + Math.abs(net)));
  } else if (kind === "scope_moved") {
    const scope = elem("span", "scope-pill");
    scope.append(elem("span", "", (info.from_scope || info.old_scope || "free fn") + " → "
      + (info.to_scope || info.new_scope || "?")));
    const fromVis = info.from_visibility || info.old_visibility;
    const toVis = info.to_visibility || info.new_visibility;
    if (fromVis || toVis) scope.append(elem("span", "", " · " + (fromVis || "private") + " → " + (toVis || "private")));
    box.append(scope);
  } else return null;
  return box;
}

function symbolBlock(entry: DiffEntry, showPath: boolean): HTMLElement {
  const cat = category(entry);
  const kind = moveKindOf(entry);
  const card = elem("article", "sym-card sym-block");
  card.dataset.cat = cat;
  const head = elem("header", "sym-head");
  head.append(pill(kindLabel(entry), "sym-kind"), elem("strong", "sym-name mono", nameOf(entry)));
  if (showPath) head.append(elem("span", "sym-path", entry.path || "—"));
  head.append(elem("span", "sym-head-spacer"));
  const addBadge = (label: string, status: string, tone: string): void => {
    const badge = elem("span", "sym-badge", label);
    badge.dataset.status = status;
    badge.dataset.cat = tone;
    head.append(badge);
  };
  if (kind === "moved_edited") addBadge("MOVED + EDITED", "moved-edited", "contract");
  else if (kind) addBadge(MOVE_LABEL[kind] || kind.replace(/_/g, " "), "move", "moves");
  addBadge(CAT_LABEL.get(cat) || cat, cat, cat);
  const status = statusFor(entry);
  addBadge(status === "added" ? "Added" : status === "deleted" ? "Deleted" : "Modified", status, status);
  card.append(head);
  const move = moveDetails(entry);
  if (move) card.append(move);
  const impact = elem("div", "sym-impact");
  if (entry.old_signature && entry.new_signature && entry.old_signature !== entry.new_signature) {
    impact.append(signatureBox(entry));
  }
  if ((cat === "api" || cat === "contract") && kind !== "symbol_renamed") {
    const callers = callerImpact(entry);
    if (callers) impact.append(callers);
  }
  if (impact.childElementCount) card.append(impact);
  let rows = rowsFor(entry);
  const changed = rows.some(row => row.type === "add" || row.type === "del");
  if (kind === "moved_edited") rows = trimContext(rows, 2);
  if (kind === "scope_moved") rows = changed ? trimContext(rows, 1) : [];
  if (rows.length) {
    const body = elem("div", "sym-body");
    body.append(renderLines(rows));
    card.append(body);
  }
  return card;
}

function moveRow(entry: DiffEntry): HTMLElement {
  const row = elem("div", "move-row");
  row.dataset.cat = category(entry);
  row.append(pill(kindLabel(entry), "sym-kind"), elem("strong", "sym-name mono", nameOf(entry)));
  const info = moveInfo(entry);
  const kind = moveKindOf(entry);
  if (kind === "pure_move") row.append(pathFlow(fromPath(entry), toPath(entry)));
  if (kind === "reordered") {
    const before = info.old_rank ?? info.from_rank;
    const after = info.new_rank ?? info.to_rank;
    row.append(elem("span", "move-meta", before != null && after != null
      ? "rank " + before + " → " + after : "order_rank changed"));
  }
  if (kind === "file_relocated") row.append(elem("span", "move-meta", "✓ identical body"));
  return row;
}

function bodyEdits(entry: DiffEntry): number {
  const edits = moveInfo(entry).body_edits;
  if (typeof edits === "number" && Number.isFinite(edits)) return edits;
  const counts = stats(rowsFor(entry));
  return counts.add + counts.del;
}

function relocateCard(from: string, to: string): RelocateCard {
  const section = fold("move-fold relocate-card", "", ["Symbols", "Hide"]);
  let symbols = 0;
  let edits = 0;
  const relabel = (): void => {
    const label = elem("span", "relocate-label");
    label.append(pathFlow(from, to), elem("span", "move-meta", " · " + (edits ? "~" + edits + " body edits"
      : "✓ 0 body edits") + " · " + pluralize(symbols, "symbol")));
    section.setLabel(label);
  };
  relabel();
  return {
    node: section.node,
    add(entry, group) {
      symbols++;
      const changes = bodyEdits(entry);
      edits += changes;
      const target = changes ? symbolBlock(entry, false) : moveRow(entry);
      section.body.append(target);
      addOutline(group, entry, target);
      relabel();
    },
  };
}

/* ---------- Outline ---------- */

function setActive(item: HTMLElement, card: HTMLElement): void {
  if (activeCard) {
    activeCard.item.classList.remove("active");
    activeCard.item.removeAttribute("aria-current");
    activeCard.card.classList.remove("active");
  }
  item.classList.add("active");
  item.setAttribute("aria-current", "true");
  card.classList.add("active");
  activeCard = { item, card };
}

function reveal(target: HTMLElement, stage: HTMLElement): void {
  for (let node: HTMLElement | null = target; node && node !== stage; node = node.parentElement) {
    if (node.classList.contains("fold-body") && node.hidden) foldOpeners.get(node)?.();
  }
}

function focusTarget(item: HTMLElement, target: HTMLElement): void {
  const stage = byId("diff-stage");
  if (!stage) return;
  reveal(target, stage);
  setActive(item, target);
  const top = target.getBoundingClientRect().top - stage.getBoundingClientRect().top;
  const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  stage.scrollTo({ top: stage.scrollTop + top - 8, behavior: reduced ? "auto" : "smooth" });
}

function addOutline(group: HTMLElement, entry: OutlineEntry, target: HTMLElement, label?: string): HTMLElement {
  const item = elem("button", "outline-item");
  item.type = "button";
  item.dataset.cat = category(entry);
  item.title = entry.path || "";
  item.append(elem("span", "outline-dot"), elem("span", "outline-name", label || nameOf(entry)));
  const kind = moveKindOf(entry);
  if (kind) item.append(elem("span", "outline-tag", MOVE_LABEL[kind] || kind));
  item.onclick = () => focusTarget(item, target);
  group.append(item);
  return item;
}

/* ---------- Stage rendering ---------- */

function renderMembers(members: readonly DiffEntry[], container: HTMLElement, group: HTMLElement, inFile: boolean): void {
  const relocations = new Map<string, RelocateCard>();
  let reorder: Fold | null = null;
  let reordered = 0;
  let lastBlock = false;
  const gapLabel = members.some(isSectionFile)
    ? "⋯ unchanged sections in file ⋯" : "⋯ unchanged code in file ⋯";
  const place = (node: HTMLElement): void => {
    const block = node.classList.contains("sym-card");
    if (inFile && block && lastBlock) container.append(elem("div", "unchanged-divider", gapLabel));
    container.append(node);
    lastBlock = block;
  };
  for (let index = 0; index < members.length; index++) {
    const entry = members[index];
    if (!entry) continue;
    const kind = moveKindOf(entry);
    if (kind === "pure_move") {
      const run = [entry];
      for (let next = members[index + 1]; next && moveKindOf(next) === "pure_move"; next = members[++index + 1]) {
        run.push(next);
      }
      const section = fold("move-fold pure-fold", "", ["Expand", "Collapse"]);
      section.setLabel(pluralize(run.length, "pure move") + " collapsed · ✓ 100% identical AST bodies");
      for (const item of run) {
        const row = moveRow(item);
        section.body.append(row);
        addOutline(group, item, row);
      }
      place(section.node);
    } else if (kind === "reordered") {
      if (!reorder) {
        reorder = fold("move-fold reorder-fold", "", ["Noise hidden", "Hide"]);
        place(reorder.node);
      }
      reordered++;
      const row = moveRow(entry);
      reorder.body.append(row);
      addOutline(group, entry, row);
    } else if (kind === "file_relocated") {
      const key = fromPath(entry) + "\n" + toPath(entry);
      let card = relocations.get(key);
      if (!card) {
        card = relocateCard(fromPath(entry), toPath(entry));
        relocations.set(key, card);
        place(card.node);
      }
      card.add(entry, group);
    } else {
      const block = symbolBlock(entry, !inFile);
      place(block);
      addOutline(group, entry, block);
    }
  }
  if (reorder) {
    reorder.setLabel(pluralize(reordered, "symbol") + " reordered · order_rank changed · 0 logic edits");
  }
}

function countsText(symbols: readonly DiffEntry[], chores: readonly DiffEntry[]): string {
  const parts = [pluralize(symbols.length, "change")];
  const counts = new Map<ChangeCategory, number>();
  for (const entry of symbols) counts.set(category(entry), (counts.get(category(entry)) || 0) + 1);
  for (const [key] of TAXONOMY) {
    const count = counts.get(key);
    if (key !== "chores" && count) parts.push(count + " " + CAT_SHORT.get(key));
  }
  if (chores.length) parts.push(pluralize(chores.length, "import"));
  return parts.join(" · ");
}

function splitPath(path: string): [string, string] {
  const cut = path.lastIndexOf("/");
  return cut < 0 ? ["", path] : [path.slice(0, cut + 1), path.slice(cut + 1)];
}

// Parent directory for the outline rail: no trailing slash, middle-elided only when very long.
function dirLabel(dir: string): string {
  const clean = dir.replace(/\/$/, "");
  if (!clean) return "repo root";
  return clean.length > 40 ? clean.slice(0, 14) + "…" + clean.slice(-25) : clean;
}

function fileHeading(base: string, dir: string): HTMLElement {
  const text = elem("span", "outline-file-text");
  text.append(elem("strong", "outline-file-name", base), elem("span", "outline-file-dir", dirLabel(dir)));
  return text;
}

function renderByFile(visible: readonly DiffEntry[], outline: HTMLElement, stage: HTMLElement): void {
  const files = new Map<string, DiffEntry[]>();
  for (const entry of visible) {
    const path = entry.path || "(unknown file)";
    const members = files.get(path);
    if (members) members.push(entry);
    else files.set(path, [entry]);
  }
  for (const path of [...files.keys()].sort()) {
    const members = files.get(path) ?? [];
    const chores = members.filter(entry => category(entry) === "chores");
    const symbols = members.filter(entry => category(entry) !== "chores");
    const [dir, base] = splitPath(path);
    const card = elem("section", "file-card");
    const head = elem("header", "file-card-head");
    const title = elem("span", "file-title mono");
    title.title = path;
    title.append(elem("span", "file-dir", dir), elem("strong", "file-name", base));
    head.append(title, elem("span", "file-counts", countsText(symbols, chores)));
    card.append(head);
    const group = elem("div", "outline-group");
    group.dataset.path = path;
    const label = elem("div", "outline-section-label outline-file-label");
    label.title = path;
    label.append(fileHeading(base, dir));
    group.append(label);
    if (chores.length) {
      const total = chores.reduce((sum, entry) => {
        const counts = stats(rowsFor(entry));
        return { add: sum.add + counts.add, del: sum.del + counts.del };
      }, { add: 0, del: 0 });
      const section = fold("chore-bar", "Imports & boilerplate collapsed (+" + total.add + " / -" + total.del
        + ") — never counted under Logic", ["Expand", "Collapse"]);
      for (const entry of chores) section.body.append(symbolBlock(entry, false));
      card.append(section.node);
      const marker: OutlineEntry = { ui_cat: "chores", path, name: "Imports & boilerplate (" + chores.length + ")" };
      addOutline(group, marker, section.node);
      section.node.dataset.cat = "chores";
    }
    const body = elem("div", "file-card-body");
    renderMembers(symbols, body, group, true);
    // Git file diffs carry one synthetic `file` row named after the file: fold the header into
    // that single row instead of showing the file twice.
    const only = members.length === 1 ? members[0] : undefined;
    const solo = !!only && String(only.kind || "").toLowerCase() === "file" && nameOf(only) === base;
    const soloItem = solo ? group.querySelector<HTMLElement>(".outline-item") : null;
    if (soloItem) {
      label.remove();
      soloItem.classList.add("outline-file-item");
      soloItem.title = path;
      soloItem.querySelector(".outline-name")?.replaceWith(fileHeading(base, dir));
    }
    if (body.childElementCount) card.append(body);
    stage.append(card);
    outline.append(group);
  }
}

function renderByImpact(visible: readonly DiffEntry[], outline: HTMLElement, stage: HTMLElement): void {
  for (const [key, title] of TAXONOMY) {
    const members = visible.filter(entry => category(entry) === key);
    if (!members.length) continue;
    const group = elem("div", "outline-group");
    const label = elem("div", "outline-section-label", title);
    label.dataset.section = key;
    label.dataset.cat = key;
    group.append(label);
    const section = elem("section", "impact-section");
    section.dataset.cat = key;
    const head = elem("header", "impact-section-head");
    head.append(elem("span", "", title), elem("span", "impact-section-count", String(members.length)));
    section.append(head);
    renderMembers(members, section, group, false);
    stage.append(section);
    outline.append(group);
  }
}

function pathName(item: TopologyFile | undefined): string {
  return typeof item === "string" ? item : item?.path || item?.file || item?.from || item?.to || "?";
}

function topoFile(item: TopologyFile | undefined, side: "source" | "target"): HTMLElement {
  const box = elem("div", "topo-file topo-" + side);
  box.append(elem("code", "", pathName(item)));
  if (item && typeof item === "object") {
    const edited = item.edited ?? item.edits ?? item.edited_symbols ?? item.body_edits;
    const identical = item.identical === true || item.status === "identical" || edited === 0;
    if (identical) box.append(catPill("✓ identical", "ok"));
    else if (edited != null) box.append(catPill("~" + edited + " edited", "contract"));
    const symbols = item.symbols ?? item.symbol_count;
    if (symbols != null) {
      const total = Array.isArray(symbols) ? symbols.length : Number(symbols) || 0;
      box.append(elem("span", "move-meta", pluralize(total, "symbol")));
    }
  }
  return box;
}

function flowCard(
  kind: "split" | "merge", lefts: readonly (TopologyFile | undefined)[], rights: readonly (TopologyFile | undefined)[],
  title: string, note: string,
): HTMLElement {
  const card = elem("div", "topo-card");
  card.dataset.dir = kind;
  const head = elem("div", "topo-head");
  head.append(catPill(title, "moves"), elem("span", "move-meta", note));
  const flow = elem("div", "topo-flow");
  flow.dataset.dir = kind;
  const rows = Math.max(lefts.length, rights.length, 1);
  flow.style.gridTemplateRows = "repeat(" + rows + ", minmax(38px, auto))";
  const place = (node: HTMLElement, row: string, column: number): void => {
    node.style.gridRow = row;
    node.style.gridColumn = String(column);
    flow.append(node);
  };
  const many = kind === "split" ? rights : lefts;
  const single = kind === "split" ? lefts[0] : rights[0];
  many.forEach((item, index) => {
    const wire = elem("div", "topo-wire");
    if (index === 0) wire.classList.add("wire-first");
    if (index === many.length - 1) wire.classList.add("wire-last");
    place(wire, String(index + 1), 2);
    place(topoFile(item, kind === "split" ? "target" : "source"), String(index + 1), kind === "split" ? 3 : 1);
  });
  place(elem("div", "topo-stub"), "1 / span " + rows, 2);
  place(topoFile(single, kind === "split" ? "source" : "target"), "1 / span " + rows, kind === "split" ? 1 : 3);
  card.append(head, flow);
  return card;
}

function isPureSource(item: TopologyFile): boolean {
  return typeof item === "object" && (item.identical === true || (item.edited ?? item.edits) === 0);
}

function topologyStrip(): HTMLElement | null {
  const splits = list(refactors.file_splits || refactors.splits);
  const merges = list(refactors.file_merges || refactors.merges);
  const covered = new Set(entries.filter(entry => moveKindOf(entry) === "file_relocated")
    .map(entry => fromPath(entry) + "\n" + toPath(entry)));
  const relocations = list(refactors.file_relocations || refactors.relocations || refactors.file_moves)
    .filter(item => !covered.has((item.from_path || item.from || item.old_path) + "\n"
      + (item.to_path || item.to || item.new_path)));
  if (!splits.length && !merges.length && !relocations.length) return null;
  const strip = elem("section", "topo-strip");
  strip.append(elem("div", "sym-impact-label", "REFACTOR TOPOLOGY"));
  for (const split of splits) {
    const targets = list(split.targets || split.to || split.into);
    strip.append(flowCard("split", [split.source || split.from || split.path], targets,
      "File Split (1 → " + targets.length + ")", "symbols redistributed · bodies preserved"));
  }
  for (const merge of merges) {
    const sources = list(merge.sources || merge.from);
    const pure = sources.every(isPureSource);
    strip.append(flowCard("merge", sources, [merge.target || merge.to || merge.into || merge.path],
      "File Merge (" + sources.length + " → 1)", pure ? "✓ 0 red/green noise on pure moves" : "sources unified"));
  }
  for (const item of relocations) {
    const row = elem("div", "topo-reloc");
    const edits = item.body_edits ?? item.edits ?? 0;
    const symbols = item.symbols ?? item.symbol_count;
    row.append(catPill("Relocated", "moves"), pathFlow(item.from_path || item.from || item.old_path,
      item.to_path || item.to || item.new_path), elem("span", "move-meta", (edits ? "~" + edits + " body edits"
      : "✓ 0 body edits") + (symbols != null ? " · " + pluralize(Number(symbols) || 0, "symbol") : "")));
    strip.append(row);
  }
  return strip;
}

function ensureFilters(): void {
  const container = byId("outline-filter-all")?.parentElement
    || document.querySelector<HTMLElement>(".outline-filters");
  if (!container || container.dataset.taxonomy === "v4") return;
  container.dataset.taxonomy = "v4";
  container.replaceChildren(...FILTERS.map(([key, label]) => {
    const button = elem("button", "filter-chip");
    button.id = "outline-filter-" + key;
    button.type = "button";
    button.dataset.cat = key;
    button.append(elem("span", "chip-label", label), elem("span", "chip-count", "0"));
    return button;
  }));
}

function renderFilters(): void {
  ensureFilters();
  for (const [key] of FILTERS) {
    const toggle = byId("outline-filter-" + key);
    if (!toggle) continue;
    const count = key === "all" ? entries.length
      : entries.filter(entry => filterKey(category(entry)) === key).length;
    const counter = toggle.querySelector(".chip-count");
    if (counter) counter.textContent = String(count);
    toggle.dataset.empty = String(count === 0);
    toggle.setAttribute("aria-pressed", String(filter === key));
    toggle.classList.toggle("active", filter === key);
    toggle.onclick = () => { filter = key; renderSymbols(); };
  }
}

function renderSymbols(): void {
  const outline = byId("outline-list");
  const stage = byId("diff-stage");
  if (!outline || !stage) return;
  outline.replaceChildren();
  stage.replaceChildren();
  stage.scrollTop = 0;
  stage.dataset.grouping = grouping;
  activeCard = null;
  renderFilters();
  const visible = entries.filter(entry => filter === "all" || filterKey(category(entry)) === filter);
  const topology = filter === "all" || filter === "moves" ? topologyStrip() : null;
  if (topology) stage.append(topology);
  if (grouping === "file") renderByFile(visible, outline, stage);
  else renderByImpact(visible, outline, stage);
  if (!visible.length) stage.append(elem("p", "diff-note", "No changes in this view."));
  if (truncated) stage.append(elem("p", "diff-note", "Diff truncated. Use sace diff for the full output."));
}

/* ---------- Header ---------- */

function impactPill(text: string, kind: string, impact: string): HTMLElement {
  const badge = pill(text, kind);
  badge.dataset.impact = impact;
  badge.dataset.cat = impact;
  return badge;
}

function uniqueCallers(key: "adapted_callers" | "unchanged_callers" | "untouched_callers"): number {
  const seen = new Set<string>();
  for (const entry of entries) {
    for (const caller of list(entry[key])) seen.add(idOf(caller));
  }
  seen.delete("");
  return seen.size;
}

function renderImpact(data: DiffPayload, commit: InspectorSubject): void {
  const strip = byId("drawer-impact-strip");
  if (!strip) return;
  strip.replaceChildren();
  if (gitCommit) strip.append(impactPill("Git commit", "pill-git", "git"));
  if (commit.agent_id || commit.agent || commit.host) strip.append(agentPill(commit));
  const branch = data.branch || branchFor(commit);
  if (branch) strip.append(pill(branch, "pill-branch"));
  const summary: ImpactSummary = data.impact_summary || data.impact || {};
  const counts = new Map<ChangeCategory, number>();
  for (const entry of entries) counts.set(category(entry), (counts.get(category(entry)) || 0) + 1);
  const add = (count: number | undefined, label: string, impact: string): void => {
    if ((count ?? 0) > 0) strip.append(impactPill(label, "impact-pill", impact));
  };
  add(counts.get("api"), (counts.get("api") || 0) + " Public API", "api");
  add(counts.get("contract"), (counts.get("contract") || 0) + " Internal Contract", "contract");
  const adapted = uniqueCallers("adapted_callers");
  const untouched = uniqueCallers("unchanged_callers") || uniqueCallers("untouched_callers");
  add(adapted, "✓ " + adapted + " Callers Adapted", "adapted");
  add(untouched, untouched + " Untouched Callers", "untouched");
  if (!adapted && !untouched) {
    const legacy = new Set(entries.flatMap(entry => list(entry.callers).map(idOf)));
    const impacted = summary.callers_impacted ?? legacy.size;
    add(impacted, impacted + " callers impacted", "callers");
  }
  const splits = list(refactors.file_splits || refactors.splits).length;
  const merges = list(refactors.file_merges || refactors.merges).length;
  const moves = entries.filter(entry => moveKindOf(entry)).length;
  const parts: string[] = [];
  if (splits) parts.push(pluralize(splits, "split"));
  if (merges) parts.push(pluralize(merges, "merge"));
  if (moves) parts.push(pluralize(moves, "move"));
  add(parts.length, parts.join(" · "), "moves");
  add(counts.get("ui"), (counts.get("ui") || 0) + " UI", "ui");
  add(counts.get("logic"), (counts.get("logic") || 0) + " Logic", "logic");
  add(counts.get("tests"), (counts.get("tests") || 0) + " Tests", "tests");
  add(counts.get("chores"), (counts.get("chores") || 0) + " Chores", "chores");
  const status: Record<SymbolStatus, number> = { added: 0, modified: 0, deleted: 0 };
  for (const entry of entries) {
    if (category(entry) !== "chores") status[statusFor(entry)]++;
  }
  const added = summary.symbols_added ?? status.added;
  const modified = summary.symbols_modified ?? status.modified;
  const deleted = summary.symbols_removed ?? status.deleted;
  strip.append(pill("+" + added + " added · ~" + modified + " mod · -" + deleted + " del", "pill-count mono"));
  if ((summary.mvcc_clean ?? data.mvcc_clean) === true) strip.append(impactPill("✓ MVCC clean", "pill-ok", "clean"));
  const downstream = byId("outline-downstream");
  if (!downstream) return;
  const verified = summary.callers_verified ?? data.callers_verified;
  const broken = summary.broken_refs ?? data.broken_refs;
  const labels: string[] = [];
  if (verified != null) labels.push(verified + " callers verified");
  if (broken != null) labels.push(broken + " broken refs");
  downstream.textContent = labels.join(" / ");
  downstream.hidden = labels.length === 0;
}

// The single entry point for opening a commit from the graph, the feed or the stepper. A Git-sourced
// entry (Git log) has no SACE commit, so it loads through the Git diff endpoint; the full commit
// metadata travels with the request so entries outside the feed keep their message and parents.
export function openEntry(commit: CommitEntry): void {
  if (isGitEntry(commit)) {
    void openGitCommit((currentRepo() || repo)?.repo_id, commit.sha || commit.commit_id, commit);
    return;
  }
  void openSaceCommit(commit);
}

function updateStepper(): void {
  const index = commits.findIndex(commit => commit.commit_id === selected);
  for (const [id, offset] of [["drawer-prev", -1], ["drawer-next", 1]] as const) {
    const button = byId<HTMLButtonElement>(id);
    if (!button) continue;
    const target = index < 0 ? undefined : commits[index + offset];
    button.disabled = !target;
    button.onclick = target ? () => openEntry(target) : null;
  }
}

function renderHeading(message: string | undefined, fallback: string): void {
  const [headline, notes] = messageParts(message, fallback);
  const heading = byId("drawer-headline");
  if (heading) {
    heading.textContent = headline;
    heading.title = headline;
  }
  const toggle = byId("drawer-notes-toggle");
  const panel = byId("drawer-notes-body");
  if (!toggle) return;
  toggle.hidden = !notes || !panel;
  toggle.textContent = "Show notes ▾";
  toggle.setAttribute("aria-expanded", "false");
  if (!panel) return;
  panel.textContent = notes;
  panel.hidden = true;
  toggle.onclick = () => {
    panel.hidden = !panel.hidden;
    toggle.textContent = panel.hidden ? "Show notes ▾" : "Hide notes ▴";
    toggle.setAttribute("aria-expanded", String(!panel.hidden));
  };
}

export function closeInspector(): void {
  const wrap = byId("inspector-drawer");
  if (!wrap || wrap.hidden) return;
  inflight?.abort();
  wrap.hidden = true;
  const previous = selected;
  selected = "";
  gitCommit = null;
  markFeed();
  updateStepper();
  if (returnFocus?.isConnected) returnFocus.focus({ preventScroll: true });
  else focusFeedRow(previous);
  returnFocus = null;
}

function ensureViewToggle(): void {
  if (byId("diff-group-file")) return;
  const toolbar = byId("diff-mode-unified")?.closest(".drawer-toolbar");
  if (!toolbar) return;
  const group = elem("div", "segmented view-toggle");
  group.setAttribute("role", "group");
  group.setAttribute("aria-label", "Group changes");
  for (const [value, label] of [["file", "By File"], ["impact", "By Impact"]] as const) {
    const button = elem("button", "", label);
    button.id = "diff-group-" + value;
    button.type = "button";
    group.append(button);
  }
  toolbar.prepend(group);
}

function setPressed(button: HTMLElement, active: boolean): void {
  button.setAttribute("aria-pressed", String(active));
  button.classList.toggle("active", active);
}

function bindControls(): void {
  for (const id of ["commit-backdrop", "drawer-back", "drawer-close"]) bind(id, closeInspector);
  ensureViewToggle();
  const drawer = byId("commit-drawer");
  const wrapButton = byId("diff-wrap-btn");
  if (drawer && wrapButton) {
    wrapButton.onclick = () => {
      const wrap = drawer.dataset.wrap !== "true";
      drawer.dataset.wrap = String(wrap);
      wrapButton.setAttribute("aria-pressed", String(wrap));
    };
  }
  for (const value of ["unified", "split"] as const) {
    const button = byId("diff-mode-" + value);
    if (!button) continue;
    setPressed(button, diffMode === value);
    button.onclick = () => {
      diffMode = value;
      bindControls();
      if (!loading && entries.length) renderSymbols();
    };
  }
  for (const value of ["file", "impact"] as const) {
    const button = byId("diff-group-" + value);
    if (!button) continue;
    setPressed(button, grouping === value);
    button.onclick = () => {
      grouping = value;
      bindControls();
      if (!loading && entries.length) renderSymbols();
    };
  }
}

async function loadInspector(
  path: string, fallbackPath: string | null, commit: InspectorSubject, title: string, repoOverride?: string,
): Promise<void> {
  const wrap = byId("inspector-drawer");
  const stage = byId("diff-stage");
  if (!wrap || !stage) return;
  if (wrap.hidden) returnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  wrap.hidden = false;
  inflight?.abort();
  const controller = new AbortController();
  inflight = controller;
  entries = [];
  refactors = {};
  rowCache = new Map();
  truncated = false;
  filter = "all";
  renderSymbols();
  for (const [key] of FILTERS) bind("outline-filter-" + key, null);
  loading = true;
  renderHeading(commit.message, title);
  const sha = byId("drawer-sha");
  const parentAge = byId("drawer-parent-age");
  if (sha) sha.textContent = commit.commit_id?.slice(0, 8) || "";
  if (parentAge) {
    const parents = (commit.parents || []).map(parent => String(parent).slice(0, 8)).join(" + ");
    parentAge.textContent = [parents, commit.timestamp_ms && age(commit.timestamp_ms)]
      .filter(Boolean).join(" · ");
  }
  byId("drawer-impact-strip")?.replaceChildren();
  const downstream = byId("outline-downstream");
  if (downstream) downstream.hidden = true;
  stage.replaceChildren(elem("p", "diff-note", "Loading symbol diff…"));
  markFeed();
  updateStepper();
  bindControls();
  byId("drawer-close")?.focus({ preventScroll: true });
  try {
    const repoId = repoOverride || (currentRepo() || repo)?.repo_id;
    if (!repoId) throw new Error("No repository selected");
    const base = "/v1/repos/" + encodeURIComponent(repoId);
    const options: RequestInit = {
      headers: authHeaders(), signal: controller.signal, cache: "no-store", redirect: "error",
    };
    let response = await fetch(base + path, options);
    const mime = response.headers.get("content-type") || "";
    if (fallbackPath && (response.status === 404 || (response.ok && !mime.includes("json")))) {
      response = await fetch(base + fallbackPath, options);
    }
    if (!response.ok) throw new Error("Diff request failed");
    const payload = await response.json() as DiffPayload;
    if (controller.signal.aborted) return;
    const data = payload.result || payload;
    refactors = data.refactors || {};
    entries = prepare(data);
    truncated = !!data.truncated;
    renderHeading(data.message || data.summary || commit.message, title);
    renderImpact(data, { ...commit, ...data });
    renderSymbols();
  } catch {
    if (!controller.signal.aborted) stage.replaceChildren(elem("p", "diff-note", "Could not load this diff."));
  } finally {
    if (inflight === controller) loading = false;
  }
}

function openSaceCommit(entry: CommitEntry): Promise<void> {
  const commitId = entry.commit_id;
  selected = commitId;
  gitCommit = null;
  const known = commits.find(item => item.commit_id === commitId);
  const commit: CommitEntry = { ...known, ...entry };
  const id = encodeURIComponent(commitId);
  return loadInspector("/commits/" + id + "/diff", "/diff?commit=" + id,
    commit, "Commit " + commitId.slice(0, 8));
}

export function openBranchDiff(branchName: string): Promise<void> {
  selected = "";
  gitCommit = null;
  const branch = repo?.branches?.find(item => item.name === branchName);
  const commit: InspectorSubject = { branch: branchName, agent_id: branch?.last_agent_id };
  return loadInspector("/branches/diff?branch=" + encodeURIComponent(branchName) + "&base=main",
    null, commit, branchName + " vs main");
}

function openGitCommit(repoId: string | undefined, sha: string | undefined, meta: Partial<CommitEntry> = {}): Promise<void> {
  const id = String(sha || "");
  if (!id) return Promise.resolve();
  // Keep the row selected so the stepper can walk on across SACE and Git history.
  selected = id;
  const targetRepo = repoId || (currentRepo() || repo)?.repo_id;
  gitCommit = { repoId: targetRepo, sha: id };
  const stamp = meta.timestamp_ms ?? (Number(meta.timestamp) < 1e12 ? Number(meta.timestamp) * 1000 : meta.timestamp);
  const commit: InspectorSubject = {
    commit_id: id, message: meta.message || meta.subject || meta.summary || "", parents: meta.parents ?? [],
    timestamp_ms: typeof stamp === "number" && Number.isFinite(stamp) ? stamp : undefined,
    agent: meta.author || meta.author_name || meta.agent_id,
  };
  return loadInspector("/git/commits/" + encodeURIComponent(id) + "/diff", null, commit,
    "Git commit " + id.slice(0, 8), targetRepo);
}

export function initInspector(): void {
  document.addEventListener("keydown", event => {
    const wrap = byId("inspector-drawer");
    if (event.key === "Escape" && wrap && !wrap.hidden) {
      event.preventDefault();
      closeInspector();
    }
  });
}

