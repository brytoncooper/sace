import assert from "node:assert/strict";
import { test } from "node:test";

import {
  canonicalContractSurface,
  canonicalQuintText,
  classifyCompat,
  extractContract,
  parseQuintDecl,
  tokenizeQuint,
} from "../contracts.js";

const hash = (src: string): string => extractContract(src).contract_hash;
const compat = (a: string, b: string): string => classifyCompat(extractContract(a), extractContract(b));

test("typed def: body-only edits keep the contract hash", () => {
  const a = "pure def inc(x: int): int = x + 1";
  const b = "/// doc changed\npure def inc(x: int): int = {\n  // proof tweak\n  x + 2\n}";
  assert.equal(hash(a), hash(b));
  assert.equal(canonicalContractSurface(a), "pure def inc(x: int): int");
  assert.equal(compat(a, b), "Identical");
});

test("typed val / pure val / def with type params", () => {
  assert.equal(canonicalContractSurface("pure val N: int = 3"), "pure val N: int");
  assert.equal(hash("pure val N: int = 3"), hash("pure val N : int = 42"));
  assert.equal(
    canonicalContractSurface("def  id[a]( x :a ) : Set[ a ] =\n Set(x)"),
    "def id[a](x: a): Set[a]",
  );
});

test("action / temporal imply bool; explicit bool is the same contract", () => {
  assert.equal(canonicalContractSurface("action step = x' = x + 1"), "action step: bool");
  assert.equal(hash("action step = x' = x + 1"), hash("action step: bool = all { x' = x + 2 }"));
  assert.equal(canonicalContractSurface("temporal Live = eventually(done)"), "temporal Live: bool");
  assert.equal(hash("temporal Live = eventually(done)"), hash("temporal Live = always(eventually(done))"));
  assert.equal(
    canonicalContractSurface("action send(a: str, v: int): bool = msgs' = msgs.union(Set(v))"),
    "action send(a: str, v: int): bool",
  );
});

test("untyped declarations fold the body in (inferred type may change)", () => {
  const a = "pure val SYMS = Set(\"f\", \"g\")";
  const b = "pure val SYMS = Set(\"f\", \"g\", \"h\")";
  assert.notEqual(hash(a), hash(b));
  assert.equal(compat(a, b), "Unknown");
  // Untyped parameter with explicit return type: body still matters.
  assert.notEqual(hash("pure def f(x): int = x"), hash("pure def f(x): int = x + 0"));
  // But a conflicting explicit slot is a definite break.
  assert.equal(compat("pure def f(x): int = x", "pure def f(x): str = x"), "Breaking");
});

test("type / const / var / assume: full canonical declaration", () => {
  assert.equal(
    canonicalContractSurface("type Phase =\n  | Idle\n  | NeedsCheck // c\n  | Checked"),
    "type Phase = | Idle | NeedsCheck | Checked",
  );
  assert.equal(canonicalContractSurface("const  AGENTS : Set[str]"), "const AGENTS: Set[str]");
  assert.equal(canonicalContractSurface("var x: int"), "var x: int");
  assert.equal(compat("var x: int", "var x: str"), "Breaking");
  assert.equal(compat("type T = int", "type T = str"), "Breaking");
  assert.equal(compat("type Box[a] = { v: a }", "type Box[b] = { v: b }"), "Compatible");
  assert.notEqual(hash("assume _ = N > 0"), hash("assume _ = N > 1"));
});

test("run is an isolated leaf: body edits never change it", () => {
  const a = "run fooTest = init.then(step)";
  const b = "run fooTest = init.then(step).then(step).expect(x == 2)";
  assert.equal(canonicalContractSurface(a), "run fooTest");
  assert.equal(hash(a), hash(b));
  assert.equal(compat(a, b), "Identical");
  assert.notEqual(hash(a), hash("run barTest = init"));
});

test("classifyCompat: names, arity, purity, param renames", () => {
  assert.equal(compat("pure def f(x: int): int = x", "pure def f(y: int): int = y"), "Compatible");
  assert.equal(compat("def f[a](x: a): a = x", "def f[b](x: b): b = x"), "Compatible");
  assert.equal(compat("def f(x: int): int = x", "pure def f(x: int): int = x"), "Compatible");
  assert.equal(compat("pure def f(x: int): int = x", "def f(x: int): int = x"), "Breaking");
  assert.equal(compat("val v: int = 1", "pure val v: int = 1"), "Compatible");
  assert.equal(compat("pure val v: int = 1", "val v: int = 1"), "Breaking");
  assert.equal(compat("pure def f(x: int): int = x", "pure def f(x: int, y: int): int = x"), "Breaking");
  assert.equal(compat("pure def f(x: int): int = x", "pure def f(x: str): int = 1"), "Breaking");
  assert.equal(compat("pure def f(x: int): int = x", "pure def g(x: int): int = x"), "Breaking");
  assert.equal(compat("pure def f(x: int): bool = true", "action f(x: int): bool = true"), "Breaking");
  assert.equal(compat("val v: int = 1", "const v: int"), "Breaking");
  assert.equal(classifyCompat({ contract_hash: "a", surface: "%%" }, { contract_hash: "b", surface: "%" }), "Unknown");
});

test("canonicalization is idempotent and comment/whitespace-insensitive", () => {
  const srcs = [
    "pure def f(x: int, y: Set[int]): { a: int, b: str } = { a: x, b: \"s\" }",
    "pure val M = Map(1 -> 2).keys().map(k => k + 1)",
    "type R = { ...base, a: int }",
    "action a = x' = x + 1 // trailing",
    "import commit(AGENTS = Set(\"A\"), BUG = \"none\").* from \"./commit\"",
  ];
  for (const s of srcs) {
    const once = canonicalContractSurface(s);
    assert.equal(canonicalContractSurface(once), once, s);
    assert.equal(canonicalQuintText(canonicalQuintText(s)), canonicalQuintText(s), s);
  }
  assert.deepEqual(
    tokenizeQuint("a /* x */ // y\n b").map((t) => t.text),
    ["a", "b"],
  );
});

test("parseQuintDecl: kinds, params, annotations", () => {
  const d = parseQuintDecl("/// d\npure def f[a](x: a, y): Set[a] = Set(x)");
  assert.ok(d);
  assert.equal(d.kind, "pure_def");
  assert.equal(d.name, "f");
  assert.deepEqual(d.typeParams, ["a"]);
  assert.deepEqual(
    d.params?.map((p) => [p.name, p.type]),
    [
      ["x", "a"],
      ["y", null],
    ],
  );
  assert.equal(d.returnType, "Set[a]");
  assert.equal(parseQuintDecl("val x = 1")?.kind, "val");
  assert.equal(parseQuintDecl("module M {")?.kind, "module");
  assert.equal(canonicalContractSurface("module   M { var x: int }"), "module M");
  assert.equal(parseQuintDecl("1 + 2"), null);
});
