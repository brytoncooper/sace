import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";

import {
  GENERATED_SYMBOL,
  QuintCheckMirror,
  byteOffsetOfLineCol,
  loadQuintApi,
  mapByteOffset,
  mapLineCol,
  normalizeMirrorPath,
  resolveImportPath,
  type Diagnostic,
  type SymbolMapEntry,
} from "../check.js";

/** Build a projected `.qnt` file and its SymbolMap from generated and per-symbol segments. */
function project(
  moduleName: string,
  members: Array<[string | null, string]>,
  header: string[] = [],
): { text: string; map: SymbolMapEntry[] } {
  const chunks: string[] = [];
  const map: SymbolMapEntry[] = [];
  let off = 0;
  const push = (sid: string | null, text: string): void => {
    const len = Buffer.byteLength(text, "utf8");
    map.push({ start_byte: off, end_byte: off + len, symbol_id: sid, line_offset: sid === null ? 0 : 1 });
    chunks.push(text);
    off += len;
  };
  push(null, `module ${moduleName} {\n${header.map((h) => `  ${h}\n`).join("")}`);
  for (const [sid, body] of members) push(sid, `${body}\n\n`);
  push(null, "}\n");
  return { text: chunks.join(""), map };
}

const quintAvailable = loadQuintApi() !== null;
const skipNoQuint = quintAvailable ? false : "@informalsystems/quint not loadable (set SACE_QUINT_MODULE)";

function bySymbol(diags: Diagnostic[], sid: string): Diagnostic[] {
  return diags.filter((d) => d.symbol_id === sid);
}

// ----- pure helpers ---------------------------------------------------------------------------

test("normalizeMirrorPath and resolveImportPath", () => {
  assert.equal(normalizeMirrorPath("./specs/./a.qnt"), "specs/a.qnt");
  assert.equal(normalizeMirrorPath("specs\\a.qnt"), "specs/a.qnt");
  assert.equal(resolveImportPath(".", "./bank"), "bank.qnt");
  assert.equal(resolveImportPath("specs", "./bank"), "specs/bank.qnt");
  assert.equal(resolveImportPath("specs", "./bank.qnt"), "specs/bank.qnt");
  assert.equal(resolveImportPath("specs/sub", "../lib/x"), "specs/lib/x.qnt");
});

test("byteOffsetOfLineCol counts code points and UTF-8 bytes", () => {
  const text = "ab\n// é😀x\nz";
  assert.equal(byteOffsetOfLineCol(text, 0, 1), 1);
  // line 1: "// é😀x" — col 5 is 'x' after 2-byte é and 4-byte 😀
  assert.equal(byteOffsetOfLineCol(text, 1, 5), 3 + 3 + 2 + 4);
  assert.equal(byteOffsetOfLineCol(text, 2, 0), Buffer.byteLength("ab\n// é😀x\n"));
  assert.equal(byteOffsetOfLineCol(text, 9, 9), Buffer.byteLength(text));
});

test("mapByteOffset maps to symbol + 1-based line, generated regions to __generated__", () => {
  const { text, map } = project("M", [
    ["s1", "  val a = 1"],
    ["s2", "  val b =\n    2 +\n    3"],
  ]);
  assert.deepEqual(mapByteOffset(text, map, 0), { symbol_id: GENERATED_SYMBOL, line: 1 });
  const bStart = text.indexOf("  val b");
  assert.deepEqual(mapByteOffset(text, map, bStart), { symbol_id: "s2", line: 1 });
  const three = Buffer.byteLength(text.slice(0, text.indexOf("3")));
  assert.deepEqual(mapByteOffset(text, map, three), { symbol_id: "s2", line: 3 });
  assert.deepEqual(mapLineCol(text, map, 1, 6), { symbol_id: "s1", line: 1 });
  assert.deepEqual(mapByteOffset(text, map, Buffer.byteLength(text) - 1), { symbol_id: GENERATED_SYMBOL, line: 1 });
});

// ----- in-process Quint checks ----------------------------------------------------------------

test("clean spec with cross-file import produces no diagnostics", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror({ backend: "api" });
  const bank = project("bank", [
    ["bank:ACCOUNTS", '  pure val ACCOUNTS = Set("a", "b")'],
    ["bank:credit", "  pure def credit(b: str -> int, a: str, amt: int): str -> int = b.set(a, b.get(a) + amt)"],
  ]);
  const main = project(
    "main",
    [
      ["main:balances", "  var balances: str -> int"],
      ["main:init", "  action init = balances' = ACCOUNTS.mapBy(_ => 0)"],
      ["main:step", '  action step = balances\' = credit(balances, "a", 1)'],
      ["main:inv", "  val noNegative = ACCOUNTS.forall(a => balances.get(a) >= 0)"],
    ],
    ['import bank.* from "./bank"'],
  );
  m.setFile("specs/bank.qnt", bank.text, bank.map);
  m.setFile("specs/main.qnt", main.text, main.map);
  assert.deepEqual(m.checkFiles(["specs/main.qnt", "specs/bank.qnt"]), []);
  assert.equal(m.stats().backend, "api");
  assert.deepEqual(m.dependentsOf("specs/bank.qnt"), ["specs/main.qnt"]);
});

test("mode error: pure def reading a var (QNT200) maps to the def with a fix suggestion", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const f = project("bank", [
    ["s:balances", "  var balances: str -> int"],
    ["s:credit", "  pure def credit(a: str, amt: int): str -> int =\n    balances.set(a, balances.get(a) + amt)"],
  ]);
  m.setFile("bank.qnt", f.text, f.map);
  const diags = m.checkFiles(["bank.qnt"]);
  const credit = bySymbol(diags, "s:credit");
  assert.equal(credit.length, 1, JSON.stringify(diags));
  assert.match(credit[0].message, /QNT200/);
  assert.match(credit[0].message, /pure def/);
  assert.equal(credit[0].line, 1);
  assert.equal(credit[0].suggestion, "replace `pure def` with `def`");
});

test("mode error: pure def calling an action (QNT200)", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const f = project("M", [
    ["s:x", "  var x: int"],
    ["s:inc", "  action inc = x' = x + 1"],
    ["s:bad", "  pure def bad = inc"],
  ]);
  m.setFile("m.qnt", f.text, f.map);
  const diags = m.checkFiles(["m.qnt"]);
  assert.deepEqual(
    diags.map((d) => d.symbol_id),
    ["s:bad"],
    JSON.stringify(diags),
  );
  assert.match(diags[0].message, /QNT200.*updates variables/);
});

test("type error (QNT000) maps to the symbol and line of the offending expression", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const f = project("M", [
    ["s:ACCOUNTS", '  pure val ACCOUNTS = Set("a")'],
    ["s:balances", "  var balances: str -> int"],
    ["s:ok", "  val ok = true"],
    ["s:noNegative", '  val noNegative =\n    ACCOUNTS.forall(a =>\n      balances.get(a) >= "zero")'],
  ]);
  m.setFile("m.qnt", f.text, f.map);
  const diags = m.checkFiles(["m.qnt"]);
  assert.ok(diags.length >= 1, "expected a type error");
  for (const d of diags) {
    assert.equal(d.symbol_id, "s:noNegative", JSON.stringify(diags));
    assert.match(d.message, /QNT000/);
    assert.match(d.message, /unify/);
    assert.ok(d.line >= 1 && d.line <= 3);
  }
});

test("unresolved identifier (QNT404) maps to the referencing symbol", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const f = project("M", [
    ["s:a", "  val a = 1"],
    ["s:b", "  val b =\n    a + missingThing"],
  ]);
  m.setFile("m.qnt", f.text, f.map);
  const diags = m.checkFiles(["m.qnt"]);
  assert.equal(diags.length, 1, JSON.stringify(diags));
  assert.deepEqual({ ...diags[0], message: "" }, { symbol_id: "s:b", line: 2, message: "", suggestion: null });
  assert.match(diags[0].message, /QNT404.*missingThing/);
});

test("parse error maps to the symbol whose body is malformed", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const f = project("M", [
    ["s:a", "  val a = 1"],
    ["s:b", "  val b = (1 +\n    )"],
    ["s:c", "  val c = 2"],
  ]);
  m.setFile("m.qnt", f.text, f.map);
  const diags = m.checkFiles(["m.qnt"]);
  assert.ok(diags.length >= 1);
  assert.equal(diags[0].symbol_id, "s:b", JSON.stringify(diags));
  assert.equal(diags[0].line, 2);
});

test("multi-byte text before an error keeps byte-exact symbol mapping", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const f = project("M", [
    ["s:a", '  /// naïve 😀 doc\n  val a = "😀😀😀"'],
    ["s:b", '  val b = "é" + nope'],
  ]);
  m.setFile("m.qnt", f.text, f.map);
  const diags = m.checkFiles(["m.qnt"]);
  assert.ok(diags.some((d) => d.symbol_id === "s:b" && d.line === 1 && /nope/.test(d.message)), JSON.stringify(diags));
  assert.ok(!diags.some((d) => d.symbol_id === "s:a"));
});

test("cross-file edits invalidate importers; unchanged entries hit the cache", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const lib = project("lib", [["lib:helper", "  pure def helper(x: int): int = x + 1"]]);
  const app = project("app", [["app:use", "  val use = helper(1)"]], ['import lib.* from "./lib.qnt"']);
  m.setFile("lib.qnt", lib.text, lib.map);
  m.setFile("app.qnt", app.text, app.map);
  assert.deepEqual(m.checkFiles(["app.qnt"]), []);
  const checks = m.stats().entryChecks;

  assert.deepEqual(m.checkFiles(["app.qnt"]), []);
  assert.equal(m.stats().entryChecks, checks, "unchanged entry must be served from cache");
  assert.ok(m.stats().cacheHits >= 1);

  // Change lib so `helper` returns bool: the importer must be re-checked and fail.
  const lib2 = project("lib", [["lib:helper", "  pure def helper(x: int): bool = x > 1"]]);
  assert.equal(m.setFile("lib.qnt", lib2.text, lib2.map), true);
  assert.deepEqual(m.checkFiles(["app.qnt"]), []); // `val use = helper(1)` is still well-typed
  assert.equal(m.stats().entryChecks, checks + 1);

  // Rename the helper away: unresolved name in the importer.
  const lib3 = project("lib", [["lib:helper", "  pure def helper2(x: int): int = x"]]);
  m.setFile("lib.qnt", lib3.text, lib3.map);
  const diags = m.checkFiles(["app.qnt"]);
  assert.deepEqual(diags.map((d) => d.symbol_id), ["app:use"], JSON.stringify(diags));
  assert.match(diags[0].message, /QNT404.*helper/);
});

test("missing import reports QNT013 on the import line, then resolves once the file appears", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const app = project("app", [["app:use", "  val use = helper(1)"]], ['import lib.* from "./lib"']);
  m.setFile("app.qnt", app.text, app.map);
  const diags = m.checkFiles(["app.qnt"]);
  assert.equal(diags.length, 1, JSON.stringify(diags));
  assert.equal(diags[0].symbol_id, GENERATED_SYMBOL);
  assert.match(diags[0].message, /QNT013/);

  const lib = project("lib", [["lib:helper", "  pure def helper(x: int): int = x + 1"]]);
  m.setFile("lib.qnt", lib.text, lib.map);
  assert.deepEqual(m.checkFiles(["app.qnt"]), []);
});

test("syntax errors in an imported file are reported against that file's symbols", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const lib = project("lib", [["lib:helper", "  pure def helper(x: int): int = x +"]]);
  const app = project("app", [["app:use", "  val use = helper(1)"]], ['import lib.* from "./lib"']);
  m.setFile("lib.qnt", lib.text, lib.map);
  m.setFile("app.qnt", app.text, app.map);
  const all = m.checkFiles(["app.qnt"]);
  assert.ok(all.some((d) => d.symbol_id === "lib:helper"), JSON.stringify(all));
  // Restricted to app's symbols, the imported file's errors are filtered out.
  assert.deepEqual(m.checkSymbols(["app:use"]).filter((d) => d.symbol_id === "lib:helper"), []);
});

test("Quint's parser debug output never reaches stdout (stdio JSON-RPC safety)", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const f = project("M", [["s:b", "  val b = (1 +\n    )"]]);
  m.setFile("m.qnt", f.text, f.map);
  const original = process.stdout.write.bind(process.stdout);
  const written: string[] = [];
  process.stdout.write = ((chunk: string | Uint8Array): boolean => {
    written.push(String(chunk));
    return true;
  }) as typeof process.stdout.write;
  let diags: Diagnostic[];
  try {
    diags = m.checkFiles(["m.qnt"]);
  } finally {
    process.stdout.write = original;
  }
  assert.ok(diags.length >= 1);
  assert.deepEqual(written, []);
});

test("a truncated last member is blamed on that member, not on the generated `}`", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const f = project("M", [
    ["s:a", "  val a = 1"],
    ["s:b", "  val b =\n    a +"],
  ]);
  m.setFile("m.qnt", f.text, f.map);
  const diags = m.checkFiles(["m.qnt"]);
  assert.ok(diags.length >= 1);
  assert.deepEqual([diags[0].symbol_id, diags[0].line], ["s:b", 2], JSON.stringify(diags));
});

test("checkSymbols reports only the requested symbols", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const f = project("M", [
    ["s:x", "  var x: int"],
    ["s:p1", "  pure def p1(a: int): int = x + a"],
    ["s:p2", "  pure def p2(a: int): int = x - a"],
  ]);
  m.setFile("m.qnt", f.text, f.map);
  assert.deepEqual(m.filesForSymbols(["s:p2"]), ["m.qnt"]);
  const diags = m.checkSymbols(["s:p2"]);
  assert.deepEqual(diags.map((d) => d.symbol_id), ["s:p2"]);
  assert.deepEqual(m.checkSymbols(["s:unknown"]), []);
});

test("applyProjection / removeFile maintain the mirror", { skip: skipNoQuint }, () => {
  const m = new QuintCheckMirror();
  const a = project("a", [["a:v", "  val v = 1"]]);
  assert.deepEqual(m.applyProjection({ files: { "./a.qnt": a.text }, maps: { "./a.qnt": a.map } }), ["a.qnt"]);
  assert.deepEqual(m.applyProjection({ files: { "a.qnt": a.text }, maps: { "a.qnt": a.map } }), []);
  assert.deepEqual(m.paths(), ["a.qnt"]);
  assert.equal(m.removeFile("a.qnt"), true);
  const diags = m.checkFiles(["a.qnt"]);
  assert.equal(diags.length, 1);
  assert.equal(diags[0].symbol_id, GENERATED_SYMBOL);
  assert.match(diags[0].message, /not in check mirror/);
});

// ----- CLI fallback ---------------------------------------------------------------------------

const api = loadQuintApi();
const cliCmd = api?.cliPath ? [process.execPath, api.cliPath] : null;
const cliWorks = cliCmd !== null && spawnSync(cliCmd[0], [...cliCmd.slice(1), "--version"]).status === 0;

test("CLI fallback produces the same symbol-mapped diagnostics", { skip: cliWorks ? false : "quint CLI unavailable" }, () => {
  const lib = project("lib", [["lib:helper", "  pure def helper(x: int): int = x + 1"]]);
  const app = project(
    "app",
    [
      ["app:x", "  var x: int"],
      ["app:p", "  pure def p(a: int): int =\n    x + helper(a)"],
      ["app:q", "  val q = nope"],
    ],
    ['import lib.* from "./lib"'],
  );
  const cli = new QuintCheckMirror({ backend: "cli", quintCli: cliCmd ?? [] });
  const inproc = new QuintCheckMirror({ backend: "api" });
  try {
    for (const mm of [cli, inproc]) {
      mm.setFile("sub/lib.qnt", lib.text, lib.map);
      mm.setFile("sub/app.qnt", app.text, app.map);
    }
    const fromCli = cli.checkFiles(["sub/app.qnt"]);
    assert.equal(cli.stats().backend, "cli");
    assert.deepEqual(fromCli.map((d) => [d.symbol_id, d.line]), [["app:q", 1]], JSON.stringify(fromCli));
    assert.match(fromCli[0].message, /QNT404/);
    const fromApi = inproc.checkFiles(["sub/app.qnt"]);
    assert.deepEqual(fromApi.map((d) => [d.symbol_id, d.line, d.message]), fromCli.map((d) => [d.symbol_id, d.line, d.message]));

    // After fixing the name error, the mode error surfaces through the CLI too.
    const app2 = project(
      "app",
      [
        ["app:x", "  var x: int"],
        ["app:p", "  pure def p(a: int): int =\n    x + helper(a)"],
      ],
      ['import lib.* from "./lib"'],
    );
    cli.setFile("sub/app.qnt", app2.text, app2.map);
    const again = cli.checkFiles(["sub/app.qnt"]);
    assert.deepEqual(again.map((d) => d.symbol_id), ["app:p"], JSON.stringify(again));
    assert.match(again[0].message, /QNT200/);
  } finally {
    cli.dispose();
  }
});
