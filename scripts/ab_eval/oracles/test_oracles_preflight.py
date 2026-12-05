"""Exercise the real offline toolchains and manifest contracts."""

from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from . import LAYERS
from .preflight import verify_bundle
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


if __name__ == "__main__":
    unittest.main()
