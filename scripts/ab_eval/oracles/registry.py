"""Deterministic registry and SHA-256 manifest for the six held-out bundles."""

from __future__ import annotations

from hashlib import sha256
import json
from pathlib import Path
from types import MappingProxyType
from typing import Iterable

from . import LAYERS, OracleBundle
from .t1_rust_bugfix import BUNDLE as T1
from .t2_rust_ts_feature import BUNDLE as T2
from .t3_rust_refactor import BUNDLE as T3
from .t4_polyglot_contract import BUNDLE as T4
from .t5_swarm_8_agents import BUNDLE as T5
from .t6_swarm_50_agents import BUNDLE as T6

REGISTRY = MappingProxyType({bundle.task_id: bundle for bundle in (T1, T2, T3, T4, T5, T6)})


def select_bundles(task_ids: Iterable[str] | None = None) -> tuple[OracleBundle, ...]:
    """Return the requested bundles in canonical task order."""
    selected = set(REGISTRY) if task_ids is None else set(task_ids)
    if not selected or selected - REGISTRY.keys():
        raise ValueError(f"expected task IDs from {', '.join(REGISTRY)}; got {sorted(selected)}")
    return tuple(bundle for name, bundle in REGISTRY.items() if name in selected)


def _canonical(value: object) -> bytes:
    return json.dumps(value, sort_keys=True, ensure_ascii=True, separators=(",", ":")).encode("utf-8")


def _file_hashes(files: dict[str, str]) -> dict[str, str]:
    return {name: sha256(content.encode("utf-8")).hexdigest() for name, content in sorted(files.items())}


def build_manifest(bundles: Iterable[OracleBundle] | None = None) -> dict:
    """Hash UTF-8 file bytes and canonical JSON metadata, independent of run order."""
    tasks = {}
    for bundle in sorted(REGISTRY.values() if bundles is None else bundles, key=lambda item: item.task_id):
        bundle.validate()
        entry = {
            "title": bundle.title,
            "agents": bundle.agents,
            "languages": list(bundle.languages),
            "layers": list(LAYERS),
            "prompt_sha256": sha256(bundle.prompt.encode("utf-8")).hexdigest(),
            "p2p_command": bundle.p2p_command.copy(),
            "oracle_command": bundle.oracle_command.copy(),
            "baseline_files": _file_hashes(bundle.baseline_files),
            "oracle_files": _file_hashes(bundle.oracle_files),
            "reference_files": _file_hashes(bundle.reference_files),
        }
        entry["sha256"] = sha256(_canonical(entry)).hexdigest()
        tasks[bundle.task_id] = entry
    payload = {"schema_version": 1, "algorithm": "sha256", "tasks": tasks}
    return {**payload, "sha256": sha256(_canonical(payload)).hexdigest()}


def manifest_json(manifest: dict) -> str:
    return json.dumps(manifest, sort_keys=True, ensure_ascii=True, indent=2) + "\n"


def export_manifest(path: str | Path, bundles: Iterable[OracleBundle] | None = None) -> dict:
    manifest = build_manifest(bundles)
    Path(path).write_bytes(manifest_json(manifest).encode("utf-8"))
    return manifest
