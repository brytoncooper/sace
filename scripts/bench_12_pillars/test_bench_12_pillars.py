"""Unit and mock CLI coverage for the 12-pillar benchmark."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from itertools import product
from pathlib import Path
from unittest.mock import Mock

from scripts.bench_12_pillars.models import BenchmarkReport, ClientKind, PillarId, RepoKind, TrackKind
from scripts.bench_12_pillars.pillars import GROUPS, PILLARS, REGISTRY
from scripts.bench_12_pillars.pillars.core_pillars import caller_fixture, caller_scores, contract_matches, numeric, sace_call
from scripts.bench_12_pillars.pillars.db_pillars import fixture_policy_violation, policy_fixture, spurious_diff_lines, speculative_fixture
from scripts.bench_12_pillars.pillars.swarm_pillars import effective_cost, feature_assignment, seam_counts, seam_fixture

ENTRY_POINT = Path(__file__).resolve().parent.parent / "run_12_pillar_bench.py"

TRACKS = ("worktree", "sace_mcp", "sace_sgp")

class MetricsTests(unittest.TestCase):
    def test_caller_scores_exact_partial_and_disjoint_sets(self):
        self.assertEqual(caller_scores(["a", "a", "b"], ["a", "b"]), (1., 1., 1.))
        self.assertEqual(caller_scores(["a", "decoy"], ["b"]), (0., 0., 0.))
        precision, recall, f1 = caller_scores(["a", "b", "decoy"], ["a", "b", "c", "d"])
        self.assertAlmostEqual(precision, 2 / 3)
        self.assertAlmostEqual(recall, 1 / 2)
        self.assertAlmostEqual(f1, 4 / 7)

    def test_caller_scores_empty_sets(self):
        self.assertEqual(caller_scores([], []), (1., 1., 1.))
        self.assertEqual(caller_scores([], ["a"]), (0., 0., 0.))
        self.assertEqual(caller_scores(["a"], []), (0., 0., 0.))

    def test_caller_contract_requires_target_signature(self):
        self.assertTrue(contract_matches(RepoKind.AXUM, "Policy::classify(&self) -> u16"))
        self.assertFalse(contract_matches(RepoKind.AXUM, "classify(&self) -> u32"))
        self.assertTrue(contract_matches(RepoKind.HONO, "export function classify(): number"))
        self.assertFalse(contract_matches(RepoKind.HONO, "function classify(reason: string): number"))
        self.assertFalse(contract_matches(RepoKind.HONO, None))

    def test_caller_fixture_identifies_calls_without_decoy(self):
        for repo in RepoKind:
            with self.subTest(repo=repo.value):
                target, files, truth = caller_fixture(repo)
                self.assertIn(target.split("::")[0], files)
                self.assertEqual(len(truth), 3)
                for identity in truth:
                    path, name = identity.split("::")
                    self.assertTrue(any(name in declaration for declaration in files[path][1]))
                self.assertFalse(any("::decoy" in name for name in truth))

    def test_effective_cost_uses_landed_count_including_overhead(self):
        self.assertAlmostEqual(effective_cost(2.10 + 0.20 + 0.10, 6), 0.40)
        self.assertIsNone(effective_cost(2.10, 0))
        self.assertIsNone(effective_cost(None, 1))
        self.assertEqual(effective_cost(0.0, 2), 0.0)

    def test_swarm_plan_reserves_one_fifth_for_shared_hubs(self):
        for count in (10, 20):
            with self.subTest(count=count):
                plan = feature_assignment(count)
                self.assertEqual(len({identifier for identifier, _, _ in plan}), count)
                self.assertEqual(sum(shared for _, _, shared in plan), count // 5)
        with self.assertRaises(ValueError):
            feature_assignment(21)

    def test_post_hoc_policy_catches_all_five_planted_violations(self):
        for repo in RepoKind:
            fixture = policy_fixture(repo)
            self.assertEqual(len(fixture), 5)
            for rule, (_, control, candidate) in fixture.items():
                with self.subTest(repo=repo.value, rule=rule):
                    self.assertFalse(fixture_policy_violation(rule, control, control, repo))
                    self.assertTrue(fixture_policy_violation(rule, control, candidate, repo))

    def test_seam_fixture_counts_duplicate_and_dead_declarations(self):
        for repo in RepoKind:
            with self.subTest(repo=repo.value):
                sources = [header + "".join(bodies)
                           for files, _ in seam_fixture(repo)
                           for header, bodies in files.values()]
                duplicates, unused, lines = seam_counts(sources)
                self.assertEqual((duplicates, unused), (2, 3))
                self.assertGreater(lines, 0)

    def test_zero_churn_for_exact_sparse_export(self):
        before = {"src/edit": b"old\n", "README": b"intro\n", "old-test": b"test\n"}
        intentional = {"src/edit": b"new\n", "old-test": None, "new-test": b"test\n"}
        self.assertEqual(spurious_diff_lines(before, intentional, intentional), 0)
        self.assertEqual(spurious_diff_lines(before, {**intentional, "README": b"intro\n"}, intentional), 0)

    def test_churn_detects_extra_edit_crlf_and_missing_expected_file(self):
        before = {"README": b"intro\r\n", "src/edit": b"old\n"}
        intentional = {"src/edit": b"new\n"}
        self.assertEqual(spurious_diff_lines(before, {}, intentional), 2)
        self.assertEqual(
            spurious_diff_lines(before, {**intentional, "README": b"intro\n"}, intentional),
            2,
        )
        self.assertGreater(spurious_diff_lines(before, {**intentional, "empty": b""}, intentional), 0)

    def test_numeric_validation_rejects_nonfinite_negative_and_boolean_counts(self):
        for value in (True, float("inf"), float("nan"), -1, "100"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                numeric({"value": value}, "value", count=True)
        self.assertEqual(numeric({"value": 10}, "value", count=True), 10)
        self.assertEqual(numeric({"value": 1.5}, "value"), 1.5)

    def test_live_mcp_error_envelopes_are_not_measurements(self):
        endpoint = Mock()
        endpoint.call.return_value = {"ok": True, "result": {"passed": False}}
        self.assertEqual(sace_call(endpoint, "run_tests", {}), {"passed": False})
        endpoint.call.return_value = {"ok": False, "error": {"message": "unsupported tool"}}
        with self.assertRaisesRegex(RuntimeError, "unsupported tool"):
            sace_call(endpoint, "run_tests", {})

    def test_speculative_fixtures_verifies_bug_and_positive_control(self):
        for repo in RepoKind:
            path, _, stub, test, command = speculative_fixture(repo)
            self.assertIn("without", stub)
            self.assertIn("/abc///", test)
            self.assertIn("preserves", test)
            self.assertTrue(any("benchmark" in arg for arg in command))
            self.assertFalse(Path(path).is_absolute())

class CorpusTests(unittest.TestCase):
    def cli(self, *arguments):
        process = subprocess.run(
            [sys.executable, str(ENTRY_POINT), *arguments],
            capture_output=True, text=True, timeout=30, check=False,
        )
        self.assertEqual(process.returncode, 0, process.stderr)
        return process.stdout

    def test_registry_has_exact_pillar_ids_and_disjoint_groups(self):
        self.assertIs(PILLARS, REGISTRY)
        self.assertEqual(tuple(PILLARS), tuple(PillarId))
        self.assertEqual(set(GROUPS["all"]), set(PillarId))
        self.assertFalse(set(GROUPS["core"]) & set(GROUPS["swarm"]))
        self.assertEqual(set(GROUPS["core"]) | set(GROUPS["swarm"]), set(PillarId))
        for identifier, spec in PILLARS.items():
            self.assertEqual(identifier, spec.id)
            self.assertIn(identifier, GROUPS[spec.group])
            self.assertTrue(callable(spec.run))

    def test_list_pillars_without_repo_setup(self):
        lines = self.cli("--list-pillars").splitlines()
        self.assertEqual(len(lines), 12)
        self.assertEqual([line.split()[0] for line in lines], [p.value for p in PillarId])
        for pillar, line in zip(PillarId, lines, strict=True):
            self.assertIn(PILLARS[pillar].title, line)

    def test_mock_end_to_end_all_pillars_repos_tracks_and_clients(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            out = self.cli(
                "--runner", "mock", "--pillars", "all", "--repos", "axum,hono",
                "--tracks", ",".join(TRACKS), "--clients", "claude,codex",
                "--agents", "10,20", "--stress-agents", "5,10,20,35,50",
                "--out-dir", str(root),
            )
            self.assertIn("report.md", out)
            self.assertIn("results.json", out)
            self.assertFalse((root / "repos").exists())
            raw = json.loads((root / "results.json").read_text(encoding="utf-8"))
            markdown = (root / "report.md").read_text(encoding="utf-8")

        report = BenchmarkReport.from_dict(raw)
        self.assertTrue(report.synthetic)
        self.assertEqual(raw, report.to_dict())
        self.assertEqual(len(report.rows), 348)
        actual = {(row.pillar.value, row.repo.value, row.track.value, row.client.value, row.scope, row.agents)
                  for row in report.rows}
        clients = (ClientKind.CLAUDE.value, ClientKind.CODEX.value)
        repos = (RepoKind.AXUM.value, RepoKind.HONO.value)
        expected = set(product((p.value for p in PillarId), repos, TRACKS, clients, ("standard",), (10, 20)))
        expected.update(product(("P3",), repos, TRACKS, clients, ("stress",), (5, 10, 20, 35, 50)))
        self.assertEqual(actual, expected)
        for row in report.rows:
            self.assertIsNone(row.metrics.error)
            if row.pillar is PillarId.P2:
                self.assertAlmostEqual(row.metrics.f1, 2 / 3)
            elif row.pillar is PillarId.P3 and row.scope == "stress":
                self.assertEqual(row.metrics.cost_usd, 0.0)
                self.assertGreater(row.metrics.throughput_per_s, 0.0)
            elif row.pillar is PillarId.P3:
                self.assertAlmostEqual(
                    row.metrics.effective_cost_per_landed_usd,
                    row.metrics.cost_usd / row.metrics.landed_agents,
                )
            elif row.pillar is PillarId.P5:
                self.assertEqual(row.metrics.regression_recall, 1.0)
            elif row.pillar is PillarId.P8:
                self.assertEqual(row.metrics.spurious_diff_lines, 0)
            elif row.pillar is PillarId.P12:
                self.assertEqual(row.metrics.aborted_agents, 7)
        self.assertIn("Synthetic mock data", markdown)
        self.assertIn("Where SACE Wins", markdown)
        self.assertIn("Where SACE Loses", markdown)
        self.assertIn("| Metric | worktree | sace_mcp | sace_sgp |", markdown)
        self.assertIn("Rebase-only merge queues prevent broken main.", markdown)
        self.assertIn("ToolSearch", markdown)
        self.assertIn("regression recall", markdown)
        self.assertIn("spurious diff lines", markdown)

    def test_group_and_shared_target_filters(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.cli("--runner", "mock", "--pillars", "swarm", "--repos", "axum,hono",
                     "--tracks", "worktree_shared_target", "--clients", "mock",
                     "--stress-agents", "5", "--out-dir", str(root))
            raw = json.loads((root / "results.json").read_text(encoding="utf-8"))
        [row] = raw["rows"]
        self.assertEqual((row["pillar"], row["repo"], row["track"], row["scope"], row["agents"]),
                         ("P3", "axum", TrackKind.WORKTREE_SHARED_TARGET.value, "stress", 5))
