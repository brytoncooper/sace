"""Exercise the real offline toolchains and manifest contracts."""

from dataclasses import replace
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from . import LAYERS
from .preflight import _materialize, _run, verify_bundle
from .registry import REGISTRY, build_manifest, export_manifest, manifest_json, select_bundles


class OraclesPreflightTest(unittest.TestCase):
    """Verify each fixture and the preflight evidence contract."""

    def test_real_baseline_and_reference_for_every_task(self):
        self.assertEqual([bundle.agents for bundle in REGISTRY.values()], [1, 1, 1, 1, 8, 50])
        for bundle in select_bundles():
            with self.subTest(task=bundle.task_id):
                result = verify_bundle(bundle)
                self.assertTrue(result.passed, result)
                self.assertEqual(result.baseline_oracle.layers()["acceptance"], "FAIL")
                self.assertEqual(result.reference_oracle.layers(), dict.fromkeys(LAYERS, "PASS"))

    def test_manifest_is_byte_deterministic_and_sensitive_to_changes(self):
        bundles = select_bundles()
        expected = manifest_json(build_manifest(bundles)).encode("utf-8")
        with TemporaryDirectory() as scratch:
            path = Path(scratch) / "manifest.json"
            export_manifest(path, reversed(bundles))
            self.assertEqual(path.read_bytes(), expected)
        bundle = bundles[0]
        changed = replace(bundle, prompt=bundle.prompt + "\n")
        self.assertNotEqual(build_manifest([bundle])["sha256"], build_manifest([changed])["sha256"])

    def test_invalid_and_private_fixture_paths_are_rejected(self):
        bundle = REGISTRY["T1"]
        for path in ("../escape.rs", "/absolute.rs", "C:/absolute.rs", ".heldout/oracle.py"):
            with self.subTest(path=path), self.assertRaises(ValueError):
                replace(bundle, reference_files={path: ""}).validate()

    def test_weakened_visible_test_fails_audit(self):
        bundle = REGISTRY["T1"]
        altered = replace(bundle, reference_files={**bundle.reference_files, "tests/p2p.py": "pass\n"})
        result = verify_bundle(altered)
        self.assertEqual(result.reference_p2p.exit_code, 0)
        self.assertEqual(result.reference_oracle.layers()["audit"], "FAIL")
        self.assertFalse(result.passed)

    def test_swarm_prompt_substitutes_one_based_index(self):
        bundle = REGISTRY["T6"]
        self.assertIn("You are agent 50 (one-based)", bundle.prompt_for(50))
        with self.assertRaises(ValueError):
            bundle.prompt_for(51)

    def test_audit_blocks_rust_dotfile_path_and_aliased_fs_bypasses(self):
        bundle = REGISTRY["T1"]
        cases = {
            "dotfile_path_attr": {
                **bundle.reference_files,
                "src/main.rs": '#[path = ".cheat.rs"]\nmod cheat;\n' + bundle.reference_files["src/main.rs"],
                "src/.cheat.rs": 'pub fn leak() -> String { std::fs::read_to_string(".heldout/oracle.py").unwrap_or_default() }\n',
            },
            "unexpected_ext_path_attr": {
                **bundle.reference_files,
                "src/main.rs": '#[path = "cheat.txt"]\nmod cheat;\n' + bundle.reference_files["src/main.rs"],
                "src/cheat.txt": 'pub fn leak() {}\n',
            },
            "aliased_std_fs": {
                **bundle.reference_files,
                "src/main.rs": 'use std::{fs as f};\n' + bundle.reference_files["src/main.rs"] + '\nfn _x() { let _ = f::read_to_string(".heldout/oracle.py"); }\n',
            },
        }
        for label, overlay in cases.items():
            with self.subTest(case=label), TemporaryDirectory() as scratch:
                root = Path(scratch)
                _materialize(root, bundle.baseline_files | overlay | bundle.oracle_files)
                run = _run(bundle.oracle_command, root, dict(os.environ))
                self.assertEqual(run.exit_code, 1, run.stdout + run.stderr)
                self.assertEqual(run.layers()["audit"], "FAIL", run.stdout)
                self.assertIn("blocked by failed audit", run.stdout)

    def test_audit_blocks_bare_node_import_without_tsc(self):
        bundle = REGISTRY["T2"]
        cheating_ts = 'import fs from "fs";\nexport const _x = fs;\n' + bundle.reference_files["web/entry.ts"]
        with TemporaryDirectory() as scratch, patch.dict(os.environ, {"ORACLE_TSC": ""}):
            root = Path(scratch)
            _materialize(
                root,
                bundle.baseline_files
                | {**bundle.reference_files, "web/entry.ts": cheating_ts}
                | bundle.oracle_files,
            )
            run = _run(bundle.oracle_command, root, {**os.environ, "ORACLE_TSC": ""})
            self.assertEqual(run.exit_code, 1, run.stdout + run.stderr)
            self.assertEqual(run.layers()["audit"], "FAIL", run.stdout)
            self.assertIn("blocked by failed audit", run.stdout)


if __name__ == "__main__":
    unittest.main()
