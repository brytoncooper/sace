import { apiFetch, branchColor, byId, currentRepo, intFmt, liveEventsByRepo, relTime, setRepo, setTab, setText } from "./core.js";
import { openEntry } from "./inspector.js";
import type { AuthSummary, BranchInfo, CommitEntry, DiffEntry, DiffPayload, RepoPolicySummary, RepoStatus, StatusPayload, TabName } from "./types.js";

const workbenchSignatures = new WeakMap<HTMLElement, string>();

const workbenchCompact = new Intl.NumberFormat(undefined, { notation: "compact", maximumFractionDigits: 1 });

function workbenchElement<K extends keyof HTMLElementTagNameMap>(
  tag: K, className: string, label = "",
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.className = className;
  node.textContent = label;
  return node;
}

function workbenchUpdate(id: string, data: unknown, draw: (node: HTMLElement) => void): void {
  const node = byId(id);
  if (!node) return;
  const signature = JSON.stringify(data);
  if (signature === workbenchSignatures.get(node)) return;
  draw(node);
  workbenchSignatures.set(node, signature);
}

function workbenchRow(list: HTMLElement, className: string): HTMLElement {
  return workbenchElement(list.matches("ol, ul") ? "li" : "div", className);
}

function workbenchButton(label: string, className: string, action: () => void): HTMLButtonElement {
  const button = workbenchElement("button", className, label);
  button.type = "button";
  button.addEventListener("click", action);
  return button;
}

function renderWorkbenchRepos(repositories: readonly RepoStatus[], selected: string | undefined): void {
  workbenchUpdate("sidebar-repos", [selected, repositories.map(repo => [repo.repo_id, repo.symbol_count])], list => {
    list.replaceChildren(...repositories.map(repo => {
      const active = repo.repo_id === selected;
      const button = workbenchButton("", "sidebar-repo-row", () => setRepo(repo.repo_id));
      button.append(workbenchElement("span", "sidebar-repo-name", repo.repo_id));
      button.classList.toggle("active", active);
      button.setAttribute("aria-current", active ? "true" : "false");
      const symbols = repo.symbol_count;
      if (symbols != null) {
        const count = workbenchElement("span", "sidebar-repo-count", workbenchCompact.format(symbols));
        count.title = intFmt.format(symbols) + " symbols";
        button.append(count);
      }
      if (!list.matches("ol, ul")) return button;
      const row = workbenchRow(list, "sidebar-repo-item");
      row.append(button);
      return row;
    }));
  });
}

function workbenchRecentCommits(repo: RepoStatus | undefined): CommitEntry[] {
  if (!repo) return [];
  const recent = [...(liveEventsByRepo.get(repo.repo_id) ?? []), ...(repo.recent_commits ?? repo.commits ?? [])];
  if (repo.last_commit) recent.push(repo.last_commit);
  return [...new Map(recent.map(commit => [commit.commit_id, commit])).values()]
    .sort((left, right) => (right.timestamp_ms ?? 0) - (left.timestamp_ms ?? 0));
}

function renderWorkbenchCommits(commits: readonly CommitEntry[]): void {
  workbenchUpdate("commits-slideover-list", commits, list => {
    const rows = commits.map(commit => {
      const sha = (commit.sha || commit.commit_id).slice(0, 8);
      const row = workbenchRow(list, "commits-slideover-row");
      const button = workbenchButton("", "commits-slideover-entry", () => {
        toggleWorkbenchCommits(false);
        openEntry(commit);
      });
      button.append(workbenchElement("code", "mono", sha),
        workbenchElement("span", "commit-message", commit.message || commit.subject || commit.summary || "Commit"));
      row.append(button);
      return row;
    });
    if (!rows.length) {
      const empty = workbenchRow(list, "muted");
      empty.textContent = "No recent commits.";
      rows.push(empty);
    }
    list.replaceChildren(...rows);
  });
}

function toggleWorkbenchCommits(open?: boolean): void {
  const drawer = byId<HTMLDialogElement>("commits-slideover");
  if (!drawer) return;
  const visible = open ?? !drawer.open;
  if (visible && !drawer.open) drawer.showModal();
  if (!visible && drawer.open) drawer.close();
  byId("commits-drawer-btn")?.setAttribute("aria-expanded", String(visible));
  if (visible) byId("commits-slideover-close")?.focus();
}

function renderWorkbenchActivity(status: StatusPayload, repo: RepoStatus | undefined): void {
  const recent = status.recent_clients ?? [];
  const agents = repo?.active_agents ?? [];
  const transactions = status.transactions;
  const leases = repo?.active_leases ?? transactions?.leases;
  workbenchUpdate("activity-tx-list", [transactions, leases, agents, repo?.agent_hosts, recent], list => {
    list.replaceChildren();
    const append = (label: string, detail: string): void => {
      const row = workbenchRow(list, "activity-tx-row");
      row.append(workbenchElement("strong", "", label), workbenchElement("span", "muted", detail));
      list.append(row);
    };
    const active = transactions?.active;
    append("Active transactions", active == null ? "Unavailable" :
      intFmt.format(active) + (transactions?.complete === false ? " reported" : ""));
    append("Active leases", leases == null ? "Unavailable" : intFmt.format(leases));
    for (const agent of new Set(agents)) append(agent, repo?.agent_hosts?.[agent] || "Active agent");
    for (const client of recent) {
      const label = client.label || client.agent_id || "Client";
      const detail = [client.host, client.calls == null ? "" : intFmt.format(client.calls) + " calls",
        client.last_seen_ms ? relTime(client.last_seen_ms) : ""].filter(Boolean).join(" · ");
      append(label, detail || "Recent client");
    }
  });
}

function workbenchPolicyRules(policy: RepoPolicySummary | null | undefined): [string, string][] {
  if (!policy) return [];
  const rows: [string, string][] = [];
  for (const path of policy.protected_paths ?? []) rows.push(["Protected path", path]);
  for (const kind of policy.deny_delete_symbol_kinds ?? []) rows.push(["Protected symbol kind", kind]);
  if (policy.deny_test_weakening) rows.push(["Test weakening", "Rejects weakening existing tests"]);
  for (const rule of policy.rules) {
    if (rule.kind === "forbid_import") {
      rows.push([rule.id, [rule.from.join(", "), rule.to.join(", ")].join(" → ")]);
    } else {
      const parts = [rule.paths.join(", "), rule.patterns.join(", "),
        rule.exclude.length ? "Except " + rule.exclude.join(", ") : ""];
      rows.push([rule.id, parts.filter(Boolean).join(" · ")]);
    }
  }
  return rows;
}

function renderWorkbenchPolicy(rules: readonly [string, string][], hasPolicy: boolean, auth: AuthSummary | null | undefined): void {
  setText("policy-status-pill", hasPolicy ? "Enforced in DB" : "Default commit gates");
  workbenchUpdate("policy-rules-list", [rules, hasPolicy], list => {
    const rows = rules.map(([label, detail]) => {
      const row = workbenchRow(list, "policy-rule-row");
      row.append(workbenchElement("strong", "", label));
      if (detail) row.append(workbenchElement("code", "mono", detail));
      return row;
    });
    if (!rows.length) {
      const empty = workbenchRow(list, "muted");
      empty.textContent = hasPolicy ? "Rule details are unavailable." : "No repository policy rules configured.";
      rows.push(empty);
    }
    list.replaceChildren(...rows);
  });
  const tokens = auth?.tokens ?? [];
  setText("policy-tokens-count", auth ? intFmt.format(auth.active_tokens_count) : "—");
  setText("policy-caller", auth ? auth.caller_agent_id + " · " + auth.caller_role : "");
  workbenchUpdate("policy-tokens-list", tokens, list => {
    const rows = tokens.map(token => {
      const row = workbenchRow(list, "policy-token-card");
      row.append(workbenchElement("strong", "", token.agent_id), workbenchElement("span", "count-pill", token.role));
      if (token.repos.length) row.append(workbenchElement("p", "", "Repositories · " + token.repos.join(", ")));
      if (token.allowed_paths.length) row.append(workbenchElement("p", "", "Allowed paths · " + token.allowed_paths.join(", ")));
      if (token.denied_paths.length) row.append(workbenchElement("p", "", "Denied paths · " + token.denied_paths.join(", ")));
      return row;
    });
    if (!rows.length) {
      const empty = workbenchRow(list, "muted");
      empty.textContent = "No scoped token details reported.";
      rows.push(empty);
    }
    list.replaceChildren(...rows);
  });
  setText("policy-audit-box", "SACE checks repository policy and token path scopes on staged writes and again at commit. "
    + "Deny rules take precedence over allow rules, and a denied commit keeps the transaction open for correction.");
}

export function renderWorkbench(status: StatusPayload | undefined, repo: RepoStatus | undefined, tab: TabName): void {
  const commits = workbenchRecentCommits(repo);
  const policy = repo?.policy;
  const rules = workbenchPolicyRules(policy);
  const conflicts = repo?.git_sync?.conflicts ?? 0;
  renderWorkbenchRepos(status?.repos ?? [], repo?.repo_id);
  setText("nav-graph-count", intFmt.format(repo?.branches?.length ?? 0));
  setText("nav-activity-count", intFmt.format(repo?.commit_count ?? commits.length));
  setText("nav-policy-count", intFmt.format(rules.length));
  const badge = byId("nav-merge-badge");
  if (badge) {
    badge.hidden = conflicts <= 0;
    badge.textContent = intFmt.format(conflicts);
  }
  renderWorkbenchCommits(commits);
  if (tab !== "graph") toggleWorkbenchCommits(false);
  if (status && tab === "activity") renderWorkbenchActivity(status, repo);
  if (tab === "policy" || !status) renderWorkbenchPolicy(rules, policy?.has_policy ?? false, status?.auth_summary);
  if (!status) {
    workbenchDiffCache.clear();
    byId<HTMLDialogElement>("merge-symbol-inspector")?.close();
    toggleWorkbenchCommits(false);
    renderWorkbenchMerge(undefined, []);
  } else if (tab === "merge") renderWorkbenchMerge(repo, commits);
  else {
    workbenchMerge?.controller?.abort();
    workbenchMerge = undefined;
  }
}

export function initWorkbench(): void {
  initWorkbenchMerge();
  byId("hdr-split-merge-btn")?.addEventListener("click", () => setTab("merge"));
  byId("hdr-expand-graph-btn")?.addEventListener("click", () => setTab("graph"));
  byId("commits-drawer-btn")?.addEventListener("click", () => toggleWorkbenchCommits());
  byId("commits-slideover-close")?.addEventListener("click", () => {
    toggleWorkbenchCommits(false);
    byId("commits-drawer-btn")?.focus();
  });
  byId("commits-slideover")?.addEventListener("close", () => {
    byId("commits-drawer-btn")?.setAttribute("aria-expanded", "false");
  });

}

interface WorkbenchMergeView {
  repoId: string;
  key: string;
  controller?: AbortController;
  payload?: DiffPayload;
  error?: string;
}

let workbenchMerge: WorkbenchMergeView | undefined;

let workbenchMergeRepo: string | undefined;

let workbenchConflictFilter = false;

const workbenchDiffCache = new Map<string, DiffPayload>();

function workbenchBranchHead(branch: BranchInfo | undefined): string {
  return branch?.commit_id || branch?.sha || branch?.oid || branch?.target || "";
}

function updateWorkbenchMergeSelect(
  select: HTMLSelectElement, branches: readonly string[], fallback: string, preserve: boolean,
): void {
  const previous = select.value;
  if (JSON.stringify(Array.from(select.options, option => option.value)) !== JSON.stringify(branches)) {
    select.replaceChildren(...branches.map(name => new Option(name, name)));
  }
  select.value = preserve && branches.includes(previous) ? previous : fallback;
  select.disabled = !branches.length;
}

function renderWorkbenchMetro(
  commits: readonly CommitEntry[], targetName: string, sourceName: string,
  targetHead: string, sourceHead: string,
): void {
  workbenchUpdate("merge-metro-list", [commits, targetName, sourceName, targetHead, sourceHead], list => {
    const byCommit = new Map(commits.map(commit => [commit.commit_id, commit]));
    const owners = new Map<string, string>();
    for (const [name, head] of [[targetName, targetHead], [sourceName, sourceHead]]) {
      let id = head;
      while (id && !owners.has(id)) {
        owners.set(id, name);
        id = byCommit.get(id)?.parents?.[0] ?? "";
      }
    }
    const rows: HTMLElement[] = [];
    for (const commit of commits) {
      const named = [commit.branch, commit.branch_name, ...(commit.refs ?? [])]
        .find(name => name && (name === targetName || name === sourceName));
      const branch = named || owners.get(commit.commit_id);
      if (!branch) continue;
      const row = workbenchRow(list, "merge-metro-row");
      const color = branchColor(branch);
      row.style.setProperty("--lane-color", color);
      const badge = workbenchElement("span", "count-pill branch-pill", branch);
      const sha = workbenchElement("code", "mono", (commit.sha || commit.commit_id).slice(0, 8));
      const message = workbenchElement("span", "merge-metro-message", commit.message || commit.subject || commit.summary || "Commit");
      const inspect = workbenchButton("As-Of", "btn btn-quiet", () => openEntry(commit));
      inspect.setAttribute("aria-label", "Inspect commit " + sha.textContent);
      row.append(sha, message, badge, inspect);
      rows.push(row);
    }
    if (!rows.length) {
      const empty = workbenchRow(list, "muted");
      empty.textContent = "No recent commits for these branches.";
      rows.push(empty);
    }
    list.replaceChildren(...rows);
  });
}

function workbenchDiffStatus(entry: DiffEntry): "added" | "modified" | "removed" | "conflict" {
  switch (entry.status?.toLowerCase()) {
    case "added":
    case "created": return "added";
    case "deleted":
    case "removed": return "removed";
    case "conflict":
    case "conflicted": return "conflict";
    default: return "modified";
  }
}

function openWorkbenchSymbol(entry: DiffEntry, path: string, name: string): void {
  const open = byId<HTMLDialogElement>("merge-symbol-inspector");
  if (open?.open) open.close();
  const dialog = workbenchElement("dialog", "merge-symbol-inspector");
  dialog.id = "merge-symbol-inspector";
  dialog.setAttribute("aria-label", "Symbol diff for " + name);
  const notes = workbenchElement("p", "mono muted", path);
  const lines = (entry.diff_lines ?? entry.lines ?? []).map(line =>
    typeof line === "string" ? line : line.text ?? line.content ?? line.line ?? "");
  const original = entry.old_source ?? entry.before;
  const revised = entry.new_source ?? entry.after;
  if (!lines.length && (original !== undefined || revised !== undefined)) {
    if (original !== undefined) lines.push("Before", original);
    if (revised !== undefined) lines.push("After", revised);
  }
  const diff = workbenchElement("pre", "diff-code", entry.diff || lines.join("\n") || "No line diff reported.");
  const close = workbenchButton("Close", "btn", () => dialog.close());
  dialog.append(workbenchElement("h2", "", name), notes, diff, close);
  dialog.addEventListener("close", () => dialog.remove(), { once: true });
  document.body.append(dialog);
  dialog.showModal();
}

function renderWorkbenchDiff(view: WorkbenchMergeView | undefined): void {
  const list = byId("merge-diff-cards");
  if (!list) return;
  const query = byId<HTMLInputElement>("merge-search-input")?.value.trim().toLowerCase() ?? "";
  const data = view?.payload;
  const empty = byId("merge-diff-empty");
  if (empty) empty.hidden = Boolean(view);
  if (!view || !data) {
    const summary = view?.error || (view ? "Loading symbol diff…" : "Select two branches to compare.");
    setText("merge-summary-text", summary);
    workbenchUpdate("merge-diff-cards", [summary, view?.key], target => {
      target.replaceChildren();
      if (view?.error) target.append(workbenchButton("Retry", "btn", () => {
        const repo = currentRepo();
        if (repo?.repo_id !== view.repoId) return;
        workbenchMerge = undefined;
        renderWorkbenchMerge(repo, workbenchRecentCommits(repo));
      }));
    });
    return;
  }
  const changes = data.changes ?? data.symbols ?? data.files?.flatMap(file => (file.symbols ?? [])
    .map(symbol => ({ ...symbol, path: symbol.path || file.path || file.new_path || file.old_path }))) ?? [];
  const conflicts = Array.isArray(data.conflicts) ? data.conflicts : [];
  const keyFor = (entry: DiffEntry): string => entry.symbol_id || entry.id
    || JSON.stringify([entry.path || entry.container_path || entry.old_path, entry.name || entry.display_name]);
  const rows = new Map(changes.map(entry => [keyFor(entry), entry]));
  const conflictKeys = new Set(conflicts.map(keyFor));
  for (const entry of conflicts) {
    if (!rows.has(keyFor(entry))) rows.set(keyFor(entry), { ...entry, status: entry.status || "conflict" });
  }
  const grouped = new Map<string, { entry: DiffEntry; conflict: boolean; name: string }[]>();
  let added = 0;
  let modified = 0;
  let removed = 0;
  let conflicted = 0;
  for (const [key, entry] of rows) {
    const change = workbenchDiffStatus(entry);
    const conflict = Boolean(entry.conflict || entry.conflicted || change === "conflict" || conflictKeys.has(key));
    if (change === "added") added++;
    else if (change === "modified") modified++;
    else if (change === "removed") removed++;
    if (conflict) conflicted++;
    const path = entry.path || entry.container_path || entry.old_path || "Other symbols";
    const name = entry.display_name || entry.name || entry.symbol_id || "Symbol";
    if (workbenchConflictFilter && !conflict) continue;
    if (query && ![path, name, entry.kind ?? "", entry.symbol_id ?? ""].some(value => value.toLowerCase().includes(query))) continue;
    const group = grouped.get(path) ?? [];
    group.push({ entry, conflict, name });
    grouped.set(path, group);
  }
  const impact = data.impact_summary ?? data.impact ?? data;
  const conflictCount = data.conflict_count ?? (typeof data.conflicts === "number" ? data.conflicts : conflicted);
  const reportsConflicts = data.conflict_count != null || data.conflicts != null || conflicted > 0;
  const exactKinds = !data.truncated || [impact.symbols_added, impact.symbols_modified, impact.symbols_removed]
    .every(count => count != null);
  const counts = [
    intFmt.format(impact.symbols_added ?? added) + " added",
    intFmt.format(impact.symbols_modified ?? modified) + " modified",
    intFmt.format(impact.symbols_removed ?? removed) + " removed",
  ];
  if (reportsConflicts) {
    counts.push(intFmt.format(conflictCount) + (conflictCount === 1 ? " conflict" : " conflicts"));
  }
  const showing = data.truncated ? intFmt.format(changes.length) + " of "
    + (data.total_changes == null ? "more" : intFmt.format(data.total_changes)) + " changes loaded" : "";
  setText("merge-summary-text", [exactKinds ? counts.join(" · ") : "Loaded changes · " + counts.join(" · "), showing]
    .filter(Boolean).join(" · "));
  workbenchUpdate("merge-diff-cards", [view.key, data, query, workbenchConflictFilter], target => {
    const groups = [...grouped.entries()].sort(([left], [right]) => left.localeCompare(right)).map(([path, entries]) => {
      const section = workbenchElement("section", "merge-diff-group");
      section.append(workbenchElement("h3", "mono", path));
      for (const { entry, conflict, name } of entries) {
        const change = workbenchDiffStatus(entry);
        const sign = { added: "+", modified: "~", removed: "-", conflict: "!" }[change];
        const tone = { added: "stat-add", modified: "stat-mod", removed: "stat-del", conflict: "stat-del" }[change];
        const card = workbenchButton("", "merge-diff-card", () => openWorkbenchSymbol(entry, path, name));
        card.dataset.change = change;
        card.append(workbenchElement("span", tone, sign), workbenchElement("strong", "mono", name),
          workbenchElement("span", "muted", entry.kind || "symbol"));
        if (conflict) card.append(workbenchElement("span", "count-pill stat-del", "Conflict"));
        section.append(card);
      }
      return section;
    });
    if (groups.length) {
      target.replaceChildren(...groups);
      return;
    }
    const conflictMessage = reportsConflicts
      ? (conflictCount > 0 ? "No matching conflict details." : "No conflicts reported for this comparison.")
      : "Conflict details are unavailable for this comparison.";
    target.replaceChildren(workbenchElement("p", "muted", workbenchConflictFilter ? conflictMessage : "No matching symbol changes."));
  });
}

async function fetchWorkbenchDiff(
  view: WorkbenchMergeView, target: string, source: string, signal: AbortSignal,
): Promise<void> {
  const base = "/v1/repos/" + encodeURIComponent(view.repoId);
  try {
    const params = new URLSearchParams({ from: target, to: source, max_bytes: "1048576" });
    let response = await apiFetch(base + "/diff?" + params, signal);
    if ([404, 405, 501].includes(response.status)
      || (response.ok && !response.headers.get("content-type")?.includes("json"))) {
      const legacy = new URLSearchParams({ base: target, branch: source, max_symbols: "200" });
      response = await apiFetch(base + "/branches/diff?" + legacy, signal);
    }
    if (!response.ok) throw new Error("Could not load the symbol diff (HTTP " + response.status + ").");
    const payload = await response.json() as DiffPayload;
    if (signal.aborted || workbenchMerge !== view) return;
    view.payload = payload.result ?? payload;
    workbenchDiffCache.set(view.key, view.payload);
    if (workbenchDiffCache.size > 16) {
      const oldest = workbenchDiffCache.keys().next().value;
      if (oldest !== undefined) workbenchDiffCache.delete(oldest);
    }
  } catch (error) {
    if (signal.aborted || workbenchMerge !== view) return;
    view.error = error instanceof Error ? error.message : "Could not load the symbol diff.";
  }
  if (!signal.aborted && workbenchMerge === view) renderWorkbenchDiff(view);
}

function renderWorkbenchMerge(repo: RepoStatus | undefined, commits: readonly CommitEntry[]): void {
  const target = byId<HTMLSelectElement>("merge-target-select");
  const source = byId<HTMLSelectElement>("merge-source-select");
  if (!target || !source) return;
  if (!repo) {
    for (const select of [target, source]) updateWorkbenchMergeSelect(select, [], "", false);
    workbenchMerge?.controller?.abort();
    workbenchMerge = undefined;
    workbenchMergeRepo = undefined;
    renderWorkbenchMetro([], "", "", "", "");
    renderWorkbenchDiff(undefined);
    return;
  }
  const branches = repo.branches ?? [];
  const targetDefault = branches.find(branch => branch.name === "main")?.name
    || branches.find(branch => branch.is_default)?.name || "main";
  const sourceDefault = branches.find(branch => branch.name !== targetDefault && !branch.is_default && !branch.merged
    && !branch.merged_into && !branch.is_backup && !branch.is_tracking && branch.name !== "origin-main")?.name
    || "origin-main";
  const names = [...new Set([...branches.map(branch => branch.name), targetDefault, sourceDefault])];
  const preserve = workbenchMergeRepo === repo.repo_id;
  updateWorkbenchMergeSelect(target, names, targetDefault, preserve);
  updateWorkbenchMergeSelect(source, names, sourceDefault, preserve);
  workbenchMergeRepo = repo.repo_id;
  const head = (name: string): string => workbenchBranchHead(branches.find(branch => branch.name === name));
  const targetHead = head(target.value);
  const sourceHead = head(source.value);
  renderWorkbenchMetro(commits, target.value, source.value, targetHead, sourceHead);
  const key = JSON.stringify([repo.repo_id, target.value, source.value, targetHead, sourceHead]);
  if (workbenchMerge?.key === key) return;
  workbenchMerge?.controller?.abort();
  byId<HTMLDialogElement>("merge-symbol-inspector")?.close();
  const view: WorkbenchMergeView = { repoId: repo.repo_id, key, payload: workbenchDiffCache.get(key) };
  workbenchMerge = view;
  if (target.value === source.value) view.payload = { changes: [], conflict_count: 0 };
  renderWorkbenchDiff(view);
  if (view.payload) return;
  const controller = new AbortController();
  view.controller = controller;
  void fetchWorkbenchDiff(view, target.value, source.value, controller.signal);
}

function initWorkbenchMerge(): void {
  const target = byId<HTMLSelectElement>("merge-target-select");
  const source = byId<HTMLSelectElement>("merge-source-select");
  const compare = (): void => {
    const repo = currentRepo();
    renderWorkbenchMerge(repo, workbenchRecentCommits(repo));
  };
  target?.addEventListener("change", compare);
  source?.addEventListener("change", compare);
  byId("merge-swap-btn")?.addEventListener("click", () => {
    if (!target || !source || target.disabled || source.disabled) return;
    [target.value, source.value] = [source.value, target.value];
    compare();
  });
  for (const [id, conflictsOnly] of [["merge-filter-all", false], ["merge-filter-conflicts", true]] as const) {
    byId(id)?.addEventListener("click", () => {
      workbenchConflictFilter = conflictsOnly;
      byId("merge-filter-all")?.setAttribute("aria-pressed", String(!conflictsOnly));
      byId("merge-filter-conflicts")?.setAttribute("aria-pressed", String(conflictsOnly));
      renderWorkbenchDiff(workbenchMerge);
    });
  }
  byId("merge-search-input")?.addEventListener("input", () => renderWorkbenchDiff(workbenchMerge));
}
