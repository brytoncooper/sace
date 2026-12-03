"""Data shared by the benchmark scenarios, runners, and reports."""

from __future__ import annotations

from dataclasses import asdict, dataclass, field, fields
from enum import Enum
from typing import Any

class PillarId(str, Enum):
    P1 = "P1"
    P2 = "P2"
    P3 = "P3"
    P4 = "P4"
    P5 = "P5"
    P6 = "P6"
    P7 = "P7"
    P8 = "P8"
    P9 = "P9"
    P10 = "P10"
    P11 = "P11"
    P12 = "P12"

class TrackKind(str, Enum):
    WORKTREE = "worktree"
    WORKTREE_SHARED_TARGET = "worktree_shared_target"
    SACE_MCP = "sace_mcp"
    SACE_SGP = "sace_sgp"

class ClientKind(str, Enum):
    CLAUDE = "claude"
    CODEX = "codex"
    SCRIPTED = "scripted"
    MOCK = "mock"

class RepoKind(str, Enum):
    AXUM = "axum"
    HONO = "hono"

@dataclass
class PillarMetrics:
    """None means a metric was unavailable or inapplicable."""

    pass_rate: float | None = None
    landed_agents: int | None = None
    total_agents: int | None = None
    wall_s: float | None = None
    cpu_s: float | None = None
    cost_usd: float | None = None
    effective_cost_per_landed_usd: float | None = None
    total_tokens: int | None = None
    cache_read_tokens: int | None = None
    cache_write_tokens: int | None = None
    tool_search_calls: int | None = None
    turns: int | None = None
    tool_calls: int | None = None
    tool_errors: int | None = None
    first_try_valid_call_rate: float | None = None
    ttfc_p50_ms: float | None = None
    clean_rebase_rate: float | None = None
    sibling_reuse_rate: float | None = None
    slice_granularity_p50: float | None = None
    sgp_auto_rebase_saves: int | None = None
    seam_signals_count: int | None = None
    needs_consolidation: bool | None = None
    conflicts: int | None = None
    resolver_turns: int | None = None
    resolver_cost_usd: float | None = None
    precision: float | None = None
    recall: float | None = None
    f1: float | None = None
    peak_rss_mb: float | None = None
    peak_disk_mb: float | None = None
    peak_cpu_pct: float | None = None
    policy_violations_escaped: int | None = None
    policy_block_latency_ms: float | None = None
    spurious_diff_lines: int | None = None
    tool_search_wall_s: float | None = None
    wall_per_landed_s: float | None = None
    coordinator_cost_usd: float | None = None
    throughput_per_s: float | None = None
    lock_wait_s: float | None = None
    detect_ms: float | None = None
    green_fix_s: float | None = None
    wasted_ci_build_s: float | None = None
    wasted_agent_tokens: int | None = None
    scoped_s: float | None = None
    full_suite_s: float | None = None
    speedup: float | None = None
    regression_recall: float | None = None
    rebase_s: float | None = None
    rebuild_s: float | None = None
    healthy_degradation: bool | None = None
    remaining_locks: int | None = None
    reclaimed_mb: float | None = None
    remaining_temp_paths: int | None = None
    import_s: float | None = None
    export_s: float | None = None
    idle_sidecar_pids: int | None = None
    duplicate_helpers_before: int | None = None
    duplicate_helpers_after: int | None = None
    dead_exports_before: int | None = None
    dead_exports_after: int | None = None
    changed_lines_before: int | None = None
    changed_lines_after: int | None = None
    policy_escape_rate: float | None = None
    policy_bypass_block_rate: float | None = None
    provenance_accuracy: float | None = None
    aborted_agents: int | None = None
    notes: list[str] = field(default_factory=list)
    error: str | None = None

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> PillarMetrics:
        return cls(**{item.name: data[item.name] for item in fields(cls) if item.name in data})

@dataclass
class BenchmarkRow:
    pillar: PillarId
    repo: RepoKind
    track: TrackKind
    client: ClientKind
    agents: int
    metrics: PillarMetrics
    scope: str = "standard"

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> BenchmarkRow:
        return cls(
            pillar=PillarId(data["pillar"]),
            repo=RepoKind(data["repo"]),
            track=TrackKind(data["track"]),
            client=ClientKind(data["client"]),
            agents=data["agents"],
            metrics=PillarMetrics.from_dict(data["metrics"]),
            scope=data.get("scope", "standard"),
        )

@dataclass
class BenchmarkReport:
    rows: list[BenchmarkRow] = field(default_factory=list)
    synthetic: bool = False
    schema_version: int = 1
    zero_instructions: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "synthetic": self.synthetic,
            "zero_instructions": self.zero_instructions,
            "rows": [
                {
                    **asdict(row),
                    "pillar": row.pillar.value,
                    "repo": row.repo.value,
                    "track": row.track.value,
                    "client": row.client.value,
                }
                for row in self.rows
            ],
        }

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> BenchmarkReport:
        if data.get("schema_version", 1) != 1:
            raise ValueError("unsupported benchmark report schema")
        return cls(
            rows=[BenchmarkRow.from_dict(row) for row in data["rows"]],
            synthetic=data.get("synthetic", False),
            zero_instructions=data.get("zero_instructions", False),
        )

