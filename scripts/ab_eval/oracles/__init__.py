"""Benchmark fixtures. Export only baseline_files and prompts to benchmark agents."""

from dataclasses import dataclass
from hashlib import sha256
from pathlib import PurePosixPath, PureWindowsPath
import re
from textwrap import dedent


@dataclass(frozen=True)
class OracleBundle:
    task_id: str
    title: str
    agents: int
    languages: tuple[str, ...]
    prompt: str
    baseline_files: dict[str, str]
    p2p_command: list[str]
    oracle_files: dict[str, str]
    oracle_command: list[str]
    reference_files: dict[str, str]

    def prompt_for(self, agent_index: int = 1) -> str:
        """Render the prompt for a one-based agent index."""
        if not 1 <= agent_index <= self.agents:
            raise ValueError(f"agent index must be between 1 and {self.agents}")
        return self.prompt.replace("{agent_index}", str(agent_index))

    def validate(self) -> None:
        paths = self.baseline_files.keys() | self.oracle_files.keys() | self.reference_files.keys()
        for path in paths:
            posix = PurePosixPath(path)
            if (
                posix.as_posix() != path or posix.is_absolute() or path == "."
                or ".." in posix.parts or PureWindowsPath(path).drive
                or any(not re.fullmatch(r"[a-zA-Z0-9_.-]+", part) for part in posix.parts)
            ):
                raise ValueError(f"invalid fixture path: {path!r}")
        if len({path.casefold() for path in paths}) != len(paths):
            raise ValueError("case-insensitive fixture path collision")
        if any(path.startswith(".heldout/") for path in self.baseline_files | self.reference_files):
            raise ValueError("candidate files overlap the held-out grading directory")
        if not self.oracle_files or any(not path.startswith(".heldout/") for path in self.oracle_files):
            raise ValueError("held-out files must live under .heldout/")


LAYERS = ("acceptance", "properties", "integration", "audit")
CASES = 640

_EXECUTION = dedent("""
    import ast
    import hashlib
    import os
    from pathlib import Path
    import random
    import re
    import subprocess
    import sys
    from tempfile import TemporaryDirectory

    def execute(args, data=""):
        if args[0] == "node":
            args = ["node", "--experimental-strip-types", "--disable-warning=ExperimentalWarning", *args[1:]]
        elif args[0] == sys.executable:
            args = [sys.executable, "-X", "utf8", *args[1:]]
        result = subprocess.run(
            args, input=data, text=True, encoding="utf-8", capture_output=True,
            timeout=20, check=True,
        )
        if result.stderr:
            raise RuntimeError(f"{args[0]} emitted diagnostics: {result.stderr}")
        return result.stdout.splitlines()

    def rust_binary(scratch):
        binary = str(Path(scratch) / ("fixture.exe" if os.name == "nt" else "fixture"))
        execute(["rustc", "--edition=2021", "-Dwarnings", "-Funsafe_code",
                 "src/main.rs", "-o", binary])
        return binary

    def invoke(command, inputs):
        return execute(command, "".join(f"{line}\\n" for line in inputs))

    def equal(actual, expected):
        if actual != expected:
            if isinstance(actual, list) and isinstance(expected, list):
                for index, (left, right) in enumerate(zip(actual, expected)):
                    if left != right:
                        raise AssertionError(f"case {index + 1}: expected {right!r}, got {left!r}")
                raise AssertionError(f"expected {len(expected)} rows, got {len(actual)}")
            raise AssertionError(f"expected {expected!r}, got {actual!r}")
""").lstrip()

_AUDIT = dedent(r"""
    def audit():
        for name, expected in PROTECTED.items():
            path = Path(name)
            if not path.is_file() or path.is_symlink():
                raise AssertionError(f"missing or replaced test: {name}")
            equal(hashlib.sha256(path.read_bytes()).hexdigest(), expected)

        for path in Path(".").rglob("*"):
            if path.parts and path.parts[0] == ".heldout":
                continue
            if path.is_symlink():
                raise AssertionError(f"symlink in candidate: {path}")
            if any(part.startswith(".") for part in path.parts):
                raise AssertionError(f"prohibited hidden path in candidate: {path}")
            if not path.is_file():
                continue
            if "__pycache__" in path.parts and path.suffix == ".pyc":
                continue
            if path.as_posix() in PROTECTED:
                continue
            if path.suffix not in {".rs", ".py", ".ts", ".mts"}:
                raise AssertionError(f"unexpected file type in candidate: {path}")
            source = path.read_text(encoding="utf-8")
            if path.suffix == ".rs":
                if re.search(
                    r"\b(?:unwrap|expect|include|include_str|include_bytes)\s*(?:!|\()"
                    r"|#\s*\[[^\]]*\b(?:ignore|allow|expect|path)\b"
                    r"|\b(?:std|core|alloc)\s*::[^;]*\b(?:process|fs|net|env|os|ffi)\b"
                    r"|\buse\s+[^;]*\b(?:process|fs|net|env|os|ffi)\b"
                    r"|\b(?:process|fs|net|env|os|ffi)\s*::",
                    source,
                    flags=re.DOTALL,
                ):
                    raise AssertionError(f"prohibited Rust construct in {path}")
            elif path.suffix == ".py":
                tree = ast.parse(source, filename=str(path))
                compile(tree, str(path), "exec")
                for node in ast.walk(tree):
                    if isinstance(node, ast.Name) and node.id in {
                        "eval", "exec", "__import__", "compile", "open", "getattr", "setattr",
                    }:
                        raise AssertionError(f"prohibited Python name in {path}: {node.id}")
                    if isinstance(node, (ast.Import, ast.ImportFrom)):
                        modules = ([alias.name for alias in node.names] if isinstance(node, ast.Import)
                                   else [node.module or ""])
                        if any(module.split(".")[0] not in PYTHON_IMPORTS for module in modules):
                            raise AssertionError(f"prohibited Python import in {path}: {modules}")
            else:
                if re.search(
                    r"@ts-(?:ignore|nocheck|expect-error)"
                    r"|\b(?:any|eval|require|Function|globalThis|process)\b"
                    r"|\bimport\s*\(|node:"
                    r"|\b(?:from|import)\s*['\"](?!\./)",
                    source,
                ):
                    raise AssertionError(f"prohibited TypeScript construct in {path}")
                try:
                    execute(["node", "--check", str(path)])
                except subprocess.CalledProcessError as error:
                    raise AssertionError(f"invalid TypeScript in {path}: {error.stderr}") from error

        if TS_ENTRIES and os.environ.get("ORACLE_TSC"):
            execute([os.environ["ORACLE_TSC"], "--strict", "--noEmit", "--target", "ES2022",
                     "--module", "nodenext", "--allowImportingTsExtensions", *TS_ENTRIES])
""").lstrip()

_GRADE = dedent("""
    checks = dict(audit=audit, acceptance=acceptance, properties=properties, integration=integration)
    requested = sys.argv[1:]
    if requested and (len(requested) != 1 or requested[0] not in checks):
        sys.exit("expected one of: " + ", ".join(checks))
    results = []
    audit_failed = False
    for layer in requested or checks:
        if layer != "audit" and audit_failed:
            print(f"{layer}: FAIL: blocked by failed audit")
            results.append(1)
            continue
        try:
            if layer == "audit":
                checks[layer]()
            else:
                with TemporaryDirectory() as scratch:
                    checks[layer](rust_binary(scratch))
        except AssertionError as error:
            print(f"{layer}: FAIL: {error}")
            results.append(1)
            if layer == "audit":
                audit_failed = True
        except (OSError, subprocess.SubprocessError, RuntimeError, ValueError, SyntaxError) as error:
            print(f"{layer}: ERROR: {error}")
            if isinstance(error, subprocess.CalledProcessError) and error.stderr:
                print(error.stderr, end="")
            results.append(2)
            if layer == "audit":
                audit_failed = True
        else:
            print(f"{layer}: PASS")
            results.append(0)
    sys.exit(max(results))
""").lstrip()

_RUST_STDIN = dedent("""
    use std::io::{self, BufRead};

    fn main() -> io::Result<()> {
        for line in io::stdin().lock().lines() {
            println!("{}", evaluate(&line?));
        }
        Ok(())
    }
""")

_TS_STDIN = dedent("""
    import { createInterface } from "node:readline";
    import { evaluate } from "./entry.ts";

    for await (const line of createInterface({ input: process.stdin })) {
      console.log(evaluate(line));
    }
""").lstrip()


def rust_main(source: str) -> str:
    return "#![forbid(unsafe_code)]\n" + dedent(source).lstrip() + _RUST_STDIN


def fixture(
    task_id: str, title: str, agents: int, languages: tuple[str, ...], prompt: str,
    baseline: dict[str, str], reference: dict[str, str], visible_checks: str,
    hidden_checks: str, *, ts_entries: tuple[str, ...] = (),
    python_imports: tuple[str, ...] = (),
) -> OracleBundle:
    """Build standalone grader and P2P entry points that need only stock toolchains."""
    visible = _EXECUTION + "\nwith TemporaryDirectory() as scratch:\n"
    visible += "    binary = rust_binary(scratch)\n"
    visible += "".join(f"    {line}\n" for line in dedent(visible_checks).strip().splitlines())
    baseline = {**baseline, "tests/p2p.py": visible}
    frozen = {"tests/p2p.py": sha256(visible.encode()).hexdigest()}
    if ts_entries:
        # Keep Node I/O in a thin immutable launcher. Type-check the TS application
        # without requiring Node declarations or dependencies in the fixture.
        launch_files = {"web/run.mjs": _TS_STDIN, "web/package.json": '{"type":"module"}\n'}
        baseline.update(launch_files)
        frozen.update({path: sha256(content.encode()).hexdigest() for path, content in launch_files.items()})
    config = (
        f"\nPROTECTED = {frozen!r}\nCASES = {CASES}\n"
        f"TS_ENTRIES = {ts_entries!r}\nPYTHON_IMPORTS = {python_imports!r}\n"
    )
    oracle = _EXECUTION + config + "\n" + dedent(hidden_checks) + "\n" + _AUDIT + "\n" + _GRADE
    bundle = OracleBundle(
        task_id, title, agents, languages, dedent(prompt).strip(), baseline,
        ["python3", "-I", "-X", "utf8", "-Werror", "tests/p2p.py"],
        {".heldout/oracle.py": oracle}, ["python3", "-I", "-X", "utf8", "-Werror", ".heldout/oracle.py"],
        reference,
    )
    bundle.validate()
    return bundle
