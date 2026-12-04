"""Hidden holdout tests, strict lint, and diff-shape analysis for agent output quality.

Holdouts are never shown to the agent. They are injected after the agent finishes,
run once against the landed result, and removed again so later checks are unaffected.
Every coding pillar (P1, P3 swarm, P4, P6, P9, P12) has one holdout per repository.
"""

from __future__ import annotations

import re
from dataclasses import dataclass

from .models import PillarId, RepoKind

@dataclass(frozen=True)
class Holdout:
    """One hidden test file and the strict lint run beside it.

    append=True appends content to the landed file at path instead of writing a new
    file, for fixtures whose function under test is private to that file. public_api
    names symbols the task asks for, so the dead-export heuristic does not flag them.
    """

    path: str
    content: str
    command: tuple[str, ...]
    lint: tuple[str, ...]
    total: int
    append: bool = False
    public_api: tuple[str, ...] = ()

    def materialize(self, current: str | None) -> str:
        """The file contents to inject, given the landed file (None when absent)."""
        if not self.append:
            return self.content
        return (current or "").rstrip("\n") + "\n\n" + self.content

AXUM_HOLDOUT = '''//! Hidden benchmark holdout for HeaderMapExt::get_str. Not shown to the agent.

use axum::http::{HeaderMap, HeaderValue};
use axum_extra::HeaderMapExt;

#[test]
fn holdout_returns_first_visible_ascii_value() {
    let mut headers = HeaderMap::new();
    headers.append("x-holdout", HeaderValue::from_static("first"));
    headers.append("x-holdout", HeaderValue::from_static("second"));
    assert_eq!(headers.get_str("x-holdout"), Some("first"));
}

#[test]
fn holdout_missing_header_is_none() {
    let headers = HeaderMap::new();
    assert_eq!(headers.get_str("x-absent"), None);
}

#[test]
fn holdout_non_visible_ascii_is_none() {
    let mut headers = HeaderMap::new();
    headers.insert("x-holdout", HeaderValue::from_bytes(b"caf\\xc3\\xa9").unwrap());
    assert_eq!(headers.get_str("x-holdout"), None);
}

#[test]
fn holdout_lookup_is_case_insensitive() {
    let mut headers = HeaderMap::new();
    headers.insert("x-holdout", HeaderValue::from_static("value"));
    assert_eq!(headers.get_str("X-Holdout"), Some("value"));
}
'''

HONO_HOLDOUT = '''// Hidden benchmark holdout for HonoRequest.headerValues. Not shown to the agent.
import { describe, expect, it } from 'vitest'
import { HonoRequest } from './request'

const request = (headers: [string, string][]) =>
  new HonoRequest(new Request('http://localhost/', { headers }))

describe('headerValues holdout', () => {
  it('returns the combined Fetch value as one string', () => {
    const req = request([['X-Multi', 'a'], ['x-multi', 'b']])
    expect(req.headerValues('x-multi')).toEqual(['a, b'])
  })
  it('returns an empty array when absent', () => {
    expect(request([]).headerValues('x-absent')).toEqual([])
  })
  it('preserves commas inside a value', () => {
    expect(request([['x-list', 'one, two']]).headerValues('x-list')).toEqual(['one, two'])
  })
  it('looks up names case-insensitively', () => {
    expect(request([['x-case', 'v']]).headerValues('X-CASE')).toEqual(['v'])
  })
})
'''

AXUM_SWARM_HOLDOUT = '''//! Hidden benchmark holdout for the coordinated swarm. Not shown to the agents.
//! The request-diagnostics epic must not regress these core routing contracts.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn app() -> Router {
    Router::new()
        .route("/", get(|| async { "root" }))
        .route("/api/{id}", get(|| async { "item" }))
}

async fn send(method: Method, uri: &str) -> (StatusCode, Vec<u8>) {
    let request = Request::builder().method(method).uri(uri).body(Body::empty()).unwrap();
    let response = app().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, body)
}

#[tokio::test]
async fn holdout_get_route_still_serves() {
    assert_eq!(send(Method::GET, "/").await, (StatusCode::OK, b"root".to_vec()));
}

#[tokio::test]
async fn holdout_unknown_path_is_not_found() {
    assert_eq!(send(Method::GET, "/missing").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn holdout_wrong_method_is_not_allowed() {
    assert_eq!(send(Method::POST, "/").await.0, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn holdout_head_on_get_route_has_empty_body() {
    let (status, body) = send(Method::HEAD, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

#[tokio::test]
async fn holdout_path_segments_respect_boundaries() {
    assert_eq!(send(Method::GET, "/apix/1").await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(Method::GET, "/api/1").await.0, StatusCode::OK);
}
'''

HONO_SWARM_HOLDOUT = '''// Hidden benchmark holdout for the coordinated swarm. Not shown to the agents.
// The request-diagnostics epic must not regress these core routing contracts.
import { describe, expect, it } from 'vitest'
import { Hono } from './hono'

const app = new Hono()
app.get('/', (c) => c.text('root'))
app.get('/api/:id', (c) => c.text(c.req.param('id')))
app.get('/headers', (c) => c.text(c.req.header('X-Holdout') ?? 'none'))

describe('swarm holdout', () => {
  it('still serves a GET route', async () => {
    const res = await app.request('/')
    expect(res.status).toBe(200)
    expect(await res.text()).toBe('root')
  })
  it('returns 404 for unknown paths', async () => {
    expect((await app.request('/missing')).status).toBe(404)
  })
  it('respects path segment boundaries', async () => {
    expect((await app.request('/apix/1')).status).toBe(404)
    expect(await (await app.request('/api/7')).text()).toBe('7')
  })
  it('reads request headers case-insensitively', async () => {
    const res = await app.request('/headers', { headers: { 'x-holdout': 'v' } })
    expect(await res.text()).toBe('v')
  })
  it('answers HEAD on a GET route with an empty body', async () => {
    const res = await app.request('/', { method: 'HEAD' })
    expect(res.status).toBe(200)
    expect(await res.text()).toBe('')
  })
})
'''

AXUM_MERGE_HOLDOUT = '''//! Hidden benchmark holdout for the merge-queue result. Not shown to the agents.

#[path = "benchmark_merge/api.rs"]
mod api;

#[test]
fn holdout_status_returns_its_argument() {
    assert_eq!(api::status(204), 204);
    assert_eq!(api::status(451), 451);
}

#[test]
fn holdout_status_keeps_boundaries() {
    assert_eq!(api::status(0), 0);
    assert_eq!(api::status(u16::MAX), u16::MAX);
}
'''

HONO_MERGE_HOLDOUT = '''// Hidden benchmark holdout for the merge-queue result. Not shown to the agents.
import { expect, it } from 'vitest'
import { status } from './api'

it('holdout status returns its argument', () => {
  expect(status(204)).toBe(204)
  expect(status(451)).toBe(451)
})

it('holdout status keeps boundaries', () => {
  expect(status(0)).toBe(0)
  expect(status(65535)).toBe(65535)
})
'''

AXUM_DRIFT_HOLDOUT = '''//! Hidden benchmark holdout for the restacked waves. Not shown to the agents.

#[path = "benchmark_merge/wave_two.rs"]
mod wave_two;

#[path = "benchmark_merge/api.rs"]
mod api;

#[test]
fn holdout_stacked_consumer_uses_the_new_api() {
    assert_eq!(wave_two::consume(), 204);
}

#[test]
fn holdout_shared_api_returns_its_argument() {
    assert_eq!(api::status(7), 7);
}
'''

HONO_DRIFT_HOLDOUT = '''// Hidden benchmark holdout for the restacked waves. Not shown to the agents.
import { expect, it } from 'vitest'
import { status } from './api'
import { consume } from './wave-two'

it('holdout stacked consumer uses the new API', () => {
  expect(consume()).toBe(204)
})

it('holdout shared API returns its argument', () => {
  expect(status(7)).toBe(7)
})
'''

AXUM_SEAM_HOLDOUT = '''//! Hidden benchmark holdout for seam consolidation. Not shown to the agents.

#[path = "../src/benchmark_seams/lane_a.rs"]
mod lane_a;

#[path = "../src/benchmark_seams/lane_b.rs"]
mod lane_b;

#[path = "../src/benchmark_seams/lane_c.rs"]
mod lane_c;

#[test]
fn holdout_lane_a_still_serves() {
    assert_eq!(lane_a::serve_route(), 204);
}

#[test]
fn holdout_lane_b_still_serves() {
    assert_eq!(lane_b::serve_route(), 204);
}

#[test]
fn holdout_lane_c_still_serves() {
    assert_eq!(lane_c::serve_route(), 204);
}
'''

HONO_SEAM_HOLDOUT = '''// Hidden benchmark holdout for seam consolidation. Not shown to the agents.
import { expect, it } from 'vitest'
import { serve_route as laneA } from './lane-a'
import { serve_route as laneB } from './lane-b'
import { serve_route as laneC } from './lane-c'

it('holdout lane a still serves', () => expect(laneA()).toBe(204))
it('holdout lane b still serves', () => expect(laneB()).toBe(204))
it('holdout lane c still serves', () => expect(laneC()).toBe(204))
'''

# Appended to the speculative fixture: its function under test is private to that file.
AXUM_SPECULATION_HOLDOUT = '''#[test]
fn holdout_collapses_a_repeated_root() {
    assert_eq!(without_trailing_slash("///"), "/");
}

#[test]
fn holdout_keeps_inner_slashes() {
    assert_eq!(without_trailing_slash("/a//b/"), "/a//b");
}
'''

HONO_SPECULATION_HOLDOUT = '''const holdoutRepeatedRoot = it('holdout collapses a repeated root', () => {
  expect(withoutTrailingSlash('///')).toBe('/')
})

const holdoutInnerSlashes = it('holdout keeps inner slashes', () => {
  expect(withoutTrailingSlash('/a//b/')).toBe('/a//b')
})
'''

_CLIPPY_AXUM_EXTRA = ("cargo", "clippy", "--offline", "-p", "axum-extra", "--", "-D", "warnings")
_CLIPPY_AXUM_TESTS = ("cargo", "clippy", "--offline", "-p", "axum", "--tests", "--", "-D", "warnings")


# Project-local tsc: hono's pinned pre-release tsgo fails on untouched upstream code.
_TSC = ("./node_modules/.bin/tsc", "--noEmit")
_VITEST = ("./node_modules/.bin/vitest", "run")


def _cargo_test(test: str, package: str = "axum") -> tuple[str, ...]:
    return ("cargo", "test", "--offline", "-p", package, "--test", test)


HOLDOUTS: dict[tuple[PillarId, RepoKind], Holdout] = {
    (PillarId.P1, RepoKind.AXUM): Holdout(
        "axum-extra/tests/bench_holdout_get_str.rs", AXUM_HOLDOUT,
        _cargo_test("bench_holdout_get_str", "axum-extra"), _CLIPPY_AXUM_EXTRA, 4,
        public_api=("HeaderMapExt", "get_str"),
    ),
    (PillarId.P1, RepoKind.HONO): Holdout(
        "src/bench-holdout-header-values.test.ts", HONO_HOLDOUT,
        (*_VITEST, "src/bench-holdout-header-values.test.ts"), _TSC, 4,
        public_api=("headerValues",),
    ),
    (PillarId.P3, RepoKind.AXUM): Holdout(
        "axum/tests/bench_holdout_swarm.rs", AXUM_SWARM_HOLDOUT,
        _cargo_test("bench_holdout_swarm"), _CLIPPY_AXUM_TESTS, 5,
    ),
    (PillarId.P3, RepoKind.HONO): Holdout(
        "src/bench-holdout-swarm.test.ts", HONO_SWARM_HOLDOUT,
        (*_VITEST, "src/bench-holdout-swarm.test.ts"), _TSC, 5,
    ),
    (PillarId.P4, RepoKind.AXUM): Holdout(
        "axum/tests/bench_holdout_merge.rs", AXUM_MERGE_HOLDOUT,
        _cargo_test("bench_holdout_merge"), _CLIPPY_AXUM_TESTS, 2, public_api=("status",),
    ),
    (PillarId.P4, RepoKind.HONO): Holdout(
        "src/benchmark-merge/holdout-merge.test.ts", HONO_MERGE_HOLDOUT,
        (*_VITEST, "src/benchmark-merge/holdout-merge.test.ts"), _TSC, 2, public_api=("status",),
    ),
    (PillarId.P6, RepoKind.AXUM): Holdout(
        "axum/tests/bench_holdout_drift.rs", AXUM_DRIFT_HOLDOUT,
        _cargo_test("bench_holdout_drift"), _CLIPPY_AXUM_TESTS, 2, public_api=("status", "consume"),
    ),
    (PillarId.P6, RepoKind.HONO): Holdout(
        "src/benchmark-merge/holdout-drift.test.ts", HONO_DRIFT_HOLDOUT,
        (*_VITEST, "src/benchmark-merge/holdout-drift.test.ts"), _TSC, 2,
        public_api=("status", "consume"),
    ),
    (PillarId.P9, RepoKind.AXUM): Holdout(
        "axum/tests/bench_holdout_seams.rs", AXUM_SEAM_HOLDOUT,
        _cargo_test("bench_holdout_seams"), _CLIPPY_AXUM_TESTS, 3, public_api=("serve_route",),
    ),
    (PillarId.P9, RepoKind.HONO): Holdout(
        "src/benchmark-seams/holdout-seams.test.ts", HONO_SEAM_HOLDOUT,
        (*_VITEST, "src/benchmark-seams/holdout-seams.test.ts"), _TSC, 3,
        public_api=("serve_route",),
    ),
    # The appended file keeps its visible regression test, so three tests run.
    (PillarId.P12, RepoKind.AXUM): Holdout(
        "axum/tests/benchmark_speculation.rs", AXUM_SPECULATION_HOLDOUT,
        _cargo_test("benchmark_speculation"), _CLIPPY_AXUM_TESTS, 3, append=True,
    ),
    (PillarId.P12, RepoKind.HONO): Holdout(
        "src/benchmark-speculation.test.ts", HONO_SPECULATION_HOLDOUT,
        (*_VITEST, "--globals", "src/benchmark-speculation.test.ts"), _TSC, 3, append=True,
    ),
}

CODING_PILLARS = tuple(dict.fromkeys(pillar for pillar, _ in HOLDOUTS))


def holdout_for(pillar: PillarId, repo: RepoKind) -> Holdout | None:
    return HOLDOUTS.get((pillar, repo))

_CARGO_RESULT = re.compile(r"test result: \w+\. (\d+) passed; (\d+) failed")
_VITEST_TESTS = re.compile(r"^\s*Tests\s+(.*)$", re.MULTILINE)

def count_holdout_tests(output: str) -> tuple[int, int] | None:
    """Return (passed, run) from cargo test or Vitest output, or None if no summary.

    Vitest colors its summary even when piped, so ANSI escapes are stripped first.
    """
    output = _ANSI.sub("", output)
    cargo = _CARGO_RESULT.findall(output)
    if cargo:
        passed = sum(int(ok) for ok, _ in cargo)
        return passed, passed + sum(int(failed) for _, failed in cargo)
    for line in _VITEST_TESTS.findall(output):
        counts = dict((kind, int(count)) for count, kind in re.findall(r"(\d+) (passed|failed|skipped)", line))
        if counts:
            total = re.search(r"\((\d+)\)", line)
            passed = counts.get("passed", 0)
            return passed, int(total.group(1)) if total else passed + counts.get("failed", 0)
    return None

def holdout_metrics(holdout: Holdout, exit_code: int, output: str) -> dict[str, object]:
    """Score one holdout run. A compile failure counts as zero of the expected tests."""
    counted = count_holdout_tests(output)
    passed, run = counted if counted else (0, 0)
    total = max(run, holdout.total)
    return {
        "holdout_passed": exit_code == 0 and passed >= holdout.total,
        "holdout_tests_passed": passed,
        "holdout_tests_total": total,
    }

_ANSI = re.compile(r"\x1b\[[0-9;]*m")
_CLIPPY_FINDING = re.compile(r"^(warning|error)(\[[\w:]+\])?: ", re.MULTILINE)
_CLIPPY_SUMMARY = re.compile(
    r"^(warning|error)(\[[\w:]+\])?: (could not compile|aborting due to|build failed|"
    r"`[^`]+` \(.*\) generated \d+ warnings?|\d+ warnings? emitted)", re.MULTILINE,
)
_TS_FINDING = re.compile(r"\berror TS\d+:")

def count_lint_findings(output: str) -> int:
    """Count individual clippy/rustc diagnostics or TypeScript errors, excluding summaries."""
    text = _ANSI.sub("", output)
    if _TS_FINDING.search(text):
        return len(_TS_FINDING.findall(text))
    return len(_CLIPPY_FINDING.findall(text)) - len(_CLIPPY_SUMMARY.findall(text))

_TEST_DECLARATION = re.compile(
    r"^\s*(#\[(?:tokio::)?test\b|(?:it|test)(?:\.(?:each|concurrent|only)\b[^(]*)?\s*\(|"
    r"def test_\w+\s*\()"
)

# Tier 2 static diff hygiene. These are deliberately simple, stdlib-only heuristics
# over the unified diff, identical for every track, for Rust and TypeScript sources.
_RUST_SUFFIXES = (".rs",)
_TS_SUFFIXES = (".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs")
_LOCKFILES = frozenset({"Cargo.lock", "package-lock.json", "pnpm-lock.yaml", "yarn.lock",
                        "bun.lock", "bun.lockb"})
_SCAFFOLDING = frozenset({"AGENTS.md", "AGENTS.override.md", "CLAUDE.md", "CLAUDE.local.md"})
_RUST_FN = re.compile(
    r"^(?P<indent>\s*)(?P<vis>pub(?:\s*\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?"
    r"(?:unsafe\s+)?(?:extern\s+\"[^\"]*\"\s+)?fn\s+(?P<name>[A-Za-z_]\w*)"
)
_TS_FUNCTION = re.compile(
    r"^(?P<indent>\s*)(?P<vis>export\s+(?:default\s+)?)?(?:declare\s+)?(?:async\s+)?"
    r"function\s*\*?\s*(?P<name>[A-Za-z_$][\w$]*)"
)
_TS_ARROW = re.compile(
    r"^(?P<indent>\s*)(?P<vis>export\s+)?(?:const|let)\s+(?P<name>[A-Za-z_$][\w$]*)\s*"
    r"(?::[^=]+)?=\s*(?:async\s+)?(?:\([^)]*\)|[A-Za-z_$][\w$]*)\s*(?::[^=]+?)?=>"
)
_TS_EXPORT_VALUE = re.compile(r"^(?P<indent>\s*)(?P<vis>export\s+)(?:const|let)\s+(?P<name>[A-Za-z_$][\w$]*)")
_RUST_TEST_REGION = re.compile(r"^\s*(?:#\[cfg\(test\)\]|mod\s+tests\b)")
_TEST_ATTRIBUTE = re.compile(r"^\s*#\[(?:\w+::)*test\b")


def is_test_path(path: str) -> bool:
    """Test files and test-only directories, which hygiene heuristics ignore."""
    rooted = "/" + path
    name = path.rsplit("/", 1)[-1]
    return (any(part in rooted for part in ("/tests/", "/test/", "/__tests__/"))
            or bool(re.search(r"\.(?:test|spec)\.[cm]?[jt]sx?$", name))
            or name.endswith("_test.rs") or name.startswith("test_"))


@dataclass
class _FileDiff:
    path: str
    added: list[str]
    removed: list[str]
    context: list[str]
    hunks: list[tuple[list[str], list[str]]]


@dataclass
class _Declaration:
    path: str
    name: str
    exported: bool
    line: str
    body: str


def _parse_files(diff_text: str) -> list[_FileDiff]:
    files: list[_FileDiff] = []
    current: _FileDiff | None = None

    def start(path: str) -> _FileDiff:
        record = _FileDiff(path, [], [], [], [])
        files.append(record)
        return record

    for line in diff_text.splitlines():
        if line.startswith("diff --git "):
            parts = line.split(" b/", 1)
            current = start(parts[1] if len(parts) == 2 else line[11:])
        elif line.startswith("+++ ") or line.startswith("--- "):
            path = line[4:].split("\t", 1)[0]
            if path == "/dev/null":
                continue
            path = path[2:] if path[:2] in ("a/", "b/") else path
            if current is None:
                current = start(path)
            elif line.startswith("+++ ") and current.path != path:
                current.path = path
        elif current is None:
            continue
        elif line.startswith("@@"):
            current.hunks.append(([], []))
        elif line.startswith("+"):
            current.added.append(line[1:])
            if current.hunks:
                current.hunks[-1][1].append(line[1:])
        elif line.startswith("-"):
            current.removed.append(line[1:])
            if current.hunks:
                current.hunks[-1][0].append(line[1:])
        elif line.startswith(" "):
            current.context.append(line[1:])
    return files


def _match_declaration(path: str, line: str) -> re.Match[str] | None:
    if path.endswith(_RUST_SUFFIXES):
        return _RUST_FN.match(line)
    if path.endswith(_TS_SUFFIXES):
        return _TS_FUNCTION.match(line) or _TS_ARROW.match(line) or _TS_EXPORT_VALUE.match(line)
    return None


def _body(lines: list[str], start: int) -> str:
    """The declaration's added text, from its first line until its braces balance."""
    depth = 0
    opened = False
    collected: list[str] = []
    for line in lines[start:start + 200]:
        code = re.sub(r"//.*$", "", line)
        collected.append(code)
        depth += code.count("{") - code.count("}")
        opened = opened or "{" in code
        if (opened and depth <= 0) or (not opened and ("=>" in code or code.rstrip().endswith(";"))):
            break
    return "\n".join(collected)


def _declarations(record: _FileDiff) -> list[_Declaration]:
    """Newly added, non-test free functions, arrow helpers, and exported values."""
    removed_names = {match.group("name") for line in record.removed
                     if (match := _match_declaration(record.path, line))}
    found: list[_Declaration] = []
    test_region = previous_is_test_attribute = False
    for index, line in enumerate(record.added):
        if _RUST_TEST_REGION.match(line):
            test_region = True
        is_attribute = bool(_TEST_ATTRIBUTE.match(line))
        match = _match_declaration(record.path, line)
        follows_test_attribute = previous_is_test_attribute
        previous_is_test_attribute = is_attribute or (previous_is_test_attribute and line.strip().startswith("#["))
        if match is None or test_region or follows_test_attribute:
            continue
        name = match.group("name")
        visibility = (match.group("vis") or "").strip()
        # Indented Rust fns are methods; indented TS declarations are locals.
        if match.group("indent") and not visibility.startswith("pub"):
            continue
        if name in removed_names:
            continue
        found.append(_Declaration(record.path, name, bool(visibility), line, _body(record.added, index)))
    return found


def _normalized_body(declaration: _Declaration) -> str | None:
    """Parameters plus body, without the name, keywords, comments, whitespace, or a
    single-expression `{ return x }` wrapper (so `fn`/`function` and arrows compare
    equal); None for empty bodies."""
    text = re.sub(rf"(?<![\w$]){re.escape(declaration.name)}(?![\w$])", "_", declaration.body)
    text = re.sub(r"\s+", "", text)
    params = re.search(r"\([^()]*\)", text)
    arrow, brace = text.find("=>"), text.find("{")
    if arrow >= 0 and (brace < 0 or arrow < brace):
        inner = text[arrow + 2:]
    elif brace >= 0:
        inner = text[brace:]
    else:
        return None
    inner = inner.rstrip(";")
    if inner.startswith("{") and inner.endswith("}"):
        inner = inner[1:-1]
    inner = re.sub(r"^return", "", inner).rstrip(";")
    if not inner.strip("{}();"):
        return None
    return (params.group(0) if params else "()") + "=>" + inner


def duplicate_helper_count(declarations: list[_Declaration], public_api: frozenset[str]) -> int:
    """Extra copies of helpers sharing a name or a normalized body, across or within files."""
    helpers = [item for item in declarations if item.name not in public_api]
    parent = list(range(len(helpers)))

    def find(index: int) -> int:
        while parent[index] != index:
            parent[index] = parent[parent[index]]
            index = parent[index]
        return index

    first_by_key: dict[tuple[str, str], int] = {}
    for index, helper in enumerate(helpers):
        body = _normalized_body(helper)
        for key in (("name", helper.name), ("body", body)):
            if key[1] is None:
                continue
            if key in first_by_key:
                parent[find(index)] = find(first_by_key[key])
            else:
                first_by_key[key] = index
    groups: dict[int, int] = {}
    for index in range(len(helpers)):
        root = find(index)
        groups[root] = groups.get(root, 0) + 1
    return sum(size - 1 for size in groups.values())


def dead_export_count(records: list[_FileDiff], declarations: list[_Declaration],
                      public_api: frozenset[str]) -> int:
    """New public functions and exported values never referenced elsewhere in the diff."""
    lines = [line for record in records for line in (*record.added, *record.removed, *record.context)]
    dead = 0
    for item in declarations:
        if not item.exported or item.name in public_api:
            continue
        pattern = re.compile(rf"(?<![\w$]){re.escape(item.name)}(?![\w$])")
        references = sum(len(pattern.findall(line)) for line in lines) - len(pattern.findall(item.line))
        dead += references <= 0
    return dead


def spurious_line_count(records: list[_FileDiff]) -> int:
    """Lines that change no behavior: whitespace-only rewrites, trailing whitespace,
    and lockfile or agent-instruction churn."""
    spurious = 0
    for record in records:
        name = record.path.rsplit("/", 1)[-1]
        if name in _LOCKFILES or name in _SCAFFOLDING:
            spurious += len(record.added) + len(record.removed)
            continue
        for removed, added in record.hunks:
            pending: dict[str, list[str]] = {}
            for line in removed:
                pending.setdefault(re.sub(r"\s+", "", line), []).append(line)
            for line in added:
                key = re.sub(r"\s+", "", line)
                candidates = pending.get(key)
                if key and candidates and line not in candidates:
                    candidates.pop()
                    spurious += 2
                elif line != line.rstrip():
                    spurious += 1
    return spurious


def analyze_diff(diff_text: str, public_api: tuple[str, ...] | frozenset[str] = ()) -> dict[str, int]:
    """Summarize a unified diff: files touched, line churn, newly declared tests, and
    Tier 2 hygiene (spurious lines, duplicate helpers, dead exports)."""
    files: set[str] = set()
    added = deleted = tests = 0
    for line in diff_text.splitlines():
        if line.startswith("diff --git "):
            parts = line.split(" b/", 1)
            if len(parts) == 2:
                files.add(parts[1])
        elif line.startswith("+++ ") or line.startswith("--- "):
            path = line[4:].split("\t", 1)[0]
            if path != "/dev/null":
                files.add(path[2:] if path[:2] in ("a/", "b/") else path)
        elif line.startswith("+"):
            added += 1
            tests += bool(_TEST_DECLARATION.match(line[1:]))
        elif line.startswith("-"):
            deleted += 1
    records = _parse_files(diff_text)
    api = frozenset(public_api)
    declarations = [item for record in records if not is_test_path(record.path)
                    for item in _declarations(record)]
    return {"changed_files": len(files), "lines_added": added, "lines_deleted": deleted,
            "agent_tests_added": tests, "spurious_diff_lines": spurious_line_count(records),
            "duplicate_helpers": duplicate_helper_count(declarations, api),
            "dead_exports": dead_export_count(records, declarations, api)}
