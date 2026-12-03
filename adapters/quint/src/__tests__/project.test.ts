import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  indentMemberBody,
  isDedentedBody,
  locateLine,
  MEMBERS_MARKER,
  projectQuintContainer,
  projectQuintMembers,
  QuintProjectionError,
  QuintSplitError,
  splitModuleBody,
  splitQuintSource,
  splitSymbols,
  type ProjectableSymbol,
  type QuintProjection,
} from "../project.js";

/** `models/` of the SACE repo: `SACE_MODELS_DIR`, else the first ancestor holding `models/commit.qnt`. */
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
const MODEL_FILES = fs
  .readdirSync(MODELS)
  .filter((f) => f.endsWith(".qnt"))
  .sort();

/** The local Quint CLI (`models/node_modules`), or null when it is not installed. */
/** `quint` CLI: `SACE_QUINT_BIN`, else the adapter's own install, else `models/`' install. */
function quintBin(): string | null {
  const env = process.env["SACE_QUINT_BIN"];
  if (env) return env;
  const adapterRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
  for (const bin of [
    path.join(adapterRoot, "node_modules", ".bin", "quint"),
    path.join(MODELS, "node_modules", ".bin", "quint"),
  ]) {
    if (fs.existsSync(bin)) return bin;
  }
  return null;
}

function quintParses(text: string): { ok: boolean; json: unknown; stderr: string } {
  const bin = quintBin();
  assert.ok(bin !== null);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "sace-quint-project-"));
  try {
    const file = path.join(dir, "m.qnt");
    const out = path.join(dir, "m.json");
    fs.writeFileSync(file, text);
    const r = spawnSync(bin, ["parse", file, "--out", out], { encoding: "utf8", timeout: 60_000 });
    const json: unknown = fs.existsSync(out) ? JSON.parse(fs.readFileSync(out, "utf8")) : null;
    return { ok: r.status === 0, json, stderr: `${r.stdout}${r.stderr}` };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

/** Every byte covered exactly once, entries contiguous, and each span holding its symbol's text. */
function assertMapExact(p: QuintProjection, symbols: ProjectableSymbol[]): void {
  const buf = Buffer.from(p.text, "utf8");
  let at = 0;
  for (const e of p.map) {
    assert.equal(e.start_byte, at, `${p.path}: map gap/overlap at byte ${at}`);
    assert.ok(e.end_byte > e.start_byte, `${p.path}: empty map entry at byte ${at}`);
    at = e.end_byte;
  }
  assert.equal(at, buf.length, `${p.path}: map does not cover the file`);
  const byId = new Map(symbols.map((s) => [s.symbol_id, s]));
  for (const e of p.map) {
    const span = buf.subarray(e.start_byte, e.end_byte).toString("utf8");
    if (e.symbol_id === null) {
      assert.match(span, /^\s+$/, "generated separators are whitespace only");
      continue;
    }
    const sv = byId.get(e.symbol_id);
    assert.ok(sv, `unknown symbol ${e.symbol_id}`);
    if (sv.kind === "module") {
      const { open, close } = splitModuleBody(sv.body);
      assert.ok(span === open || span === close, `${e.symbol_id}: ${JSON.stringify(span)}`);
    } else {
      assert.equal(span, isDedentedBody(sv.body) ? indentMemberBody(sv.body) : sv.body);
    }
  }
}

function sym(
  id: string,
  kind: string,
  rank: number,
  body: string,
  parent: string | null = null,
  container = "c1",
): ProjectableSymbol {
  return { symbol_id: id, alive: true, kind, container_id: container, parent_id: parent, order_rank: rank, body };
}

// ── Round-trip over the real models ───────────────────────────────────────────────────────────

test("every models/*.qnt splits and projects back byte-for-byte with an exact symbol map", () => {
  assert.ok(MODEL_FILES.length >= 18, `expected >= 18 models, found ${MODEL_FILES.length}`);
  let members = 0;
  let dedented = 0;
  for (const f of MODEL_FILES) {
    const src = fs.readFileSync(path.join(MODELS, f), "utf8");
    const split = splitQuintSource(src);
    assert.ok(split.modules.length > 0, f);
    const symbols = splitSymbols(split.modules, "c1");
    const p = projectQuintMembers(`models/${f}`, symbols);
    assert.equal(p.text, src, `${f}: projection differs from source`);
    assertMapExact(p, symbols);
    // Module boundaries: every module body keeps `module <Name> {` and the members marker.
    for (const m of split.modules) {
      assert.match(m.body, new RegExp(`(^|\\n)module ${m.name}\\s*\\{`), `${f}: ${m.name}`);
      assert.ok(m.body.includes(MEMBERS_MARKER));
      for (const mem of m.members) {
        members++;
        if (isDedentedBody(mem.body)) dedented++;
      }
    }
    // Determinism: input order of symbols does not matter.
    const shuffled = [...symbols].reverse();
    assert.equal(projectQuintMembers(`models/${f}`, shuffled).text, src);
  }
  assert.ok(members > 1000, `members: ${members}`);
  assert.ok(dedented / members > 0.9, `most members use the dedented form (${dedented}/${members})`);
});

test("split member spans are exact UTF-8 byte ranges of the source", () => {
  for (const f of ["gc.qnt", "commit.qnt", "polyglot.qnt"]) {
    const src = fs.readFileSync(path.join(MODELS, f), "utf8");
    const buf = Buffer.from(src, "utf8");
    for (const m of splitQuintSource(src).modules) {
      const open = buf.subarray(m.open_start_byte, m.open_end_byte).toString("utf8");
      const close = buf.subarray(m.close_start_byte, m.close_end_byte).toString("utf8");
      assert.equal(open + MEMBERS_MARKER + close, m.body);
      for (const mem of m.members) {
        const slice = buf.subarray(mem.start_byte, mem.end_byte).toString("utf8");
        assert.equal(isDedentedBody(mem.body) ? indentMemberBody(mem.body) : mem.body, slice);
        const declLine = src.split("\n")[mem.decl_line - 1] ?? "";
        assert.ok(declLine.includes(mem.kind === "pure_def" || mem.kind === "pure_val" ? "pure" : mem.kind === "instance" ? "import" : mem.kind), `${f}:${mem.decl_line} ${mem.kind}`);
      }
    }
  }
});

test("declaration boundaries agree with `quint parse` on every model", { skip: quintBin() === null }, async () => {
  const bin = quintBin() as string;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "sace-quint-oracle-"));
  try {
    await Promise.all(
      MODEL_FILES.map(async (f) => {
        const src = fs.readFileSync(path.join(MODELS, f), "utf8");
        const out = path.join(dir, `${f}.json`);
        const status = await new Promise<number | null>((resolve) => {
          const child = spawn(bin, ["parse", path.join(MODELS, f), "--out", out], { stdio: "ignore" });
          child.on("close", resolve);
          child.on("error", () => resolve(-1));
        });
        assert.equal(status, 0, `quint parse ${f}`);
        const q = JSON.parse(fs.readFileSync(out, "utf8")) as {
          modules: Array<{ name: string; declarations: Array<{ kind: string; name: string }> }>;
        };
        for (const m of splitQuintSource(src).modules) {
          const qm = q.modules.find((x) => x.name === m.name);
          assert.ok(qm, `${f}: module ${m.name}`);
          const imports = ["import", "export", "instance"];
          const mine = m.members.filter((x) => !imports.includes(x.kind)).map((x) => x.name);
          // Quint also lists sum-type constructors (`type T = A | B(int)`) as declarations.
          const theirs = qm.declarations.filter((d) => !imports.includes(d.kind)).map((d) => d.name);
          for (const n of mine) assert.ok(theirs.includes(n), `${f}: ${m.name}::${n} unknown to quint`);
          assert.equal(new Set(mine).size, mine.length, `${f}: ${m.name} duplicate members`);
          assert.equal(
            m.members.filter((x) => imports.includes(x.kind)).length,
            qm.declarations.filter((d) => imports.includes(d.kind)).length,
            `${f}: ${m.name} import/export/instance count`,
          );
        }
      }),
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// ── Structure ─────────────────────────────────────────────────────────────────────────────────

const SAMPLE = [
  "// -*- mode: Bluespec; -*-",
  "",
  "/// The bank.",
  "module bank {",
  "  import basics.* from \"./basics\"",
  "  export basics.*",
  "",
  "  const N: int",
  "  var balance: int // trailing note",
  "",
  "  // ── Section ──",
  "",
  "  /// Deposits money.",
  "  /// Never negative.",
  "  action deposit(x: int): bool = all {",
  "    x > 0,",
  "    balance' = balance + x,",
  "  }",
  "",
  "  pure def double(x: int): int =",
  "    val y = x + x",
  "    def helper(z) = z",
  "    helper(y)",
  "",
  "  run depositTest = deposit(1).then(deposit(2))",
  "}",
  "",
  "module real { import bank(N = 3).* }",
  "module named { import bank(N = 4) as B }",
  "",
  "",
].join("\n");

test("modules, imports/exports/instances, docs and declaration order are preserved", () => {
  const split = splitQuintSource(SAMPLE);
  assert.deepEqual(
    split.modules.map((m) => m.name),
    ["bank", "real", "named"],
  );
  const bank = split.modules[0];
  assert.ok(bank);
  assert.equal(bank.doc, "The bank.");
  assert.equal(bank.body, `// -*- mode: Bluespec; -*-\n\n/// The bank.\nmodule bank {\n${MEMBERS_MARKER}}\n`);
  assert.deepEqual(
    bank.members.map((m) => `${m.kind}:${m.name}`),
    [
      'import:import basics.* from "./basics"',
      "export:export basics.*",
      "const:N",
      "var:balance",
      "action:deposit",
      "pure_def:double",
      "run:depositTest",
    ],
  );
  const deposit = bank.members[4];
  assert.ok(deposit);
  assert.equal(deposit.doc, "Deposits money.\nNever negative.");
  assert.equal(
    deposit.body,
    "\n// ── Section ──\n\n/// Deposits money.\n/// Never negative.\naction deposit(x: int): bool = all {\n  x > 0,\n  balance' = balance + x,\n}",
  );
  assert.equal(bank.members[3]?.body, "var balance: int // trailing note");
  // Unbraced let bindings stay inside their declaration.
  assert.equal(bank.members[5]?.body, "\npure def double(x: int): int =\n  val y = x + x\n  def helper(z) = z\n  helper(y)");

  const real = split.modules[1];
  assert.ok(real);
  assert.equal(real.body, `\nmodule real {${MEMBERS_MARKER} }\n`);
  assert.deepEqual(real.members.map((m) => [m.kind, m.body]), [["instance", " import bank(N = 3).*"]]);
  const named = split.modules[2];
  assert.equal(named?.members[0]?.kind, "instance");
  assert.equal(named?.body, `module named {${MEMBERS_MARKER} }\n\n`, "the last module owns the file trailer");

  const symbols = splitSymbols(split.modules);
  assert.equal(projectQuintMembers("bank.qnt", symbols).text, SAMPLE);
});

test("create_symbol before/after lands between its neighbours, re-indented", () => {
  const symbols = splitSymbols(splitQuintSource(SAMPLE).modules);
  const bankId = symbols[0]?.symbol_id ?? "";
  const constN = symbols.find((s) => s.body === "\nconst N: int");
  const deposit = symbols.find((s) => s.kind === "action");
  assert.ok(constN && deposit);
  // `create_symbol(after: N)` gets a rank between N and its successor.
  symbols.push(sym("new.after", "const", constN.order_rank + 0.5, "const M: int", bankId));
  // `create_symbol(before: deposit)` with a multi-line body and a doc comment.
  symbols.push(
    sym(
      "new.before",
      "action",
      deposit.order_rank - 0.5,
      "\n/// Withdraws money.\naction withdraw(x: int): bool = all {\n  balance >= x,\n  balance' = balance - x,\n}",
      bankId,
    ),
  );
  const p = projectQuintMembers("bank.qnt", symbols);
  assertMapExact(p, symbols);
  assert.ok(p.text.includes("  const N: int\n  const M: int\n  var balance: int // trailing note\n"));
  assert.ok(
    p.text.includes(
      "  var balance: int // trailing note\n\n  /// Withdraws money.\n  action withdraw(x: int): bool = all {\n    balance >= x,\n    balance' = balance - x,\n  }\n\n  // ── Section ──",
    ),
    p.text,
  );
  // Diagnostics map back to the right line of the new symbol.
  const lines = p.text.split("\n");
  const withdrawLine = lines.findIndex((l) => l.includes("action withdraw")) + 1;
  assert.deepEqual(locateLine(p, withdrawLine), { symbol_id: "new.before", line: 3 });
  assert.deepEqual(locateLine(p, withdrawLine + 2), { symbol_id: "new.before", line: 5 });
  const depositLine = lines.findIndex((l) => l.includes("action deposit")) + 1;
  assert.deepEqual(locateLine(p, depositLine), { symbol_id: deposit.symbol_id, line: 6 });
  assert.deepEqual(locateLine(p, 4), { symbol_id: bankId, line: 4 }, "module header line");
  const closeLine = lines.indexOf("}") + 1;
  assert.deepEqual(locateLine(p, closeLine), { symbol_id: bankId, line: 5 }, "module closing brace");
  assert.deepEqual(locateLine(p, 10_000), { symbol_id: null, line: 0 });
});

test("agent-authored modules and members without layout are laid out canonically", () => {
  const all = [
    ...splitSymbols(splitQuintSource("module a {\n  val x = 1\n}\n").modules),
    sym("b", "module", 10, "/// Fresh.\nmodule b {\n}"),
    sym("b.1", "val", 11, "val y = a::x", "b"),
    sym("b.2", "def", 12, "def f(z) =\n  z + 1", "b"),
    sym("c", "module", 20, "module c {}"),
    sym("c.1", "import", 21, "import b.*", "c"),
  ];
  const p = projectQuintMembers("a.qnt", all);
  assert.equal(
    p.text,
    "module a {\n  val x = 1\n}\n\n/// Fresh.\nmodule b {\n  val y = a::x\n  def f(z) =\n    z + 1\n}\n\nmodule c {\n  import b.*\n}\n",
  );
  assertMapExact(p, all);
  // The extractor-style module body (members cut out, no marker) also projects canonically.
  assert.equal(
    projectQuintMembers("m.qnt", [sym("m", "module", 1, "module m {\n}"), sym("m.1", "const", 2, "const K: int", "m")]).text,
    "module m {\n  const K: int\n}\n",
  );
});

test("membership: parent_id wins, otherwise the closest preceding module", () => {
  const p = projectQuintMembers("x.qnt", [
    sym("a", "module", 1, "module a {\n}"),
    sym("b", "module", 5, "module b {\n}"),
    sym("orphan", "val", 6, "val o = 1"), // no parent: follows module b
    sym("early", "val", 2, "val e = 1"), // no parent: follows module a
    sym("pinned", "val", 7, "val p = 1", "a"), // explicit parent beats rank position
  ]);
  assert.equal(p.text, "module a {\n  val e = 1\n  val p = 1\n}\n\nmodule b {\n  val o = 1\n}\n");
  assert.throws(() => projectQuintMembers("y.qnt", [sym("v", "val", 1, "val v = 1")]), QuintProjectionError);
  assert.throws(() => projectQuintMembers("z.qnt", [sym("m", "module", 1, "module m")]), QuintProjectionError);
});

test("deleting or editing one member leaves every other byte untouched", () => {
  const src = fs.readFileSync(path.join(MODELS, "gc.qnt"), "utf8");
  const symbols = splitSymbols(splitQuintSource(src).modules);
  const target = symbols.find((s) => s.body.includes("action endTx("));
  assert.ok(target);
  const dead = symbols.map((s) => (s === target ? { ...s, alive: false } : s));
  const without = projectQuintMembers("gc.qnt", dead).text;
  assert.equal(without, src.replace(indentMemberBody(target.body), ""));
  const edited = symbols.map((s) => (s === target ? { ...s, body: s.body.replace("Set()", "Set( )") } : s));
  const p = projectQuintMembers("gc.qnt", edited);
  assert.equal(p.text, src.replace(indentMemberBody(target.body), indentMemberBody(target.body.replace("Set()", "Set( )"))));
  assertMapExact(p, edited);
});

test("projectQuintContainer projects only the container's live symbols", () => {
  const snapshot = {
    symbols: {
      m: sym("m", "module", 1, "module m {\n}", null, "c1"),
      x: sym("x", "val", 2, "val x = 1", "m", "c1"),
      y: { ...sym("y", "val", 3, "val y = 2", "m", "c1"), alive: false },
      o: sym("o", "module", 1, "module other {\n}", null, "c2"),
    },
    containers: { c1: { path_meta: "specs/m.qnt" }, c2: { path_meta: "specs/o.qnt" } },
  };
  const out = projectQuintContainer(snapshot, "c1");
  assert.deepEqual(Object.keys(out.files), ["specs/m.qnt"]);
  assert.equal(out.files["specs/m.qnt"], "module m {\n  val x = 1\n}\n");
  assert.deepEqual(out.maps["specs/m.qnt"], [
    { start_byte: 0, end_byte: 11, symbol_id: "m", line_offset: 1 },
    { start_byte: 11, end_byte: 23, symbol_id: "x", line_offset: 1 },
    { start_byte: 23, end_byte: 24, symbol_id: "m", line_offset: 2 },
    { start_byte: 24, end_byte: 25, symbol_id: null, line_offset: 0 },
  ]);
  assert.throws(() => projectQuintContainer(snapshot, "nope"), QuintProjectionError);
});

test("CRLF, tabs and odd indentation fall back to exact verbatim bodies", () => {
  const crlf = "module m {\r\n  const A: int\r\n\r\n  val b = A\r\n}\r\n";
  const tabs = "module t {\n\tconst A: int\n\tval b =\n\t\tA\n}\n";
  const deep = "module d {\n    const A: int\n  val b = A + 1 /* multi\nline */\n}\n";
  for (const src of [crlf, tabs, deep]) {
    const split = splitQuintSource(src);
    assert.equal(split.modules[0]?.members.length, 2, JSON.stringify(src));
    assert.equal(projectQuintMembers("m.qnt", splitSymbols(split.modules)).text, src);
  }
});

test("non-module text and unrepresentable layouts are rejected", () => {
  assert.throws(() => splitQuintSource("val x = 1\n"), QuintSplitError);
  assert.throws(() => splitQuintSource("module m {\n  val x = (1\n}\n"), QuintSplitError);
  assert.throws(() => splitQuintSource("// only a comment\n"), QuintSplitError);
  assert.throws(() => splitQuintSource(`module m {\n  // ${MEMBERS_MARKER}\n}\n`), QuintSplitError);
  // A declaration glued to `{` in column 0 has no lossless member form.
  assert.throws(() => splitQuintSource("module m {val x = 1}\n"), QuintSplitError);
  assert.deepEqual(splitQuintSource(""), { modules: [] });
});

test("edited projections stay valid Quint", { skip: quintBin() === null }, () => {
  const src = fs.readFileSync(path.join(MODELS, "gc.qnt"), "utf8");
  const symbols = splitSymbols(splitQuintSource(src).modules);
  const gcId = symbols[0]?.symbol_id ?? "";
  const init = symbols.find((s) => s.body.includes("action init"));
  assert.ok(init);
  symbols.push(sym("new.1", "pure_def", init.order_rank - 0.5, "\n/// Helper.\npure def twice(x: int): int =\n  x + x", gcId));
  symbols.push(sym("new.2", "module", 1e9, "module extra {\n}"));
  symbols.push(sym("new.3", "instance", 1e9 + 1, 'import gc(AGENTS = Set("A"), REFS = Set("main"), MAX_SNAPS = 2, BUG = "none").*', "new.2"));
  const p = projectQuintMembers("gc.qnt", symbols);
  const r = quintParses(p.text);
  assert.ok(r.ok, r.stderr);
  assert.deepEqual(
    splitQuintSource(p.text).modules.map((m) => m.name),
    ["gc", "real", "bugNoTxPin", "bugUnpinFirst", "bugDeleteRefWithOpenTx", "bugDeleteMain", "extra"],
  );
});
