pub(crate) const JS: &str = r#"
(() => {
  "use strict";

  const api = window.__saceV3 || (window.__saceV3 = {});
  const byId = id => document.getElementById(id);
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
  const SOURCES = [["combined", "Combined"], ["sace", "SACE only"], ["git", "Git log"]];
  const motion = window.matchMedia("(prefers-reduced-motion: reduce)");
  const pending = new Map();
  const histories = new Map();
  let mode = "active";
  let source = "combined";
  let showMerged = true;
  let historyVersion = 0;
  let anchorRight = false;
  // followLatest keeps the viewport pinned to the newest (rightmost) commits until the user scrolls away.
  let followLatest = true;
  // Scroll events before this timestamp come from our own scrolls and must not pause following.
  let programmaticScrollUntil = 0;
  let pinFrame = 0;
  let currentRepo;
  let currentLayout;
  let currentSignature;
  let wired = false;
  let feedMore;

  function html(tag, className, label) {
    const node = document.createElement(tag);
    node.className = className;
    node.textContent = label ?? "";
    return node;
  }

  function svg(tag, attributes) {
    const node = document.createElementNS(svgNS, tag);
    for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, value);
    return node;
  }

  function shortId(id) {
    return String(id || "").slice(0, 8);
  }

  function count(value) {
    return api.intFmt?.format(value) ?? String(value);
  }

  function ageLabel(timestamp, now = Date.now()) {
    if (!timestamp) return "";
    const minutes = Math.floor(Math.max(0, now - timestamp) / 60000);
    if (minutes < 1) return "Now";
    if (minutes < 60) return minutes + "m ago";
    const hours = Math.floor(minutes / 60);
    return hours < 24 ? hours + "h ago" : Math.floor(hours / 24) + "d ago";
  }

  // ---- Full-history pagination (SACE log + Git log) -------------------------------------

  function historyFor(repoId) {
    if (!histories.has(repoId)) {
      const page = () => ({ commits: new Map(), cursor: null, done: false, loading: false,
        unavailable: false, failed: false, total: null, widen: false, requested: false });
      histories.set(repoId, { sace: { ...page(), merged: new Map() }, git: { ...page(), branches: new Map(), defaultBranch: null } });
    }
    return histories.get(repoId);
  }

  function payloadOf(body) {
    if (Array.isArray(body)) return { commits: body };
    if (!body || typeof body !== "object") return {};
    const result = body.result;
    if (Array.isArray(result)) return { ...body, commits: result };
    return result && typeof result === "object" ? { ...body, ...result } : body;
  }

  function normalizeSace(raw) {
    const id = raw?.commit_id || raw?.id;
    if (!id) return null;
    const parents = Array.isArray(raw.parents) ? raw.parents.filter(Boolean) : [];
    const written = typeof raw.written_symbols === "number" ? raw.written_symbols
      : Array.isArray(raw.written_symbols) ? raw.written_symbols.length : 0;
    return { ...raw, commit_id: id, parents, changed_symbols: raw.changed_symbols ?? written,
      is_merge: raw.is_merge ?? parents.length > 1, timestamp_ms: raw.timestamp_ms ?? null };
  }

  function gitTime(raw) {
    for (const key of ["timestamp_ms", "committed_at_ms", "author_time_ms", "time_ms"]) {
      if (Number.isFinite(raw[key])) return raw[key];
    }
    for (const key of ["timestamp", "time", "committed_at", "author_time", "date"]) {
      const value = raw[key];
      if (Number.isFinite(value)) return value < 1e12 ? value * 1000 : value;
      if (typeof value === "string") {
        const parsed = Date.parse(value);
        if (Number.isFinite(parsed)) return parsed;
      }
    }
    return null;
  }

  function refName(ref) {
    return String(typeof ref === "string" ? ref : ref?.name || "")
      .replace(/^HEAD -> /, "").replace(/^refs\/(heads|remotes)\//, "").trim();
  }

  function refNames(raw) {
    return [].concat(raw.refs || [], raw.branches || [], raw.ref ? [raw.ref] : [])
      .map(refName).filter(name => name && name !== "HEAD" && !name.startsWith("tag:"));
  }

  function normalizeGit(raw) {
    const sha = raw?.sha || raw?.oid || raw?.commit_id || raw?.id || raw?.hash;
    if (!sha) return null;
    const parents = (raw.parents || raw.parent_shas || raw.parent_ids || [])
      .map(parent => typeof parent === "string" ? parent : parent?.sha || parent?.id).filter(Boolean);
    const author = raw.author_name || (typeof raw.author === "string" ? raw.author : raw.author?.name)
      || raw.committer_name || "git";
    const files = raw.files_changed ?? raw.changed_files;
    return {
      commit_id: sha, sha, parents, git: true, kind: "git", agent_id: author, author,
      message: raw.message || raw.summary || raw.subject || "",
      timestamp_ms: gitTime(raw), files_changed: files, changed_symbols: Number(files) || 0,
      refs: refNames(raw), is_merge: parents.length > 1
    };
  }

  async function requestJson(url) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), 15000);
    try {
      const response = await fetch(url, {
        headers: { ...(api.authHeaders?.() || {}), Accept: "application/json" },
        signal: controller.signal, cache: "no-store", redirect: "error"
      });
      let body = null;
      try { body = await response.json(); } catch { body = null; }
      return { status: response.status, ok: response.ok, body };
    } finally {
      clearTimeout(timer);
    }
  }

  function pageUrl(repoId, kind, state) {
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

  function absorbGitRefs(state, data, added) {
    const branches = data.branches;
    const entries = Array.isArray(branches)
      ? branches.map(branch => [refName(branch), branch?.sha || branch?.commit_id || branch?.target || branch?.oid])
      : branches && typeof branches === "object" ? Object.entries(branches) : [];
    for (const [name, sha] of entries) {
      if (name && sha && !state.branches.has(name)) state.branches.set(name, String(sha));
    }
    for (const commit of added) {
      for (const name of commit.refs) if (!state.branches.has(name)) state.branches.set(name, commit.commit_id);
    }
    const head = data.default_branch || data.head_branch || data.head;
    if (typeof head === "string" && head && !state.defaultBranch) state.defaultBranch = refName(head);
  }

  // `merged_branches` of the DAG view: branches merged into main whose ref is gone.
  function absorbMerged(state, data) {
    for (const merged of Array.isArray(data.merged_branches) ? data.merged_branches : []) {
      const name = merged?.name || merged?.branch;
      if (name && state.merged && !state.merged.has(name)) state.merged.set(name, merged);
    }
  }

  function absorb(state, kind, body) {
    const data = payloadOf(body);
    if (data.has_git === false) {
      state.unavailable = true;
      state.noGit = true;
      return;
    }
    const list = Array.isArray(data.commits) ? data.commits : Array.isArray(data.items) ? data.items : [];
    const before = state.commits.size;
    const added = [];
    for (const raw of list) {
      const commit = kind === "git" ? normalizeGit(raw) : normalizeSace(raw);
      if (!commit || state.commits.has(commit.commit_id)) continue;
      state.commits.set(commit.commit_id, commit);
      added.push(commit);
    }
    if (kind === "git") absorbGitRefs(state, data, added);
    else absorbMerged(state, data);
    const total = data.total ?? data.total_count ?? data.total_commits;
    if (Number.isFinite(total)) state.total = total;
    const next = data.next_cursor ?? data.cursor ?? null;
    const more = data.has_more ?? data.truncated ?? next != null;
    if (!more || !list.length || (!added.length && before > 0)) state.done = true;
    else if (next != null) state.cursor = String(next);
    else if (kind === "git") state.cursor = list.length ? added.at(-1)?.commit_id ?? null : null;
    else state.widen = true;
    if (state.widen && state.commits.size >= WIDEN_MAX) state.done = true;
    if (state.total != null && state.commits.size >= state.total) state.done = true;
  }

  async function loadPage(repoId, kind) {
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
      if (repoId === currentRepo?.repo_id) {
        anchorRight = true;
        rerender();
      }
    }
  }

  function kindsFor(repo) {
    const state = historyFor(repo.repo_id);
    if (source === "sace") return ["sace"];
    if (source === "git") return state.git.unavailable && !state.git.commits.size ? ["sace"] : ["git"];
    return ["sace", "git"];
  }

  function ensureHistory(repo) {
    const state = historyFor(repo.repo_id);
    for (const kind of kindsFor(repo)) {
      if (!state[kind].requested) void loadPage(repo.repo_id, kind);
    }
  }

  function loadOlder() {
    const repo = currentRepo;
    if (!repo) return;
    for (const kind of kindsFor(repo)) void loadPage(repo.repo_id, kind);
  }

  function historyCommits(repo) {
    const state = historyFor(repo.repo_id);
    const gitReady = state.git.commits.size > 0;
    const gitMode = source === "git" && gitReady;
    const sace = new Map();
    if (!gitMode) {
      for (const commit of state.sace.commits.values()) sace.set(commit.commit_id, commit);
      for (const commit of repo.recent_commits || []) {
        if (commit?.commit_id) sace.set(commit.commit_id, { ...sace.get(commit.commit_id), ...commit });
      }
    }
    const git = gitMode || (source === "combined" && gitReady) ? Array.from(state.git.commits.values()) : [];
    return { gitMode, sace: Array.from(sace.values()), git };
  }

  function historyStats(repo) {
    const state = historyFor(repo.repo_id);
    const { gitMode, sace, git } = historyCommits(repo);
    const kinds = gitMode ? ["git"] : source === "combined" ? ["sace", "git"] : ["sace"];
    const stats = { loaded: 0, total: 0, exact: true, more: false, loading: false, failed: false, gitMode };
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

  function ancestry(commits, start, firstParentOnly) {
    const seen = new Set();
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

  function topoOrder(list) {
    const byCommit = new Map(list.map(commit => [commit.commit_id, commit]));
    const ordered = [];
    const visited = new Set();
    const oldestFirst = list.slice().sort((left, right) => (left.timestamp_ms || 0) - (right.timestamp_ms || 0));
    for (const start of oldestFirst) {
      if (visited.has(start.commit_id)) continue;
      visited.add(start.commit_id);
      const stack = [[start, 0]];
      while (stack.length) {
        const frame = stack[stack.length - 1];
        const parents = frame[0].parents || [];
        if (frame[1] < parents.length) {
          const next = byCommit.get(parents[frame[1]++]);
          if (next && !visited.has(next.commit_id)) {
            visited.add(next.commit_id);
            stack.push([next, 0]);
          }
        } else {
          ordered.push(frame[0]);
          stack.pop();
        }
      }
    }
    return ordered;
  }

  function mergeSourceName(commit) {
    const message = String(commit.message || "");
    const match = /Merge (?:remote-tracking )?branch(?:es)? '([^']+)'/.exec(message)
      || /Merge pull request \S+ from (\S+)/.exec(message)
      || /^Merge (\S+) into /.exec(message);
    return match ? match[1].replace(/^origin\//, "").replace(/['".,]+$/, "") : "";
  }

  function saceBranches(repo) {
    const branches = (repo.branches || []).slice();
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

  function gitBranches(repo, history) {
    const state = historyFor(repo.repo_id).git;
    const branches = Array.from(state.branches, ([name, commitId]) => ({ name, commit_id: commitId, git: true }));
    const names = new Set(branches.map(branch => branch.name));
    const mainName = [state.defaultBranch, "main", "master", "origin/main", "origin/master"]
      .find(name => name && names.has(name)) || state.defaultBranch || "main";
    if (!names.has(mainName)) branches.unshift({ name: mainName, commit_id: history[0]?.commit_id, git: true });
    return { branches, mainName };
  }

  function buildLayout(repo, viewportWidth) {
    const { gitMode, sace, git } = historyCommits(repo);
    const history = gitMode ? git : sace;
    const commits = new Map(history.map(commit => [commit.commit_id, commit]));
    const zoneCommits = gitMode ? [] : git.filter(commit => !commits.has(commit.commit_id));
    const { branches, mainName } = gitMode ? gitBranches(repo, history) : { branches: saceBranches(repo), mainName: "main" };
    const main = branches.find(branch => branch.name === mainName)
      || { name: mainName, commit_id: gitMode ? history[0]?.commit_id : repo.last_commit?.commit_id };
    const others = branches.filter(branch => branch !== main && branch.name !== main.name);
    const now = api.serverNow?.() ?? Date.now();
    const mainAncestors = ancestry(commits, main.commit_id, false);
    const mainLine = ancestry(commits, main.commit_id, true);
    const isMerged = branch => Boolean(branch.merged || branch.merged_into)
      || (Boolean(branch.commit_id) && branch.commit_id !== main.commit_id
        && mainAncestors.has(branch.commit_id) && !mainLine.has(branch.commit_id));
    const active = gitMode ? others.slice() : others.filter(branch => {
      const timestamp = branch.last_commit_ms ?? commits.get(branch.commit_id)?.timestamp_ms;
      return timestamp ? now - timestamp <= RECENT_MS : commits.has(branch.commit_id);
    });
    const forceGit = zoneCommits.length > 0;
    let visible = gitMode || mode === "all" ? others.slice() : others.filter(branch => active.includes(branch)
      || (showMerged && isMerged(branch)) || (forceGit && isGitTracking(branch, repo)));
    if (!showMerged) visible = visible.filter(branch => !isMerged(branch));
    const newestVisible = new Map();
    for (const branch of visible) {
      let id = branch.commit_id;
      const seen = new Set();
      while (commits.has(id) && !seen.has(id)) {
        seen.add(id);
        const commit = commits.get(id);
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
    const laneFor = branch => ({
      branch,
      merged: branch !== main && isMerged(branch),
      mergedInto: branch.merged_into || (mainAncestors.has(branch.commit_id) ? main.name : null),
      color: "var(--lane-" + (colors.get(branch.name) ?? 0) + ")"
    });
    const named = [main, ...visible].map(laneFor);

    // Walk first parents from each ref, reserving main's ancestry and assigning shared commits once.
    const owners = new Map();
    const claim = (start, lane, stop) => {
      let id = start;
      while (commits.has(id) && !owners.has(id) && !stop.has(id)) {
        owners.set(id, lane);
        id = commits.get(id).parents?.[0];
      }
    };
    const none = new Set();
    for (const lane of named) claim(lane.branch.commit_id, lane, none);
    const hidden = new Set();
    for (const branch of others) {
      if (visible.includes(branch)) continue;
      let id = branch.commit_id;
      while (commits.has(id) && !owners.has(id) && !hidden.has(id)) {
        hidden.add(id);
        id = commits.get(id).parents?.[0];
      }
    }

    // Second-parent chains nobody owns are merged-away branches: give them their own lane.
    const side = [];
    const newestFirst = history.slice().sort((left, right) => (right.timestamp_ms || 0) - (left.timestamp_ms || 0));
    for (const commit of newestFirst) {
      if ((commit.parents || []).length < 2 || hidden.has(commit.commit_id)) continue;
      for (const parentId of commit.parents.slice(1)) {
        if (!commits.has(parentId) || owners.has(parentId) || hidden.has(parentId)) continue;
        if (!showMerged) {
          let id = parentId;
          while (commits.has(id) && !owners.has(id) && !hidden.has(id)) {
            hidden.add(id);
            id = commits.get(id).parents?.[0];
          }
          continue;
        }
        if (side.length >= MAX_SIDE_LANES) continue;
        const into = owners.get(commit.commit_id)?.branch.name || main.name;
        const lane = {
          branch: { name: mergeSourceName(commit) || "merged-" + shortId(parentId), commit_id: parentId,
            merged: true, synthetic: true, merged_into: into, git: gitMode },
          merged: true,
          mergedInto: into,
          color: "var(--lane-" + (((others.length + side.length) % 4) + 1) + ")"
        };
        side.push(lane);
        claim(parentId, lane, hidden);
      }
    }

    const tracking = gitMode ? [] : named.slice(1).filter(lane => isGitTracking(lane.branch, repo));
    const lanes = [named[0], ...named.slice(1).filter(lane => !tracking.includes(lane)), ...side, ...tracking];
    lanes.forEach((lane, index) => {
      lane.y = index === 0 ? PINNED_H / 2 : PINNED_H + LANE_H * (index - 0.5);
    });

    // Ensure parents appear to the left even if commit clocks disagree.
    const shown = topoOrder(history).filter(commit => !hidden.has(commit.commit_id));
    const zoneShown = topoOrder(zoneCommits);
    const gitLane = forceGit ? tracking[0] || lanes[0] : null;
    const lastGitX = START_X + Math.max(0, zoneShown.length - 1) * GIT_STEP_X;
    const bridgeX = zoneShown.length ? lastGitX + BRIDGE_GAP : 0;
    const startX = zoneShown.length ? bridgeX + BRIDGE_GAP + 12 : START_X;
    const columns = Math.max(1, shown.length - 1);
    const step = Math.max(STEP_X, (viewportWidth - startX - END_PAD) / columns);
    const zoneNodes = zoneShown.map((commit, index) => ({
      commit, lane: gitLane, x: START_X + index * GIT_STEP_X, git: true
    }));
    const saceNodes = shown.map((commit, index) => ({
      commit,
      lane: owners.get(commit.commit_id) || lanes[0],
      x: startX + index * step,
      git: gitMode
    }));
    const nodes = [...zoneNodes, ...saceNodes];
    const points = new Map(nodes.map(node => [node.commit.commit_id, node]));

    let zone = null;
    if (zoneNodes.length) {
      const syncSha = String(repo.git_sync?.last_synced_git_sha || "");
      const syncNode = (syncSha && zoneNodes.find(node =>
        node.commit.commit_id.startsWith(syncSha) || syncSha.startsWith(node.commit.commit_id)))
        || zoneNodes[zoneNodes.length - 1];
      const mainNodes = saceNodes.filter(node => node.lane === lanes[0]);
      const saceNode = mainNodes.find(node => /sync/i.test(node.commit.agent_id || ""))
        || mainNodes[0] || saceNodes[0] || null;
      zone = { bridgeX, count: zoneNodes.length, lane: gitLane, syncNode, saceNode };
    }

    return {
      activeCount: active.length + 1,
      allCount: others.length + 1,
      gitMode,
      height: Math.max(1, lanes.length - 1) * LANE_H,
      lanes,
      mainAncestors,
      nodes,
      now,
      points,
      stubX: zone ? bridgeX : 0,
      zone,
      width: Math.ceil(Math.max(viewportWidth, startX + Math.max(0, shown.length - 1) * step + END_PAD))
    };
  }

  function isGitTracking(branch, repo) {
    if (!branch) return false;
    const tracking = repo?.git_sync?.tracking_ref;
    return Boolean(branch.is_tracking || branch.name === "origin-main" || (tracking && branch.name === tracking));
  }

  function renderRails(layout) {
    const mainName = layout.lanes[0].branch.name;
    const rows = layout.lanes.map(({ branch, color, merged, mergedInto }, index) => {
      const interactive = index > 0 && !branch.synthetic && !layout.gitMode;
      const row = html(interactive ? "button" : "div", "rail-lane");
      row.style.height = (index === 0 ? PINNED_H : LANE_H) + "px";
      row.style.setProperty("--lane-color", color);
      const isGit = layout.gitMode || isGitTracking(branch, currentRepo);
      const nameWrap = html("span", "rail-name");
      nameWrap.append(html("span", "rail-name-text", branch.name));
      if (isGit) nameWrap.append(html("span", "rail-git-badge", "Git"));
      if (merged) nameWrap.append(html("span", "rail-merged-badge", "Merged"));
      row.append(nameWrap);
      let subtitle = layout.gitMode ? "Git default branch"
        : "tracks " + (currentRepo?.git_sync?.tracking_ref || "origin-main");
      if (index === 0) {
        row.append(html("span", "rail-stat", "pinned"));
      } else {
        if (interactive) {
          row.type = "button";
          row.addEventListener("click", () => api.openBranchDiff?.(branch.name));
        }
        const ahead = branch.commits_ahead || 0;
        const added = branch.symbols_added || 0;
        const modified = branch.symbols_modified || 0;
        if (merged) {
          subtitle = "merged → " + (mergedInto || mainName);
          row.append(html("span", "rail-stat", "merged"));
        } else if (layout.gitMode) {
          subtitle = "Git branch";
          row.append(html("span", "rail-stat", "branch"));
        } else if (isGit) {
          subtitle = "Git remote mirror";
          row.append(html("span", "rail-stat", ahead > 0 ? ahead + " ahead" : "mirror"));
        } else {
          subtitle = ahead > 0 ? ahead + " ahead"
            : layout.mainAncestors.has(branch.commit_id) ? "up to date" : "active";
          row.append(html("span", "rail-stat",
            (added || modified) ? "+" + added + " ~" + modified : "—"));
        }
      }
      row.append(html("span", "rail-subtitle", subtitle));
      return row;
    });
    byId("graph-rail-main").replaceChildren(rows[0]);
    byId("graph-rail-lanes").replaceChildren(...rows.slice(1));
  }

  function renderAxis(layout) {
    const axis = byId("graph-time-axis");
    const track = html("div", "graph-time-track");
    Object.assign(track.style, { position: "relative", width: layout.width + "px", height: "100%" });
    const ticks = [];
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
    axis.replaceChildren(track);
    return ticks;
  }

  function inspect(commit) {
    if (commit.git) {
      const open = window.saceOpenGitCommit || api.openGitCommit;
      if (typeof open === "function") open(currentRepo?.repo_id, commit.sha || commit.commit_id, commit);
      return;
    }
    api.openCommit?.(commit.commit_id);
  }

  function showTooltip(event, node) {
    const tooltip = byId("dag-tooltip");
    if (!tooltip) return;
    const commit = node.commit;
    const target = event.currentTarget.getBoundingClientRect();
    const hosts = currentRepo?.agent_hosts || {};
    const host = !commit.git && Object.hasOwn(hosts, commit.agent_id) ? hosts[commit.agent_id] : null;
    const summary = [commit.git ? "Git" : null, shortId(commit.commit_id), commit.agent_id, host,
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

  function hideTooltip() {
    const tooltip = byId("dag-tooltip");
    if (tooltip) tooltip.hidden = true;
  }

  function mergeInfo(node, layout) {
    const parents = node.commit.parents || [];
    if (parents.length < 2 && !node.commit.is_merge) return null;
    const total = Math.max(2, parents.length);
    if (node.git && !layout.gitMode) return { kind: "plain", total };
    const mainLane = layout.lanes[0];
    if (node.lane === mainLane) {
      return { kind: "main", total, label: "Merged → " + mainLane.branch.name };
    }
    const other = layout.points.get(parents[1]);
    if (other && other.lane !== node.lane) return { kind: "cross", total, label: "Cross-merge · " + total + "p" };
    return { kind: "plain", total };
  }

  function commitMarker(node, y, tips, merge) {
    const { commit, lane, x } = node;
    const marker = svg("g", {
      class: "dag-node" + (node.git ? " dag-node-git" : ""), role: "button", tabindex: "0",
      "aria-label": "Inspect " + (node.git ? "Git" : "SACE") + " commit " + shortId(commit.commit_id),
      transform: "translate(" + x + " " + y + ")", color: lane.color
    });
    marker.append(svg("circle", { r: 16, fill: "transparent" }));
    if (tips.length) {
      marker.append(
        svg("circle", { r: 14, class: "dag-tip-halo", fill: "currentColor", opacity: 0.15 }),
        svg("circle", { r: 10, class: "dag-tip-ring", fill: "none", stroke: "currentColor" })
      );
    }
    if (merge) {
      marker.append(
        svg("circle", { r: 8.5, class: "dag-merge dag-merge-outer", stroke: "currentColor" }),
        svg("circle", { r: 4, class: "dag-merge-inner", stroke: "currentColor" })
      );
    } else if (node.git) {
      marker.append(svg("circle", { r: 4.5, class: "dag-commit dag-commit-git", stroke: "currentColor" }));
    } else {
      marker.append(svg("circle", { r: 5.5, class: "dag-commit", fill: "currentColor" }));
    }
    if (tips.length) {
      const label = svg("text", { x: 0, y: 26, "text-anchor": "middle", class: "dag-sha", fill: "currentColor" });
      label.textContent = shortId(commit.commit_id);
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

  function overlaps(box, placed) {
    return placed.some(other => box.x1 < other.x2 + 4 && other.x1 < box.x2 + 4
      && box.y1 < other.y2 + 2 && other.y1 < box.y2 + 2);
  }

  function mergePill(merge, x, y, isTip, height, placed, color) {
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

  function edgePath(fromX, fromY, x, y, sameLaneMerge) {
    if (sameLaneMerge) {
      const dip = 22;
      return "M " + fromX + " " + fromY + " C " + fromX + " " + (fromY + dip)
        + " " + x + " " + (y + dip) + " " + x + " " + y;
    }
    const midX = (fromX + x) / 2;
    return "M " + fromX + " " + fromY + " C " + midX + " " + fromY
      + " " + midX + " " + y + " " + x + " " + y;
  }

  function renderGitZone(layout, offset, height, pinned, grid, edges) {
    const zone = layout.zone;
    if (!zone) return;
    grid.append(svg("rect", { x: 0, y: 0, width: zone.bridgeX, height, class: "dag-git-zone" }));
    if (pinned) {
      const label = svg("text", { x: 10, y: 13, class: "dag-git-zone-label" });
      label.textContent = "GIT HISTORY (" + count(zone.count) + " commits · ← older)";
      grid.append(label);
    }
    const from = zone.syncNode;
    const to = zone.saceNode;
    if (!from) return;
    const bx = zone.bridgeX;
    const gy = from.lane.y - offset;
    const my = (to?.lane || layout.lanes[0]).y - offset;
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

  function renderCanvas(canvas, layout, ticks, pinned, animations) {
    const offset = pinned ? 0 : PINNED_H;
    const height = pinned ? PINNED_H : layout.height;
    canvas.setAttribute("width", layout.width);
    canvas.setAttribute("height", height);
    canvas.setAttribute("viewBox", "0 0 " + layout.width + " " + height);
    canvas.style.width = layout.width + "px";
    canvas.style.height = height + "px";
    canvas.style.overflow = "hidden";
    const grid = svg("g", { "aria-hidden": "true" });
    const edges = svg("g", { "aria-hidden": "true" });
    const markers = svg("g", {});
    const labels = svg("g", { "aria-hidden": "true" });
    const effects = svg("g", { "pointer-events": "none", "aria-hidden": "true" });

    renderGitZone(layout, offset, height, pinned, grid, edges);
    for (const lane of layout.lanes) {
      const y = lane.y - offset;
      if (y < 0 || y > height) continue;
      grid.append(svg("line", { x1: 0, x2: layout.width, y1: y, y2: y, class: "dag-rail" }));
    }
    for (const { x } of ticks) {
      grid.append(svg("line", { x1: x, x2: x, y1: 0, y2: height, class: "dag-rail dag-gridline" }));
    }

    const laneTips = new Map(layout.lanes.map(lane => [lane, layout.points.get(lane.branch.commit_id)]));
    const placed = [];
    for (const [lane, tip] of laneTips) {
      const y = lane.y - offset;
      if (!tip || tip.lane !== lane || y < 0 || y > height) continue;
      placed.push({ x1: tip.x - 28, x2: tip.x + 28, y1: y + 17, y2: y + 30 });
    }
    for (const node of layout.nodes) {
      const { commit, lane, x } = node;
      const y = lane.y - offset;
      const mainLane = layout.lanes[0];
      for (const [index, parentId] of (commit.parents || []).entries()) {
        const parent = layout.points.get(parentId);
        if (!parent && index > 0) continue;
        const fromLane = parent?.lane || mainLane;
        const fromY = fromLane.y - offset;
        if ((Math.max(y, fromY) < 0) || (Math.min(y, fromY) > height)) continue;
        const fromX = parent?.x ?? (node.git && !layout.gitMode ? 0 : layout.stubX);
        const d = edgePath(fromX, fromY, x, y, index > 0 && fromLane === lane);
        const color = index > 0 ? fromLane.color : lane.color;
        const kind = index > 0 ? (lane === mainLane ? " dag-edge-merge dag-edge-merge-main" : " dag-edge-merge")
          : fromLane !== lane ? " dag-edge-branch" : "";
        const extra = (node.git ? " dag-edge-git" : "") + kind;
        const dash = parent ? {} : { "stroke-dasharray": "6 7" };
        const glow = svg("path", { d, class: "dag-edge-glow" + extra, stroke: color, ...dash });
        const path = svg("path", { d, class: (parent ? "dag-edge" : "dag-edge dag-edge-stub") + extra, stroke: color, ...dash });
        edges.append(glow, path);
        if (animations.has(commit.commit_id)) animateTraveler(path, effects, color);
      }

      if (y < 0 || y > height) continue;
      const isTip = laneTips.get(lane) === node;
      const merge = mergeInfo(node, layout);
      markers.append(commitMarker(node, y, isTip ? [lane] : [], merge));
      const pill = mergePill(merge, x, y, isTip, height, placed, merge?.kind === "main" ? lane.color
        : layout.points.get(commit.parents?.[1])?.lane.color || lane.color);
      if (pill) labels.append(pill);
      if (animations.has(commit.commit_id)) animateRipple(effects, x, y, lane.color);
    }

    // Keep shared and out-of-window tips visible in their own rows.
    for (const [lane, tip] of laneTips) {
      if (!lane.branch.commit_id || tip?.lane === lane) continue;
      const y = lane.y - offset;
      if (y < 0 || y > height) continue;
      const commit = tip?.commit ?? { commit_id: lane.branch.commit_id, timestamp_ms: lane.branch.last_commit_ms,
        git: layout.gitMode, sha: lane.branch.commit_id };
      const x = tip?.x ?? (layout.width - END_PAD / 2);
      if (tip) {
        const fromY = tip.lane.y - offset;
        const d = "M " + x + " " + fromY + " C " + (x - 20) + " " + fromY
          + " " + (x - 20) + " " + y + " " + x + " " + y;
        edges.append(svg("path", { d, class: "dag-edge dag-edge-stub", fill: "none",
          stroke: lane.color, "stroke-dasharray": "5 6", "stroke-width": 2 }));
      } else {
        edges.append(svg("line", { x1: layout.stubX, x2: layout.width, y1: y, y2: y,
          class: "dag-edge dag-edge-stub", stroke: lane.color, "stroke-dasharray": "5 6" }));
      }
      markers.append(commitMarker({ commit, lane, x, git: layout.gitMode }, y, [lane], null));
    }
    canvas.replaceChildren(grid, edges, markers, labels, effects);
  }

  function animateTraveler(path, effects, color) {
    if (motion.matches) return;
    const dot = svg("circle", { r: 7.5, class: "dag-traveler", fill: color });
    dot.style.filter = "drop-shadow(0 0 7px " + color + ")";
    const started = performance.now();
    let length;
    function frame(now) {
      if (!path.isConnected) return;
      length ??= path.getTotalLength();
      const progress = Math.min(1, (now - started) / 650);
      const point = path.getPointAtLength(length * (1 - (1 - progress) ** 3));
      dot.setAttribute("cx", point.x);
      dot.setAttribute("cy", point.y);
      if (!dot.isConnected) effects.append(dot);
      if (progress < 1) requestAnimationFrame(frame);
      else dot.remove();
    }
    requestAnimationFrame(frame);
  }

  function animateRipple(effects, x, y, color) {
    if (motion.matches) return;
    const ring = svg("circle", { cx: x, cy: y, r: 8, fill: "none", stroke: color, "stroke-width": 2 });
    const started = performance.now() + 650;
    function frame(now) {
      if (!effects.isConnected) return;
      const progress = Math.max(0, Math.min(1, (now - started) / 360));
      if (now >= started) {
        ring.setAttribute("r", 8 + 18 * progress);
        ring.setAttribute("opacity", 1 - progress);
        if (!ring.isConnected) effects.append(ring);
      }
      if (progress < 1) requestAnimationFrame(frame);
      else ring.remove();
    }
    requestAnimationFrame(frame);
  }

  function renderMinimap(layout) {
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

  function maxScrollLeft(body) {
    return Math.max(0, body.scrollWidth - body.clientWidth);
  }

  function distanceFromRight(body) {
    return Math.max(0, maxScrollLeft(body) - body.scrollLeft);
  }

  function guardProgrammaticScroll(durationMs) {
    programmaticScrollUntil = Math.max(programmaticScrollUntil, performance.now() + durationMs);
  }

  function pinToLatest(smooth = false) {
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
  function schedulePinToLatest() {
    if (pinFrame) return;
    pinFrame = requestAnimationFrame(() => {
      pinFrame = 0;
      if (followLatest) pinToLatest();
    });
  }

  function onBodyScroll() {
    const body = byId("graph-scroll-body");
    if (distanceFromRight(body) <= FOLLOW_SLACK_PX) followLatest = true;
    else if (performance.now() >= programmaticScrollUntil) followLatest = false;
    syncScroll();
  }

  function onBodyScrollEnd() {
    programmaticScrollUntil = 0;
    onBodyScroll();
  }

  // Direct user input (wheel, drag, keys, minimap) always wins over a programmatic scroll in flight.
  function noteUserScrollIntent() {
    programmaticScrollUntil = 0;
  }

  function applyUserScroll() {
    const body = byId("graph-scroll-body");
    noteUserScrollIntent();
    followLatest = distanceFromRight(body) <= FOLLOW_SLACK_PX;
    syncScroll();
  }

  function syncScroll() {
    const body = byId("graph-scroll-body");
    const rail = byId("graph-rail-lanes");
    rail.style.paddingBottom = Math.max(0, body.offsetHeight - body.clientHeight) + "px";
    rail.scrollTop = body.scrollTop;
    for (const id of ["graph-time-axis", "graph-main-sticky"]) {
      const strip = byId(id);
      strip.style.width = body.clientWidth + "px";
      strip.scrollLeft = body.scrollLeft;
    }
    const viewport = byId("graph-viewport");
    viewport.dataset.scrolledX = String(body.scrollLeft > 8);
    viewport.dataset.atLatest = String(followLatest);
    const jump = byId("graph-jump-latest");
    jump.hidden = followLatest || distanceFromRight(body) <= FOLLOW_SLACK_PX;
    const left = body.scrollWidth ? Math.round(100 * body.scrollLeft / body.scrollWidth) : 0;
    const right = body.scrollWidth ? Math.min(100, Math.round(100 * (body.scrollLeft + body.clientWidth) / body.scrollWidth)) : 100;
    const badge = byId("graph-scroll-badge");
    const windowLabel = left + "–" + right + "% of history";
    badge.hidden = jump.hidden;
    badge.textContent = windowLabel;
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

  function setSource(name) {
    if (source === name || !SOURCES.some(([key]) => key === name)) return;
    source = name;
    followLatest = true;
    if (currentRepo) ensureHistory(currentRepo);
    rerender();
  }

  function buildHistoryBar() {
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

  function buildFooterPager() {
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

  function loadLabel(stats) {
    if (stats.loading) return "Loading…";
    return stats.failed ? "Retry older ▾" : "Load older ▾";
  }

  function refreshHistoryUi() {
    if (!currentRepo) return;
    const stats = historyStats(currentRepo);
    const state = historyFor(currentRepo.repo_id);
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
    const totalLabel = count(stats.total) + (stats.exact ? "" : "+");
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
        ? "Showing 1–" + count(stats.loaded) + " of " + totalLabel + (canLoad ? " ·" : " · start of history")
        : "No history yet";
    }
    for (const button of [byId("graph-load-older"), feedMore]) {
      if (!button) continue;
      button.hidden = !canLoad;
      button.disabled = stats.loading;
      button.textContent = button === feedMore
        ? (stats.loading ? "Loading older commits…" : "Load older commits") : loadLabel(stats);
    }
  }

  function feedHistory(repo) {
    if (!repo?.repo_id) return undefined;
    const { gitMode, sace, git } = historyCommits(repo);
    const list = gitMode ? git : sace.concat(git);
    return list.length ? list : undefined;
  }

  function wrapFeed() {
    const base = api.renderFeed;
    if (typeof base !== "function" || base.saceHistoryWrapped) return;
    const wrapped = function renderFeedWithHistory(repo, commits) {
      if (Array.isArray(repo) || commits) return base.call(this, repo, commits);
      const target = repo && typeof repo === "object" ? repo
        : repo === currentRepo?.repo_id || repo == null ? currentRepo : null;
      return base.call(this, repo, target ? feedHistory(target) : undefined);
    };
    wrapped.saceHistoryWrapped = true;
    api.renderFeed = wrapped;
  }

  function decorateFeed() {
    const feed = byId("feed");
    if (!feed || !currentRepo) return;
    const lookup = new Map();
    const { sace, git } = historyCommits(currentRepo);
    for (const commit of [...sace, ...git, ...historyFor(currentRepo.repo_id).git.commits.values()]) {
      lookup.set(commit.commit_id, commit);
    }
    for (const row of feed.querySelectorAll(".feed-row")) {
      if (row.dataset.historyDecorated === "true") continue;
      row.dataset.historyDecorated = "true";
      const commit = lookup.get(row.dataset.commitId);
      if (!commit) continue;
      const badges = [];
      if (commit.git) badges.push(html("span", "feed-badge feed-badge-git", "Git"));
      const parents = (commit.parents || []).length;
      if (parents > 1 || commit.is_merge) {
        badges.push(html("span", "feed-badge feed-badge-merge", "Merge · " + Math.max(2, parents) + "p"));
      }
      const sha = row.querySelector(".feed-sha");
      if (sha) sha.after(...badges);
      else row.querySelector(".feed-top")?.append(...badges);
      if (!commit.git) continue;
      row.dataset.git = "true";
      const button = row.querySelector("button");
      if (button) button.onclick = () => inspect(commit);
      const meta = row.querySelector(".feed-meta");
      if (meta) {
        meta.textContent = [commit.files_changed != null ? commit.files_changed + " files" : "Git",
          ageLabel(commit.timestamp_ms, api.serverNow?.() ?? Date.now())].filter(Boolean).join(" · ");
      }
    }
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
    if (feed.lastElementChild !== item) feed.append(item);
    refreshHistoryUi();
  }

  function watchFeed() {
    const feed = byId("feed");
    if (!feed) return;
    const observer = new MutationObserver(() => {
      observer.disconnect();
      decorateFeed();
      observer.observe(feed, { childList: true });
    });
    observer.observe(feed, { childList: true });
  }

  function rerender() {
    refreshHistoryUi();
    if (!currentRepo) return;
    currentSignature = undefined;
    renderGraph(currentRepo);
    api.renderFeed?.(currentRepo);
  }

  function wireControls() {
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
    watchFeed();
    const body = byId("graph-scroll-body");
    body.addEventListener("scroll", onBodyScroll, { passive: true });
    body.addEventListener("scrollend", onBodyScrollEnd, { passive: true });
    for (const type of ["wheel", "pointerdown", "touchstart", "keydown"]) {
      body.addEventListener(type, noteUserScrollIntent, { passive: true });
    }
    byId("graph-jump-latest").addEventListener("click", () => pinToLatest(true));
    for (const name of ["active", "all"]) {
      byId("graph-mode-" + name).addEventListener("click", () => {
        if (mode === name) return;
        mode = name;
        renderGraph(currentRepo);
      });
    }
    const track = byId("minimap-track");
    if (track) {
      track.style.touchAction = "none";
      const scrub = event => {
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
        const range = body.scrollWidth - body.clientWidth;
        const offsets = { Home: 0, End: range, ArrowLeft: body.scrollLeft - STEP_X,
          ArrowRight: body.scrollLeft + STEP_X };
        if (!Object.hasOwn(offsets, event.key)) return;
        event.preventDefault();
        body.scrollLeft = offsets[event.key];
        applyUserScroll();
      });
      track.tabIndex = 0;
      track.setAttribute("aria-label", "Scrub commit history");
    }
    new ResizeObserver(() => renderGraph(currentRepo)).observe(body);
  }

  function renderGraph(repo) {
    const body = byId("graph-scroll-body");
    if (!repo || !body) return;
    wireControls();
    wrapFeed();
    const sameRepo = currentRepo && currentRepo.repo_id === repo.repo_id;
    if (!sameRepo) followLatest = true;
    const rightGap = body.scrollWidth - body.scrollLeft;
    const keepRight = anchorRight && sameRepo && !followLatest;
    anchorRight = false;
    currentRepo = repo;
    ensureHistory(repo);
    refreshHistoryUi();
    const signature = JSON.stringify([repo.repo_id, repo.branches, repo.recent_commits, repo.merged_branches,
      repo.git_sync?.last_synced_git_sha, repo.last_commit?.commit_id, body.clientWidth, mode, source,
      showMerged, historyVersion, Math.floor(Date.now() / 60000)]);
    if (signature === currentSignature) {
      playVisibleEvents();
      return;
    }
    currentSignature = signature;
    const layout = buildLayout(repo, body.clientWidth);
    currentLayout = layout;
    for (const [name, label, total] of [["active", "Active", layout.activeCount], ["all", "All", layout.allCount]]) {
      const button = byId("graph-mode-" + name);
      button.textContent = label + " " + total;
      button.setAttribute("aria-pressed", String(mode === name));
      button.classList.toggle("active", mode === name);
    }
    const branchButton = byId("branches-open-btn");
    if (branchButton && !layout.gitMode) branchButton.textContent = "Branches (" + layout.allCount + ")";
    renderRails(layout);
    renderMinimap(layout);
    const empty = byId("dag-empty");
    if (empty) empty.hidden = Boolean(layout.nodes.length);
    drawGraph();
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

  function drawGraph(animations = takeVisibleEvents()) {
    const ticks = renderAxis(currentLayout);
    renderCanvas(byId("graph-main-svg"), currentLayout, ticks, true, animations);
    renderCanvas(byId("graph-svg"), currentLayout, ticks, false, animations);
  }

  function takeVisibleEvents() {
    const events = pending.get(currentRepo.repo_id);
    const visible = new Set();
    if (!events) return visible;
    for (const id of events) {
      if (!currentLayout.points.has(id)) continue;
      visible.add(id);
      events.delete(id);
    }
    if (!events.size) pending.delete(currentRepo.repo_id);
    return visible;
  }

  function playVisibleEvents() {
    const visible = takeVisibleEvents();
    if (visible.size) drawGraph(visible);
  }

  function onLiveCommit(event, repo) {
    if (!event?.commit_id) return;
    const repoId = event.repo_id ?? repo?.repo_id ?? currentRepo?.repo_id;
    if (!pending.has(repoId)) pending.set(repoId, new Set());
    const events = pending.get(repoId);
    events.add(event.commit_id);
    if (events.size > 128) events.delete(events.values().next().value);
    // The poll provides the authoritative parent list, including every parent of a merge.
    if (currentLayout && repoId === currentRepo?.repo_id) {
      playVisibleEvents();
      if (followLatest) schedulePinToLatest();
    }
  }

  api.renderGraph = renderGraph;
  api.onLiveCommit = onLiveCommit;
  api.loadOlderHistory = loadOlder;
  api.setHistorySource = setSource;
})();
"#;

#[cfg(test)]
mod tests {
    use super::JS;

    #[test]
    fn graph_script_is_safe_to_embed() {
        assert!(!JS.contains('#'));
        assert!(!JS.contains("innerHTML"));
    }

    #[test]
    fn graph_script_exposes_topology_and_scrolling_hooks() {
        for marker in [
            "function buildLayout",
            "api.renderGraph = renderGraph",
            "api.onLiveCommit = onLiveCommit",
            "graph-rail-main",
            "graph-rail-lanes",
            "graph-main-svg",
            "graph-svg",
            "graph-scroll-body",
            "graph-time-axis",
            "graph-jump-latest",
            "graph-scroll-badge",
            "minimap-track",
            "minimap-ticks",
            "minimap-window",
            "minimap-label",
            "getPointAtLength",
            "prefers-reduced-motion",
        ] {
            assert!(JS.contains(marker), "missing {marker}");
        }
    }

    #[test]
    fn graph_script_renders_full_sace_and_git_history() {
        for marker in [
            "graph-history-bar",
            "graph-source-",
            "\"Combined\"",
            "\"SACE only\"",
            "\"Git log\"",
            "graph-show-merged",
            "Show merged",
            "Full History (",
            "Showing 1–",
            "Load older ▾",
            "feed-load-older-btn",
            "/git/commits",
            "\"/commits\"",
            "cursor",
            "has_git === false",
            "params.set(\"include_merged\", \"true\")",
            "data.total_commits",
            "data.next_cursor",
            "data.has_more",
            "data.merged_branches",
            "merged?.source_tip",
            "merged.target_branch",
            "Cross-merge · ",
            "Merged → ",
            "dag-merge-outer",
            "dag-merge-inner",
            "GIT HISTORY (",
            "dag-git-bridge",
            "git-sync",
            "window.saceOpenGitCommit",
            "Merge · ",
            "feed-badge-git",
        ] {
            assert!(JS.contains(marker), "missing {marker}");
        }
    }
}
