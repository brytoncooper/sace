pub(crate) const JS: &str = r#"
(() => {
  "use strict";

  const ui = window.__saceV3 ||= {};
  const find = id => document.getElementById(id);
  const groups = [
    ["api", "CONTRACT / API CHANGES", "API"],
    ["logic", "LOGIC CHANGES", "Logic"],
    ["tests", "TESTS & VERIFICATION", "Tests"],
  ];
  let repo;
  let commits = [];
  let selected = "";
  let entries = [];
  let activeCard = null;
  let filter = "all";
  let mode = "unified";
  let truncated = false;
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

  function category(entry) {
    const value = String(entry.category || "").toLowerCase();
    if (/contract|api/.test(value)) return "api";
    if (/test|verif/.test(value)) return "tests";
    if (value === "logic") return "logic";
    if (entry.contract_changed) return "api";
    if (/(^|[/_.-])(tests?|spec|benches|verification)([/_.-]|$)/i.test(entry.path || "")
        || /^test_/.test(entry.name || "")) return "tests";
    return "logic";
  }

  function statusFor(entry) {
    if (entry.status === "created" || entry.status === "added") return "added";
    if (entry.status === "deleted" || entry.status === "removed") return "deleted";
    return "modified";
  }

  function impactPill(text, kind, impact) {
    const badge = pill(text, kind);
    badge.dataset.impact = impact;
    return badge;
  }

  function renderImpact(data, commit, symbols) {
    const strip = find("drawer-impact-strip");
    strip.replaceChildren();
    if (commit.agent_id || commit.agent || commit.host) strip.append(agentPill(commit));
    const branch = data.branch || branchFor(commit);
    if (branch) strip.append(pill(branch, "pill-branch"));
    const summary = data.impact_summary || data.impact || {};
    const contracts = summary.contracts_changed ?? summary.contract_changed
      ?? symbols.filter(symbol => symbol.contract_changed).length;
    const callers = new Set(symbols.flatMap(symbol => (symbol.callers || []).map(caller =>
      caller.symbol_id || caller.id || caller.name || caller)));
    const impacted = summary.callers_impacted ?? callers.size;
    if (contracts > 0) strip.append(impactPill(contracts + " contract changed", "pill-warn", "contract"));
    if (impacted > 0) strip.append(impactPill(impacted + " callers impacted", "pill-info", "callers"));
    const counts = { added: 0, modified: 0, deleted: 0 };
    for (const symbol of symbols) counts[statusFor(symbol)]++;
    const added = summary.symbols_added ?? counts.added;
    const modified = summary.symbols_modified ?? counts.modified;
    const deleted = summary.symbols_removed ?? counts.deleted;
    strip.append(pill("+" + added + " added · ~" + modified + " mod · -" + deleted + " del", "pill-count mono"));
    if ((summary.mvcc_clean ?? data.mvcc_clean) === true) strip.append(impactPill("✓ MVCC clean", "pill-ok", "clean"));
    const downstream = find("outline-downstream");
    const verified = summary.callers_verified ?? data.callers_verified;
    const broken = summary.broken_refs ?? data.broken_refs;
    const labels = [];
    if (verified != null) labels.push(verified + " callers verified");
    if (broken != null) labels.push(broken + " broken refs");
    downstream.textContent = labels.join(" / ");
    downstream.hidden = labels.length === 0;
  }

  function parseDiff(diff) {
    const rows = [];
    let oldLine;
    let newLine;
    let inHunk = false;
    for (const line of diff.replace(/\r?\n$/, "").split(/\r?\n/)) {
      const hunk = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(line);
      if (hunk) {
        oldLine = Number(hunk[1]);
        newLine = Number(hunk[2]);
        inHunk = true;
        rows.push({ type: "hunk", text: line });
      } else if (inHunk) {
        switch (line[0]) {
          case " ": rows.push({ type: "context", old: oldLine++, new: newLine++, text: line.slice(1) }); break;
          case "-": rows.push({ type: "delete", old: oldLine++, text: line.slice(1) }); break;
          case "+": rows.push({ type: "add", new: newLine++, text: line.slice(1) }); break;
          default: rows.push({ type: "note", text: line });
        }
      }
    }
    return rows;
  }

  function gutter(number, side) {
    const cell = el("td", "diff-ln-" + side, number);
    cell.setAttribute("aria-hidden", "true");
    return cell;
  }

  function lineCode(row, prefix = "") {
    const kind = row?.type === "delete" ? "del" : row?.type;
    const cell = el("td", "diff-line-code" + (kind ? " diff-" + kind : ""));
    cell.append(el("code", "", row ? prefix + row.text : ""));
    return cell;
  }

  function sourceRows(source, type, side) {
    if (typeof source !== "string" || !source) return [];
    return source.replace(/\r?\n$/, "").split(/\r?\n/).map((text, index) => ({
      type, [side]: index + 1, text
    }));
  }

  function renderCode(diff, before, after) {
    const patchRows = diff ? parseDiff(diff) : [];
    const rows = patchRows.length ? patchRows : [
      ...sourceRows(before, "delete", "old"),
      ...sourceRows(after, "add", "new")
    ];
    if (!rows.length) return el("p", "diff-note", "No line changes.");
    const table = el("table", "diff-table diff-" + mode);
    table.setAttribute("aria-label", mode === "split" ? "Split code diff" : "Unified code diff");
    const body = el("tbody", "");
    table.append(body);
    for (let index = 0; index < rows.length;) {
      const row = rows[index++];
      if (row.type === "hunk" || row.type === "note") {
        const line = el("tr", "");
        const cell = lineCode(row);
        cell.colSpan = mode === "split" ? 4 : 3;
        line.append(cell);
        body.append(line);
      } else if (mode === "unified") {
        const line = el("tr", "");
        const prefix = row.type === "add" ? "+" : row.type === "delete" ? "-" : " ";
        line.append(gutter(row.old, "old"), gutter(row.new, "new"), lineCode(row, prefix));
        body.append(line);
      } else if (row.type === "context") {
        const line = el("tr", "");
        line.append(gutter(row.old, "old"), lineCode(row), gutter(row.new, "new"), lineCode(row));
        body.append(line);
      } else {
        const removed = [];
        const added = [];
        let change = row;
        while (change?.type === "delete" || change?.type === "add") {
          (change.type === "delete" ? removed : added).push(change);
          change = rows[index++];
        }
        if (change) index--;
        for (let pair = 0; pair < Math.max(removed.length, added.length); pair++) {
          const left = removed[pair];
          const right = added[pair];
          const line = el("tr", "");
          line.append(gutter(left?.old, "old"), lineCode(left), gutter(right?.new, "new"), lineCode(right));
          body.append(line);
        }
      }
    }
    return table;
  }

  function impactDetails(entry) {
    const callers = entry.callers || [];
    const impact = el("div", "sym-impact");
    if ((entry.old_signature || entry.new_signature) && entry.old_signature !== entry.new_signature) {
      const signature = el("div", "sym-signature");
      signature.append(el("span", "sym-impact-label", "SIGNATURE"),
        el("code", "signature-old", entry.old_signature || "—"),
        el("span", "signature-arrow", "→"),
        el("code", "signature-new", entry.new_signature || "—"));
      impact.append(signature);
    }
    if (callers.length) {
      const list = el("div", "sym-callers");
      list.append(el("span", "sym-impact-label", "CALLERS (" + (entry.caller_count ?? callers.length) + ")"));
      for (const caller of callers) {
        const name = typeof caller === "string" ? caller : caller.name || caller.symbol_id || caller.id;
        const chip = pill(name, "caller-chip");
        if (caller.path) chip.title = caller.path;
        list.append(chip);
      }
      impact.append(list);
    }
    return impact;
  }

  function symbolCard(entry) {
    const card = el("article", "sym-card");
    const head = el("header", "sym-head");
    const kind = entry.kind === "function" ? "fn" : entry.kind || "imports";
    head.append(pill(kind, "sym-kind"), el("strong", "sym-name mono", entry.name || "Imports"),
      el("span", "sym-path", entry.path || "—"));
    const addBadge = (label, status) => {
      const badge = el("span", "sym-badge", label);
      badge.dataset.status = status;
      head.append(badge);
    };
    if (category(entry) === "api") addBadge("Contract changed", "contract");
    const status = statusFor(entry);
    if (status === "added") addBadge("Added", "added");
    if (status === "deleted") addBadge("Deleted", "deleted");
    card.append(head);
    const impact = impactDetails(entry);
    if (impact.childElementCount) card.append(impact);
    const before = entry.old_source ?? entry.before;
    const after = entry.new_source ?? entry.after;
    if (entry.diff || typeof before === "string" || typeof after === "string") {
      card.append(renderCode(entry.diff, before, after));
    }
    return card;
  }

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

  function renderSymbols() {
    const outline = find("outline-list");
    const stage = find("diff-stage");
    outline.replaceChildren();
    stage.replaceChildren();
    stage.scrollTop = 0;
    activeCard = null;
    const grouped = new Map(groups.map(([key]) => [key, []]));
    for (const entry of entries) grouped.get(category(entry)).push(entry);
    for (const [key, title, label] of [["all", "", "All"], ...groups]) {
      const toggle = find("outline-filter-" + key);
      if (toggle) {
        toggle.textContent = label + " " + (grouped.get(key)?.length ?? entries.length);
        toggle.setAttribute("aria-pressed", String(filter === key));
        toggle.classList.toggle("active", filter === key);
        toggle.onclick = () => { filter = key; renderSymbols(); };
      }
      const members = grouped.get(key);
      if (!members?.length || (filter !== "all" && filter !== key)) continue;
      const group = el("div", "outline-group");
      group.append(el("div", "outline-section-label", title));
      for (const entry of members) {
        const card = symbolCard(entry);
        const item = el("button", "outline-item", entry.name || "Imports");
        item.type = "button";
        item.title = entry.path || "";
        item.onclick = () => {
          setActive(item, card);
          const top = card.getBoundingClientRect().top - stage.getBoundingClientRect().top;
          const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
          stage.scrollTo({ top: stage.scrollTop + top, behavior: reduced ? "auto" : "smooth" });
        };
        group.append(item);
        stage.append(card);
      }
      outline.append(group);
    }
    if (!stage.childElementCount) stage.append(el("p", "diff-note", "No changes in this view."));
    if (truncated) stage.append(el("p", "diff-note", "Diff truncated. Use sace diff for the full output."));
  }

  function updateStepper() {
    const index = commits.findIndex(commit => commit.commit_id === selected);
    for (const [id, offset] of [["drawer-prev", -1], ["drawer-next", 1]]) {
      const button = find(id);
      if (!button) continue;
      const target = index < 0 ? null : commits[index + offset];
      button.disabled = !target;
      button.onclick = target ? () => openCommit(target.commit_id) : null;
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

  function bindControls() {
    for (const id of ["commit-backdrop", "drawer-back", "drawer-close"]) bind(id, closeInspector);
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
      button.setAttribute("aria-pressed", String(mode === value));
      button.classList.toggle("active", mode === value);
      button.onclick = () => {
        mode = value;
        bindControls();
        if (!loading && entries.length) renderSymbols();
      };
    }
  }

  async function loadInspector(path, fallbackPath, commit, title) {
    const wrap = find("inspector-drawer");
    const stage = find("diff-stage");
    if (!wrap || !stage) return;
    if (wrap.hidden) returnFocus = document.activeElement;
    wrap.hidden = false;
    request?.abort();
    const controller = new AbortController();
    request = controller;
    entries = [];
    truncated = false;
    filter = "all";
    renderSymbols();
    for (const key of ["all", ...groups.map(([key]) => key)]) {
      bind("outline-filter-" + key, null);
    }
    loading = true;
    renderHeading(commit.message, title);
    const sha = find("drawer-sha");
    const parentAge = find("drawer-parent-age");
    if (sha) sha.textContent = commit.commit_id?.slice(0, 8) || "";
    if (parentAge) {
      const parents = (commit.parents || []).map(parent => parent.slice(0, 8)).join(" + ");
      parentAge.textContent = [parents, commit.timestamp_ms && age(commit.timestamp_ms)]
        .filter(Boolean).join(" · ");
    }
    find("drawer-impact-strip").replaceChildren();
    find("outline-downstream").hidden = true;
    stage.replaceChildren(el("p", "diff-note", "Loading symbol diff…"));
    markFeed();
    updateStepper();
    bindControls();
    find("drawer-close")?.focus({ preventScroll: true });
    try {
      const repoId = (ui.currentRepo?.() || repo)?.repo_id;
      if (!repoId) throw new Error("No repository selected");
      const base = "/v1/repos/" + encodeURIComponent(repoId);
      const options = {
        headers: ui.authHeaders(), signal: controller.signal, cache: "no-store", redirect: "error",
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
      const symbols = data.changes || data.symbols || [];
      entries = [...symbols, ...(data.imports || [])];
      truncated = !!data.truncated;
      renderHeading(data.message || commit.message, title);
      renderImpact(data, { ...commit, ...data }, symbols);
      renderSymbols();
    } catch {
      if (!controller.signal.aborted) stage.replaceChildren(el("p", "diff-note", "Could not load this diff."));
    } finally {
      if (request === controller) loading = false;
    }
  }

  function openCommit(commitId) {
    selected = commitId;
    const commit = commits.find(item => item.commit_id === commitId) || { commit_id: commitId };
    const id = encodeURIComponent(commitId);
    return loadInspector("/commits/" + id + "/diff", "/diff?commit=" + id,
      commit, "Commit " + commitId.slice(0, 8));
  }

  function openBranchDiff(branchName) {
    selected = "";
    const branch = repo?.branches?.find(item => item.name === branchName);
    const commit = { branch: branchName, agent_id: branch?.last_agent_id };
    return loadInspector("/branches/diff?branch=" + encodeURIComponent(branchName) + "&base=main",
      null, commit, branchName + " vs main");
  }

  document.addEventListener("keydown", event => {
    const wrap = find("inspector-drawer");
    if (event.key === "Escape" && wrap && !wrap.hidden) {
      event.preventDefault();
      closeInspector();
    }
  });

  Object.assign(ui, { renderFeed, openCommit, openBranchDiff, closeInspector });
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
}
