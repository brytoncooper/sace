pub(crate) const JS: &str = r#"
(() => {
  "use strict";

  window.__saceV3 ??= {};
  const find = id => document.getElementById(id);
  const number = new Intl.NumberFormat();
  const decimal = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });
  const colors = ["--sace-stripe1", "--sace-stripe3", "--sace-status-success"];
  const laneInfo = [
    ["fast_ast", "Fast AST parsing", "budget-seg-fast"],
    ["compile", "Compile & check", "budget-seg-compile"],
    ["test", "Isolated test runs", "budget-seg-test"]
  ];
  const expandedRepos = new Set();

  function element(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = text;
    return node;
  }

  function setText(id, text) {
    const node = find(id);
    if (node) node.textContent = text;
  }

  function setRows(id, rows, emptyMessage) {
    const node = find(id);
    if (!node) return;
    node.replaceChildren(...(rows.length ? rows : [element("p", "muted", emptyMessage)]));
  }

  function count(value, singular, plural = singular + "s") {
    return value == null ? "— " + plural
      : number.format(value) + " " + (value === 1 ? singular : plural);
  }

  function mib(value) {
    return value == null ? "—" : decimal.format(value) + " MiB";
  }

  function relativeTime(now, timestamp, recent = "just now") {
    if (timestamp == null) return "—";
    const seconds = Math.max(0, Math.floor((now - timestamp) / 1000));
    if (seconds < 5) return recent;
    if (seconds < 60) return seconds + "s ago";
    if (seconds < 3600) return Math.floor(seconds / 60) + "m ago";
    if (seconds < 86400) return Math.floor(seconds / 3600) + "h ago";
    return Math.floor(seconds / 86400) + "d ago";
  }

  function statusColor(tone) {
    return { good: "--sace-status-success", warn: "--sace-status-warning", bad: "--sace-status-danger" }[tone];
  }

  function dot(tone, color) {
    const node = element("span", "dot");
    node.setAttribute("aria-hidden", "true");
    node.dataset.tone = tone;
    if (color) node.style.backgroundColor = "var(" + color + ")";
    return node;
  }

  function svgPath(attributes) {
    const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
    for (const [name, value] of Object.entries(attributes)) path.setAttribute(name, value);
    return path;
  }

  function drawSparkline(id, history, color) {
    const svg = find(id);
    if (!svg) return;
    const values = (history ?? []).filter(Number.isFinite);
    svg.replaceChildren();
    if (!values.length) return;
    if (values.length === 1) values.push(values[0]);
    const width = 140;
    const height = 30;
    const min = Math.min(...values);
    const range = Math.max(...values) - min || 1;
    const points = values.map((value, index) => [
      index * width / (values.length - 1),
      27 - (value - min) * 24 / range
    ]);
    let line = "M" + points[0].join(",");
    for (let index = 1; index < points.length; index++) {
      const [prevX, prevY] = points[index - 1];
      const [x, y] = points[index];
      const middle = (prevX + x) / 2;
      line += " C" + [middle, prevY, middle, y, x, y].join(",");
    }
    const paint = "var(" + color + ")";
    svg.classList.add("tile-spark");
    svg.setAttribute("viewBox", "0 0 " + width + " " + height);
    svg.setAttribute("preserveAspectRatio", "none");
    svg.append(
      svgPath({ d: line + " V" + height + " H0 Z", fill: paint, "fill-opacity": 0.18 }),
      svgPath({ d: line, fill: "none", stroke: paint, "stroke-width": 1.6,
        "stroke-linecap": "round", "vector-effect": "non-scaling-stroke" })
    );
  }

  function renderRuntime(status, history, cpu) {
    const { active_workers: active = 0, worker_capacity: capacity = 0, queue_depth: queued = 0 } =
      status.compiler ?? {};
    const tx = status.transactions ?? {};
    const minutes = Math.floor((status.uptime_seconds ?? 0) / 60);
    setText("rt-uptime", "up " + Math.floor(minutes / 60) + "h " + (minutes % 60) + "m");
    setText("rt-cpu", Number.isFinite(cpu) ? decimal.format(cpu) + "%" : "—");
    setText("rt-cpu-sub", "Process CPU");
    const bytes = status.process?.rss_bytes;
    setText("rt-ram", mib(bytes == null ? null : bytes / 1048576));
    setText("rt-ram-sub", "Resident memory");
    setText("rt-workers", number.format(active) + " / " + number.format(capacity));
    setText("rt-workers-sub", number.format(queued) + " queued");
    setText("rt-tx", tx.active == null ? "—" : number.format(tx.active));
    setText("rt-tx-sub", tx.complete === false ? "Partial lease count" : count(tx.leases, "active lease"));

    [history.cpu, history.ram, history.tx].forEach((series, index) => {
      drawSparkline(["cpu-spark", "ram-spark", "tx-spark"][index], series, colors[index]);
    });

    const slots = find("worker-slots");
    if (slots) {
      const filled = capacity > 0 && active > 0
        ? Math.min(12, Math.max(1, Math.round(active * 12 / capacity))) : 0;
      slots.classList.add("slot-bar");
      slots.setAttribute("aria-hidden", "true");
      slots.replaceChildren(...Array.from({ length: 12 }, (_, index) => {
        const pip = element("span", index < filled ? "slot-pip active" : "slot-pip");
        pip.dataset.active = String(index < filled);
        return pip;
      }));
    }
  }

  function renderBudget(memory) {
    const pressure = {
      green: ["Pressure normal", "good"],
      yellow: ["Elevated", "warn"],
      red: ["High", "bad"]
    }[memory.pressure] ?? ["—", ""];
    const pill = find("budget-pressure");
    if (pill) {
      pill.classList.add("pressure-pill");
      pill.textContent = pressure[0];
      pill.dataset.tone = pressure[1];
      const tone = pressure[1] === "warn" ? "warning" : pressure[1] === "bad" ? "danger" : "success";
      pill.style.color = "var(--sace-status-" + tone + ")";
      pill.style.backgroundColor = "var(--sace-status-" + tone + "-surface)";
    }
    const { used_mib: used, limit_mib: limit } = memory;
    const percentage = limit > 0 ? Math.min(100, Math.max(0, (used ?? 0) * 100 / limit)) : 0;
    setText("budget-used", mib(used));
    setText("budget-of", "of " + mib(limit));
    const bar = find("budget-bar");
    if (bar) {
      bar.classList.add("seg-meter-track");
      bar.removeAttribute("aria-hidden");
      bar.setAttribute("role", "meter");
      bar.setAttribute("aria-label", "Memory budget used");
      bar.setAttribute("aria-valuemin", "0");
      bar.setAttribute("aria-valuemax", "100");
      bar.setAttribute("aria-valuenow", String(Math.round(percentage)));
      bar.setAttribute("aria-valuetext", mib(used) + " used of " + mib(limit));
    }
    const lanes = new Map((memory.lanes ?? []).map(lane => [lane.name, lane]));
    const weights = laneInfo.map(([name]) => lanes.get(name)?.admitted ?? 0);
    const total = weights.reduce((sum, weight) => sum + weight, 0);
    find("lanes-list")?.classList.add("lane-list");
    setRows("lanes-list", laneInfo.map(([name, label, segment], index) => {
      const lane = lanes.get(name);
      const laneClass = segment.replace("budget-", "");
      const fill = find(segment);
      if (fill) {
        // The API exposes cumulative admissions, so they estimate the split of current usage.
        const share = total ? weights[index] / total : 1 / laneInfo.length;
        fill.classList.add(laneClass);
        fill.style.width = percentage * share + "%";
      }
      const row = element("li", "lane-row");
      const indicator = dot("");
      indicator.classList.add("lane-dot", laneClass);
      const admitted = element("span", "lane-admitted mono", number.format(lane?.admitted ?? 0) + " admitted");
      admitted.style.color = "var(--sace-status-success)";
      const rejected = element("span", "lane-rejected mono", number.format(lane?.rejected ?? 0) + " rejected");
      if (lane?.rejected > 0) rejected.style.color = "var(--sace-status-danger)";
      row.append(indicator, element("span", "lane-name", label), admitted, rejected);
      return row;
    }));
  }

  function renderMachines(clients, now) {
    const machines = new Map();
    for (const client of clients) {
      const name = client.host || client.ip || "localhost";
      if (!machines.has(name)) machines.set(name, { name, ips: new Set(), agents: new Set(), calls: 0, seen: null });
      const machine = machines.get(name);
      if (client.ip) machine.ips.add(client.ip);
      if (client.agent_id) machine.agents.add(client.agent_id);
      machine.calls += client.calls ?? 0;
      if (client.last_seen_ms != null) machine.seen = Math.max(machine.seen ?? 0, client.last_seen_ms);
    }
    setText("machines-count", count(machines.size, "machine"));
    const ordered = Array.from(machines.values()).sort((left, right) => (right.seen ?? 0) - (left.seen ?? 0));
    setRows("machines-grid", ordered.map(machine => {
      const card = element("article", "machine-tile");
      const title = element("div", "machine-name");
      const seen = relativeTime(now, machine.seen, "live now");
      const live = seen === "live now";
      const indicator = dot(live ? "good" : "", live ? "--sace-status-success" : "--sace-stripe3");
      indicator.classList.add("machine-dot");
      title.append(element("strong", "machine-host mono", machine.name));
      const summary = [...machine.ips, count(machine.agents.size, "agent")].join(" · ");
      const agents = element("div", "machine-subtitle", summary);
      agents.title = [...machine.agents].join(", ");
      title.append(agents);
      const stats = element("div", "machine-stats mono", count(machine.calls, "call"));
      stats.append(element("div", "machine-recency", seen));
      card.append(indicator, title, stats);
      return card;
    }), "No recent clients.");
  }

  function syncLabel(sync, now) {
    if (!sync) return "Local only";
    if (sync.state === "conflict") return count(sync.conflicts, "conflict");
    if (sync.auto_sync_outcome === "error") return "Last sync failed";
    switch (sync.state) {
      case "up_to_date":
        return "In sync" + (sync.last_synced_at_ms == null ? ""
          : " · " + relativeTime(now, sync.last_synced_at_ms));
      case "ahead": return number.format(sync.ahead ?? 0) + " ahead of Git";
      case "behind": return number.format(sync.behind ?? 0) + " behind Git";
      case "diverged": return number.format(sync.ahead ?? 0) + " ahead · " + number.format(sync.behind ?? 0) + " behind";
      case "unavailable": return "Sync unavailable";
      default: return sync.auto_sync_interval_seconds == null ? "Local only" : "Awaiting first sync";
    }
  }

  function renderRepos(repos, now) {
    find("repos-list")?.classList.add("repo-list");
    const restoreFocus = document.activeElement?.dataset.serverRepo;
    const rows = repos.map((repo, index) => {
      const id = repo.repo_id;
      const card = element("div", "repo-item");
      const row = element("button", "repo-row repo-trigger");
      Object.assign(row.style, { display: "flex", flexWrap: "wrap", alignItems: "center",
        gap: "0.5rem", width: "100%", border: "0", color: "inherit", textAlign: "start" });
      row.type = "button";
      row.dataset.serverRepo = id;
      const health = repo.db_health === "healthy" ? "good" : repo.db_health === "unavailable" ? "bad" : "warn";
      const title = element("span", "repo-name");
      const healthDot = dot(health, statusColor(health));
      healthDot.classList.add("machine-dot");
      healthDot.style.display = "inline-block";
      healthDot.style.marginInlineEnd = "0.4rem";
      healthDot.title = repo.db_health ?? "Unknown health";
      title.append(healthDot, element("strong", "mono", id));

      const summary = count(repo.symbol_count, "symbol") + " · " + count(repo.branches?.length, "branch", "branches");
      const storage = mib(repo.db_bytes == null ? null : repo.db_bytes / 1048576)
        + (repo.wal_bytes >= 1048576 ? " + " + mib(repo.wal_bytes / 1048576) + " WAL" : "");
      const conflict = repo.git_sync?.state === "conflict";
      const sync = element("span", "repo-sync", syncLabel(repo.git_sync, now));
      if (conflict) {
        sync.style.color = "var(--sace-status-danger)";
        sync.title = "Show conflict details and language adapters";
      }

      const adapters = repo.adapters ?? [];
      const healthy = adapters.filter(adapter => adapter.health === "healthy").length;
      const pill = element("span", "pill adapter-health mono", healthy + "/" + adapters.length);
      pill.dataset.tone = healthy === adapters.length ? "good" : "warn";
      pill.setAttribute("aria-label", healthy + " of " + adapters.length + " adapters healthy");

      const panel = element("div", "adapter-panel");
      panel.id = "server-adapters-" + index;
      if (conflict) {
        const detail = syncLabel(repo.git_sync, now) + " on " + (repo.git_sync.tracking_ref || "origin-main")
          + " · " + number.format(repo.git_sync.ahead ?? 0) + " ahead · "
          + number.format(repo.git_sync.behind ?? 0) + " behind";
        panel.append(element("p", "repo-conflict", detail));
      }
      if (!adapters.length) panel.append(element("span", "muted", "No language adapters loaded."));
      for (const adapter of adapters) {
        const chip = element("span", "adapter-chip");
        const tone = adapter.health === "healthy" ? "good" : adapter.health === "respawning" ? "warn" : "bad";
        chip.title = adapter.language + " · " + adapter.health;
        const label = adapter.health === "healthy" ? adapter.language : adapter.language + " · " + adapter.health;
        const indicator = dot(tone, statusColor(tone));
        indicator.classList.add("adapter-dot");
        chip.append(indicator, document.createTextNode(label));
        panel.append(chip);
      }

      function setExpanded(expanded) {
        row.setAttribute("aria-expanded", String(expanded));
        row.dataset.expanded = String(expanded);
        panel.hidden = !expanded;
      }

      row.setAttribute("aria-controls", panel.id);
      setExpanded(expandedRepos.has(id));
      row.addEventListener("click", () => {
        if (expandedRepos.has(id)) expandedRepos.delete(id);
        else expandedRepos.add(id);
        setExpanded(expandedRepos.has(id));
      });
      row.append(title, element("span", "repo-counts muted", summary), element("span", "repo-storage mono", storage), sync, pill);
      card.append(row, panel);
      return card;
    });
    const currentIds = new Set(repos.map(repo => repo.repo_id));
    for (const id of expandedRepos) {
      if (!currentIds.has(id)) expandedRepos.delete(id);
    }
    setRows("repos-list", rows, "No hosted repositories.");
    if (restoreFocus != null) {
      rows.find(card => card.firstElementChild.dataset.serverRepo === restoreFocus)
        ?.firstElementChild.focus({ preventScroll: true });
    }
  }

  function renderTools(telemetry) {
    find("tools-list")?.classList.add("tool-list");
    setText("tools-meta", count(telemetry.calls ?? 0, "call")
      + " · " + number.format(telemetry.estimated_tokens ?? 0) + " est. tokens");
    const tools = [...(telemetry.tools ?? [])].sort((left, right) => right.calls - left.calls);
    const mostCalls = Math.max(1, ...tools.map(tool => tool.calls ?? 0));
    setRows("tools-list", tools.map((tool, index) => {
      const row = element("div", "tool-row");
      const track = element("span", "tool-bar");
      track.setAttribute("aria-hidden", "true");
      const fill = element("span", "tool-bar-fill");
      fill.style.width = (tool.calls ?? 0) * 100 / mostCalls + "%";
      fill.style.backgroundColor = "var(" + colors[index % colors.length] + ")";
      track.append(fill);
      row.append(
        element("span", "tool-name mono", tool.tool),
        track,
        element("span", "tool-calls mono", count(tool.calls, "call")),
        element("span", "tool-latency mono", tool.p50_ms == null ? "—" : decimal.format(tool.p50_ms) + " ms"),
        element("span", "tool-tokens mono", number.format(tool.estimated_tokens ?? 0) + " tokens")
      );
      return row;
    }), "No MCP tool calls recorded.");
  }

  function renderServer(status, cpu) {
    const app = window.__saceV3;
    const state = app.getState?.() ?? app;
    const history = state.history ?? {};
    const snapshot = status ?? state.status ?? state.latestStatus;
    if (!snapshot) return;
    const now = snapshot.sampled_at_ms ?? Date.now();
    renderRuntime(snapshot, history, cpu ?? history.cpu?.at(-1));
    renderBudget(snapshot.memory_budget ?? {});
    renderMachines(snapshot.recent_clients ?? [], now);
    renderRepos(snapshot.repos ?? [], now);
    renderTools(snapshot.telemetry ?? {});
  }

  window.__saceV3.renderServer = renderServer;
  find("repo-add")?.addEventListener("click", () => window.__saceV3.openAddDialog());
})();
"#;

#[cfg(test)]
mod tests {
    use super::JS;

    #[test]
    fn server_script_uses_safe_dom_and_expected_hooks() {
        assert!(!JS.contains('#'));
        assert!(!JS.contains("innerHTML"));
        for hook in [
            "rt-uptime",
            "cpu-spark",
            "ram-spark",
            "tx-spark",
            "worker-slots",
            "budget-pressure",
            "budget-bar",
            "budget-seg-fast",
            "budget-seg-compile",
            "budget-seg-test",
            "lanes-list",
            "machines-grid",
            "machines-count",
            "repos-list",
            "adapter-panel",
            "repo-add",
            "tools-list",
            "tools-meta",
            "window.__saceV3.renderServer = renderServer",
        ] {
            assert!(JS.contains(hook), "missing Server page hook: {hook}");
        }
    }
}
