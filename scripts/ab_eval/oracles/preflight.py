"""Verify trusted fixtures offline. Use a separate sandbox to grade agent submissions."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import perf_counter

from . import LAYERS, OracleBundle
from .registry import build_manifest, manifest_json, select_bundles


@dataclass(frozen=True)
class CommandResult:
    exit_code: int
    stdout: str
    stderr: str
    seconds: float

    def layers(self) -> dict[str, str]:
        return dict(re.findall(r"^(\w+): (PASS|FAIL|ERROR)(?=:|$)", self.stdout, re.MULTILINE))


@dataclass(frozen=True)
class PreflightResult:
    task_id: str
    baseline_p2p: CommandResult
    baseline_oracle: CommandResult
    reference_p2p: CommandResult
    reference_oracle: CommandResult

    @property
    def passed(self) -> bool:
        baseline = self.baseline_oracle.layers()
        reference = self.reference_oracle.layers()
        return (
            self.baseline_p2p.exit_code == self.reference_p2p.exit_code == 0
            and self.baseline_oracle.exit_code == 1
            and set(baseline) == set(LAYERS)
            and baseline["acceptance"] == "FAIL"
            and baseline["audit"] == "PASS"
            and "ERROR" not in baseline.values()
            and self.reference_oracle.exit_code == 0
            and reference == dict.fromkeys(LAYERS, "PASS")
        )


def _materialize(root: Path, files: dict[str, str]) -> None:
    for name, content in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content.encode("utf-8"))


def _run(command: list[str], root: Path, env: dict[str, str]) -> CommandResult:
    argv = [sys.executable, *command[1:]] if command[0] == "python3" else command
    start = perf_counter()
    try:
        run = subprocess.run(
            argv, cwd=root, env=env, capture_output=True,
            encoding="utf-8", errors="replace", timeout=35, check=False,
        )
        return CommandResult(run.returncode, run.stdout, run.stderr, perf_counter() - start)
    except (OSError, subprocess.TimeoutExpired) as error:
        return CommandResult(2, "", str(error), perf_counter() - start)


def _environment() -> dict[str, str]:
    env = {
        key: value for key, value in os.environ.items()
        if key.upper() in {"PATH", "HOME", "USERPROFILE", "SYSTEMROOT", "WINDIR",
                           "TMP", "TEMP", "TMPDIR", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN",
                           "CARGO_HOME", "ORACLE_TSC"}
    }
    if "ORACLE_TSC" not in env:
        compiler = shutil.which("tsc")
        if compiler is None:
            workspace = Path(__file__).resolve().parents[3]
            local = workspace / "adapters" / "ts" / "node_modules" / ".bin"
            compiler = shutil.which("tsc", path=str(local))
        if compiler is not None:
            env["ORACLE_TSC"] = str(Path(compiler).resolve())
    return env


def verify_bundle(bundle: OracleBundle) -> PreflightResult:
    """Run the four commands in fresh copies so tests cannot leave state for grading."""
    bundle.validate()
    env = _environment()
    results = []
    with TemporaryDirectory(prefix=f"oracle-{bundle.task_id.lower()}-") as directory:
        root = Path(directory)
        for state, overlay in (("baseline", {}), ("reference", bundle.reference_files)):
            for phase, injected, command in (
                ("p2p", {}, bundle.p2p_command), ("heldout", bundle.oracle_files, bundle.oracle_command),
            ):
                sandbox = root / state / phase
                _materialize(sandbox, bundle.baseline_files | overlay | injected)
                results.append(_run(command, sandbox, env))
    return PreflightResult(bundle.task_id, *results)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tasks", help="comma-separated task IDs, default T1–T6")
    parser.add_argument("--manifest-out", type=Path)
    parser.add_argument("--verbose", action="store_true")
    args = parser.parse_args(argv)
    try:
        bundles = select_bundles(None if args.tasks is None else [word.strip() for word in args.tasks.split(",")])
    except ValueError as error:
        parser.error(str(error))

    start = perf_counter()
    results = [verify_bundle(bundle) for bundle in bundles]
    for result in results:
        print(f"{result.task_id} {'PASS' if result.passed else 'FAIL'}")
        if args.verbose or not result.passed:
            for label, command in (
                ("baseline P2P", result.baseline_p2p),
                ("baseline held-out", result.baseline_oracle),
                ("reference P2P", result.reference_p2p),
                ("reference held-out", result.reference_oracle),
            ):
                print(f"  {label} exit={command.exit_code} elapsed={command.seconds:.3f}s")
                for line in (command.stdout + command.stderr).splitlines():
                    print(f"    {line}")
    if not all(result.passed for result in results):
        return 1
    manifest = build_manifest(bundles)
    if args.manifest_out:
        args.manifest_out.write_bytes(manifest_json(manifest).encode("utf-8"))
    print(f"SHA-256 {manifest['sha256']}")
    for task_id, task in manifest["tasks"].items():
        print(f"  {task_id} {task['sha256']}")
    print(f"Elapsed {perf_counter() - start:.3f}s")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
