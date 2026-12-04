"""Registry for the twelve real-project benchmark scenarios."""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING, Callable

if __name__ == "pillars":
    # `unittest discover -s scripts/bench_12_pillars` imports this directory as a
    # top-level package while searching for tests. It holds none, so skip it.
    import unittest
    raise unittest.SkipTest("scenarios load as scripts.bench_12_pillars.pillars")
from ..models import PillarMetrics, PillarId
from .core_pillars import p1_efficiency, p2_caller_discovery, p4_semantic_merge_safety, p5_impacted_tests
from .db_pillars import p8_onboarding_hygiene, p10_policy_guardrails, p11_symbol_provenance, p12_speculative_best_of_n
from .swarm_pillars import p3_coordinated_swarm, p6_multi_wave_drift, p7_fault_isolation, p9_seam_hygiene

if TYPE_CHECKING:
    from ..runners import RunContext

@dataclass(frozen=True)
class PillarSpec:
    id: PillarId
    title: str
    group: str
    run: Callable[[RunContext], PillarMetrics]
    # False for scripted, deterministic scenarios that never call an LLM client.
    uses_llm: bool = True
    # Scopes of an LLM pillar that are nevertheless deterministic (P3B, the build ramp).
    llm_free_scopes: frozenset[str] = frozenset()
PILLARS = {
    spec.id: spec for spec in (
        PillarSpec(PillarId.P1, "Single-agent efficiency", "core", p1_efficiency),
        PillarSpec(PillarId.P2, "Caller and contract discovery", "core", p2_caller_discovery),
        PillarSpec(PillarId.P3, "Coordinated swarm and stress ramp", "swarm", p3_coordinated_swarm,
                   llm_free_scopes=frozenset({"stress"})),
        PillarSpec(PillarId.P4, "Semantic merge safety", "core", p4_semantic_merge_safety, uses_llm=False),
        PillarSpec(PillarId.P5, "Impacted tests", "core", p5_impacted_tests, uses_llm=False),
        PillarSpec(PillarId.P6, "Multi-wave drift", "swarm", p6_multi_wave_drift, uses_llm=False),
        PillarSpec(PillarId.P7, "Fault isolation", "swarm", p7_fault_isolation, uses_llm=False),
        PillarSpec(PillarId.P8, "Onboarding and surgical export", "core", p8_onboarding_hygiene, uses_llm=False),
        PillarSpec(PillarId.P9, "Seam hygiene", "swarm", p9_seam_hygiene),
        PillarSpec(PillarId.P10, "Policy guardrails", "core", p10_policy_guardrails, uses_llm=False),
        PillarSpec(PillarId.P11, "Symbol provenance", "core", p11_symbol_provenance, uses_llm=False),
        PillarSpec(PillarId.P12, "Speculative best-of-eight", "swarm", p12_speculative_best_of_n),
    )
}

REGISTRY = PILLARS

GROUPS = {
    group: tuple(key for key, spec in PILLARS.items() if group == "all" or spec.group == group)
    for group in ("core", "swarm", "all")
}


def pillar_needs_llm(spec: PillarSpec, scope: str = "standard") -> bool:
    """Whether this pillar scope calls an LLM client (and so runs once per client)."""
    return spec.uses_llm and scope not in spec.llm_free_scopes
