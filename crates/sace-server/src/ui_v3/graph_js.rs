pub(crate) const JS: &str = r#"
(() => {
  "use strict";

  const api = window.__saceV3 || (window.__saceV3 = {});
  const byId = id => document.getElementById(id);
  const svgNS = "http://www.w3.org/2000/svg";
  const LANE_H = 78;
  const PINNED_H = 64;
  const STEP_X = 64;
  const START_X = 30;
  const END_PAD = 96;
  const RECENT_MS = 24 * 60 * 60 * 1000;
  const motion = window.matchMedia("(prefers-reduced-motion: reduce)");
  const pending = new Map();
  let mode = "active";
  let currentRepo;
  let currentLayout;
  let currentSignature;
  let wired = false;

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
    return id.slice(0, 8);
  }

  function ageLabel(timestamp, now = Date.now()) {
    if (!timestamp) return "";
    const minutes = Math.floor(Math.max(0, now - timestamp) / 60000);
    if (minutes < 1) return "Now";
    if (minutes < 60) return minutes + "m ago";
    const hours = Math.floor(minutes / 60);
    return hours < 24 ? hours + "h ago" : Math.floor(hours / 24) + "d ago";
  }

  function buildLayout(repo, viewportWidth) {
    const history = (repo.recent_commits || []).filter(commit => commit.commit_id);
    const commits = new Map(history.map(commit => [commit.commit_id, commit]));
    const branches = repo.branches || [];
    const main = branches.find(branch => branch.name === "main")
      || { name: "main", commit_id: repo.last_commit?.commit_id };
    const others = branches.filter(branch => branch.name !== "main");
    const now = api.serverNow?.() ?? Date.now();
    const active = others.filter(branch => {
      const timestamp = branch.last_commit_ms ?? commits.get(branch.commit_id)?.timestamp_ms;
      return timestamp ? now - timestamp <= RECENT_MS : commits.has(branch.commit_id);
    });
    const visible = mode === "all" ? others.slice() : active;
    const newestVisible = new Map();
    for (const branch of visible) {
      let id = branch.commit_id;
      while (commits.has(id)) {
        const commit = commits.get(id);
        const timestamp = Math.max(newestVisible.get(branch.name) ?? 0, commit.timestamp_ms ?? 0);
        newestVisible.set(branch.name, timestamp);
        id = commit.parents?.[0];
      }
    }
    visible.sort((left, right) =>
      Number(newestVisible.has(right.name)) - Number(newestVisible.has(left.name))
      || (newestVisible.get(right.name) ?? 0) - (newestVisible.get(left.name) ?? 0)
      || (right.last_commit_ms ?? 0) - (left.last_commit_ms ?? 0)
      || left.name.localeCompare(right.name));
    const colors = new Map(others.map((branch, index) => [branch.name, (index % 4) + 1]));
    const lanes = [main, ...visible].map((branch, index) => ({
      branch,
      y: index === 0 ? PINNED_H / 2 : PINNED_H + LANE_H * (index - 0.5),
      color: "var(--lane-" + (colors.get(branch.name) ?? 0) + ")"
    }));

    // Walk first parents from each ref, reserving main's ancestry and assigning shared commits once.
    const owners = new Map();
    for (const lane of lanes) {
      let id = lane.branch.commit_id;
      while (commits.has(id) && !owners.has(id)) {
        owners.set(id, lane);
        id = commits.get(id).parents?.[0];
      }
    }
    const hidden = new Set();
    for (const branch of others) {
      if (visible.includes(branch)) continue;
      let id = branch.commit_id;
      while (commits.has(id) && !owners.has(id) && !hidden.has(id)) {
        hidden.add(id);
        id = commits.get(id).parents?.[0];
      }
    }

    // Ensure parents appear to the left even if commit clocks disagree.
    const ordered = [];
    const visited = new Set();
    function visit(commit) {
      if (!commit || visited.has(commit.commit_id)) return;
      visited.add(commit.commit_id);
      for (const parent of commit.parents || []) visit(commits.get(parent));
      ordered.push(commit);
    }
    history.slice().sort((left, right) => (left.timestamp_ms || 0) - (right.timestamp_ms || 0))
      .forEach(visit);

    const shown = ordered.filter(commit => !hidden.has(commit.commit_id));
    const columns = Math.max(1, shown.length - 1);
    const step = Math.max(STEP_X, (viewportWidth - START_X - END_PAD) / columns);
    const nodes = shown.map((commit, index) => ({
      commit,
      lane: owners.get(commit.commit_id) || lanes[0],
      x: START_X + index * step
    }));
    const points = new Map(nodes.map(node => [node.commit.commit_id, node]));
    const mainAncestors = new Set();
    const upstream = [main.commit_id];
    while (upstream.length) {
      const id = upstream.pop();
      if (!id || mainAncestors.has(id)) continue;
      mainAncestors.add(id);
      upstream.push(...(commits.get(id)?.parents || []));
    }

    return {
      activeCount: active.length + 1,
      allCount: others.length + 1,
      height: Math.max(1, lanes.length - 1) * LANE_H,
      lanes,
      mainAncestors,
      nodes,
      now,
      points,
      width: Math.ceil(Math.max(viewportWidth, START_X + (shown.length - 1) * step + END_PAD))
    };
  }

  function isGitTracking(branch, repo) {
    if (!branch) return false;
    const tracking = repo?.git_sync?.tracking_ref;
    return Boolean(branch.is_tracking || branch.name === "origin-main" || (tracking && branch.name === tracking));
  }

  function renderRails(layout) {
    const rows = layout.lanes.map(({ branch, color }, index) => {
      const row = html(index === 0 ? "div" : "button", "rail-lane");
      row.style.height = (index === 0 ? PINNED_H : LANE_H) + "px";
      row.style.setProperty("--lane-color", color);
      const isGit = isGitTracking(branch, currentRepo);
      const nameWrap = html("span", "rail-name");
      nameWrap.append(html("span", "rail-name-text", branch.name));
      if (isGit) nameWrap.append(html("span", "rail-git-badge", "Git"));
      row.append(nameWrap);
      let subtitle = "tracks " + (currentRepo?.git_sync?.tracking_ref || "origin-main");
      if (index === 0) {
        row.append(html("span", "rail-stat", "pinned"));
      } else {
        row.type = "button";
        row.addEventListener("click", () => api.openBranchDiff?.(branch.name));
        const ahead = branch.commits_ahead || 0;
        const added = branch.symbols_added || 0;
        const modified = branch.symbols_modified || 0;
        if (isGit) {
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

  function showTooltip(event, node) {
    const tooltip = byId("dag-tooltip");
    if (!tooltip) return;
    const commit = node.commit;
    const target = event.currentTarget.getBoundingClientRect();
    const hosts = currentRepo?.agent_hosts || {};
    const host = Object.hasOwn(hosts, commit.agent_id) ? hosts[commit.agent_id] : null;
    const summary = [shortId(commit.commit_id), commit.agent_id, host, ageLabel(commit.timestamp_ms)]
      .filter(Boolean).join(" · ");
    tooltip.replaceChildren(
      html("div", "tip-head mono", summary),
      html("div", "tip-msg", commit.message || "No commit message"),
      html("div", "tip-sub", (commit.changed_symbols || 0) + " changed")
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

  function commitMarker(node, y, tips) {
    const { commit, lane, x } = node;
    const marker = svg("g", {
      class: "dag-node", role: "button", tabindex: "0",
      "aria-label": "Inspect commit " + shortId(commit.commit_id),
      transform: "translate(" + x + " " + y + ")", color: lane.color
    });
    marker.append(svg("circle", { r: 16, fill: "transparent" }));
    if (tips.length) {
      marker.append(
        svg("circle", { r: 14, class: "dag-tip-halo", fill: "currentColor", opacity: 0.15 }),
        svg("circle", { r: 10, class: "dag-tip-ring", fill: "none", stroke: "currentColor" })
      );
    }
    if (commit.is_merge || (commit.parents || []).length > 1) {
      marker.append(svg("rect", {
        x: -5, y: -5, width: 10, height: 10, rx: 1,
        transform: "rotate(45)", class: "dag-merge", stroke: "currentColor"
      }));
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
    marker.addEventListener("click", () => api.openCommit?.(commit.commit_id));
    marker.addEventListener("keydown", event => {
      if (event.key === "Escape") hideTooltip();
      if (event.key !== "Enter" && event.key !== " ") return;
      event.preventDefault();
      api.openCommit?.(commit.commit_id);
    });
    return marker;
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
    const effects = svg("g", { "pointer-events": "none", "aria-hidden": "true" });

    for (const lane of layout.lanes) {
      const y = lane.y - offset;
      if (y < 0 || y > height) continue;
      grid.append(svg("line", { x1: 0, x2: layout.width, y1: y, y2: y, class: "dag-rail" }));
    }
    for (const { x } of ticks) {
      grid.append(svg("line", { x1: x, x2: x, y1: 0, y2: height, class: "dag-rail dag-gridline" }));
    }

    const laneTips = new Map(layout.lanes.map(lane => [lane, layout.points.get(lane.branch.commit_id)]));
    for (const node of layout.nodes) {
      const { commit, lane, x } = node;
      const y = lane.y - offset;
      for (const [index, parentId] of (commit.parents || []).entries()) {
        const parent = layout.points.get(parentId);
        const fromLane = parent?.lane || layout.lanes[0];
        const fromY = fromLane.y - offset;
        if ((Math.max(y, fromY) < 0) || (Math.min(y, fromY) > height)) continue;
        const fromX = parent?.x ?? 0;
        const midX = (fromX + x) / 2;
        const d = "M " + fromX + " " + fromY + " C " + midX + " " + fromY
          + " " + midX + " " + y + " " + x + " " + y;
        const color = index > 0 ? fromLane.color : lane.color;
        const dash = parent ? {} : { "stroke-dasharray": "6 7" };
        const glow = svg("path", { d, class: "dag-edge-glow", stroke: color, ...dash });
        const path = svg("path", { d, class: parent ? "dag-edge" : "dag-edge dag-edge-stub", stroke: color, ...dash });
        edges.append(glow, path);
        if (animations.has(commit.commit_id)) animateTraveler(path, effects, color);
      }

      if (y < 0 || y > height) continue;
      markers.append(commitMarker(node, y, laneTips.get(lane) === node ? [lane] : []));
      if (animations.has(commit.commit_id)) animateRipple(effects, x, y, lane.color);
    }

    // Keep shared and out-of-window tips visible in their own rows.
    for (const [lane, tip] of laneTips) {
      if (!lane.branch.commit_id || tip?.lane === lane) continue;
      const y = lane.y - offset;
      if (y < 0 || y > height) continue;
      const commit = tip?.commit ?? { commit_id: lane.branch.commit_id, timestamp_ms: lane.branch.last_commit_ms };
      const x = tip?.x ?? (layout.width - END_PAD / 2);
      if (tip) {
        const fromY = tip.lane.y - offset;
        const d = "M " + x + " " + fromY + " C " + (x - 20) + " " + fromY
          + " " + (x - 20) + " " + y + " " + x + " " + y;
        edges.append(svg("path", { d, class: "dag-edge dag-edge-stub", fill: "none",
          stroke: lane.color, "stroke-dasharray": "5 6", "stroke-width": 2 }));
      } else {
        edges.append(svg("line", { x1: 0, x2: layout.width, y1: y, y2: y,
          class: "dag-edge dag-edge-stub", stroke: lane.color, "stroke-dasharray": "5 6" }));
      }
      markers.append(commitMarker({ commit, lane, x }, y, [lane]));
    }
    canvas.replaceChildren(grid, edges, markers, effects);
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
    byId("graph-viewport").dataset.scrolledX = String(body.scrollLeft > 8);
    const remaining = body.scrollWidth - body.clientWidth - body.scrollLeft;
    const jump = byId("graph-jump-latest");
    jump.hidden = remaining < 48;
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
    const body = byId("graph-scroll-body");
    body.addEventListener("scroll", syncScroll, { passive: true });
    byId("graph-jump-latest").addEventListener("click", () => {
      body.scrollTo({ left: body.scrollWidth, behavior: motion.matches ? "instant" : "smooth" });
    });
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
        syncScroll();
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
    const sameRepo = currentRepo && currentRepo.repo_id === repo.repo_id;
    const atLatest = !sameRepo || body.scrollWidth - body.clientWidth - body.scrollLeft < 48;
    currentRepo = repo;
    const signature = JSON.stringify([repo.repo_id, repo.branches, repo.recent_commits,
      repo.last_commit?.commit_id, body.clientWidth, mode, Math.floor(Date.now() / 60000)]);
    if (signature === currentSignature) {
      playVisibleEvents();
      return;
    }
    currentSignature = signature;
    const layout = buildLayout(repo, body.clientWidth);
    currentLayout = layout;
    for (const [name, label, count] of [["active", "Active", layout.activeCount], ["all", "All", layout.allCount]]) {
      const button = byId("graph-mode-" + name);
      button.textContent = label + " " + count;
      button.setAttribute("aria-pressed", String(mode === name));
      button.classList.toggle("active", mode === name);
    }
    const branchButton = byId("branches-open-btn");
    if (branchButton) branchButton.textContent = "Branches (" + layout.allCount + ")";
    renderRails(layout);
    renderMinimap(layout);
    const empty = byId("dag-empty");
    if (empty) empty.hidden = Boolean(layout.nodes.length);
    drawGraph();
    if (atLatest) body.scrollLeft = body.scrollWidth;
    if (!sameRepo) body.scrollTop = 0;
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
    if (currentLayout && repoId === currentRepo?.repo_id) playVisibleEvents();
  }

  api.renderGraph = renderGraph;
  api.onLiveCommit = onLiveCommit;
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
}
