import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { projectQuintMembers, splitQuintSource, splitSymbols } from "../project.js";
import { isQuintIdentifier, isSignificant, lexQuint, renameSymbolBody } from "../rename.js";

function modelsDir(): string {
  const env = process.env["SACE_MODELS_DIR"];
  if (env) return env;
  let dir = path.dirname(fileURLToPath(import.meta.url));
  for (;;) {
    if (fs.existsSync(path.join(dir, "models", "commit.qnt"))) return path.join(dir, "models");
    const up = path.dirname(dir);
    if (up === dir) throw new Error("models/ not found; set SACE_MODELS_DIR");
    dir = up;
  }
}

const MODELS = modelsDir();
const QUINT = path.join(MODELS, "node_modules", ".bin", "quint");

const ren = (body: string, from: string, to: string, isDef = false, qualifier?: string): string =>
  renameSymbolBody(body, from, to, isDef, qualifier === undefined ? {} : { qualifier }).body;

test("lexQuint is lossless on every model and classifies comments / strings", () => {
  for (const f of fs.readdirSync(MODELS).filter((x) => x.endsWith(".qnt"))) {
    const src = fs.readFileSync(path.join(MODELS, f), "utf8");
    const toks = lexQuint(src);
    assert.equal(toks.map((t) => t.text).join(""), src, f);
    let at = 0;
    for (const t of toks) {
      assert.equal(t.start, at);
      at = t.end;
    }
  }
  const kinds = lexQuint('/// d\n// c\n/* b */ x\' "s // no" 12 :: => ...').map((t) => `${t.kind}:${t.text}`);
  assert.deepEqual(
    kinds.filter((k) => !k.startsWith("ws") && !k.startsWith("newline")),
    ["doc:/// d", "comment:// c", "comment:/* b */", "ident:x", "punct:'", 'string:"s // no"', "number:12", "punct:::", "punct:=>", "punct:..."],
  );
  assert.equal(lexQuint("/* open").length, 1, "unterminated block comment runs to EOF");
  assert.ok(lexQuint('"a\\"b" c').some((t) => t.kind === "string" && t.text === '"a\\"b"'));
  assert.equal(lexQuint("é😀x").filter(isSignificant).length, 3);
});

test("rewrites references, primes, UFCS calls and keeps everything else", () => {
  const body = [
    "/// Uses `objects` (doc is untouched)",
    "action land = all {",
    "  // objects in a comment",
    '  objects\' = objects.union(Set(1)), /* objects */ s.objects, "objects",',
    "  objectsCount' = objects.size() + x.objects(1) + myobjects,",
    "  { objects: objects, ...r }.objects == objects,",
    "}",
  ].join("\n");
  const r = renameSymbolBody(body, "objects", "store", false);
  assert.equal(
    r.body,
    [
      "/// Uses `objects` (doc is untouched)",
      "action land = all {",
      "  // objects in a comment",
      '  store\' = store.union(Set(1)), /* objects */ s.objects, "objects",',
      "  objectsCount' = store.size() + x.store(1) + myobjects,",
      "  { objects: store, ...r }.objects == store,",
      "}",
    ].join("\n"),
  );
  assert.equal(r.replacements, 6);
});

test("declaration names: renamed in the definition, homonyms elsewhere untouched", () => {
  assert.equal(ren("pure def inc(x: int): int = x + 1", "inc", "succ", true), "pure def succ(x: int): int = x + 1");
  assert.equal(ren("var balance: int", "balance", "funds", true), "var funds: int");
  assert.equal(ren("const N: int", "N", "M", true), "const M: int");
  assert.equal(ren("type Id = int", "Id", "Key", true), "type Key = int");
  assert.equal(ren("module gc {/* sace:members */}\n", "gc", "collector", true), "module collector {/* sace:members */}\n");
  // Another module's own `inc` is a different declaration.
  const other = "pure def inc(x: int): int = inc2(x)";
  assert.deepEqual(renameSymbolBody(other, "inc", "succ", false), { body: other, replacements: 0 });
  assert.equal(ren("val total = inc(1) + inc(2)", "inc", "succ"), "val total = succ(1) + succ(2)");
});

test("qualified references, module qualifiers and instance parameters", () => {
  assert.equal(ren("val a = bank::balance + other::balance", "balance", "funds"), "val a = bank::funds + other::funds");
  assert.equal(ren("val a = bank::balance + other::balance", "balance", "funds", false, "bank"), "val a = bank::funds + other::balance");
  assert.equal(ren("val a = bank::balance", "bank", "ledger"), "val a = ledger::balance");
  assert.equal(ren('import gc(AGENTS = Set("A"), BUG = "none").*', "AGENTS", "WORKERS"), 'import gc(WORKERS = Set("A"), BUG = "none").*');
  assert.equal(ren('import gc(AGENTS = Set("A")) as G from "./gc"', "gc", "collector"), 'import collector(AGENTS = Set("A")) as G from "./gc"');
  assert.equal(ren("export gc.*", "gc", "collector"), "export collector.*");
});

test("record field keys and record types are not references", () => {
  assert.equal(
    ren("var r: { balance: int, owner: str }\nval z = { balance: balance, owner: o }", "balance", "funds"),
    "var r: { balance: int, owner: str }\nval z = { balance: funds, owner: o }",
  );
  assert.equal(ren("val z = r.with(\"balance\", balance)", "balance", "funds"), 'val z = r.with("balance", funds)');
});

test("shadowing binders keep their scope untouched", () => {
  // Operator parameter shadows the whole declaration.
  assert.equal(ren("def f(x: int, n: int): int = x + n", "n", "count"), "def f(x: int, n: int): int = x + n");
  // Lambda parameters shadow only the lambda body.
  assert.equal(ren("val s = S.map(n => n + 1).union(Set(n))", "n", "m"), "val s = S.map(n => n + 1).union(Set(m))");
  assert.equal(ren("val s = S.fold(0, (acc, n) => acc + n) + n", "n", "m"), "val s = S.fold(0, (acc, n) => acc + n) + m");
  assert.equal(ren("val s = S.map(_ => n)", "n", "m"), "val s = S.map(_ => m)");
  // Match arm binders shadow only their arm; nullary constructors are references.
  assert.equal(
    ren("val v = match o { | Some(n) => n + n | None => n }", "n", "m"),
    "val v = match o { | Some(n) => n + n | None => m }",
  );
  assert.equal(ren("val v = match o { | Idle => 1 | Busy(x) => x }", "Idle", "Free"), "val v = match o { | Free => 1 | Busy(x) => x }");
  // Unbraced let bindings and `nondet` shadow the rest of their block.
  assert.equal(
    ren("def g(x: int): int =\n  val y = x + 1\n  val n = y\n  n * 2", "n", "m"),
    "def g(x: int): int =\n  val y = x + 1\n  val n = y\n  n * 2",
  );
  assert.equal(
    ren("action step = all {\n  { nondet n = S.oneOf()\n  x' = n },\n  y' = n,\n}", "n", "m"),
    "action step = all {\n  { nondet n = S.oneOf()\n  x' = n },\n  y' = m,\n}",
  );
  // A let-bound operator's parameters shadow inside that operator only.
  assert.equal(
    ren("val v = {\n  def h(n) = n + 1\n  h(n)\n}", "n", "m"),
    "val v = {\n  def h(n) = n + 1\n  h(n)\n}",
  );
});

test("rejects invalid names and short-circuits no-op renames", () => {
  assert.throws(() => renameSymbolBody("val x = 1", "x", "val", false), /not a valid Quint identifier/);
  assert.throws(() => renameSymbolBody("val x = 1", "x", "1y", false), /not a valid Quint identifier/);
  assert.throws(() => renameSymbolBody("val x = 1", "x y", "z", false), /not a valid Quint identifier/);
  assert.deepEqual(renameSymbolBody("val x = 1", "x", "x", false), { body: "val x = 1", replacements: 0 });
  assert.deepEqual(renameSymbolBody("val x = 1", "q", "z", false), { body: "val x = 1", replacements: 0 });
  assert.equal(isQuintIdentifier("balance_2"), true);
  assert.equal(isQuintIdentifier("Set"), false);
});

test("renaming a state variable across a whole model keeps it valid Quint", () => {
  const src = fs.readFileSync(path.join(MODELS, "gc.qnt"), "utf8");
  const symbols = splitSymbols(splitQuintSource(src).modules).map((s) => {
    const isDef = s.kind === "var" && /^\s*var objects\b/m.test(s.body);
    return { ...s, body: renameSymbolBody(s.body, "objects", "snapshots", isDef).body };
  });
  const text = projectQuintMembers("gc.qnt", symbols).text;
  // Only comments still mention the old name.
  for (const t of lexQuint(text)) {
    if (t.kind === "ident") assert.notEqual(t.text, "objects");
  }
  assert.ok(text.includes("var snapshots: Set[SnapId]"));
  assert.ok(text.includes("snapshots' = Set(1),"));
  const comments = lexQuint(src).filter((t) => t.kind === "comment" || t.kind === "doc").map((t) => t.text);
  const after = lexQuint(text).filter((t) => t.kind === "comment" || t.kind === "doc").map((t) => t.text);
  assert.deepEqual(after, comments, "comments are byte-identical");
  if (!fs.existsSync(QUINT)) return;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "sace-quint-rename-"));
  try {
    const file = path.join(dir, "gc.qnt");
    fs.writeFileSync(file, text);
    const r = spawnSync(QUINT, ["typecheck", file], { encoding: "utf8", timeout: 120_000 });
    assert.equal(r.status, 0, `${r.stdout}${r.stderr}`);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
