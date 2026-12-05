"""`results.json` + side-by-side Markdown report of the A/B LLM-agent eval (issue #37).

`results.json` is `models.RunReport.to_dict()` (schema_version `models.SCHEMA_VERSION`): config,
tasks, one `TrackResult` per track (per-agent `AgentTelemetry`, 1 s `ResourceSample`s, per-task
verdicts, conflicts / retries, notes) and the `EvalComparison` of baseline `worktree` vs.
candidate `sace` over `models.COMPARED_METRICS`.

`report.md` renders that document: a side-by-side `worktree | sace | delta | sace/worktree |
better` table, explicit "SACE wins" / "SACE loses" lists (so optimisation work can target the
losing metrics), per-task verdicts, every agent session, and each track's notes / errors.

Usage (from `scripts/`, or via the CLI):
  python3 -m ab_eval.report target/ab-eval/results.json -o report.md

Stdlib only.
"""
from __future__ import annotations
import argparse
import datetime
import json
import platform
import sys
from pathlib import Path
from . import models


METRIC_LABELS: dict[str, str] = {
    "success_rate": "Task success rate",
    "tasks_passed": "Tasks passed",
    "agents_ok": "Agents finished OK",
    "wall_s": "Wall-clock (s)",
    "cpu_s": "CPU-seconds",
    "total_to_green_s": "Total to green (s)",
    "setup_s": "Setup (s)",
    "agents_s": "Agents (s)",
    "integration_s": "Integration (s)",
    "compile_and_test_s": "Compile and test (s)",
    "cost_usd": "Cost (USD)",
    "total_tokens": "Total tokens",
    "input_tokens": "Input tokens (uncached)",
    "output_tokens": "Output tokens",
    "cache_read_input_tokens": "Cached-input tokens (reads)",
    "cache_creation_input_tokens": "Cache-write tokens",
    "num_turns": "LLM turns",
    "tool_calls": "Tool calls",
    "tool_errors": "Tool errors",
    "conflicts": "Conflicts",
    "retries": "Retries (resolver sessions / rebases)",
    "peak_rss_mb": "Peak RAM (MB, process tree)",
    "peak_cpu_pct": "Peak CPU (%)",
    "peak_mem_pressure_pct": "Peak memory pressure (%)",
    "peak_disk_mb": "Peak disk (MB)",
    "commits": "Commits landed",
    "agent_wall_s_total": "Agent wall-clock, summed (s)",
    "server_peak_rss_mb": "Server RSS (MB, /metrics)",
    "peak_procs": "Peak processes",
    "sample_count": "Resource samples",
}


# Shown side by side but not scored (no better / worse direction, or context only).
INFO_METRICS = ("commits", "agent_wall_s_total", "server_peak_rss_mb", "peak_procs", "sample_count")


def build_report(config: models.EvalConfig, tasks: list[models.TaskSpec],
                 tracks: list[models.TrackResult], *, run_id: str | None = None,
                 started_at: str | None = None) -> models.RunReport:
    """Assemble the persisted `RunReport`, comparing baseline `worktree` against candidate
    `sace` when both tracks ran without a harness error."""
    now = datetime.datetime.now(datetime.timezone.utc)
    report = models.RunReport(
        run_id=run_id or f"{now:%Y%m%dT%H%M%SZ}-{config.runner}-{config.model}",
        config=config,
        started_at=started_at or now.isoformat(timespec="seconds"),
        finished_at=now.isoformat(timespec="seconds"),
        platform=f"{platform.platform()} / Python {platform.python_version()}",
        tasks=list(tasks),
        tracks=list(tracks),
    )
    baseline = report.track(models.TRACK_WORKTREE)
    candidate = report.track(models.TRACK_SACE)
    if baseline and candidate and not baseline.error and not candidate.error:
        report.comparisons.append(models.EvalComparison.from_tracks(baseline, candidate))
    return report


def load_results(path: Path) -> models.RunReport:
    """Load a `results.json`; refuses documents from a newer schema."""
    data = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(data, dict) or "tracks" not in data:
        raise ValueError(f"{path}: not an A/B eval results document")
    version = int(data.get("schema_version") or 0)
    if version > models.SCHEMA_VERSION:
        raise ValueError(f"{path}: schema_version {version} is newer than supported "
                         f"{models.SCHEMA_VERSION}")
    return models.RunReport.from_dict(data)


def fmt(value: object) -> str:
    if value is None:
        return "n/a"
    if isinstance(value, bool):
        return "pass" if value else "FAIL"
    if isinstance(value, int):
        return f"{value:,}"
    if isinstance(value, float):
        if abs(value) >= 100:
            return f"{value:,.0f}"
        if abs(value) >= 10:
            return f"{value:.1f}"
        return f"{value:.2f}" if abs(value) >= 0.01 or value == 0 else f"{value:.4f}"
    return str(value)


def _cell(text: object) -> str:
    """Make free text safe inside a Markdown table cell."""
    return str(text).replace("|", "/").replace("\n", " ").strip()


def render_comparison(report: models.RunReport) -> list[str]:
    """Side-by-side table of every track's summary; with a worktree-vs-sace comparison it adds
    delta / ratio / better columns and the SACE wins / loses lists."""
    tracks = [t for t in report.tracks if not t.error]
    if not tracks:
        return ["No track produced results.", ""]
    comparison = report.comparisons[0] if report.comparisons else None
    summaries = {t.track: t.summary() for t in tracks}
    header = "| Metric | " + " | ".join(t.track for t in tracks) + " |"
    align = "|---|" + "---:|" * len(tracks)
    if comparison:
        header += " delta | sace / worktree | Better |"
        align += "---:|---:|:---:|"
    out = [header, align]
    wins: list[str] = []
    losses: list[str] = []
    ties = 0
    keys = [k for k, _ in models.COMPARED_METRICS] + list(INFO_METRICS)
    for key in keys:
        values = [summaries[t.track].get(key) for t in tracks]
        if all(v is None for v in values):
            continue
        label = METRIC_LABELS.get(key, key)
        line = f"| {label} | " + " | ".join(fmt(v) for v in values) + " |"
        if comparison:
            delta = None if key in INFO_METRICS else comparison.metric(key)
            if delta is None or delta.delta is None:
                line += "  |  |  |"
            else:
                ratio = f"{delta.ratio:.2f}x" if delta.ratio is not None else ""
                change = ("+" if delta.delta > 0 else "") + fmt(delta.delta)
                if delta.improved is True:
                    better = "sace"
                elif delta.improved is False:
                    better = "worktree"
                else:
                    better = "tie"
                    ties += 1
                line += f" {change} | {ratio} | {better} |"
                summary = f"{label} ({fmt(delta.baseline)} -> {fmt(delta.candidate)}" + (f", {ratio})" if ratio else ")")
                if delta.improved is True:
                    wins.append(summary)
                elif delta.improved is False:
                    losses.append(summary)
        out.append(line)
    out.append("")
    if comparison:
        out += [f"**SACE wins ({len(wins)}):** " + ("; ".join(wins) or "none"), "",
                f"**SACE loses ({len(losses)}):** " + ("; ".join(losses) or "none"), "",
                f"Ties: {ties}. Lower is better except success rate, tasks passed and agents OK.", ""]
    return out


def render_task_verdicts(report: models.RunReport) -> list[str]:
    tracks = report.tracks
    task_ids = [t.task_id for t in report.tasks] or sorted({k for t in tracks for k in t.task_results})
    if not task_ids or not tracks:
        return []
    titles = {t.task_id: t.title for t in report.tasks}
    out = ["## Per-task verdicts", "",
           "| Task | Title | " + " | ".join(t.track for t in tracks) + " |",
           "|---|---|" + ":---:|" * len(tracks)]
    for task_id in task_ids:
        cells = [fmt(t.task_results.get(task_id)) for t in tracks]
        out.append(f"| {task_id} | {_cell(titles.get(task_id, ''))} | " + " | ".join(cells) + " |")
    out.append("")
    return out

def render_coordination(report: models.RunReport) -> list[str]:
    rows = [(track.track, task_id, score) for track in report.tracks
            for task_id, score in track.coordination.items()]
    if not rows:
        return []

    def percent(value: float | None) -> str:
        return f"{value:.1%}" if value is not None else fmt(None)

    out = ["## Coordination & SGP Scorecard", "",
           "| Track | Task | TTFC p50 (ms) | Clean rebase | Sibling reuse | "
           "Slice p50 (symbols) | Seam signals | Needs consolidation | SGP auto-rebase saves | "
           "First-try valid calls | MVCC paths |",
           "|---|---|---:|---:|---:|---:|---:|:---:|---:|---:|---|"]
    for track, task, score in rows:
        mvcc = ", ".join(f"{key}: {value}" for key, value in sorted(score.mvcc_paths.items()))
        verdict = {True: "yes", False: "no", None: "n/a"}[score.needs_consolidation]
        out.append(
            f"| {track} | {_cell(task)} | {fmt(score.ttfc_p50_ms)} | "
            f"{percent(score.clean_rebase_rate)} | {percent(score.sibling_reuse_rate)} | "
            f"{fmt(score.slice_granularity_p50)} | {fmt(score.seam_signals_count)} | "
            f"{verdict} | {fmt(score.sgp_auto_rebase_saves)} | "
            f"{percent(score.first_try_valid_call_rate)} | {mvcc or fmt(None)} |")
    out.append("")
    return out



def render_agent_sessions(report: models.RunReport) -> list[str]:
    rows = [(t.track, a) for t in report.tracks for a in t.agents]
    if not rows:
        return []
    out = ["## Agent sessions", "",
           "| Track | Task | Agent | OK | Turns | Tool calls | Tool errors | Input | Cache read | "
           "Cache write | Output | Cost (USD) | Wall (s) | Error |",
           "|---|---|---|:---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|"]
    for track, a in rows:
        out.append(
            f"| {track} | {a.task_id} | {a.agent_id} | {fmt(a.success)} | {fmt(a.num_turns)} | "
            f"{fmt(a.total_tool_calls)} | {fmt(a.tool_errors)} | {fmt(a.input_tokens)} | "
            f"{fmt(a.cache_read_input_tokens)} | {fmt(a.cache_creation_input_tokens)} | "
            f"{fmt(a.output_tokens)} | {fmt(a.cost_usd)} | {fmt(a.wall_s)} | "
            f"{_cell(a.error or '')[:160]} |")
    out.append("")
    return out


def render_scorecard_details(report: models.RunReport) -> list[str]:
    fields = ("setup_s", "agents_s", "integration_s", "compile_and_test_s", "total_to_green_s",
              "time_to_first_edit_s", "agent_p50_ms", "agent_p95_ms")
    out = [f"Git SHA `{report.config.git_sha or 'unknown'}` · "
           f"Instance type `{report.config.instance_type or 'unknown'}`", ""]
    if any(track.phase_timings for track in report.tracks):
        out += ["## Task timing", "",
                "| Track | Task | Setup (s) | Agents (s) | Integration (s) | Compile and test (s) "
                "| Total to green (s) | First edit (s) | Agent p50 (ms) | Agent p95 (ms) |",
                "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"]
        for track in report.tracks:
            for task_id, timing in track.phase_timings.items():
                values = " | ".join(fmt(getattr(timing, field)) for field in fields)
                out.append(f"| {_cell(track.track)} | {_cell(task_id)} | {values} |")
        out.append("")
    if report.oracle_preflight:
        out += ["## Oracle preflight", ""]
        for task_id, preflight in report.oracle_preflight.items():
            checks = ", ".join(f"{key}={value}" for key, value in preflight.items()
                               if key != "oracle_sha256")
            out.append(f"- {_cell(task_id)} · {_cell(checks)}")
            for name, digest in sorted(preflight.get("oracle_sha256", {}).items()):
                out.append(f"  - {_cell(name)} · SHA-256 `{digest}`")
        out.append("")
    if any(track.oracle_verdicts for track in report.tracks):
        out += ["## Held-out oracle verdicts", "",
                "| Track | Task | F2P | P2P | Existing tests intact | Layers | Detail |",
                "| --- | --- | --- | --- | --- | --- | --- |"]
        for track in report.tracks:
            for task_id, verdict in track.oracle_verdicts.items():
                layers = ", ".join(f"{key}={value}"
                                   for key, value in sorted(verdict.layer_results.items()))
                out.append(f"| {_cell(track.track)} | {_cell(task_id)} | "
                           f"{fmt(verdict.f2p_passed)} | {fmt(verdict.p2p_passed)} | "
                           f"{fmt(verdict.existing_tests_intact)} | {_cell(layers)} | "
                           f"{_cell(verdict.detail)} |")
        out += ["", "### Oracle SHA-256", ""]
        for track in report.tracks:
            for task_id, verdict in track.oracle_verdicts.items():
                for name, digest in sorted(verdict.oracle_sha256.items()):
                    out.append(f"- {_cell(track.track)} / {_cell(task_id)} / {_cell(name)} · "
                               f"`{digest}`")
        out.append("")
    return out


def render_scorecard(report: models.RunReport) -> str:
    return "\n".join([f"# SACE A/B scorecard (`{report.run_id}`)", "",
                      *render_scorecard_details(report), *render_task_verdicts(report)])


def render_markdown(report: models.RunReport) -> str:
    """The side-by-side `report.md` for one `RunReport`."""
    cfg = report.config
    server = f"live at `{cfg.sace_url}`" if cfg.sace_url else "ephemeral (one per task)"
    out = [f"# SACE A/B agent eval: git worktrees vs. SACE {cfg.sace_mode} (`{report.run_id}`)", "",
           f"Started {report.started_at}, finished {report.finished_at or 'n/a'} on "
           f"`{report.platform or 'unknown'}`; schema v{report.schema_version}.", "",
           f"Runner `{cfg.runner}`, model `{cfg.model}`{' (fast mode)' if cfg.fast_mode else ''}, "
           f"{cfg.agents} agents per task, tracks {', '.join(cfg.tracks)}, SACE tool profile "
           f"`{cfg.sace_tool_profile}`, SACE server {server}, agent instructions "
           f"`{'zero-instructions' if cfg.zero_instructions else 'with-preamble'}`.", ""]
    if cfg.runner == "mock":
        out += ["> **Warning:** MOCK runner: synthetic, deterministic telemetry that exercises the "
                "pipeline only. It says nothing about real agents.", ""]
    out += ["## Side by side", ""] + render_comparison(report)
    out += render_task_verdicts(report)
    out += render_scorecard_details(report)
    out += render_coordination(report)
    out += render_agent_sessions(report)
    noted = [t for t in report.tracks if t.error or t.notes]
    if noted:
        out += ["## Track notes and errors", ""]
        for t in noted:
            if t.error:
                out.append(f"- **{t.track}: harness error:** {_cell(t.error)}")
            out += [f"- {t.track}: {_cell(n)}" for n in t.notes]
        out.append("")
    return "\n".join(out)


def write_outputs(report: models.RunReport, out_dir: Path) -> tuple[Path, Path]:
    """Write the three artifacts and return the two original output paths."""
    out_dir = Path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    json_path, md_path = out_dir / "results.json", out_dir / "report.md"
    json_path.write_text(json.dumps(report.to_dict(), indent=2) + "\n", encoding="utf-8")
    md_path.write_text(render_markdown(report) + "\n", encoding="utf-8")
    (out_dir / "scorecard.md").write_text(render_scorecard(report) + "\n", encoding="utf-8")
    return json_path, md_path


def write_report(report: models.RunReport, out_dir: Path) -> list[Path]:
    """Write and list all three run artifacts."""
    return [*write_outputs(report, out_dir), Path(out_dir) / "scorecard.md"]


def build_comparisons(tracks: list[models.TrackResult]) -> list[models.EvalComparison]:
    """Harness contract: baseline `worktree` vs. candidate `sace` over `COMPARED_METRICS`, when
    both tracks ran without a harness error (else no comparison)."""
    by_name = {t.track: t for t in tracks}
    baseline = by_name.get(models.TRACK_WORKTREE)
    candidate = by_name.get(models.TRACK_SACE)
    if baseline is None or candidate is None or baseline.error or candidate.error:
        return []
    return [models.EvalComparison.from_tracks(baseline, candidate)]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Render report.md from an A/B eval results.json")
    parser.add_argument("results", type=Path, help="results.json written by the eval CLI")
    parser.add_argument("-o", "--out", type=Path, help="write the Markdown here (default stdout)")
    args = parser.parse_args(argv)
    try:
        report = load_results(args.results)
    except (OSError, ValueError, TypeError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    text = render_markdown(report) + "\n"
    if args.out:
        args.out.write_text(text, encoding="utf-8")
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
