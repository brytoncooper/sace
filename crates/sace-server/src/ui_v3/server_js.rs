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
  const WINDOW_LABELS = {
    "15m": "Last 15 minutes",
    "1h": "Last 1 hour",
    "24h": "Last 24 hours",
    "7d": "Last 7 days"
  };
  const WINDOW_MS = { "15m": 900000, "1h": 3600000, "24h": 86400000, "7d": 604800000 };
  const DAY_MS = 86400000;
  const dateTime = new Intl.DateTimeFormat(undefined, {
    month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hourCycle: "h23"
  });
  const clock = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  let toolsView = "tool";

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

  function humanBytes(value) {
    if (!Number.isFinite(value)) return "—";
    const mebibytes = value / 1048576;
    return mebibytes >= 1024 ? (mebibytes / 1024).toFixed(2) + " GiB"
      : number.format(Math.round(mebibytes)) + " MiB";
  }

  function compactNumber(value) {
    if (!Number.isFinite(value)) return "—";
    if (value >= 1e6) return decimal.format(value / 1e6) + "M";
    if (value >= 1e5) return number.format(Math.round(value / 1e3)) + "k";
    if (value >= 1e3) return decimal.format(value / 1e3) + "k";
    return number.format(Math.round(value));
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
    setText("rt-cpu-sub", "Process tree CPU (100% = 1 core)");
    const server = status.server ?? {};
    const bytes = server.total_rss_bytes ?? status.process?.rss_bytes;
    setText("rt-ram", mib(bytes == null ? null : bytes / 1048576));
    renderRamSplit(server, bytes);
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

  function groupBytes(group) {
    if (Number.isFinite(group?.rss_bytes)) return group.rss_bytes;
    if (Number.isFinite(group?.rss_mib)) return group.rss_mib * 1048576;
    return 0;
  }

  function groupProcs(group) {
    const procs = group?.count ?? group?.procs ?? group?.process_count;
    return Number.isFinite(procs) ? procs : null;
  }

  function groupLabel(group) {
    return group?.name ?? group?.label ?? group?.command ?? "adapter";
  }

  function renderRamSplit(server, total) {
    const groups = Array.isArray(server.adapter_groups) ? server.adapter_groups : [];
    const serverBytes = server.server_rss_bytes;
    const summed = groups.reduce((sum, group) => sum + groupBytes(group), 0);
    const procs = groups.reduce((sum, group) => sum + (groupProcs(group) ?? 0), 0);
    let adapters = server.adapters_rss_bytes ?? (groups.length ? summed : null);
    if (adapters == null && Number.isFinite(serverBytes) && Number.isFinite(total)) {
      adapters = Math.max(0, total - serverBytes);
    }
    const warm = server.adapter_process_count ?? server.warm_adapters ?? (groups.length ? procs : null);
    const sub = find("rt-ram-sub");
    if (Number.isFinite(serverBytes)) {
      let text = humanBytes(serverBytes) + " server";
      if (Number.isFinite(adapters)) {
        text += " + " + humanBytes(adapters);
        if (Number.isFinite(warm)) text += " (" + count(warm, "warm adapter") + ")";
      }
      setText("rt-ram-sub", text);
    } else {
      setText("rt-ram-sub", "Resident memory");
    }
    const sorted = [...groups].sort((left, right) => groupBytes(right) - groupBytes(left));
    const describe = group => {
      const procCount = groupProcs(group);
      return groupLabel(group) + " · " + (procCount == null ? "" : count(procCount, "proc") + " · ")
        + humanBytes(groupBytes(group));
    };
    if (sub) {
      sub.title = ["Total resident " + humanBytes(total), ...sorted.map(describe)].join("\n");
    }
    const details = find("ram-breakdown");
    if (details) details.hidden = !groups.length;
    setText("ram-breakdown-total", groups.length && Number.isFinite(adapters) ? humanBytes(adapters) : "");
    const list = find("ram-groups");
    if (!list) return;
    const largest = Math.max(1, ...sorted.map(groupBytes));
    list.replaceChildren(...sorted.map((group, index) => {
      const row = element("li", "ram-group-row");
      row.title = describe(group);
      const label = element("span", "ram-group-label mono", groupLabel(group));
      const groupCount = groupProcs(group);
      const meta = element("span", "ram-group-meta mono",
        (groupCount == null ? "" : count(groupCount, "proc") + " · ") + humanBytes(groupBytes(group)));
      const track = element("span", "ram-group-bar");
      track.setAttribute("aria-hidden", "true");
      const fill = element("span", "ram-group-fill");
      fill.style.width = groupBytes(group) * 100 / largest + "%";
      fill.style.backgroundColor = "var(" + colors[index % colors.length] + ")";
      track.append(fill);
      row.append(label, meta, track);
      return row;
    }));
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

  function activeWindow(telemetry) {
    const known = ["15m", "1h", "24h", "7d", "all"];
    if (known.includes(telemetry.window)) return telemetry.window;
    const selected = window.__saceV3.telemetryWindow;
    return known.includes(selected) ? selected : "all";
  }

  function trackingSpan(telemetry, selected, now) {
    if (selected === "all") {
      return Number.isFinite(telemetry.since_ms)
        ? "Tracking since " + dateTime.format(telemetry.since_ms) + " (all-time across restarts)"
        : "Tracking all-time across restarts";
    }
    const until = Number.isFinite(telemetry.until_ms) ? telemetry.until_ms : now;
    const since = Number.isFinite(telemetry.since_ms) ? telemetry.since_ms : until - (WINDOW_MS[selected] ?? 0);
    const format = until - since >= DAY_MS ? dateTime : clock;
    return (WINDOW_LABELS[selected] ?? "Window") + " · " + format.format(since) + "–" + format.format(until);
  }

  function stat(label, value, hint) {
    const node = element("div", "tools-stat");
    if (hint) node.title = hint;
    node.append(element("span", "tools-stat-label", label), element("strong", "tools-stat-value mono", value));
    return node;
  }

  function renderSummary(telemetry) {
    const calls = telemetry.calls ?? 0;
    const tokens = telemetry.estimated_tokens ?? 0;
    const sessions = telemetry.session_count;
    const avgCalls = Number.isFinite(telemetry.avg_calls_per_session) ? telemetry.avg_calls_per_session
      : sessions > 0 ? calls / sessions : null;
    const avgTokens = Number.isFinite(telemetry.avg_tokens_per_session) ? telemetry.avg_tokens_per_session
      : sessions > 0 ? tokens / sessions : null;
    const whole = value => Number.isFinite(value) ? number.format(value) : "—";
    find("tools-summary")?.replaceChildren(
      stat("Sessions", whole(sessions), "Distinct agent runs (segmented by 15m idle gaps)"),
      stat("Identities", whole(telemetry.agent_count),
        "Distinct token identities / machines seen in this window; multiple agents sharing a token "
        + "count as one identity — see Sessions for agent runs"),
      stat("Avg calls / session", Number.isFinite(avgCalls) ? avgCalls.toFixed(1) : "—"),
      stat("Avg tokens / session", compactNumber(avgTokens))
    );
    const ratio = find("tools-ratio");
    if (ratio) {
      const present = Number.isFinite(telemetry.calls_per_commit);
      ratio.hidden = !present;
      ratio.textContent = present ? decimal.format(telemetry.calls_per_commit) + " calls / commit" : "";
    }
  }

  function renderActivity(buckets) {
    const node = find("tools-activity");
    if (!node) return;
    const list = Array.isArray(buckets) ? buckets : [];
    const start = bucket => bucket.ts_ms ?? bucket.start_ms ?? bucket.bucket_ms;
    if (!list.length) {
      setText("tools-activity-peak", "");
      node.setAttribute("aria-label", "No tool calls in this window");
      node.replaceChildren(element("span", "muted", "No activity in this window."));
      return;
    }
    const peak = Math.max(1, ...list.map(bucket => bucket.calls ?? 0));
    const first = start(list[0]);
    const last = start(list.at(-1));
    const format = Number.isFinite(first) && Number.isFinite(last) && last - first >= DAY_MS ? dateTime : clock;
    setText("tools-activity-peak", "peak " + count(peak, "call"));
    node.setAttribute("aria-label", "Tool calls over time, " + list.length + " buckets, peak " + count(peak, "call"));
    node.replaceChildren(...list.map(bucket => {
      const calls = bucket.calls ?? 0;
      const bar = element("span", calls > 0 ? "activity-bar" : "activity-bar empty");
      bar.style.setProperty("--bar-height", Math.max(calls > 0 ? 8 : 3, Math.round(calls * 100 / peak)) + "%");
      const at = start(bucket);
      const tokens = bucket.estimated_tokens ?? bucket.tokens ?? 0;
      bar.title = (Number.isFinite(at) ? format.format(at) + " · " : "")
        + count(calls, "call") + " · ~" + compactNumber(tokens) + " est. tokens";
      return bar;
    }));
  }

  function renderAgents(agents, now) {
    const sorted = [...(Array.isArray(agents) ? agents : [])]
      .sort((left, right) => (right.calls ?? 0) - (left.calls ?? 0));
    const head = element("div", "agent-row agent-head");
    for (const label of ["Identity", "Calls", "Sessions", "Avg / session", "Est. tokens", "p50", "Last seen"]) {
      head.append(element("span", "", label));
    }
    const rows = sorted.map(agent => {
      const row = element("div", "agent-row");
      const name = element("span", "agent-name");
      const indicator = dot("");
      indicator.classList.add("agent-dot");
      const paint = window.__saceV3.agentColor?.(agent.agent);
      if (paint) indicator.style.backgroundColor = paint;
      const label = element("span", "agent-label mono", agent.agent ?? "unknown");
      label.title = agent.agent ?? "";
      name.append(indicator, label);
      const sessions = agent.sessions ?? 0;
      const average = Number.isFinite(agent.avg_calls_per_session) ? agent.avg_calls_per_session
        : sessions > 0 ? (agent.calls ?? 0) / sessions : null;
      row.append(
        name,
        element("span", "mono", number.format(agent.calls ?? 0)),
        element("span", "mono", number.format(sessions)),
        element("span", "mono", Number.isFinite(average) ? average.toFixed(1) : "—"),
        element("span", "mono", compactNumber(agent.estimated_tokens ?? 0)),
        element("span", "mono", agent.p50_ms == null ? "—" : decimal.format(agent.p50_ms) + " ms"),
        element("span", "agent-seen", relativeTime(now, agent.last_seen_ms, "live now"))
      );
      return row;
    });
    setRows("agents-list", rows.length ? [head, ...rows] : [], "No identity activity in this window.");
  }

  function applyToolsView() {
    for (const [view, listId] of [["tool", "tools-list"], ["agent", "agents-list"]]) {
      const button = find("tools-view-" + view);
      if (button) {
        button.setAttribute("aria-selected", String(view === toolsView));
        button.tabIndex = view === toolsView ? 0 : -1;
      }
      const list = find(listId);
      if (list) list.hidden = view !== toolsView;
    }
  }

  function setToolsView(view) {
    toolsView = view === "agent" ? "agent" : "tool";
    applyToolsView();
  }

  function renderTools(telemetry, now) {
    find("tools-list")?.classList.add("tool-list");
    setText("tools-meta", count(telemetry.calls ?? 0, "call")
      + " · " + number.format(telemetry.estimated_tokens ?? 0) + " est. tokens");
    setText("tools-span", trackingSpan(telemetry, activeWindow(telemetry), now));
    renderSummary(telemetry);
    renderActivity(telemetry.buckets);
    renderAgents(telemetry.agents, now);
    applyToolsView();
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
    }), "No MCP tool calls in this window.");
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
    renderTools(snapshot.telemetry ?? {}, now);
  }

  window.__saceV3.renderServer = renderServer;
  // Telemetry groups by token identity, not by individual agent run.
  setText("tools-view-agent", "By identity");
  find("tools-view-agent")?.setAttribute("title", "Calls grouped by token identity / machine");
  find("repo-add")?.addEventListener("click", () => window.__saceV3.openAddDialog());
  for (const view of ["tool", "agent"]) {
    const button = find("tools-view-" + view);
    button?.addEventListener("click", () => setToolsView(view));
    button?.addEventListener("keydown", event => {
      if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
      event.preventDefault();
      const next = view === "tool" ? "agent" : "tool";
      setToolsView(next);
      find("tools-view-" + next)?.focus();
    });
  }
  applyToolsView();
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
            "Process tree CPU (100% = 1 core)",
            "server_rss_bytes",
            "adapters_rss_bytes",
            "adapter_process_count",
            "adapter_groups",
            "ram-breakdown",
            "ram-groups",
            "warm adapter",
            "Resident memory",
            "tools-span",
            "all-time across restarts",
            "since_ms",
            "until_ms",
            "session_count",
            "agent_count",
            "avg_calls_per_session",
            "avg_tokens_per_session",
            "calls_per_commit",
            "tools-summary",
            "tools-activity",
            "buckets",
            "agents-list",
            "tools-view-",
            "stat(\"Identities\"",
            "Distinct agent runs (segmented by 15m idle gaps)",
            "By identity",
        ] {
            assert!(JS.contains(hook), "missing Server page hook: {hook}");
        }
        assert!(
            !JS.contains("stat(\"Agents\""),
            "token identities must not be labelled as agents"
        );
    }
}
