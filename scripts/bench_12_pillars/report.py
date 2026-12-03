"""Render the same benchmark rows as JSON and side-by-side Markdown."""

from __future__ import annotations

import json
from collections import Counter
from dataclasses import fields
from html import escape
from pathlib import Path

from .models import BenchmarkReport, BenchmarkRow, PillarId, PillarMetrics, TrackKind

COMPARISONS = {
    "pass_rate": True,
    "landed_agents": True,
    "precision": True,
    "recall": True,
    "f1": True,
    "wall_s": False,
    "cpu_s": False,
    "cost_usd": False,
    "effective_cost_per_landed_usd": False,
    "total_tokens": False,
    "tool_search_calls": False,
    "tool_search_wall_s": False,
    "conflicts": False,
    "peak_rss_mb": False,
    "peak_disk_mb": False,
    "policy_violations_escaped": False,
    "spurious_diff_lines": False,
}

def _cell(value: object) -> str:
    if value is None:
        return "—"
    if isinstance(value, bool):
        return "yes" if value else "no"
    if isinstance(value, float):
        return f"{value:.6g}"
    return escape(str(value)).replace("|", "\\|").replace("\n", " ")

def _groups(report: BenchmarkReport) -> list[list[BenchmarkRow]]:
    groups: dict[tuple[object, ...], list[BenchmarkRow]] = {}
    for row in report.rows:
        key = (row.pillar, row.repo, row.client, row.scope, row.agents)
        groups.setdefault(key, []).append(row)
    return list(groups.values())

def _comparison_summary(groups: list[list[BenchmarkRow]]) -> list[str]:
    wins: Counter[tuple[str, str]] = Counter()
    losses: Counter[tuple[str, str]] = Counter()
    for rows in groups:
        measured = {row.track: row.metrics for row in rows if not row.metrics.error}
        baseline = measured.get(TrackKind.WORKTREE)
        if baseline is None:
            continue
        for track in (TrackKind.SACE_MCP, TrackKind.SACE_SGP):
            candidate = measured.get(track)
            if candidate is None:
                continue
            for metric, higher in COMPARISONS.items():
                left, right = getattr(baseline, metric), getattr(candidate, metric)
                if left is None or right is None or left == right:
                    continue
                counts = wins if (right > left) == higher else losses
                counts[(track.value, metric)] += 1
    lines: list[str] = []
    for title, counts in (("Where SACE Wins", wins), ("Where SACE Loses", losses)):
        lines += [f"## {title}", ""]
        if not counts:
            lines += ["No matched trials showed a difference in this direction.", ""]
        else:
            lines += [
                f"- `{track}` · `{metric}` in {count} matched trial(s)"
                for (track, metric), count in sorted(counts.items())
            ]
            lines.append("")
    return lines

def render_markdown(report: BenchmarkReport, titles: dict[PillarId, str] | None = None) -> str:
    mode = "zero instructions" if report.zero_instructions else "with preamble"
    lines = ["# 12-Pillar Real-Project Benchmark", "", f"**SACE instruction mode** · {mode}", ""]
    if report.synthetic:
        lines += ["Synthetic mock data. These scores do not measure live benchmark performance.", ""]
    lines += [
        "— indicates an unavailable or inapplicable measurement. Comparisons match pillar,",
        "repository, client, scope, and agent count against the isolated worktree baseline.",
        "",
    ]
    groups = _groups(report)
    lines += _comparison_summary(groups)
    for rows in groups:
        first = rows[0]
        title = (titles or {}).get(first.pillar)
        name = f"{first.pillar.value} · {title}" if title else first.pillar.value
        lines += [f"## {_cell(name)} · {first.repo.value} · {first.client.value} · "
                  f"{first.scope} · {first.agents} agents", ""]
        ordered = {row.track: row.metrics for row in rows}
        tracks = [track for track in TrackKind if track in ordered]
        lines.append("| Metric | " + " | ".join(track.value for track in tracks) + " |")
        lines.append("| --- | " + " | ".join("---" for _ in tracks) + " |")
        for item in fields(PillarMetrics):
            if item.name in COORDINATION_FIELDS or item.name in {"notes", "error"}:
                continue
            values = [getattr(ordered[track], item.name) for track in tracks]
            if all(value is None for value in values) and not item.name.startswith("tool_search_"):
                continue
            name = item.name.replace("tool_search_", "ToolSearch ").replace("_", " ")
            lines.append(f"| {name} | " + " | ".join(_cell(value) for value in values) + " |")
        lines.append("")
        if any(getattr(ordered[track], key) is not None for track in tracks for key in COORDINATION_FIELDS):
            lines += ["### Coordination & SGP Scorecard", "",
                      "| Metric | " + " | ".join(track.value for track in tracks) + " |",
                      "| --- | " + " | ".join("---" for _ in tracks) + " |"]
            for key, label in COORDINATION_FIELDS.items():
                values = (_cell(getattr(ordered[track], key)) for track in tracks)
                lines.append(f"| {label} | " + " | ".join(values) + " |")
            lines.append("")
        for track in tracks:
            metrics = ordered[track]
            if metrics.error:
                lines.append(f"- `{track.value}` failed: {_cell(metrics.error)}")
            lines += [f"- `{track.value}` · {_cell(note)}" for note in metrics.notes]
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"

def write_report(report: BenchmarkReport, out_dir: Path,
                 titles: dict[PillarId, str] | None = None) -> tuple[Path, Path]:
    json_text = json.dumps(report.to_dict(), indent=2, sort_keys=True, allow_nan=False) + "\n"
    markdown = render_markdown(report, titles)
    out_dir.mkdir(parents=True, exist_ok=True)
    results, scorecard = out_dir / "results.json", out_dir / "report.md"
    results.write_text(json_text, encoding="utf-8")
    scorecard.write_text(markdown, encoding="utf-8")
    return results, scorecard



COORDINATION_FIELDS = {
    "ttfc_p50_ms": "Time to first commit p50 (ms)",
    "clean_rebase_rate": "Clean rebase rate",
    "sibling_reuse_rate": "Sibling reuse rate",
    "slice_granularity_p50": "Slice granularity p50 (symbols)",
    "sgp_auto_rebase_saves": "SGP auto-rebase saves",
    "first_try_valid_call_rate": "First-try valid call rate",
    "seam_signals_count": "Seam signals",
    "needs_consolidation": "Needs consolidation",
}
