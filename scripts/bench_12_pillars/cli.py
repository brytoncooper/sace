"""Command-line entry point for the pinned real-project benchmark matrix."""

from __future__ import annotations

import argparse
import csv
import itertools
import math
import subprocess
import tempfile
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from typing import TYPE_CHECKING, TypeVar

from .models import BenchmarkReport, BenchmarkRow, ClientKind, PillarId, PillarMetrics, RepoKind, TrackKind
from .report import write_report
from .repos import copy_offline_repo, offline_env, prepare_offline_cache
from dataclasses import replace
from .runners import (
    ClientRunner, RunContext, boot_sace, collect_coordination, coordination_baseline, strip_instruction_files,
)

if TYPE_CHECKING:
    from .pillars import PillarSpec

VALUE = TypeVar("VALUE")

DEFAULT_TRACKS = (TrackKind.WORKTREE, TrackKind.SACE_MCP, TrackKind.SACE_SGP)

DEFAULT_CLIENTS = (ClientKind.CLAUDE, ClientKind.CODEX)

def _parse_csv(raw: str, convert: Callable[[str], VALUE]) -> tuple[VALUE, ...]:
    try:
        tokens = next(csv.reader([raw], strict=True))
        if not tokens or any(not item.strip() for item in tokens):
            raise ValueError("empty item")
        return tuple(dict.fromkeys(convert(item.strip()) for item in tokens))
    except (ValueError, csv.Error) as exc:
        raise argparse.ArgumentTypeError(f"invalid selection {raw!r}: {exc}") from exc

def _agent_counts(raw: str) -> tuple[int, ...]:
    counts = _parse_csv(raw, int)
    if min(counts) < 1:
        raise argparse.ArgumentTypeError("agent counts must be positive")
    return counts

def _codex_rates(raw: str) -> tuple[float, float, float]:
    try:
        uncached, cached, output = (float(value) for value in raw.split(","))
    except ValueError as exc:
        raise argparse.ArgumentTypeError("provide three USD-per-million-token rates") from exc
    if any(not math.isfinite(value) or value < 0 for value in (uncached, cached, output)):
        raise argparse.ArgumentTypeError("token rates must be finite and nonnegative")
    return uncached, cached, output


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prepare-repos", action="store_true", help="download, install, and check offline caches")
    parser.add_argument("--list-pillars", action="store_true")
    parser.add_argument("--pillars", default="all", help="comma-separated IDs, all, core, or swarm")
    parser.add_argument("--repos", type=lambda text: _parse_csv(text, RepoKind), default=tuple(RepoKind))
    parser.add_argument("--tracks", type=lambda text: _parse_csv(text, TrackKind), default=DEFAULT_TRACKS)
    parser.add_argument("--clients", type=lambda text: _parse_csv(text, ClientKind), default=DEFAULT_CLIENTS)
    parser.add_argument("--runner", choices=("live", "mock"), default="live")
    instructions = parser.add_mutually_exclusive_group()
    instructions.add_argument("--zero-instructions", dest="zero_instructions", action="store_true",
                              help="run SACE agents without instruction files or tool tutorials (default)")
    instructions.add_argument("--with-preamble", dest="zero_instructions", action="store_false",
                              help="enable the SACE scenario's tool hints and client instructions")
    parser.set_defaults(zero_instructions=True)
    parser.add_argument("--agents", type=_agent_counts, default=(2, 10, 20))
    parser.add_argument("--stress-agents", type=_agent_counts, default=(5, 10, 20, 35, 50))
    parser.add_argument("--out-dir", type=Path, default=Path("target/bench-12-pillars"))
    parser.add_argument("--cache-dir", type=Path, default=None, help="default: a repos cache under --out-dir")
    parser.add_argument("--claude-bin")
    parser.add_argument("--codex-bin")
    parser.add_argument("--claude-model")
    parser.add_argument("--codex-model")
    parser.add_argument("--codex-prices", type=_codex_rates, metavar="INPUT,CACHED,OUTPUT",
                        help="optional Codex USD per million tokens for each class")
    parser.add_argument("--sace-server-bin")
    parser.add_argument("--rust-adapter-bin")
    return parser

def _select_pillars(raw: str, registry: Mapping[PillarId, PillarSpec]) -> tuple[PillarId, ...]:
    selected = raw.strip().lower()
    if selected == "all":
        return tuple(pillar for pillar in PillarId if pillar in registry)
    if selected in ("core", "swarm"):
        return tuple(pillar for pillar in PillarId if pillar in registry and registry[pillar].group == selected)
    result = _parse_csv(raw.upper(), PillarId)
    if missing := [pillar.value for pillar in result if pillar not in registry]:
        raise argparse.ArgumentTypeError("unregistered pillars: " + ", ".join(missing))
    return result

def _trial(spec: PillarSpec, row: BenchmarkRow, options: argparse.Namespace, cache: Path) -> PillarMetrics:
    if options.runner == "mock":
        runner = ClientRunner(ClientKind.MOCK)
    elif row.client is ClientKind.CLAUDE:
        runner = ClientRunner(row.client, options.claude_bin, options.claude_model)
    elif row.client is ClientKind.CODEX:
        runner = ClientRunner(row.client, options.codex_bin, options.codex_model, options.codex_prices)
    else:
        runner = ClientRunner(row.client)
    runner = replace(runner, zero_instructions=options.zero_instructions)
    context = RunContext(row.pillar, row.repo, row.track, row.client, row.agents, runner, scope=row.scope)
    if runner.kind is ClientKind.MOCK:
        return spec.run(context)
    with tempfile.TemporaryDirectory(prefix=f"bench-{row.repo.value}-{row.pillar.value}-") as temporary:
        root = Path(temporary)
        context.workspace = copy_offline_repo(row.repo, cache, root / row.repo.value)
        context.env = offline_env(row.repo, cache)
        if row.track in (TrackKind.SACE_MCP, TrackKind.SACE_SGP):
            if runner.zero_instructions:
                strip_instruction_files(context.workspace)
            context.agent_cwd = root / "client"
            context.agent_cwd.mkdir()
            with boot_sace(
                context.workspace, row.track, context.env, server_bin=options.sace_server_bin,
                rust_adapter_bin=options.rust_adapter_bin,
                adapter_idle_secs=2 if row.pillar is PillarId.P8 else 600,
            ) as endpoint:
                context.mcp = endpoint
                baseline = coordination_baseline(endpoint)
                metrics = spec.run(context)
                collect_coordination(endpoint, baseline, metrics)
                return metrics
        return spec.run(context)

def run_matrix(options: argparse.Namespace, pillars: Sequence[PillarId],
               registry: Mapping[PillarId, PillarSpec], cache: Path) -> BenchmarkReport:
    report = BenchmarkReport(synthetic=options.runner == "mock", zero_instructions=options.zero_instructions)
    for pillar, repo, track, client in itertools.product(
        pillars, options.repos, options.tracks, options.clients,
    ):
        scopes = [("standard", options.agents)]
        if pillar is PillarId.P3:
            scopes.append(("stress", options.stress_agents))
        for scope, counts in scopes:
            if track is TrackKind.WORKTREE_SHARED_TARGET and not (repo is RepoKind.AXUM and scope == "stress"):
                continue
            for count in counts:
                row = BenchmarkRow(pillar, repo, track, client, count, PillarMetrics(), scope)
                try:
                    row.metrics = _trial(registry[pillar], row, options, cache)
                except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
                    message = str(exc)
                    if report.synthetic:
                        raise
                    row.metrics.error = message
                report.rows.append(row)
    return report

def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    options = parser.parse_args(argv)
    cache = options.cache_dir or options.out_dir / "repos"
    if options.prepare_repos:
        for repo in options.repos:
            print(f"{repo.value} cache {prepare_offline_cache(repo, cache)}")
        return 0
    from .pillars import REGISTRY

    if options.list_pillars:
        for pillar in PillarId:
            if pillar in REGISTRY:
                spec = REGISTRY[pillar]
                print(f"{pillar.value}\t{spec.group}\t{spec.title}")
        return 0
    try:
        pillars = _select_pillars(options.pillars, REGISTRY)
    except argparse.ArgumentTypeError as exc:
        parser.error(str(exc))
    if options.runner == "live" and ClientKind.MOCK in options.clients:
        parser.error("--clients mock requires --runner mock")
    if not pillars:
        parser.error("no matching pillars")
    report = run_matrix(options, pillars, REGISTRY, cache)
    if not report.rows:
        parser.error("no applicable trials for the selected tracks and repositories")
    for path in write_report(report, options.out_dir, {key: spec.title for key, spec in REGISTRY.items()}):
        print(path)
    return int(any(row.metrics.error is not None for row in report.rows))

