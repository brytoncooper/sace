pub(crate) const JS: &str = r#"
{
const byId = id => document.getElementById(id);
const sessionKey = "sace.status.bearer";
const themeKey = "sace.status.theme";
const repoKey = "sace.status.repo";
const tabKey = "sace.status.tab";
const windowKey = "sace.status.window";
const TELEMETRY_WINDOWS = ["15m", "1h", "24h", "7d", "all"];
const svgNs = "http://www.w3.org/2000/svg";
const numFmt = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });
const intFmt = new Intl.NumberFormat(undefined, { maximumFractionDigits: 0 });
const formatted = v => v == null ? "—" : numFmt.format(v);
const shortId = v => v ? v.slice(0, 7) : "—";
const AGENT_COLORS = {
  antigravity: "var(--lane-0)",
  claude: "var(--lane-2)",
  codex: "var(--lane-3)",
  "local-mcp": "var(--sace-fg-secondary)"
};
const FALLBACK_COLORS = [
  "var(--lane-0)",
  "var(--lane-2)",
  "var(--lane-3)",
  "var(--lane-1)",
  "var(--lane-4)"
];
function el(tag, text, className) {
  const node = document.createElement(tag);
  if (text != null && text !== "") node.textContent = text;
  if (className) node.className = className;
  return node;
}

function svgEl(tag, attrs) {
  const node = document.createElementNS(svgNs, tag);
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      if (v != null) node.setAttribute(k, String(v));
    }
  }
  return node;
}
function bytes(v) {
  if (v == null) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let i = 0;
  let scaled = v;
  while (scaled >= 1024 && i < units.length - 1) { scaled /= 1024; i++; }
  return formatted(scaled) + " " + units[i];
}

function mib(v) {
  if (v == null) return "—";
  return v >= 1024 ? formatted(v / 1024) + " GiB" : intFmt.format(v) + " MiB";
}

function compact(v) {
  if (v == null) return "—";
  if (v >= 1_000_000) return formatted(v / 1_000_000) + "M";
  if (v >= 1_000) return formatted(v / 1_000) + "k";
  return intFmt.format(v);
}

function fmtMs(v) {
  if (v == null) return "—";
  return v < 1000 ? intFmt.format(v) + " ms" : formatted(v / 1000) + " s";
}

function plural(n, word) { return intFmt.format(n) + " " + word + (n === 1 ? "" : "s"); }

function shortAgent(agent) {
  if (!agent) return "unknown";
  if (agent.startsWith("git-sync:")) return "git-sync";
  return agent.length > 18 ? agent.slice(0, 17) + "…" : agent;
}

function isSyncAgent(agent) { return /sync/i.test(agent || ""); }

function agentColor(agent) {
  const key = (agent || "").toLowerCase();
  if (isSyncAgent(key)) return "var(--lane-1)";
  for (const [prefix, color] of Object.entries(AGENT_COLORS)) {
    if (key.includes(prefix)) return color;
  }
  let h = 0;
  for (let i = 0; i < key.length; i++) h = ((h << 5) - h + key.charCodeAt(i)) | 0;
  return FALLBACK_COLORS[Math.abs(h) % FALLBACK_COLORS.length];
}
function serverNow() { return lastSample.ms + (performance.now() - lastSample.perf); }

function formatUptime(s) {
  const d = Math.floor(s / 86400);
  const h = Math.floor((s % 86400) / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (d > 0) return "up " + d + "d " + h + "h";
  if (h > 0) return "up " + h + "h " + m + "m";
  return "up " + m + "m " + (s % 60) + "s";
}

function relTime(tsMs) {
  if (!tsMs) return "—";
  const diff = Math.max(0, Math.floor((serverNow() - tsMs) / 1000));
  if (diff < 60) return diff + "s ago";
  if (diff < 3600) return Math.floor(diff / 60) + "m ago";
  if (diff < 86400) return Math.floor(diff / 3600) + "h ago";
  return Math.floor(diff / 86400) + "d ago";
}

function preference(storage, key) {
  try { return window[storage].getItem(key); } catch { return null; }
}

function save(storage, key, value) {
  try {
    if (value) window[storage].setItem(key, value);
    else window[storage].removeItem(key);
  } catch {}
}

function replaceUrl(url) {
  try { window.history.replaceState(window.history.state, "", url.href); } catch {}
}

const fragmentToken = new URLSearchParams(window.location.hash.slice(1)).get("token");
let token = preference("sessionStorage", sessionKey) || "";
if (fragmentToken !== null) {
  const url = new URL(window.location.href);
  url.hash = "";
  replaceUrl(url);
  if (fragmentToken.trim()) {
    token = fragmentToken.trim();
    save("sessionStorage", sessionKey, token);
  }
}

function normalizeTab(tab) {
  if (tab === "server" || tab === "infra") return "server";
  if (tab === "activity" || tab === "observatory") return "activity";
  return null;
}

function normalizeWindow(value) {
  return TELEMETRY_WINDOWS.includes(value) ? value : null;
}

const params = new URLSearchParams(window.location.search);
const savedRepo = preference("localStorage", repoKey);
let selectedRepo = params.get("repo") || savedRepo || "";
let activeTab = normalizeTab(params.get("tab"))
  || normalizeTab(preference("localStorage", tabKey)) || "activity";
let telemetryWindow = normalizeWindow(params.get("window"))
  || normalizeWindow(preference("localStorage", windowKey)) || "all";
let restoreRepo = true;
let latestStatus;
let previousStatus;
let lastSample = { ms: Date.now(), perf: performance.now() };
let cpu = null;
let velocity = null;
let pollTimer;
let pollController;
let activity;
const liveEventsByRepo = new Map();
const history = { cpu: [], ram: [], tx: [], velocity: [], latency: [], tokens: [] };

function branchColor(name, idx) {
  if (name === "main") return "var(--lane-0)";
  if (Number.isInteger(idx)) return "var(--lane-" + ((idx % 5 + 5) % 5) + ")";
  let hash = 0;
  for (const character of name || "") hash = (Math.imul(hash, 31) + character.codePointAt(0)) | 0;
  return "var(--lane-" + (Math.abs(hash) % 5) + ")";
}

function authHeaders() {
  return token ? { Authorization: "Bearer " + token } : {};
}

function setText(id, value) {
  const node = byId(id);
  if (node) node.textContent = value;
}

function show(id, visible) {
  const node = byId(id);
  if (node) node.hidden = !visible;
}

function listen(id, type, handler) {
  byId(id)?.addEventListener(type, handler);
}

function currentRepo() {
  return latestStatus?.repos.find(repo => repo.repo_id === selectedRepo);
}

function persistSelection() {
  const url = new URL(window.location.href);
  url.searchParams.set("tab", activeTab);
  if (selectedRepo) url.searchParams.set("repo", selectedRepo);
  else url.searchParams.delete("repo");
  if (url.href !== window.location.href) replaceUrl(url);
  save("localStorage", tabKey, activeTab);
  if (selectedRepo) save("localStorage", repoKey, selectedRepo);
}

function updateTabs() {
  for (const tab of ["activity", "server"]) {
    const button = byId("tab-" + tab);
    if (button) {
      button.setAttribute("aria-selected", String(tab === activeTab));
      button.tabIndex = tab === activeTab ? 0 : -1;
    }
    show("panel-" + tab, tab === activeTab);
  }
}

function updateWindowButtons() {
  for (const option of TELEMETRY_WINDOWS) {
    byId("tools-window-" + option)?.setAttribute("aria-pressed", String(option === telemetryWindow));
  }
}

function setTelemetryWindow(value) {
  const normalized = normalizeWindow(value);
  if (!normalized || normalized === telemetryWindow) return;
  telemetryWindow = normalized;
  save("localStorage", windowKey, telemetryWindow);
  history.latency.length = 0;
  history.tokens.length = 0;
  updateWindowButtons();
  render();
  void poll();
}

function setTab(tab) {
  const normalized = normalizeTab(tab);
  if (!normalized) return;
  activeTab = normalized;
  persistSelection();
  updateTabs();
  render();
}

function setRepo(repoId) {
  if (!repoId || repoId === selectedRepo) return;
  api.closeInspector?.();
  selectedRepo = repoId;
  restoreRepo = false;
  persistSelection();
  updatePicker();
  connectActivity();
  render();
}

function updatePicker() {
  const picker = byId("repo-select");
  if (!picker || !latestStatus) return;
  const ids = latestStatus.repos.map(repo => repo.repo_id);
  const options = Array.from(picker.options, option => option.value);
  if (JSON.stringify(options) !== JSON.stringify(ids)) {
    picker.replaceChildren(...ids.map(id => new Option(id, id)));
  }
  picker.disabled = ids.length === 0;
  picker.value = selectedRepo;
}

function selectAvailableRepo() {
  const repos = latestStatus.repos;
  if (!repos.length) return;
  const exists = id => repos.some(repo => repo.repo_id === id);
  if (!exists(selectedRepo)) {
    selectedRepo = restoreRepo && exists(savedRepo) ? savedRepo : repos[0].repo_id;
  }
  restoreRepo = false;
  persistSelection();
}

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme;
  for (const id of ["theme-button", "gate-theme-btn"]) {
    const button = byId(id);
    if (!button) continue;
    const dark = theme === "dark";
    button.textContent = dark ? "☀" : "☾";
    button.setAttribute("aria-label", dark ? "Switch to light theme" : "Switch to dark theme");
  }
}

function toggleTheme() {
  const theme = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
  save("localStorage", themeKey, theme);
  applyTheme(theme);
}

function setAuthLocked(locked) {
  document.body.classList.toggle("auth-locked", locked);
  show("auth-gate", locked);
  show("details", !locked && !!latestStatus);
}

function setToken(value) {
  token = value.trim();
  save("sessionStorage", sessionKey, token);
  stopActivity();
  latestStatus = undefined;
  previousStatus = undefined;
  liveEventsByRepo.clear();
  for (const series of Object.values(history)) series.length = 0;
  api.closeInspector?.();
  show("clear-token", !!token);
  show("auth", false);
  setAuthLocked(false);
  void poll();
}

function submitToken(event, inputId) {
  event.preventDefault();
  const input = byId(inputId) || event.currentTarget.querySelector("input[name=token]");
  const value = input?.value.trim();
  if (!value) return;
  input.value = "";
  setToken(value);
}

function renderContext(repo) {
  const branches = repo?.branches || [];
  const head = branches.find(branch => branch.is_default) || branches[0];
  setText("ctx-repo", repo?.repo_id || "No repository");
  setText("ctx-head", head ? head.name + " @ " + shortId(head.commit_id) : "—");
  const facts = [];
  if (repo?.symbol_count != null) facts.push(compact(repo.symbol_count) + " symbols");
  if (repo?.container_count != null) facts.push(compact(repo.container_count) + " files");
  if (repo) {
    facts.push(plural(branches.length, "branch").replace("branchs", "branches"));
    facts.push(plural(repo.merges_count || 0, "merge"));
  }
  setText("ctx-facts", facts.join(" · "));
}

function updateSyncChip() {
  const chip = byId("sync-chip");
  if (!chip) return;
  const gs = currentRepo()?.git_sync;
  const tracked = !!gs && (!!gs.last_synced_at_ms || !!gs.last_synced_git_sha
    || !!gs.auto_sync_interval_seconds || gs.ahead != null || gs.behind != null
    || ["up_to_date", "ahead", "behind", "diverged", "conflict"].includes(gs.state));
  chip.hidden = !tracked;
  if (!tracked) {
    delete chip.dataset.resolvable;
    chip.removeAttribute("role");
    chip.removeAttribute("tabindex");
    return;
  }
  const resolvable = gs.state === "conflict" || gs.state === "diverged";
  if (resolvable) {
    chip.dataset.resolvable = "true";
    chip.setAttribute("role", "button");
    chip.tabIndex = 0;
  } else {
    delete chip.dataset.resolvable;
    chip.removeAttribute("role");
    chip.removeAttribute("tabindex");
  }
  chip.dataset.state = gs.state === "conflict" || gs.auto_sync_outcome === "error"
    ? "bad" : resolvable || gs.behind > 0 ? "warn" : "good";
  const last = gs.last_synced_at_ms || gs.auto_sync_last_attempt_ms;
  const parts = [];
  setText("sync-when", last ? "synced " + relTime(last) : "Awaiting sync");
  setText("sync-ref", gs.tracking_ref || "origin-main");
  const ring = byId("sync-ring-progress");
  if (ring) {
    const interval = gs.auto_sync_interval_seconds;
    const progress = interval && last
      ? Math.min(1, Math.max(0, (serverNow() - last) / (interval * 1000))) : 0;
    ring.style.strokeDashoffset = String(43.98 * (1 - progress));
  }
  if (gs.ahead != null) parts.push(intFmt.format(gs.ahead) + " ahead");
  if (gs.behind != null) parts.push(intFmt.format(gs.behind) + " behind");
  if (gs.conflicts > 0) parts.push(plural(gs.conflicts, "conflict"));
  else if (resolvable) parts.push(gs.state === "conflict" ? "Conflict" : "Diverged");
  if (gs.auto_sync_outcome === "error") parts.push("Last sync failed");
  setText("sync-state", parts.join(" · "));
  chip.title = [gs.tracking_ref, ...parts, byId("sync-when")?.textContent].filter(Boolean).join(" · ");
}

function sparkline(id, series) {
  const node = byId(id);
  if (!node) return;
  const scale = Math.max(1, ...series);
  node.replaceChildren(...series.map(value => {
    const bar = el("span", "", "kpi-bar");
    bar.style.setProperty("--bar-height", Math.max(8, Math.round(100 * value / scale)) + "%");
    return bar;
  }));
}

function renderKpis(status, repo) {
  const telemetry = status.telemetry || {};
  const agents = repo?.active_agents || [];
  const leases = repo?.active_leases || 0;
  const latency = telemetry.calls > 0 ? telemetry.p50_ms : null;
  const rss = status.server?.total_rss_bytes ?? status.process?.rss_bytes;
  setText("kpi-agents-num", intFmt.format(agents.length));
  setText("kpi-agents-sub", plural(leases, "open transaction"));
  sparkline("kpi-agents-bars", history.tx);
  setText("kpi-velocity-num", formatted(velocity));
  setText("kpi-velocity-sub", "Commits per minute");
  sparkline("kpi-velocity-bars", history.velocity);
  setText("kpi-latency-num", fmtMs(latency));
  setText("kpi-latency-sub", telemetry.calls > 0 ? "p95 " + fmtMs(telemetry.p95_ms) : "No tool calls yet");
  sparkline("kpi-latency-bars", history.latency);
  setText("kpi-compute-num", compact(telemetry.estimated_tokens ?? 0));
  setText("kpi-compute-sub", plural(telemetry.calls || 0, "tool call") + " · " + bytes(rss) + " total");
  sparkline("kpi-compute-bars", history.tokens);
}

function pushSeries(series, value) {
  if (!Number.isFinite(value)) return;
  series.push(value);
  if (series.length > 12) series.shift();
}

function rate(value, before, elapsed, multiplier) {
  return elapsed > 0 && value != null && before != null && value >= before
    ? (value - before) * multiplier / elapsed : null;
}

function sample(status) {
  const elapsed = status.sampled_at_ms - previousStatus?.sampled_at_ms;
  cpu = rate(status.process?.cpu_micros_total, previousStatus?.process?.cpu_micros_total, elapsed, 0.1);
  velocity = rate(status.commits?.total, previousStatus?.commits?.total, elapsed, 60000);
  previousStatus = status;
  lastSample = { ms: status.sampled_at_ms || Date.now(), perf: performance.now() };
  const rss = status.process?.rss_bytes;
  pushSeries(history.cpu, cpu);
  pushSeries(history.ram, rss == null ? null : rss / 1048576);
  pushSeries(history.tx, status.transactions?.active);
  pushSeries(history.velocity, velocity);
  pushSeries(history.latency, status.telemetry?.calls > 0 ? status.telemetry.p50_ms : null);
  pushSeries(history.tokens, status.telemetry?.estimated_tokens);
}

function render() {
  if (!latestStatus) return;
  const repo = currentRepo();
  renderContext(repo);
  updateSyncChip();
  renderKpis(latestStatus, repo);
  api.renderGraph?.(repo);
  api.renderFeed?.(repo);
  api.renderServer?.(latestStatus, cpu);
}

function onLiveEvent(repoId, type, event) {
  if (type !== "commit" || !event.commit_id) return;
  const commits = liveEventsByRepo.get(repoId) || [];
  const repo = currentRepo();
  const previousCommit = commits[0];
  const statusHead = repo?.last_commit;
  const parent = previousCommit && previousCommit.timestamp_ms > (statusHead?.timestamp_ms ?? 0)
    ? previousCommit : statusHead;
  if (commits.some(commit => commit.commit_id === event.commit_id)
      || repo?.recent_commits?.some(commit => commit.commit_id === event.commit_id)) return;
  const count = (event.changed_symbols || []).length;
  const commit = {
    ...event,
    kind: "commit",
    parents: parent ? [parent.commit_id] : [],
    timestamp_ms: serverNow(),
    changed_symbols: count,
    message: "Live commit · " + plural(count, "symbol")
  };
  liveEventsByRepo.set(repoId, [commit, ...commits].slice(0, 24));
  api.onLiveCommit?.(commit, repo);
  render();
}

async function readEvents(body, stream) {
  let buffer = "";
  let type = "";
  let id = "";
  let data = [];
  const reader = body.pipeThrough(new TextDecoderStream()).getReader();
  try {
    while (!stream.controller.signal.aborted) {
      const { done, value } = await reader.read();
      if (done || stream.controller.signal.aborted) return;
      buffer += value;
      const lines = buffer.split(/\r?\n/);
      buffer = lines.pop();
      for (const line of lines) {
        if (line === "") {
          if (type === "overflow") {
            stream.cursor = "";
            liveEventsByRepo.delete(stream.repoId);
          } else if (data.length) {
            if (id) stream.cursor = id;
            onLiveEvent(stream.repoId, type, JSON.parse(data.join("\n")));
          }
          type = "";
          id = "";
          data = [];
        } else if (line.startsWith("event:")) type = line.slice(6).trimStart();
        else if (line.startsWith("id:")) id = line.slice(3).trimStart();
        else if (line.startsWith("data:")) data.push(line.slice(5).replace(/^ /, ""));
      }
    }
  } finally {
    await reader.cancel().catch(() => {});
  }
}

function streamLabel(label, tone) {
  setText("activity-label", label);
  const dot = byId("activity-dot");
  if (dot) dot.dataset.tone = tone;
}

async function streamActivity(stream) {
  stream.controller = new AbortController();
  const { signal } = stream.controller;
  const headers = { ...authHeaders(), Accept: "text/event-stream" };
  if (stream.cursor) headers["Last-Event-ID"] = stream.cursor;
  try {
    const response = await fetch("/v1/repos/" + encodeURIComponent(stream.repoId) + "/events", {
      headers, signal, cache: "no-store", redirect: "error"
    });
    if (signal.aborted) return;
    if (!response.ok || !response.body) return;
    streamLabel("Live", "good");
    await readEvents(response.body, stream);
  } catch {
    // The next status poll reconnects the stream.
  } finally {
    if (activity === stream) {
      stream.controller = null;
      streamLabel("Reconnecting", "warn");
    }
  }
}

function stopActivity() {
  activity?.controller?.abort();
  activity = undefined;
}

function connectActivity() {
  const repoId = currentRepo()?.repo_id;
  if (activity?.repoId !== repoId) stopActivity();
  if (!token || !repoId) {
    streamLabel(repoId ? "Stream paused" : "No repos", "");
    show("activity-auth-btn", !!repoId && !token);
    return;
  }
  show("activity-auth-btn", false);
  activity ||= { repoId, cursor: "", controller: null };
  if (activity.controller) return;
  streamLabel("Connecting", "");
  void streamActivity(activity);
}

async function poll() {
  clearTimeout(pollTimer);
  pollController?.abort();
  const controller = new AbortController();
  pollController = controller;
  const timeout = setTimeout(() => controller.abort(), 10000);
  try {
    const response = await fetch("/v1/status?window=" + encodeURIComponent(telemetryWindow), {
      headers: authHeaders(), signal: controller.signal, cache: "no-store", redirect: "error"
    });
    if (pollController !== controller || controller.signal.aborted) return;
    if (response.status === 401) {
      stopActivity();
      latestStatus = undefined;
      api.closeInspector?.();
      setAuthLocked(true);
      return;
    }
    if (!response.ok) return;
    const status = await response.json();
    if (pollController !== controller || controller.signal.aborted) return;
    latestStatus = status;
    sample(status);
    selectAvailableRepo();
    updatePicker();
    setAuthLocked(false);
    const healthy = status.health === "healthy";
    setText("heartbeat", healthy ? "Server healthy" : "Server degraded");
    const dot = byId("heartbeat-dot");
    if (dot) dot.dataset.tone = healthy ? "good" : "warn";
    connectActivity();
    render();
  } catch {
    // Keep the last successful sample during transient failures.
  } finally {
    clearTimeout(timeout);
    if (pollController === controller) {
      pollController = undefined;
      pollTimer = setTimeout(poll, 2000);
    }
  }
}

const api = window.__saceV3 = {
  byId, el, svgEl, bytes, mib, compact, fmtMs, relTime, formatUptime, plural,
  agentColor, branchColor, authHeaders, history, liveEventsByRepo,
  setText, formatted, intFmt, shortId, shortAgent, serverNow, currentRepo,
  focusRepo: setRepo, setRepo, switchTab: setTab, setTab, poll, render, sparkline,
  setTelemetryWindow, telemetryWindows: TELEMETRY_WINDOWS,
  get telemetryWindow() { return telemetryWindow; },
  get latestStatus() { return latestStatus; },
  get selectedRepo() { return selectedRepo; },
  get activeTab() { return activeTab; },
  get cpu() { return cpu; },
  get velocity() { return velocity; }
};

const savedTheme = preference("localStorage", themeKey);
const systemTheme = window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
applyTheme(savedTheme === "dark" || savedTheme === "light" ? savedTheme : systemTheme);
for (const id of ["theme-button", "gate-theme-btn"]) listen(id, "click", toggleTheme);
listen("auth-gate-form", "submit", event => submitToken(event, "gate-token"));
listen("auth", "submit", event => submitToken(event, "token"));
listen("clear-token", "click", () => setToken(""));
listen("token-button", "click", () => {
  const auth = byId("auth");
  if (!auth) return;
  auth.hidden = !auth.hidden;
  if (!auth.hidden) byId("token")?.focus();
});
listen("activity-auth-btn", "click", () => {
  show("auth", true);
  byId("token")?.focus();
});
listen("tab-activity", "click", () => setTab("activity"));
listen("tab-server", "click", () => setTab("server"));
for (const tab of ["activity", "server"]) {
  listen("tab-" + tab, "keydown", event => {
    if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
    event.preventDefault();
    const next = tab === "activity" ? "server" : "activity";
    setTab(next);
    byId("tab-" + next)?.focus();
  });
}
listen("sync-chip", "keydown", event => {
  if (event.currentTarget.dataset.resolvable !== "true") return;
  if (event.key !== "Enter" && event.key !== " ") return;
  event.preventDefault();
  event.currentTarget.click();
});
listen("repo-select", "change", event => setRepo(event.currentTarget.value));
for (const option of TELEMETRY_WINDOWS) {
  listen("tools-window-" + option, "click", () => setTelemetryWindow(option));
}
window.addEventListener("sace:refresh", () => void poll());
document.addEventListener("keydown", event => {
  if (event.key !== "Escape" || event.defaultPrevented) return;
  const dialog = [...document.querySelectorAll("dialog[open]")].at(-1);
  if (dialog) {
    event.preventDefault();
    if (typeof dialog.requestClose === "function") dialog.requestClose();
    else dialog.close();
  } else {
    const close = byId("drawer-close");
    if (close && byId("inspector-drawer")?.hidden === false) close.click();
  }
});
show("clear-token", !!token);
updateTabs();
updateWindowButtons();
setInterval(updateSyncChip, 1000);
void poll();
}
"#;

#[cfg(test)]
mod tests {
    #[test]
    fn script_contains_no_hash_characters() {
        assert!(!super::JS.contains('#'));
    }

    #[test]
    fn script_polls_windowed_status_and_renders_token_kpi() {
        for hook in [
            "/v1/status?window=",
            "telemetryWindow",
            "setTelemetryWindow",
            "\"tools-window-\"",
            "\"tool call\"",
        ] {
            assert!(super::JS.contains(hook), "missing core hook {hook}");
        }
        assert!(!super::JS.contains("kpi-compute-badge"));
        assert!(!super::JS.contains("% CPU"));
    }
}
