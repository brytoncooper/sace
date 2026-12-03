"""Client, process, and track runners for the real-project benchmark."""

from __future__ import annotations

import concurrent.futures
import contextlib
import hashlib
import json
import os
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from .models import ClientKind, PillarId, PillarMetrics, RepoKind, TrackKind
from collections.abc import Iterable, Iterator, Sequence

@dataclass
class ProcessResult:
    exit_code: int
    stdout_lines: list[str]
    stderr: str
    wall_s: float
    timed_out: bool = False

    @property
    def stdout(self) -> str:
        return "\n".join(self.stdout_lines)

def run_process(
    command: Sequence[str], cwd: Path, timeout_s: float = 900,
    env: dict[str, str] | None = None,
) -> ProcessResult:
    start = time.monotonic()
    linux_group = os.name == "posix"
    with subprocess.Popen(
        command, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, text=True, errors="replace", start_new_session=linux_group,
    ) as proc:
        timed_out = False
        try:
            stdout, stderr = proc.communicate(timeout=timeout_s)
        except subprocess.TimeoutExpired:
            timed_out = True
            with contextlib.suppress(ProcessLookupError):
                if linux_group:
                    os.killpg(proc.pid, signal.SIGKILL)
                else:
                    proc.kill()
            stdout, stderr = proc.communicate()
    return ProcessResult(proc.returncode, stdout.splitlines(), stderr, time.monotonic() - start, timed_out)

@dataclass(frozen=True)
class SaceEndpoint:
    url: str
    token: str = field(repr=False)
    ref: str = "main"
    data_dir: Path | None = None
    import_s: float | None = None
    import_peak_rss_mb: float | None = None
    pid: int | None = None
    adapter_idle_secs: int | None = None
    metrics_path: Path | None = None
    stats_bin: str | None = None
    _local: threading.local = field(default_factory=threading.local, init=False, compare=False, repr=False)

    def _post(self, method: str, params: dict[str, Any], *, notification: bool = False
              ) -> tuple[dict[str, Any], str | None]:
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notification:
            request["id"] = 1
        headers = {
            "Authorization": f"Bearer {self.token}", "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        session = getattr(self._local, "session", None)
        if session:
            headers["Mcp-Session-Id"] = session
            headers["MCP-Protocol-Version"] = self._local.protocol
        req = urllib.request.Request(self.url, data=json.dumps(request).encode(), headers=headers)
        with urllib.request.urlopen(req, timeout=310) as response:
            session = response.headers.get("Mcp-Session-Id", session)
            if notification:
                return {}, session
            if response.headers.get_content_type() == "text/event-stream":
                for raw in response:
                    if raw.startswith(b"data:"):
                        reply = json.loads(raw[5:])
                        if reply.get("id") == 1:
                            break
                else:
                    raise RuntimeError(f"no MCP response for {method}")
            else:
                reply = json.load(response)
        if "error" in reply:
            raise RuntimeError(f"MCP {method}: {reply['error']}")
        return reply["result"], session

    def _initialize(self) -> None:
        if getattr(self._local, "initialized", False):
            return
        result, session = self._post("initialize", {
            "protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "bench-12-pillars", "version": "1"},
        })
        self._local.session = session
        self._local.protocol = result["protocolVersion"]
        self._post("notifications/initialized", {}, notification=True)
        self._local.initialized = True

    def call(self, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        """Return the tool's application envelope, including tool-level errors."""
        self._initialize()
        result, _ = self._post("tools/call", {"name": name, "arguments": arguments})
        if isinstance(result.get("structuredContent"), dict):
            return result["structuredContent"]
        for item in result.get("content", []):
            if item.get("type") == "text":
                try:
                    payload = json.loads(item["text"])
                except json.JSONDecodeError:
                    continue
                if isinstance(payload, dict):
                    return payload
        return result

@dataclass
class AgentResult:
    ok: bool
    text: str
    metrics: PillarMetrics = field(default_factory=PillarMetrics)
    tool_counts: dict[str, int] = field(default_factory=dict)

    def observation(self) -> dict[str, Any]:
        text = self.text.strip()
        if text.startswith("```") and text.endswith("```"):
            _, _, text = text.partition("\n")
            text = text[:-3].strip()
        observation = json.loads(text)
        if not isinstance(observation, dict):
            raise ValueError("agent observation must be a JSON object")
        return observation

def _json_events(lines: Iterable[str]) -> Iterator[dict[str, Any]]:
    for line in lines:
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(event, dict):
            yield event

def _claude_result(proc: ProcessResult) -> AgentResult:
    counts: Counter[str] = Counter()
    usage: Counter[str] = Counter()
    usage_keys = ("input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
    errors: set[str] = set()
    assistants: set[str] = set()
    tool_ids: set[str] = set()
    first_attempts: dict[tuple[str, str], str] = {}
    result = None
    for event in _json_events(proc.stdout_lines):
        message = event.get("message") or {}
        kind = event.get("type")
        if kind == "assistant":
            identity = message.get("id", f"anonymous-{len(assistants)}")
            if identity not in assistants:
                assistants.add(identity)
                usage.update({key: int(message.get("usage", {}).get(key, 0)) for key in usage_keys})
            for block in message.get("content", []):
                if block.get("type") == "tool_use" and block.get("id") not in tool_ids:
                    tool_ids.add(block["id"])
                    name = block["name"]
                    counts[name] += 1
                    signature = (name, json.dumps(block.get("input"), sort_keys=True))
                    first_attempts.setdefault(signature, block["id"])
        elif kind == "user":
            for block in message.get("content", []):
                if block.get("type") == "tool_result" and block.get("is_error"):
                    errors.add(block["tool_use_id"])
        elif kind == "result":
            result = event
    final = result or {}
    if isinstance(final.get("usage"), dict):
        usage = Counter({key: int(final["usage"].get(key, 0)) for key in usage_keys})
    calls = sum(counts.values())
    metrics = PillarMetrics(
        wall_s=proc.wall_s, turns=final.get("num_turns", len(assistants)),
        cost_usd=final.get("total_cost_usd"), total_tokens=sum(usage.values()) if usage else None,
        cache_read_tokens=usage["cache_read_input_tokens"] if usage else None,
        cache_write_tokens=usage["cache_creation_input_tokens"] if usage else None,
        tool_search_calls=counts["ToolSearch"], tool_calls=calls, tool_errors=len(errors),
        first_try_valid_call_rate=(
            sum(identity not in errors for identity in first_attempts.values()) / len(first_attempts)
            if first_attempts else None
        ),
    )
    ok = not proc.timed_out and proc.exit_code == 0 and final.get("subtype") == "success" and not final.get("is_error")
    return AgentResult(ok, str(final.get("result", "")), metrics, dict(counts))

def _codex_result(proc: ProcessResult, rates: tuple[float, float, float] | None = None) -> AgentResult:
    counts: Counter[str] = Counter()
    usage: Counter[str] = Counter()
    turns = failed = errors = 0
    text = ""
    seen: set[str] = set()
    first_attempts: dict[tuple[str, str], bool] = {}
    for event in _json_events(proc.stdout_lines):
        kind = event.get("type")
        item = event.get("item") or {}
        item_type = item.get("type")
        if kind in {"item.completed", "item.updated"} and item_type == "agent_message":
            text = item.get("text", text)
        if kind == "item.completed" and item.get("id") not in seen:
            if item_type in {"mcp_tool_call", "command_execution", "file_change", "web_search", "tool_search"}:
                seen.add(item["id"])
                name = item.get("tool") or item_type
                counts[name] += 1
                failed_call = item.get("status") == "failed" or bool(item.get("error") or item.get("exit_code"))
                errors += int(failed_call)
                arguments = [item.get(key) for key in ("server", "arguments", "command", "changes", "query")]
                # Some item types expose no call input. Keep those invocations distinct.
                signature = json.dumps(arguments, sort_keys=True) if any(arguments) else item["id"]
                first_attempts.setdefault((name, signature), not failed_call)
        if kind == "turn.completed":
            turns += 1
            usage.update(event.get("usage") or {})
        elif kind == "turn.failed":
            failed += 1
    calls = sum(counts.values())
    cost = None
    if rates is not None and usage:
        cached = min(usage["input_tokens"], usage["cached_input_tokens"])
        cost = ((usage["input_tokens"] - cached) * rates[0] + cached * rates[1]
                + usage["output_tokens"] * rates[2]) / 1_000_000
    metrics = PillarMetrics(
        wall_s=proc.wall_s, turns=turns + failed, cost_usd=cost,
        notes=["Codex cost estimated from supplied token rates."] if cost is not None else [],
        total_tokens=usage["input_tokens"] + usage["output_tokens"] if usage else None,
        cache_read_tokens=usage["cached_input_tokens"] if usage else None,
        tool_search_calls=counts["tool_search"] + counts["ToolSearch"],
        tool_calls=calls, tool_errors=errors,
        first_try_valid_call_rate=sum(first_attempts.values()) / len(first_attempts) if first_attempts else None,
    )
    return AgentResult(not proc.timed_out and proc.exit_code == 0 and turns > 0 and not failed,
                       text, metrics, dict(counts))

@dataclass(frozen=True)
class ClientRunner:
    kind: ClientKind
    executable: str | None = None
    model: str | None = None
    codex_rates: tuple[float, float, float] | None = None
    zero_instructions: bool = False

    def run(self, prompt: str, cwd: Path, *, env: dict[str, str] | None = None,
            mcp: SaceEndpoint | None = None, timeout_s: float = 900) -> AgentResult:
        if self.kind is ClientKind.MOCK:
            seed = hashlib.sha256(prompt.encode()).digest()
            metrics = PillarMetrics(
                wall_s=(seed[0] + 1) / 1000, cost_usd=0, total_tokens=300 + seed[1],
                cache_read_tokens=seed[2], cache_write_tokens=0, turns=2,
                tool_calls=3, tool_errors=0, tool_search_calls=1, first_try_valid_call_rate=1,
            )
            return AgentResult(True, "{}", metrics, {"ToolSearch": 1})
        proc_env = dict(os.environ) if env is None else dict(env)
        if self.kind not in (ClientKind.CLAUDE, ClientKind.CODEX):
            raise ValueError(f"{self.kind.value} must be driven by the scenario")
        invoke = self._claude if self.kind is ClientKind.CLAUDE else self._codex
        if mcp is None:
            return invoke(prompt, cwd, proc_env, None, timeout_s)
        proc_env["BENCH_MCP_TOKEN"] = mcp.token
        with tempfile.TemporaryDirectory(prefix="bench-mcp-client-") as temporary:
            sandbox = Path(temporary)
            if self.zero_instructions and self.kind is ClientKind.CODEX:
                # Keep login credentials available while omitting user settings and rules.
                codex_home = Path(proc_env.get("CODEX_HOME") or Path.home() / ".codex")
                isolated_home = sandbox / "codex-home"
                isolated_home.mkdir(mode=0o700)
                if (auth := codex_home / "auth.json").is_file():
                    shutil.copy2(auth, isolated_home / auth.name)
                proc_env["CODEX_HOME"] = str(isolated_home)
                sandbox /= "client"
                sandbox.mkdir()
            return invoke(prompt, sandbox, proc_env, mcp, timeout_s)

    def _claude(self, prompt: str, cwd: Path, env: dict[str, str], mcp: SaceEndpoint | None,
                timeout_s: float) -> AgentResult:
        servers = {} if mcp is None else {"sace": {
            "type": "http", "url": mcp.url, "headers": {"Authorization": "Bearer ${BENCH_MCP_TOKEN}"},
        }}
        cmd = [self.executable or "claude", "-p", "--model", self.model or "claude-opus-5-5",
               "--output-format", "stream-json", "--verbose", "--strict-mcp-config",
               "--mcp-config", json.dumps({"mcpServers": servers}), "--no-session-persistence"]
        if mcp is not None:
            if self.zero_instructions:
                cmd.append("--bare")
            cmd += ["--allowedTools", "mcp__sace,ToolSearch", "--disallowedTools",
                    "Bash,Read,Edit,MultiEdit,Write,Grep,Glob,LS,NotebookEdit,WebFetch,WebSearch,Task,Agent"]
        else:
            cmd += ["--allowedTools", "Bash,Read,Edit,MultiEdit,Write,Grep,Glob"]
        return _claude_result(run_process([*cmd, "--", prompt], cwd, timeout_s, env))

    def _codex(self, prompt: str, cwd: Path, env: dict[str, str], mcp: SaceEndpoint | None,
               timeout_s: float) -> AgentResult:
        config = "mcp_servers={}"
        if mcp is not None:
            config = ("mcp_servers={sace={url=" + json.dumps(mcp.url)
                      + ',bearer_token_env_var="BENCH_MCP_TOKEN"}}')
        cmd = [self.executable or "codex", "-c", config, "-a", "never"]
        if mcp is not None:
            cmd += ["-c", "features.shell_tool=false"]
            if self.zero_instructions:
                cmd += ["-c", "project_doc_max_bytes=0"]
        cmd += ["exec", "--model", self.model or "gpt-6.2-sol", "--json",
                "--sandbox", "read-only" if mcp else "workspace-write",
                "--skip-git-repo-check", "--ephemeral"]
        if mcp is None:
            for key in ("CARGO_HOME", "CARGO_TARGET_DIR"):
                if location := env.get(key):
                    cmd += ["--add-dir", location]
        cmd += ["--", prompt]
        return _codex_result(run_process(cmd, cwd, timeout_s, env), self.codex_rates)

@dataclass
class RunContext:
    pillar: PillarId
    repo: RepoKind
    track: TrackKind
    client: ClientKind
    agents: int
    runner: ClientRunner
    workspace: Path | None = None
    env: dict[str, str] = field(default_factory=dict)
    mcp: SaceEndpoint | None = None
    scope: str = "standard"
    agent_cwd: Path | None = None

@dataclass
class HostSampler:
    """Measure trial process-tree RSS/CPU on Linux and workspace bytes everywhere."""

    worktree_paths: Sequence[str | Path] = ()
    interval_s: float = 0.5
    _cancel: threading.Event = field(default_factory=threading.Event, init=False)
    _thread: threading.Thread | None = field(default=None, init=False)
    _rss: float | None = field(default=None, init=False)
    _cpu: float | None = field(default=None, init=False)
    _disk: float = field(default=0, init=False)
    _previous: dict[int, int] = field(default_factory=dict, init=False)
    _previous_at: float | None = field(default=None, init=False)

    def __enter__(self) -> HostSampler:
        self._sample()
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, *exc: object) -> None:
        self._cancel.set()
        if self._thread is not None:
            self._thread.join()
        self._sample()

    def _loop(self) -> None:
        while not self._cancel.wait(self.interval_s):
            self._sample()

    def _sample(self) -> None:
        size = 0
        seen: set[tuple[int, int]] = set()
        for root in self.worktree_paths:
            for directory, _, files in os.walk(root):
                for name in files:
                    with contextlib.suppress(OSError):
                        info = (Path(directory) / name).lstat()
                        key = (info.st_dev, info.st_ino)
                        if key not in seen:
                            seen.add(key)
                            size += info.st_size
        self._disk = max(self._disk, size / (1024 * 1024))
        proc = Path("/proc")
        if not (proc / "self" / "stat").is_file():
            return
        children: dict[int, list[int]] = {}
        stats: dict[int, tuple[int, int]] = {}
        for path in proc.iterdir():
            if not path.name.isdecimal():
                continue
            with contextlib.suppress(OSError, ValueError, IndexError):
                tail = (path / "stat").read_text().rsplit(")", 1)[1].split()
                pid, parent = int(path.name), int(tail[1])
                children.setdefault(parent, []).append(pid)
                stats[pid] = (int(tail[11]) + int(tail[12]), max(0, int(tail[21])))
        stack = [os.getpid()]
        rss = 0
        ticks: dict[int, int] = {}
        while stack:
            pid = stack.pop()
            if pid in stats:
                ticks[pid], pages = stats[pid]
                rss += pages
            stack.extend(children.get(pid, ()))
        self._rss = max(self._rss or 0, rss * os.sysconf("SC_PAGE_SIZE") / (1024 * 1024))
        now = time.monotonic()
        if self._previous_at is not None and now > self._previous_at:
            elapsed = now - self._previous_at
            delta = sum(max(0, tick - self._previous.get(pid, 0)) for pid, tick in ticks.items())
            self._cpu = max(self._cpu or 0, 100 * delta / os.sysconf("SC_CLK_TCK") / elapsed)
        self._previous, self._previous_at = ticks, now

    def summary(self) -> dict[str, float | None]:
        return {"peak_rss_mb": self._rss, "peak_cpu_pct": self._cpu, "peak_disk_mb": self._disk}

def cpu_seconds() -> float | None:
    try:
        import resource
    except ImportError:
        return None
    return sum(
        usage.ru_utime + usage.ru_stime
        for usage in (resource.getrusage(resource.RUSAGE_SELF), resource.getrusage(resource.RUSAGE_CHILDREN))
    )

def _git(args: Sequence[str], cwd: Path, *, check: bool = True) -> ProcessResult:
    cmd = ["git", "-c", "user.name=SACE Benchmark", "-c", "user.email=benchmark@example.invalid",
           "-c", "commit.gpgsign=false", "-c", f"core.hooksPath={os.devnull}", *args]
    result = run_process(cmd, cwd, 120)
    if check and result.exit_code:
        raise RuntimeError(f"git {args[0]} failed in {cwd}: {result.stderr.strip()}")
    return result

def _sum_metric(sessions: Sequence[AgentResult], name: str) -> int | float | None:
    values = [getattr(session.metrics, name) for session in sessions]
    if any(value is None for value in values):
        return None
    return sum(values)

def run_worktree(context: RunContext, prompts: Sequence[str], check: Sequence[str]) -> PillarMetrics:
    """Run isolated Git worktrees of a temporary fixture and test the integrated branch."""
    if context.workspace is None or context.track not in (TrackKind.WORKTREE, TrackKind.WORKTREE_SHARED_TARGET):
        raise ValueError("worktree coordination requires a prepared worktree-track workspace")
    if context.runner.kind is ClientKind.MOCK or not prompts or not check:
        raise ValueError("worktree coordination requires live sessions, prompts, and a check command")
    repo = context.workspace.resolve()
    base = _git(["rev-parse", "HEAD"], repo).stdout
    env = dict(os.environ, **context.env)
    env.pop("CARGO_TARGET_DIR", None)
    for role in ("AUTHOR", "COMMITTER"):
        env[f"GIT_{role}_NAME"] = "SACE Benchmark"
        env[f"GIT_{role}_EMAIL"] = "benchmark@example.invalid"
    start, cpu_before = time.monotonic(), cpu_seconds()
    sessions: list[AgentResult] = []
    resolvers: list[AgentResult] = []
    conflicts = landed = 0
    notes: list[str] = []
    with tempfile.TemporaryDirectory(prefix="agents-", dir=repo.parent) as temporary:
        root = Path(temporary)
        if context.track is TrackKind.WORKTREE_SHARED_TARGET:
            target = root / "target"
            target.mkdir()
            env["CARGO_TARGET_DIR"] = str(target)
        sampler = HostSampler((repo, root))
        paths: list[Path] = []
        try:
            with sampler:
                for index in range(len(prompts)):
                    path = root / f"agent-{index}"
                    _git(["worktree", "add", "-q", "-b", path.name, str(path), base], repo)
                    paths.append(path)
                    if (repo / "node_modules").is_dir():
                        shutil.copytree(repo / "node_modules", path / "node_modules", symlinks=True)
                    lock = repo / "Cargo.lock"
                    if lock.is_file() and not (path / lock.name).exists():
                        shutil.copy2(lock, path / lock.name)

                def run_one(index: int) -> AgentResult:
                    prompt = (
                        "Work in this upstream benchmark checkout. Make the requested changes and "
                        "commit them to the current branch. Do not merge, switch branches, push, or fetch.\n\n"
                        + prompts[index]
                    )
                    return context.runner.run(prompt, paths[index], env=env)

                with concurrent.futures.ThreadPoolExecutor(max_workers=len(prompts)) as pool:
                    sessions = list(pool.map(run_one, range(len(prompts))))
                for path, session in zip(paths, sessions, strict=True):
                    if not session.ok:
                        notes.append(f"{path.name} session failed")
                        continue
                    if _git(["status", "--porcelain"], path).stdout:
                        _git(["add", "-A"], path)
                        _git(["commit", "-qm", "Capture benchmark agent changes"], path)
                    if _git(["rev-parse", path.name], repo).stdout == base:
                        notes.append(f"{path.name} produced no commit")
                        continue
                    merge = _git(["merge", "--no-edit", path.name], repo, check=False)
                    if merge.exit_code == 0:
                        landed += 1
                        continue
                    if _git(["rev-parse", "--verify", "MERGE_HEAD"], repo, check=False).exit_code:
                        raise RuntimeError(f"merge failed without a conflict: {merge.stderr.strip()}")
                    conflicts += 1
                    before = _git(["rev-parse", "HEAD"], repo).stdout
                    resolution = context.runner.run(
                        f"Resolve the pending merge of {path.name}. Preserve both agents' intended "
                        "changes and complete the current merge commit. Do not rebase, reset, or push.\n"
                        + prompts[int(path.name.rsplit("-", 1)[1])],
                        repo, env=env,
                    )
                    resolvers.append(resolution)
                    pending = _git(["rev-parse", "--verify", "MERGE_HEAD"], repo, check=False).exit_code == 0
                    if pending:
                        _git(["merge", "--abort"], repo)
                    if not pending and resolution.ok and not _git(
                        ["merge-base", "--is-ancestor", path.name, "HEAD"], repo, check=False,
                    ).exit_code:
                        landed += 1
                    else:
                        _git(["reset", "--hard", before], repo)
                        _git(["clean", "-fd"], repo)
                        notes.append(f"{path.name} merge unresolved")
                verdict = run_process(check, repo, 900, env)
                if verdict.exit_code:
                    notes.append(f"merged checkout check failed (exit {verdict.exit_code})")
        finally:
            if not _git(["rev-parse", "--verify", "MERGE_HEAD"], repo, check=False).exit_code:
                _git(["merge", "--abort"], repo)
            for path in reversed(paths):
                _git(["worktree", "remove", "--force", str(path)], repo)
                _git(["branch", "-D", path.name], repo)
    wall_s = time.monotonic() - start
    cpu_after = cpu_seconds()
    all_sessions = [*sessions, *resolvers]
    cost = _sum_metric(all_sessions, "cost_usd")
    calls = _sum_metric(all_sessions, "tool_calls")
    errors = _sum_metric(all_sessions, "tool_errors")
    notes.extend(dict.fromkeys(note for session in all_sessions for note in session.metrics.notes))
    # Per-session first-attempt denominators are unavailable after folding the traces.
    first_try = sessions[0].metrics.first_try_valid_call_rate if len(all_sessions) == 1 else None
    resolver_cost = _sum_metric(resolvers, "cost_usd")
    return PillarMetrics(
        pass_rate=float(verdict.exit_code == 0), total_agents=len(prompts), landed_agents=landed,
        wall_s=wall_s, cpu_s=cpu_after - cpu_before if cpu_after is not None and cpu_before is not None else None,
        cost_usd=cost, effective_cost_per_landed_usd=cost / landed if cost is not None and landed else None,
        wall_per_landed_s=wall_s / landed if landed else None,
        total_tokens=_sum_metric(all_sessions, "total_tokens"), turns=_sum_metric(all_sessions, "turns"),
        cache_read_tokens=_sum_metric(all_sessions, "cache_read_tokens"),
        cache_write_tokens=_sum_metric(all_sessions, "cache_write_tokens"),
        tool_search_calls=_sum_metric(all_sessions, "tool_search_calls"), tool_calls=calls, tool_errors=errors,
        first_try_valid_call_rate=first_try,
        conflicts=conflicts, resolver_turns=_sum_metric(resolvers, "turns"), resolver_cost_usd=resolver_cost,
        coordinator_cost_usd=resolver_cost, notes=notes, **sampler.summary(),
    )

def _binary(name: str, explicit: str | None, candidates: Sequence[Path]) -> str:
    if explicit is not None:
        found = shutil.which(explicit)
        if found:
            return str(Path(found).resolve())
        raise RuntimeError(f"configured {name} executable is unavailable: {explicit}")
    found = shutil.which(name)
    if found:
        return str(Path(found).resolve())
    for path in (*candidates, Path.home() / ".sace" / "bin" / (name + (".exe" if os.name == "nt" else ""))):
        if path.is_file() and os.access(path, os.X_OK):
            return str(path.resolve())
    raise RuntimeError(f"build or configure the {name} executable before live trials")

@contextlib.contextmanager
def boot_sace(
    workspace: Path, track: TrackKind, env: dict[str, str], *,
    server_bin: str | None = None, rust_adapter_bin: str | None = None,
    adapter_idle_secs: int = 600,
) -> Iterator[SaceEndpoint]:
    """Import one fresh checkout and serve the exact requested tool profile."""
    if track not in (TrackKind.SACE_MCP, TrackKind.SACE_SGP):
        raise ValueError("SACE server requires a SACE track")
    profile = "core" if track is TrackKind.SACE_MCP else "sgp"
    root = Path(__file__).resolve().parents[2]
    server = _binary("sace-server", server_bin or os.environ.get("SACE_BENCH_SERVER_BIN"), (
        root / "target/release/sace-server", root / "target/debug/sace-server",
    ))
    rust = _binary("sace-adapter-rs", rust_adapter_bin or os.environ.get("SACE_BENCH_RUST_ADAPTER_BIN"), (
        root / "adapters/rs/target/release/sace-adapter-rs",
        root / "adapters/rs/target/debug/sace-adapter-rs",
    ))
    with tempfile.TemporaryDirectory(prefix="server-", dir=workspace.parent) as temporary:
        data = Path(temporary).resolve()
        proc_env = dict(os.environ, **env)
        # Built-in TypeScript validation runs in the server, outside npm's PATH setup.
        local_bin = workspace.resolve() / "node_modules" / ".bin"
        if local_bin.is_dir():
            proc_env["PATH"] = os.pathsep.join((str(local_bin), proc_env.get("PATH", os.defpath)))
        metrics_path = data / "agent-metrics.jsonl"
        proc_env.update(TMPDIR=str(data), SACE_TELEMETRY="1", SACE_TELEMETRY_PATH=str(metrics_path))
        with socket.socket() as bind:
            bind.bind(("127.0.0.1", 0))
            port = bind.getsockname()[1]
        base_url = f"http://127.0.0.1:{port}"
        register = [server, "repo", "register", "--data-dir", str(data), "--id", "benchmark",
                    "--root", str(workspace.resolve()), "--import", "--agent", "benchmark-setup"]
        for adapter in ("python=builtin", "typescript=builtin", "sfc=builtin", "config=builtin",
                        "markdown=builtin", f"rust={rust}"):
            register += ["--adapter", adapter]
        with HostSampler(interval_s=0.1) as import_sample:
            created = run_process(register, data, 900, proc_env)
        if created.exit_code:
            raise RuntimeError(f"SACE repository import failed: {created.stderr[-4000:]}")
        minted = run_process(
            [server, "token", "create", "--data-dir", str(data), "--agent", "benchmark",
             "--role", "admin", "--repo", "benchmark"], data, 60, proc_env,
        )
        if minted.exit_code:
            raise RuntimeError(f"SACE benchmark token creation failed: {minted.stderr[-2000:]}")
        token = json.loads(minted.stdout)["token"]
        with (data / "server.log").open("w+b") as log:
            with subprocess.Popen(
                [server, "serve", "--bind", f"127.0.0.1:{port}", "--data-dir", str(data),
                 "--insecure-http", "--tool-profile", profile,
                 "--adapter-idle-secs", str(adapter_idle_secs)], cwd=data, env=proc_env,
                stdout=log, stderr=subprocess.STDOUT, start_new_session=os.name == "posix",
            ) as proc:
                try:
                    deadline = time.monotonic() + 30
                    while time.monotonic() < deadline and proc.poll() is None:
                        try:
                            with urllib.request.urlopen(f"{base_url}/healthz", timeout=1) as response:
                                if response.status == 200:
                                    break
                        except OSError:
                            time.sleep(0.05)
                    else:
                        log.seek(0)
                        message = log.read().decode(errors="replace")[-4000:]
                        raise RuntimeError(f"SACE server did not start with the {profile} profile: {message}")
                    yield SaceEndpoint(
                        f"{base_url}/v1/repos/benchmark/mcp", token, data_dir=data,
                        import_s=created.wall_s, import_peak_rss_mb=import_sample.summary()["peak_rss_mb"],
                        pid=proc.pid, adapter_idle_secs=adapter_idle_secs, metrics_path=metrics_path,
                        stats_bin=shutil.which(str(Path(server).with_name(
                            "sace.exe" if os.name == "nt" else "sace"
                        ))),
                    )
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        try:
                            proc.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.wait()



def strip_instruction_files(workspace: Path) -> None:
    """Remove agent scaffolding from the disposable SACE import fixture."""
    for directory, subdirs, filenames in os.walk(workspace):
        subdirs[:] = [name for name in subdirs if name not in {".git", "node_modules", "target"}]
        for name in {"AGENTS.md", "AGENTS.override.md", "CLAUDE.md", "CLAUDE.local.md"}.intersection(filenames):
            (Path(directory) / name).unlink()


def _telemetry_events(path: Path) -> Iterator[dict[str, Any]]:
    for log in (path.with_name(path.name + ".1"), path):
        try:
            with log.open(encoding="utf-8", errors="replace") as stream:
                yield from _json_events(stream)
        except OSError:
            continue


def _coordination_from_events(path: Path) -> dict[str, int | float]:
    """Summarize the metadata available in the current and legacy event formats."""
    starts: dict[str, int] = {}
    first_commits: dict[str, int] = {}
    written: list[int] = []
    clean = conflicts = saves = shown = reused = valid = calls = 0
    has_retries = False
    for event in _telemetry_events(path):
        tool = event.get("tool")
        session = event.get("session_id")
        stamp = event.get("ts_ms")
        timed = isinstance(session, str) and bool(session) and type(stamp) is int and stamp >= 0
        if tool == "initialize":
            if timed:
                starts[session] = min(starts.get(session, stamp), stamp)
            continue
        ok = event.get("ok")
        if type(ok) is bool:
            calls += 1
            valid += ok
        landed = event.get("committed")
        if landed is True or (landed is None and ok is True and tool in ("commit", "apply_edits", "merge_branches")):
            if timed:
                first_commits[session] = min(first_commits.get(session, stamp), stamp)
            symbols = event.get("written_symbols", event.get("staged_symbols"))
            if type(symbols) is int and symbols >= 0:
                written.append(symbols)

        outcome = event.get("rebase_outcome")
        clean += outcome == "clean"
        conflicts += outcome == "conflict" or (
            outcome is None and ok is False
            and event.get("error_code") in ("WriteConflict", "StaleRead")
            and tool in ("rebase_tx", "commit", "apply_edits", "sgp")
        )
        retries = event.get("auto_rebase_retries")
        if type(retries) is int and retries >= 0:
            has_retries = True
            if ok is True:
                saves += retries
        additions = event.get("sibling_additions_shown")
        reuse = event.get("sibling_additions_reused")
        if type(additions) is int and additions >= 0:
            shown += additions
        if type(reuse) is int and reuse >= 0:
            reused += reuse

    ttfc = sorted(stamp - starts[session] for session, stamp in first_commits.items()
                  if session in starts and stamp >= starts[session])
    written.sort()
    score: dict[str, int | float] = {}
    if ttfc:
        score["ttfc_p50_ms"] = ttfc[(len(ttfc) - 1) // 2]
    if written:
        score["slice_granularity_p50"] = written[(len(written) - 1) // 2]
    if clean + saves + conflicts:
        score["clean_rebase_rate"] = (clean + saves) / (clean + saves + conflicts)
    if shown:
        score["sibling_reuse_rate"] = reused / shown
    if has_retries:
        score["sgp_auto_rebase_saves"] = saves
    if calls:
        score["first_try_valid_call_rate"] = valid / calls
    return score


def _coordination_summary(endpoint: SaceEndpoint) -> dict[str, int | float]:
    path = endpoint.metrics_path
    if path is None:
        return {}
    command = [endpoint.stats_bin or "sace", "stats", "--json", "--file", str(path)]
    try:
        result = run_process(command, path.parent, timeout_s=15)
        summary = json.loads(result.stdout) if result.exit_code == 0 else None
    except (OSError, ValueError, subprocess.SubprocessError):
        summary = None
    if isinstance(summary, dict):
        for key in ("coordination_scorecard", "coordination"):
            if isinstance(summary.get(key), dict):
                summary = summary[key]
                break
        score = {}
        for key in ("ttfc_p50_ms", "clean_rebase_rate", "sibling_reuse_rate", "slice_granularity_p50",
                    "sgp_auto_rebase_saves", "first_try_valid_call_rate"):
            value = summary.get(key)
            if type(value) in (int, float) and 0 <= value < float("inf"):
                score[key] = value
        if score:
            return score
    return _coordination_from_events(path)


def collect_coordination(endpoint: SaceEndpoint, baseline: str | None, metrics: PillarMetrics) -> None:
    """Attach telemetry and the final seam verdict before the trial server exits."""
    for name, value in _coordination_summary(endpoint).items():
        setattr(metrics, name, value)
    if baseline is None:
        return
    try:
        reply = endpoint.call("diff_refs", {
            "from": baseline, "to": endpoint.ref, "seam_signals": True, "max_bytes": 0,
        })
    except (OSError, RuntimeError, ValueError, KeyError):
        return
    result = reply.get("result") if reply.get("ok") is True else None
    if isinstance(result, dict):
        signals = result.get("seam_signals")
        verdict = result.get("needs_consolidation")
        if isinstance(signals, list):
            metrics.seam_signals_count = len(signals)
        if type(verdict) is bool:
            metrics.needs_consolidation = verdict


def coordination_baseline(endpoint: SaceEndpoint) -> str | None:
    try:
        reply = endpoint.call("head", {"ref": endpoint.ref})
    except (OSError, RuntimeError, ValueError, KeyError):
        return None
    result = reply.get("result") if reply.get("ok") is True else None
    commit = result.get("commit_id") if isinstance(result, dict) else None
    return commit if isinstance(commit, str) else None
