pub(crate) const JS: &str = r#"
(() => {
  "use strict";

  const ui = window.__saceV3 ||= {};
  const find = id => document.getElementById(id);
  const TAXONOMY = [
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
  const FILTERS = [
    ["all", "All"], ["api", "API"], ["contract", "Contract"], ["moves", "Moves"],
    ["logic", "Logic"], ["ui", "UI"], ["tests", "Tests"], ["chores", "Chores"],
  ];
  const MOVE_LABEL = {
    file_relocated: "relocated", symbol_renamed: "renamed", extracted_helper: "extracted",
    inlined_helper: "inlined", scope_moved: "scope", pure_move: "moved", reordered: "reordered",
    moved_edited: "moved+edited",
  };
  let repo;
  let commits = [];
  let selected = "";
  let entries = [];
  let refactors = {};
  let rowCache = new Map();
  let activeCard = null;
  let filter = "all";
  let mode = "unified";
  let grouping = "file";
  let truncated = false;
  let gitCommit = null;
  let request;
  let returnFocus;

  function el(tag, className, text) {
    const node = document.createElement(tag);
    node.className = className;
    if (text != null) node.textContent = text;
    return node;
  }

  function bind(id, handler) {
    const control = find(id);
    if (control) control.onclick = handler;
  }

  function list(value) {
    return Array.isArray(value) ? value : [];
  }

  function plural(count, word) {
    return count + " " + word + (count === 1 ? "" : "s");
  }

  function messageParts(message, fallback = "No commit message") {
    const lines = (message || "").trim().split(/\r?\n/)
      .filter(line => !/^\s*co-authored-by:/i.test(line));
    const headline = lines.shift()?.trim() || fallback;
    return [headline, lines.join("\n").trim()];
  }

  function age(timestamp) {
    if (ui.relTime) return ui.relTime(timestamp);
    if (!timestamp) return "—";
    const seconds = Math.max(0, Math.floor((Date.now() - timestamp) / 1000));
    if (seconds < 60) return seconds + "s ago";
    if (seconds < 3600) return Math.floor(seconds / 60) + "m ago";
    if (seconds < 86400) return Math.floor(seconds / 3600) + "h ago";
    return Math.floor(seconds / 86400) + "d ago";
  }

  function branchFor(commit) {
    const branches = repo?.branches || [];
    return commit.branch || commit.branch_name
      || branches.find(branch => branch.commit_id === commit.commit_id)?.name;
  }

  function pill(text, kind) {
    return el("span", "pill " + kind, text);
  }

  function agentPill(commit) {
    const agent = commit.agent_id || commit.agent || "Unknown agent";
    const host = commit.host || commit.machine || commit.hostname;
    const badge = pill(host ? agent + " · " + host : agent, "pill-agent feed-agent");
    const swatch = el("span", "agent-swatch");
    swatch.style.backgroundColor = ui.agentColor?.(agent) || "var(--sace-accent-secondary)";
    Object.assign(swatch.style, { display: "inline-block", width: "0.55em", height: "0.55em",
      borderRadius: "50%", marginInlineEnd: "0.45em" });
    badge.prepend(swatch);
    return badge;
  }

  function markFeed() {
    for (const row of find("feed")?.querySelectorAll(".feed-row") || []) {
      const active = row.dataset.commitId === selected;
      row.classList.toggle("selected", active);
      if (active) row.dataset.selected = "true";
      else delete row.dataset.selected;
    }
  }

  function renderFeed(currentRepo, recentCommits) {
    const feed = find("feed");
    if (!feed) return;
    if (Array.isArray(currentRepo)) {
      recentCommits = currentRepo;
      currentRepo = ui.currentRepo?.() || repo;
    }
    if (typeof currentRepo === "string") currentRepo = { repo_id: currentRepo };
    if (selected && repo?.repo_id !== currentRepo?.repo_id) closeInspector();
    repo = currentRepo;
    const live = ui.liveEventsByRepo?.get(repo?.repo_id) || [];
    const byId = new Map();
    for (const commit of [...live, ...(recentCommits || repo?.recent_commits || repo?.commits || [])]) {
      byId.set(commit.commit_id, { ...byId.get(commit.commit_id), ...commit });
    }
    commits = Array.from(byId.values()).sort((a, b) => (b.timestamp_ms || 0) - (a.timestamp_ms || 0));
    const empty = find("feed-empty");
    if (empty) empty.hidden = commits.length > 0;
    const count = find("feed-count");
    if (count) count.textContent = commits.length;
    const fragment = document.createDocumentFragment();
    for (const commit of commits) {
      const row = el("li", "feed-row");
      row.dataset.commitId = commit.commit_id;
      const button = el("button", "feed-open");
      button.type = "button";
      Object.assign(button.style, { display: "block", width: "100%", border: "0", padding: "0",
        background: "transparent", color: "inherit", font: "inherit", textAlign: "start", cursor: "pointer" });
      const top = el("span", "feed-top");
      const changed = commit.changed_symbols ?? commit.symbol_count ?? 0;
      top.append(agentPill(commit), el("span", "feed-sha mono", commit.commit_id.slice(0, 8)),
        el("span", "feed-meta", changed + (changed === 1 ? " symbol · " : " symbols · ") + age(commit.timestamp_ms)));
      const message = el("span", "feed-bottom");
      const branch = branchFor(commit);
      if (branch) message.append(pill(branch, "pill-branch feed-branch"));
      const [headline] = messageParts(commit.message);
      const title = el("span", "feed-msg", headline);
      title.title = headline;
      message.append(title);
      button.append(top, message);
      button.onclick = () => openCommit(commit.commit_id);
      row.append(button);
      fragment.append(row);
    }
    const focusId = feed.contains(document.activeElement)
      ? document.activeElement.closest(".feed-row")?.dataset.commitId : null;
    feed.replaceChildren(fragment);
    if (focusId) {
      Array.from(feed.children).find(row => row.dataset.commitId === focusId)?.firstElementChild
        ?.focus({ preventScroll: true });
    }
    markFeed();
    updateStepper();
  }

  /* ---------- Change taxonomy ---------- */

  function idOf(item) {
    if (typeof item === "string") return item;
    return item?.symbol_id || item?.id || item?.name || "";
  }

  function nameOf(item, fallback = "Imports") {
    if (typeof item === "string") return item;
    return item?.name || item?.display_name || item?.symbol_id || item?.id || fallback;
  }

  function moveInfo(entry) {
    return entry?.move_info || entry?.move || {};
  }

  function moveKindOf(entry) {
    return String(moveInfo(entry).kind || entry?.move_kind || entry?.refactor_kind || "");
  }

  function fromPath(entry) {
    const info = moveInfo(entry);
    return info.from_path || info.old_path || info.from_container || info.from || entry.old_path || "";
  }

  function toPath(entry) {
    const info = moveInfo(entry);
    return info.to_path || info.new_path || info.to_container || info.to || entry.path || "";
  }

  function isPublic(entry) {
    const visibility = String(entry.visibility || entry.new_visibility || "").toLowerCase();
    const signature = String(entry.new_signature || entry.old_signature || "");
    return entry.public_api === true || entry.is_public === true || /^(pub|public|export)$/.test(visibility)
      || /^\s*(export\s|pub\s|public\s)/.test(signature);
  }

  function classify(entry, adapted) {
    const value = String(entry.category || entry.change_category || "").toLowerCase();
    const path = entry.path || "";
    if (/public|external/.test(value)) return "api";
    if (/internal/.test(value)) return "contract";
    if (/contract|api/.test(value)) return isPublic(entry) ? "api" : "contract";
    if (/test|verif|spec/.test(value)) return "tests";
    if (/chore|import|boilerplate|config|deps|format/.test(value)
        || ["imports", "import", "use"].includes(entry.kind) || (!entry.kind && !entry.name)) return "chores";
    if (/^ui$|view|style|component|markup|css|html/.test(value)) return "ui";
    if (/move|refactor|rename/.test(value) || moveKindOf(entry)) return "moves";
    if (adapted.has(entry.symbol_id) || adapted.has(entry.name) || /adapt|caller/.test(value)) return "adapted";
    if (!value && entry.contract_changed) return isPublic(entry) ? "api" : "contract";
    if (value === "logic") return "logic";
    if (!value && (/(^|[/_.-])(tests?|spec|benches|verification)([/_.-]|$)/i.test(path)
        || /^test_/.test(entry.name || ""))) return "tests";
    if (/\.(css|scss|html|tsx|jsx|vue|svelte)$|(^|\/)(ui|ui_v3|components|views|styles)\/|_(css|html|js)\.rs$/i
        .test(path)) return "ui";
    return "logic";
  }

  function category(entry) {
    return entry.ui_cat || "logic";
  }

  function filterKey(cat) {
    return cat === "adapted" ? "contract" : cat;
  }

  function statusFor(entry) {
    if (entry.status === "created" || entry.status === "added") return "added";
    if (entry.status === "deleted" || entry.status === "removed") return "deleted";
    return "modified";
  }

  function fileEntries(files) {
    return list(files).flatMap(file => {
      const path = file.path || file.new_path || file.old_path || "";
      if (list(file.symbols).length) return file.symbols.map(symbol => ({ path, ...symbol }));
      const oldPath = file.old_path || file.previous_path;
      const relocated = oldPath && oldPath !== path;
      return [{
        kind: "file", name: path.split("/").pop() || path, path, status: file.status,
        category: file.category, diff_lines: file.diff_lines || file.lines, diff: file.patch || file.diff,
        old_source: file.old_source, new_source: file.new_source, old_path: oldPath,
        move_info: file.move_info || (relocated
          ? { kind: "file_relocated", from_path: oldPath, to_path: path } : undefined),
      }];
    });
  }

  // A paired cross-file move is a removed row plus an added row whose `move_info` point at each
  // other: keep the target-side row (it renders `from_path → to_path`), hide the tombstone.
  function collapseMovePairs(all) {
    const byId = new Map(all.filter(entry => entry.symbol_id).map(entry => [entry.symbol_id, entry]));
    return all.filter(entry => {
      const partnerId = moveInfo(entry).related_symbol_id;
      if (!partnerId || statusFor(entry) !== "deleted") return true;
      const partner = byId.get(partnerId);
      if (!partner || partner === entry || statusFor(partner) === "deleted") return true;
      if (moveInfo(partner).related_symbol_id !== entry.symbol_id) return true;
      partner.paired_symbol_id ||= entry.symbol_id;
      return false;
    });
  }

  function prepare(data) {
    let symbols = data.changes || data.symbols;
    if (!list(symbols).length && list(data.files).length) symbols = fileEntries(data.files);
    const imports = list(data.imports).map(item => ({ kind: "imports", category: "chore", ...item }));
    const all = [...list(symbols), ...imports];
    const adapted = new Set();
    for (const entry of all) {
      for (const caller of list(entry.adapted_callers)) {
        for (const key of [caller?.symbol_id, caller?.id, caller?.name, typeof caller === "string" && caller]) {
          if (key) adapted.add(key);
        }
      }
    }
    const shown = collapseMovePairs(all);
    for (const entry of shown) entry.ui_cat = classify(entry, adapted);
    return shown;
  }

  /* ---------- Diff lines ---------- */

  function lineKind(value) {
    const kind = String(value || "").toLowerCase();
    if (/^(add|insert|plus|new|\+)/.test(kind)) return "add";
    if (/^(del|remove|minus|old|-)/.test(kind)) return "del";
    if (/^(gap|skip|fold|hunk|sep)/.test(kind)) return "gap";
    return "ctx";
  }

  function ranges(value) {
    return list(value).map(range => Array.isArray(range) ? range : [range?.start, range?.end])
      .filter(([start, end]) => Number.isFinite(start) && Number.isFinite(end) && end > start);
  }

  function normLine(line) {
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

  function parseDiff(diff) {
    const rows = [];
    let oldLine;
    let newLine;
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

  function splitLines(source) {
    return typeof source === "string" && source ? source.replace(/\r?\n$/, "").split(/\r?\n/) : [];
  }

  function trimContext(rows, keep) {
    const changed = rows.map(row => row.type === "add" || row.type === "del");
    if (!changed.includes(true)) return rows;
    const visible = rows.map((row, index) => row.type !== "ctx"
      || changed.slice(Math.max(0, index - keep), index + keep + 1).includes(true));
    const out = [];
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

  function lcsRows(before, after) {
    const a = splitLines(before);
    const b = splitLines(after);
    if (!a.length && !b.length) return [];
    const ops = [];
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
      for (let i = n - 1; i >= 0; i--) {
        for (let j = m - 1; j >= 0; j--) {
          dp[i][j] = midA[i] === midB[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
        }
      }
      let i = 0;
      let j = 0;
      while (i < n && j < m) {
        if (midA[i] === midB[j]) ops.push(["ctx", start + i++, start + j++]);
        else if (dp[i + 1][j] >= dp[i][j + 1]) ops.push(["del", start + i++, null]);
        else ops.push(["add", null, start + j++]);
      }
      while (i < n) ops.push(["del", start + i++, null]);
      while (j < m) ops.push(["add", null, start + j++]);
    } else {
      for (let i = 0; i < n; i++) ops.push(["del", start + i, null]);
      for (let j = 0; j < m; j++) ops.push(["add", null, start + j]);
    }
    for (let k = 0; endA + k < a.length; k++) ops.push(["ctx", endA + k, endB + k]);
    const rows = ops.map(([type, i, j]) => ({
      type, old: i == null ? undefined : i + 1, new: j == null ? undefined : j + 1,
      text: i == null ? b[j] : a[i], highlights: [],
    }));
    return trimContext(rows, 3);
  }

  function tokenRanges(before, after) {
    const ta = before.match(/\w+|\s+|[^\w\s]/g) || [];
    const tb = after.match(/\w+|\s+|[^\w\s]/g) || [];
    let prefix = 0;
    while (prefix < ta.length && prefix < tb.length && ta[prefix] === tb[prefix]) prefix++;
    let suffix = 0;
    while (suffix < ta.length - prefix && suffix < tb.length - prefix
        && ta[ta.length - 1 - suffix] === tb[tb.length - 1 - suffix]) suffix++;
    const shared = ta.slice(0, prefix).join("") + ta.slice(ta.length - suffix).join("");
    if (!shared.trim()) return [[], []];
    const span = (text, tokens) => {
      const head = tokens.slice(0, prefix).join("").length;
      const tail = text.length - tokens.slice(tokens.length - suffix).join("").length;
      return tail > head ? [[head, tail]] : [];
    };
    return [span(before, ta), span(after, tb)];
  }

  function withHighlights(rows) {
    for (let index = 0; index < rows.length;) {
      if (rows[index].type !== "del") { index++; continue; }
      const removed = [];
      const added = [];
      while (rows[index]?.type === "del") removed.push(rows[index++]);
      while (rows[index]?.type === "add") added.push(rows[index++]);
      for (let pair = 0; pair < Math.min(removed.length, added.length); pair++) {
        const left = removed[pair];
        const right = added[pair];
        if (left.highlights.length || right.highlights.length) continue;
        [left.highlights, right.highlights] = tokenRanges(left.text, right.text);
      }
    }
    return rows;
  }

  function rowsFor(item) {
    if (!item || typeof item !== "object") return [];
    if (rowCache.has(item)) return rowCache.get(item);
    let rows;
    const raw = item.diff_lines || item.lines;
    if (list(raw).length) rows = raw.map(normLine);
    else if (typeof item.diff === "string" && item.diff) rows = parseDiff(item.diff);
    else rows = lcsRows(item.old_source ?? item.before, item.new_source ?? item.after);
    rows = withHighlights(rows);
    rowCache.set(item, rows);
    return rows;
  }

  function stats(rows) {
    let add = 0;
    let del = 0;
    for (const row of rows) {
      if (row.type === "add") add++;
      if (row.type === "del") del++;
    }
    return { add, del };
  }

  function gutter(number, side) {
    const cell = el("td", "diff-ln-" + side, number);
    cell.setAttribute("aria-hidden", "true");
    return cell;
  }

  function marked(text, marks, kind) {
    const code = el("code", "");
    let cursor = 0;
    for (const [start, end] of [...marks].sort((x, y) => x[0] - y[0])) {
      const from = Math.max(cursor, Math.min(start, text.length));
      const to = Math.min(end, text.length);
      if (to <= from) continue;
      if (from > cursor) code.append(text.slice(cursor, from));
      code.append(el("mark", "tok tok-" + kind, text.slice(from, to)));
      cursor = to;
    }
    if (cursor < text.length) code.append(text.slice(cursor));
    return code;
  }

  function lineCode(row) {
    if (!row) return el("td", "diff-line-code dl-empty");
    const cell = el("td", "diff-line-code dl-" + row.type);
    const sign = row.type === "add" ? "+" : row.type === "del" ? "−" : " ";
    const code = marked(row.text, row.highlights || [], row.type);
    code.prepend(el("span", "dl-sign", sign));
    cell.append(code);
    return cell;
  }

  function gapText(row) {
    return row.text || (row.count ? "⋯ " + plural(row.count, "unchanged line") + " ⋯" : "⋯");
  }

  function renderLines(rows) {
    if (!rows.length) return el("p", "diff-note", "No line changes.");
    const table = el("table", "diff-table diff-" + mode);
    table.setAttribute("aria-label", mode === "split" ? "Split code diff" : "Unified code diff");
    const body = el("tbody", "");
    table.append(body);
    for (let index = 0; index < rows.length;) {
      const row = rows[index++];
      if (row.type === "gap") {
        const line = el("tr", "dl-gap-row");
        const cell = el("td", "diff-line-code dl-gap", gapText(row));
        cell.colSpan = mode === "split" ? 4 : 3;
        line.append(cell);
        body.append(line);
      } else if (mode === "unified") {
        const line = el("tr", "dl-row-" + row.type);
        line.append(gutter(row.old, "old"), gutter(row.new, "new"), lineCode(row));
        body.append(line);
      } else if (row.type === "ctx") {
        const line = el("tr", "dl-row-ctx");
        line.append(gutter(row.old, "old"), lineCode(row), gutter(row.new, "new"), lineCode(row));
        body.append(line);
      } else {
        const removed = [];
        const added = [];
        let change = row;
        while (change?.type === "del" || change?.type === "add") {
          (change.type === "del" ? removed : added).push(change);
          change = rows[index++];
        }
        if (change) index--;
        for (let pair = 0; pair < Math.max(removed.length, added.length); pair++) {
          const left = removed[pair];
          const right = added[pair];
          const line = el("tr", "dl-row-change");
          line.append(gutter(left?.old, "old"), lineCode(left), gutter(right?.new, "new"), lineCode(right));
          body.append(line);
        }
      }
    }
    return table;
  }

  /* ---------- Building blocks ---------- */

  function catPill(text, cat, className = "") {
    const badge = el("span", "cat-pill " + className, text);
    badge.dataset.cat = cat;
    return badge;
  }

  function fold(className, label, hints = ["Expand", "Collapse"], open = false) {
    const node = el("div", "fold " + className);
    const toggle = el("button", "fold-toggle");
    toggle.type = "button";
    const caret = el("span", "fold-caret");
    const text = el("span", "fold-label");
    const hint = el("span", "fold-hint");
    toggle.append(caret, text, hint);
    const body = el("div", "fold-body");
    const set = value => {
      body.hidden = !value;
      caret.textContent = value ? "▾" : "▸";
      hint.textContent = value ? hints[1] : hints[0];
      toggle.setAttribute("aria-expanded", String(value));
    };
    const setLabel = value => {
      if (typeof value === "string") text.textContent = value;
      else text.replaceChildren(value);
    };
    toggle.onclick = () => set(body.hidden);
    body.saceOpen = () => set(true);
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
  function humanKindLabel(kind, path) {
    const value = String(kind || "").toLowerCase();
    const file = String(path || "");
    if (CONFIG_KINDS.has(value)) {
      if (/(^|\/)\.github\/workflows\//.test(file)) return "job";
      if (/\.toml$/i.test(file)) return "table";
      return "section";
    }
    return KIND_NAMES.get(value) || value.replace(/_/g, " ");
  }

  function kindLabel(entry) {
    if (!entry.kind) return "imports";
    return humanKindLabel(entry.kind, entry.path) || "imports";
  }

  // Config, data and prose files are made of sections, not code.
  function isSectionFile(entry) {
    const kind = String(entry?.kind || "").toLowerCase();
    return CONFIG_KINDS.has(kind) || kind === "document"
      || /\.(ya?ml|toml|json5?|jsonc|ini|cfg|conf|md|mdx|markdown|rst|adoc|txt)$/i.test(String(entry?.path || ""));
  }

  function pathFlow(from, to, className = "path-move") {
    const flow = el("span", className);
    flow.append(el("code", "", from || "—"), el("span", "flow-arrow", "→"), el("code", "", to || "—"));
    return flow;
  }

  function signatureBox(entry) {
    const before = String(entry.old_signature);
    const after = String(entry.new_signature);
    const [left, right] = tokenRanges(before, after);
    const box = el("div", "sig-diff");
    box.dataset.cat = category(entry) === "api" ? "api" : "contract";
    box.append(el("div", "sym-impact-label", "CONTRACT SIGNATURE DIFF"));
    for (const [sign, text, marks, kind] of [["−", before, left, "del"], ["+", after, right, "add"]]) {
      const line = el("div", "sig-line");
      line.dataset.kind = kind;
      line.append(el("span", "dl-sign", sign), marked(text, marks, kind));
      box.append(line);
    }
    return box;
  }

  function callerRows(caller) {
    if (!caller || typeof caller !== "object") caller = { name: caller };
    let rows = rowsFor(caller);
    if (!rows.length) {
      const key = idOf(caller);
      const match = entries.find(entry => entry.symbol_id === key || entry.name === key);
      rows = match ? rowsFor(match) : [];
    }
    return rows.length ? trimContext(rows, 1) : rows;
  }

  function callerList(callers, container) {
    callers.forEach((caller, index) => {
      const item = el("div", "caller-item");
      const name = nameOf(caller, "caller");
      const label = el("span", "caller-name");
      label.append(el("code", "", name));
      if (caller?.path) label.append(el("span", "caller-path", caller.path));
      const section = fold("caller-fold", label, ["", ""], index === 0);
      const rows = callerRows(caller);
      section.body.append(rows.length ? renderLines(rows) : el("p", "diff-note", "Call site updated in this commit."));
      item.append(section.node);
      container.append(item);
    });
  }

  function callerImpact(entry) {
    const adapted = list(entry.adapted_callers);
    const untouched = list(entry.unchanged_callers || entry.untouched_callers);
    const legacy = adapted.length || untouched.length ? [] : list(entry.callers);
    if (!adapted.length && !untouched.length && !legacy.length) return null;
    const box = el("div", "caller-impact");
    box.append(el("div", "sym-impact-label", "CALLER IMPACT"));
    if (adapted.length) {
      const column = el("div", "caller-col caller-adapted");
      column.dataset.cat = "adapted";
      column.append(el("div", "caller-col-head", "✓ " + adapted.length + " Adapted in commit"));
      callerList(adapted, column);
      box.append(column);
    }
    if (untouched.length || legacy.length) {
      const column = el("div", "caller-col caller-untouched sym-callers");
      column.dataset.cat = "untouched";
      const total = legacy.length ? entry.caller_count ?? legacy.length : untouched.length;
      column.append(el("div", "caller-col-head", legacy.length ? "CALLERS (" + total + ")" : total + " Untouched"));
      const chips = el("div", "caller-chips");
      for (const caller of untouched.length ? untouched : legacy) {
        const chip = pill(nameOf(caller, "caller"), "caller-chip");
        if (caller?.path) chip.title = caller.path;
        chips.append(chip);
      }
      column.append(chips);
      box.append(column);
    }
    return box;
  }

  function moveDetails(entry) {
    const kind = moveKindOf(entry);
    const info = moveInfo(entry);
    const box = el("div", "move-detail");
    box.dataset.cat = kind === "moved_edited" ? "contract" : "moves";
    if (kind === "moved_edited" || kind === "file_relocated") {
      box.append(pathFlow(fromPath(entry), toPath(entry)));
    } else if (kind === "symbol_renamed") {
      const badge = el("span", "rename-badge");
      badge.append(el("code", "", info.old_name || info.from_name || info.from || "?"),
        el("span", "flow-arrow", "→"), el("code", "", info.new_name || info.to_name || nameOf(entry)));
      box.append(badge);
      const callers = list(entry.adapted_callers);
      if (callers.length) {
        const section = fold("rename-callers", "✓ " + plural(callers.length, "caller") + " updated", ["Show", "Hide"]);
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
      const flow = el("span", "extract-flow");
      flow.append(el("code", "", "fn " + (extract ? caller : helper)), el("span", "delta-del", "(−" + Math.abs(removed) + ")"),
        el("span", "flow-arrow", extract ? "──extract──▶" : "──inline──▶"),
        el("code", "", "fn " + (extract ? helper : caller)), el("span", "delta-add", "(+" + Math.abs(added) + ")"));
      const net = Math.abs(added) - Math.abs(removed);
      box.append(flow, el("span", "net-delta", "net " + (net > 0 ? "+" : net < 0 ? "−" : "±") + Math.abs(net)));
    } else if (kind === "scope_moved") {
      const scope = el("span", "scope-pill");
      scope.append(el("span", "", (info.from_scope || info.old_scope || "free fn") + " → "
        + (info.to_scope || info.new_scope || "?")));
      const fromVis = info.from_visibility || info.old_visibility;
      const toVis = info.to_visibility || info.new_visibility;
      if (fromVis || toVis) scope.append(el("span", "", " · " + (fromVis || "private") + " → " + (toVis || "private")));
      box.append(scope);
    } else return null;
    return box;
  }

  function symbolBlock(entry, showPath) {
    const cat = category(entry);
    const kind = moveKindOf(entry);
    const card = el("article", "sym-card sym-block");
    card.dataset.cat = cat;
    const head = el("header", "sym-head");
    head.append(pill(kindLabel(entry), "sym-kind"), el("strong", "sym-name mono", nameOf(entry)));
    if (showPath) head.append(el("span", "sym-path", entry.path || "—"));
    head.append(el("span", "sym-head-spacer"));
    const addBadge = (label, status, tone) => {
      const badge = el("span", "sym-badge", label);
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
    const impact = el("div", "sym-impact");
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
      const body = el("div", "sym-body");
      body.append(renderLines(rows));
      card.append(body);
    }
    return card;
  }

  function moveRow(entry) {
    const row = el("div", "move-row");
    row.dataset.cat = category(entry);
    row.append(pill(kindLabel(entry), "sym-kind"), el("strong", "sym-name mono", nameOf(entry)));
    const info = moveInfo(entry);
    const kind = moveKindOf(entry);
    if (kind === "pure_move") row.append(pathFlow(fromPath(entry), toPath(entry)));
    if (kind === "reordered") {
      const before = info.old_rank ?? info.from_rank;
      const after = info.new_rank ?? info.to_rank;
      row.append(el("span", "move-meta", before != null && after != null
        ? "rank " + before + " → " + after : "order_rank changed"));
    }
    if (kind === "file_relocated") row.append(el("span", "move-meta", "✓ identical body"));
    return row;
  }

  function bodyEdits(entry) {
    const info = moveInfo(entry);
    if (Number.isFinite(info.body_edits)) return info.body_edits;
    const counts = stats(rowsFor(entry));
    return counts.add + counts.del;
  }

  function relocateCard(from, to) {
    const section = fold("move-fold relocate-card", "", ["Symbols", "Hide"]);
    let symbols = 0;
    let edits = 0;
    const relabel = () => {
      const label = el("span", "relocate-label");
      label.append(pathFlow(from, to), el("span", "move-meta", " · " + (edits ? "~" + edits + " body edits"
        : "✓ 0 body edits") + " · " + plural(symbols, "symbol")));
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

  function setActive(item, card) {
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

  function reveal(target, stage) {
    for (let node = target; node && node !== stage; node = node.parentElement) {
      if (node.classList?.contains("fold-body") && node.hidden) node.saceOpen?.();
    }
  }

  function focusTarget(item, target) {
    const stage = find("diff-stage");
    reveal(target, stage);
    setActive(item, target);
    const top = target.getBoundingClientRect().top - stage.getBoundingClientRect().top;
    const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    stage.scrollTo({ top: stage.scrollTop + top - 8, behavior: reduced ? "auto" : "smooth" });
  }

  function addOutline(group, entry, target, label) {
    const item = el("button", "outline-item");
    item.type = "button";
    item.dataset.cat = category(entry);
    item.title = entry.path || "";
    item.append(el("span", "outline-dot"), el("span", "outline-name", label || nameOf(entry)));
    const kind = moveKindOf(entry);
    if (kind) item.append(el("span", "outline-tag", MOVE_LABEL[kind] || kind));
    item.onclick = () => focusTarget(item, target);
    group.append(item);
    return item;
  }

  /* ---------- Stage rendering ---------- */

  function renderMembers(members, container, group, inFile) {
    const relocations = new Map();
    let reorder = null;
    let reordered = 0;
    let lastBlock = false;
    const gapLabel = members.some(isSectionFile)
      ? "⋯ unchanged sections in file ⋯" : "⋯ unchanged code in file ⋯";
    const place = node => {
      const block = node.classList.contains("sym-card");
      if (inFile && block && lastBlock) container.append(el("div", "unchanged-divider", gapLabel));
      container.append(node);
      lastBlock = block;
    };
    for (let index = 0; index < members.length; index++) {
      const entry = members[index];
      const kind = moveKindOf(entry);
      if (kind === "pure_move") {
        const run = [entry];
        while (index + 1 < members.length && moveKindOf(members[index + 1]) === "pure_move") run.push(members[++index]);
        const section = fold("move-fold pure-fold", "", ["Expand", "Collapse"]);
        section.setLabel(plural(run.length, "pure move") + " collapsed · ✓ 100% identical AST bodies");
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
        if (!relocations.has(key)) {
          const card = relocateCard(fromPath(entry), toPath(entry));
          relocations.set(key, card);
          place(card.node);
        }
        relocations.get(key).add(entry, group);
      } else {
        const block = symbolBlock(entry, !inFile);
        place(block);
        addOutline(group, entry, block);
      }
    }
    if (reorder) {
      reorder.setLabel(plural(reordered, "symbol") + " reordered · order_rank changed · 0 logic edits");
    }
  }

  function countsText(symbols, chores) {
    const parts = [plural(symbols.length, "change")];
    const counts = new Map();
    for (const entry of symbols) counts.set(category(entry), (counts.get(category(entry)) || 0) + 1);
    for (const [key] of TAXONOMY) {
      if (key !== "chores" && counts.get(key)) parts.push(counts.get(key) + " " + CAT_SHORT.get(key));
    }
    if (chores.length) parts.push(plural(chores.length, "import"));
    return parts.join(" · ");
  }

  function splitPath(path) {
    const cut = path.lastIndexOf("/");
    return cut < 0 ? ["", path] : [path.slice(0, cut + 1), path.slice(cut + 1)];
  }

  // Parent directory for the outline rail: no trailing slash, middle-elided only when very long.
  function dirLabel(dir) {
    const clean = dir.replace(/\/$/, "");
    if (!clean) return "repo root";
    return clean.length > 40 ? clean.slice(0, 14) + "…" + clean.slice(-25) : clean;
  }

  function fileHeading(base, dir) {
    const text = el("span", "outline-file-text");
    text.append(el("strong", "outline-file-name", base), el("span", "outline-file-dir", dirLabel(dir)));
    return text;
  }

  function renderByFile(visible, outline, stage) {
    const files = new Map();
    for (const entry of visible) {
      const path = entry.path || "(unknown file)";
      if (!files.has(path)) files.set(path, []);
      files.get(path).push(entry);
    }
    for (const path of [...files.keys()].sort()) {
      const members = files.get(path);
      const chores = members.filter(entry => category(entry) === "chores");
      const symbols = members.filter(entry => category(entry) !== "chores");
      const [dir, base] = splitPath(path);
      const card = el("section", "file-card");
      const head = el("header", "file-card-head");
      const title = el("span", "file-title mono");
      title.title = path;
      title.append(el("span", "file-dir", dir), el("strong", "file-name", base));
      head.append(title, el("span", "file-counts", countsText(symbols, chores)));
      card.append(head);
      const group = el("div", "outline-group");
      group.dataset.path = path;
      const label = el("div", "outline-section-label outline-file-label");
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
        const marker = { ui_cat: "chores", path, name: "Imports & boilerplate (" + chores.length + ")" };
        addOutline(group, marker, section.node);
        section.node.dataset.cat = "chores";
      }
      const body = el("div", "file-card-body");
      renderMembers(symbols, body, group, true);
      // Git file diffs carry one synthetic `file` row named after the file: fold the header into
      // that single row instead of showing the file twice.
      const solo = members.length === 1 && String(members[0].kind || "").toLowerCase() === "file"
        && nameOf(members[0]) === base;
      const soloItem = solo ? group.querySelector(".outline-item") : null;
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

  function renderByImpact(visible, outline, stage) {
    for (const [key, title] of TAXONOMY) {
      const members = visible.filter(entry => category(entry) === key);
      if (!members.length) continue;
      const group = el("div", "outline-group");
      const label = el("div", "outline-section-label", title);
      label.dataset.section = key;
      label.dataset.cat = key;
      group.append(label);
      const section = el("section", "impact-section");
      section.dataset.cat = key;
      const head = el("header", "impact-section-head");
      head.append(el("span", "", title), el("span", "impact-section-count", String(members.length)));
      section.append(head);
      renderMembers(members, section, group, false);
      stage.append(section);
      outline.append(group);
    }
  }

  function pathName(item) {
    return typeof item === "string" ? item : item?.path || item?.file || item?.from || item?.to || "?";
  }

  function topoFile(item, side) {
    const box = el("div", "topo-file topo-" + side);
    box.append(el("code", "", pathName(item)));
    if (item && typeof item === "object") {
      const edited = item.edited ?? item.edits ?? item.edited_symbols ?? item.body_edits;
      const identical = item.identical === true || item.status === "identical" || edited === 0;
      if (identical) box.append(catPill("✓ identical", "ok"));
      else if (edited != null) box.append(catPill("~" + edited + " edited", "contract"));
      const symbols = item.symbols ?? item.symbol_count;
      if (symbols != null) box.append(el("span", "move-meta", plural(Number(symbols) || list(symbols).length, "symbol")));
    }
    return box;
  }

  function flowCard(kind, lefts, rights, title, note) {
    const card = el("div", "topo-card");
    card.dataset.dir = kind;
    const head = el("div", "topo-head");
    head.append(catPill(title, "moves"), el("span", "move-meta", note));
    const flow = el("div", "topo-flow");
    flow.dataset.dir = kind;
    const rows = Math.max(lefts.length, rights.length, 1);
    flow.style.gridTemplateRows = "repeat(" + rows + ", minmax(38px, auto))";
    const place = (node, row, column) => {
      node.style.gridRow = row;
      node.style.gridColumn = String(column);
      flow.append(node);
    };
    const many = kind === "split" ? rights : lefts;
    const single = kind === "split" ? lefts[0] : rights[0];
    many.forEach((item, index) => {
      const wire = el("div", "topo-wire");
      if (index === 0) wire.classList.add("wire-first");
      if (index === many.length - 1) wire.classList.add("wire-last");
      place(wire, String(index + 1), 2);
      place(topoFile(item, kind === "split" ? "target" : "source"), String(index + 1), kind === "split" ? 3 : 1);
    });
    place(el("div", "topo-stub"), "1 / span " + rows, 2);
    place(topoFile(single, kind === "split" ? "source" : "target"), "1 / span " + rows, kind === "split" ? 1 : 3);
    card.append(head, flow);
    return card;
  }

  function topologyStrip() {
    const splits = list(refactors.file_splits || refactors.splits);
    const merges = list(refactors.file_merges || refactors.merges);
    const covered = new Set(entries.filter(entry => moveKindOf(entry) === "file_relocated")
      .map(entry => fromPath(entry) + "\n" + toPath(entry)));
    const relocations = list(refactors.file_relocations || refactors.relocations || refactors.file_moves)
      .filter(item => !covered.has((item.from_path || item.from || item.old_path) + "\n"
        + (item.to_path || item.to || item.new_path)));
    if (!splits.length && !merges.length && !relocations.length) return null;
    const strip = el("section", "topo-strip");
    strip.append(el("div", "sym-impact-label", "REFACTOR TOPOLOGY"));
    for (const split of splits) {
      const targets = list(split.targets || split.to || split.into);
      strip.append(flowCard("split", [split.source || split.from || split.path], targets,
        "File Split (1 → " + targets.length + ")", "symbols redistributed · bodies preserved"));
    }
    for (const merge of merges) {
      const sources = list(merge.sources || merge.from);
      const pure = sources.every(item => typeof item === "object"
        && (item.identical === true || (item.edited ?? item.edits) === 0));
      strip.append(flowCard("merge", sources, [merge.target || merge.to || merge.into || merge.path],
        "File Merge (" + sources.length + " → 1)", pure ? "✓ 0 red/green noise on pure moves" : "sources unified"));
    }
    for (const item of relocations) {
      const row = el("div", "topo-reloc");
      const edits = item.body_edits ?? item.edits ?? 0;
      const symbols = item.symbols ?? item.symbol_count;
      row.append(catPill("Relocated", "moves"), pathFlow(item.from_path || item.from || item.old_path,
        item.to_path || item.to || item.new_path), el("span", "move-meta", (edits ? "~" + edits + " body edits"
        : "✓ 0 body edits") + (symbols != null ? " · " + plural(Number(symbols) || 0, "symbol") : "")));
      strip.append(row);
    }
    return strip;
  }

  function ensureFilters() {
    const container = find("outline-filter-all")?.parentElement
      || document.querySelector(".outline-filters");
    if (!container || container.dataset.taxonomy === "v4") return;
    container.dataset.taxonomy = "v4";
    container.replaceChildren(...FILTERS.map(([key, label]) => {
      const button = el("button", "filter-chip");
      button.id = "outline-filter-" + key;
      button.type = "button";
      button.dataset.cat = key;
      button.append(el("span", "chip-label", label), el("span", "chip-count", "0"));
      return button;
    }));
  }

  function renderFilters() {
    ensureFilters();
    for (const [key] of FILTERS) {
      const toggle = find("outline-filter-" + key);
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

  function renderSymbols() {
    const outline = find("outline-list");
    const stage = find("diff-stage");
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
    if (!visible.length) stage.append(el("p", "diff-note", "No changes in this view."));
    if (truncated) stage.append(el("p", "diff-note", "Diff truncated. Use sace diff for the full output."));
  }

  /* ---------- Header ---------- */

  function impactPill(text, kind, impact) {
    const badge = pill(text, kind);
    badge.dataset.impact = impact;
    badge.dataset.cat = impact;
    return badge;
  }

  function uniqueCallers(key) {
    const seen = new Set();
    for (const entry of entries) {
      for (const caller of list(entry[key])) seen.add(idOf(caller));
    }
    seen.delete("");
    return seen.size;
  }

  function renderImpact(data, commit) {
    const strip = find("drawer-impact-strip");
    if (!strip) return;
    strip.replaceChildren();
    if (gitCommit) strip.append(impactPill("Git commit", "pill-git", "git"));
    if (commit.agent_id || commit.agent || commit.host) strip.append(agentPill(commit));
    const branch = data.branch || branchFor(commit);
    if (branch) strip.append(pill(branch, "pill-branch"));
    const summary = data.impact_summary || data.impact || {};
    const counts = new Map();
    for (const entry of entries) counts.set(category(entry), (counts.get(category(entry)) || 0) + 1);
    const add = (count, label, impact) => {
      if (count > 0) strip.append(impactPill(label, "impact-pill", impact));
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
    const parts = [];
    if (splits) parts.push(plural(splits, "split"));
    if (merges) parts.push(plural(merges, "merge"));
    if (moves) parts.push(plural(moves, "move"));
    add(parts.length, parts.join(" · "), "moves");
    add(counts.get("ui"), (counts.get("ui") || 0) + " UI", "ui");
    add(counts.get("logic"), (counts.get("logic") || 0) + " Logic", "logic");
    add(counts.get("tests"), (counts.get("tests") || 0) + " Tests", "tests");
    add(counts.get("chores"), (counts.get("chores") || 0) + " Chores", "chores");
    const status = { added: 0, modified: 0, deleted: 0 };
    for (const entry of entries) {
      if (category(entry) !== "chores") status[statusFor(entry)]++;
    }
    const added = summary.symbols_added ?? status.added;
    const modified = summary.symbols_modified ?? status.modified;
    const deleted = summary.symbols_removed ?? status.deleted;
    strip.append(pill("+" + added + " added · ~" + modified + " mod · -" + deleted + " del", "pill-count mono"));
    if ((summary.mvcc_clean ?? data.mvcc_clean) === true) strip.append(impactPill("✓ MVCC clean", "pill-ok", "clean"));
    const downstream = find("outline-downstream");
    if (!downstream) return;
    const verified = summary.callers_verified ?? data.callers_verified;
    const broken = summary.broken_refs ?? data.broken_refs;
    const labels = [];
    if (verified != null) labels.push(verified + " callers verified");
    if (broken != null) labels.push(broken + " broken refs");
    downstream.textContent = labels.join(" / ");
    downstream.hidden = labels.length === 0;
  }

  // Step to a feed neighbour through the opener of its own history: a Git-sourced row (Git log)
  // has no SACE commit, so `openCommit` would 404 on it.
  function openEntry(commit) {
    if (commit.git || commit.kind === "git") {
      const open = window.saceOpenGitCommit || openGitCommit;
      return open((ui.currentRepo?.() || repo)?.repo_id, commit.sha || commit.commit_id, commit);
    }
    return openCommit(commit.commit_id);
  }

  function updateStepper() {
    const index = commits.findIndex(commit => commit.commit_id === selected);
    for (const [id, offset] of [["drawer-prev", -1], ["drawer-next", 1]]) {
      const button = find(id);
      if (!button) continue;
      const target = index < 0 ? null : commits[index + offset];
      button.disabled = !target;
      button.onclick = target ? () => openEntry(target) : null;
    }
  }

  function renderHeading(message, fallback) {
    const [headline, notes] = messageParts(message, fallback);
    const heading = find("drawer-headline");
    heading.textContent = headline;
    heading.title = headline;
    const toggle = find("drawer-notes-toggle");
    const panel = find("drawer-notes-body");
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

  function closeInspector() {
    const wrap = find("inspector-drawer");
    if (!wrap || wrap.hidden) return;
    request?.abort();
    wrap.hidden = true;
    const previous = selected;
    selected = "";
    gitCommit = null;
    markFeed();
    updateStepper();
    if (returnFocus?.isConnected) returnFocus.focus({ preventScroll: true });
    else {
      Array.from(find("feed")?.children || []).find(row => row.dataset.commitId === previous)
        ?.firstElementChild?.focus({ preventScroll: true });
    }
    returnFocus = null;
  }

  let loading = false;

  function ensureViewToggle() {
    if (find("diff-group-file")) return;
    const toolbar = find("diff-mode-unified")?.closest(".drawer-toolbar");
    if (!toolbar) return;
    const group = el("div", "segmented view-toggle");
    group.setAttribute("role", "group");
    group.setAttribute("aria-label", "Group changes");
    for (const [value, label] of [["file", "By File"], ["impact", "By Impact"]]) {
      const button = el("button", "", label);
      button.id = "diff-group-" + value;
      button.type = "button";
      group.append(button);
    }
    toolbar.prepend(group);
  }

  function setPressed(button, active) {
    button.setAttribute("aria-pressed", String(active));
    button.classList.toggle("active", active);
  }

  function bindControls() {
    for (const id of ["commit-backdrop", "drawer-back", "drawer-close"]) bind(id, closeInspector);
    ensureViewToggle();
    const drawer = find("commit-drawer");
    const wrapButton = find("diff-wrap-btn");
    if (drawer && wrapButton) {
      wrapButton.onclick = () => {
        const wrap = drawer.dataset.wrap !== "true";
        drawer.dataset.wrap = String(wrap);
        wrapButton.setAttribute("aria-pressed", String(wrap));
      };
    }
    for (const value of ["unified", "split"]) {
      const button = find("diff-mode-" + value);
      if (!button) continue;
      setPressed(button, mode === value);
      button.onclick = () => {
        mode = value;
        bindControls();
        if (!loading && entries.length) renderSymbols();
      };
    }
    for (const value of ["file", "impact"]) {
      const button = find("diff-group-" + value);
      if (!button) continue;
      setPressed(button, grouping === value);
      button.onclick = () => {
        grouping = value;
        bindControls();
        if (!loading && entries.length) renderSymbols();
      };
    }
  }

  async function loadInspector(path, fallbackPath, commit, title, repoOverride) {
    const wrap = find("inspector-drawer");
    const stage = find("diff-stage");
    if (!wrap || !stage) return;
    if (wrap.hidden) returnFocus = document.activeElement;
    wrap.hidden = false;
    request?.abort();
    const controller = new AbortController();
    request = controller;
    entries = [];
    refactors = {};
    rowCache = new Map();
    truncated = false;
    filter = "all";
    renderSymbols();
    for (const [key] of FILTERS) bind("outline-filter-" + key, null);
    loading = true;
    renderHeading(commit.message, title);
    const sha = find("drawer-sha");
    const parentAge = find("drawer-parent-age");
    if (sha) sha.textContent = commit.commit_id?.slice(0, 8) || "";
    if (parentAge) {
      const parents = (commit.parents || []).map(parent => String(parent).slice(0, 8)).join(" + ");
      parentAge.textContent = [parents, commit.timestamp_ms && age(commit.timestamp_ms)]
        .filter(Boolean).join(" · ");
    }
    find("drawer-impact-strip")?.replaceChildren();
    if (find("outline-downstream")) find("outline-downstream").hidden = true;
    stage.replaceChildren(el("p", "diff-note", "Loading symbol diff…"));
    markFeed();
    updateStepper();
    bindControls();
    find("drawer-close")?.focus({ preventScroll: true });
    try {
      const repoId = repoOverride || (ui.currentRepo?.() || repo)?.repo_id;
      if (!repoId) throw new Error("No repository selected");
      const base = "/v1/repos/" + encodeURIComponent(repoId);
      const options = {
        headers: ui.authHeaders?.() || {}, signal: controller.signal, cache: "no-store", redirect: "error",
      };
      let response = await fetch(base + path, options);
      const mime = response.headers.get("content-type") || "";
      if (fallbackPath && (response.status === 404 || (response.ok && !mime.includes("json")))) {
        response = await fetch(base + fallbackPath, options);
      }
      if (!response.ok) throw new Error("Diff request failed");
      const payload = await response.json();
      if (controller.signal.aborted) return;
      const data = payload.result || payload;
      refactors = data.refactors || {};
      entries = prepare(data);
      truncated = !!data.truncated;
      renderHeading(data.message || data.summary || commit.message, title);
      renderImpact(data, { ...commit, ...data });
      renderSymbols();
    } catch {
      if (!controller.signal.aborted) stage.replaceChildren(el("p", "diff-note", "Could not load this diff."));
    } finally {
      if (request === controller) loading = false;
    }
  }

  function openCommit(commitId) {
    selected = commitId;
    gitCommit = null;
    const commit = commits.find(item => item.commit_id === commitId) || { commit_id: commitId };
    const id = encodeURIComponent(commitId);
    return loadInspector("/commits/" + id + "/diff", "/diff?commit=" + id,
      commit, "Commit " + commitId.slice(0, 8));
  }

  function openBranchDiff(branchName) {
    selected = "";
    gitCommit = null;
    const branch = repo?.branches?.find(item => item.name === branchName);
    const commit = { branch: branchName, agent_id: branch?.last_agent_id };
    return loadInspector("/branches/diff?branch=" + encodeURIComponent(branchName) + "&base=main",
      null, commit, branchName + " vs main");
  }

  function openGitCommit(repoId, sha, meta = {}) {
    const id = String(sha || "");
    if (!id) return Promise.resolve();
    // Keep the row selected so the stepper can walk on across SACE and Git history.
    selected = id;
    const targetRepo = repoId || (ui.currentRepo?.() || repo)?.repo_id;
    gitCommit = { repoId: targetRepo, sha: id };
    const stamp = meta.timestamp_ms ?? (Number(meta.timestamp) < 1e12 ? Number(meta.timestamp) * 1000 : meta.timestamp);
    const commit = {
      commit_id: id, message: meta.message || meta.subject || meta.summary, parents: meta.parents,
      timestamp_ms: Number.isFinite(stamp) ? stamp : undefined,
      agent: meta.author || meta.author_name || meta.agent_id,
    };
    return loadInspector("/git/commits/" + encodeURIComponent(id) + "/diff", null, commit,
      "Git commit " + id.slice(0, 8), targetRepo);
  }

  document.addEventListener("keydown", event => {
    const wrap = find("inspector-drawer");
    if (event.key === "Escape" && wrap && !wrap.hidden) {
      event.preventDefault();
      closeInspector();
    }
  });

  Object.assign(ui, { renderFeed, openCommit, openBranchDiff, openGitCommit, closeInspector });
  window.saceOpenGitCommit = openGitCommit;
})();
"#;

#[cfg(test)]
mod tests {
    use super::JS;

    #[test]
    fn inspector_script_is_safe_to_embed() {
        assert!(!JS.contains('#'));
        assert!(!JS.contains("innerHTML"));
    }

    #[test]
    fn inspector_script_wires_dashboard_controls() {
        for expected in [
            "renderFeed",
            "openCommit",
            "openBranchDiff",
            "closeInspector",
            "feed",
            "inspector-drawer",
            "commit-backdrop",
            "drawer-back",
            "drawer-close",
            "drawer-headline",
            "drawer-notes-toggle",
            "drawer-impact-strip",
            "outline-list",
            "outline-filter-",
            "outline-downstream",
            "diff-stage",
            "diff-mode-",
            "diff-wrap-btn",
            "drawer-prev",
            "drawer-next",
            "drawer-notes-body",
            "commit-drawer",
        ] {
            assert!(JS.contains(expected), "missing inspector hook {expected}");
        }
    }

    #[test]
    fn inspector_script_renders_v4_diff_surfaces() {
        for expected in [
            "openGitCommit",
            "window.saceOpenGitCommit",
            "function openEntry(commit)",
            "() => openEntry(target)",
            "function collapseMovePairs(all)",
            "related_symbol_id",
            "value === \"logic\"",
            "/git/commits/",
            "diff-group-",
            "By File",
            "By Impact",
            "PUBLIC API (EXTERNAL)",
            "INTERNAL CONTRACTS",
            "MOVES & REFACTORS",
            "ADAPTED CALLERS",
            "CONTRACT SIGNATURE DIFF",
            "CALLER IMPACT",
            "Adapted in commit",
            "adapted_callers",
            "unchanged_callers",
            "diff_lines",
            "highlights",
            "file_splits",
            "file_merges",
            "file_relocated",
            "symbol_renamed",
            "extracted_helper",
            "inlined_helper",
            "scope_moved",
            "pure_move",
            "reordered",
            "moved_edited",
            "MOVED + EDITED",
            "identical AST bodies",
            "never counted under Logic",
            "unchanged code in file",
            "unchanged sections in file",
            "function humanKindLabel(kind, path)",
            "outline-file-name",
            "outline-file-item",
        ] {
            assert!(
                JS.contains(expected),
                "missing inspector v4 surface {expected}"
            );
        }
    }

    #[test]
    fn inspector_signature_box_requires_both_signatures() {
        assert!(JS.contains("entry.old_signature && entry.new_signature"));
        assert!(!JS.contains("\"SIGNATURE\""));
        assert!(!JS.contains("@@ -0,0"));
    }
}
