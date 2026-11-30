import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { analyzeSymbol, importRepo, parseSymbol, projectContainer } from "../ts_engine.js";
import { renameSymbolBody } from "../rename.js";
import type { Snapshot, SymbolVersion } from "../protocol.js";

// Issue #78: TypeScript overload groups, legal declaration merging, and `rootDirs` route types.

const scratchDirs78: string[] = [];

process.on("exit", () => {
  for (const d of scratchDirs78) fs.rmSync(d, { recursive: true, force: true });
});

function tree78(name: string, files: Record<string, string>): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `sace-ts-78-${name}-`));
  scratchDirs78.push(dir);
  for (const [rel, text] of Object.entries(files)) {
    const p = path.join(dir, rel);
    fs.mkdirSync(path.dirname(p), { recursive: true });
    fs.writeFileSync(p, text, "utf8");
  }
  return dir;
}

/** Import in full-checker mode and in streaming mode (threshold 0). */
function importBothModes78(dir: string): Array<[string, Snapshot]> {
  const saved = process.env["SACE_TS_STREAMING_THRESHOLD"];
  try {
    delete process.env["SACE_TS_STREAMING_THRESHOLD"];
    const full = importRepo(dir);
    process.env["SACE_TS_STREAMING_THRESHOLD"] = "0";
    const streaming = importRepo(dir);
    return [
      ["full", full],
      ["streaming", streaming],
    ];
  } finally {
    if (saved === undefined) delete process.env["SACE_TS_STREAMING_THRESHOLD"];
    else process.env["SACE_TS_STREAMING_THRESHOLD"] = saved;
  }
}

function ctrIdOf78(snap: Snapshot, rel: string): string {
  const c = Object.values(snap.containers).find((x) => x.path_meta === rel);
  assert.ok(c, `container ${rel} missing`);
  return c.container_id;
}

function membersOf78(snap: Snapshot, rel: string): SymbolVersion[] {
  const id = ctrIdOf78(snap, rel);
  return Object.values(snap.symbols)
    .filter((s) => s.alive && s.container_id === id)
    .sort((a, b) => a.order_rank - b.order_rank);
}

function named78(snap: Snapshot, rel: string, name: string): SymbolVersion {
  const hits = membersOf78(snap, rel).filter((s) => s.display_name === name);
  assert.equal(hits.length, 1, `expected one ${name} in ${rel}, got ${hits.length}`);
  return hits[0]!;
}

function lineOf78(sv: SymbolVersion): number | undefined {
  return (sv as SymbolVersion & { source_line?: number }).source_line;
}

/** Scope keys `(container, namespace, display_name)` that more than one live symbol shares. */
function scopeCollisions78(snap: Snapshot): string[] {
  const seen = new Map<string, number>();
  for (const s of Object.values(snap.symbols)) {
    if (!s.alive) continue;
    const k = `${s.container_id}|${s.namespace}|${s.display_name}`;
    seen.set(k, (seen.get(k) ?? 0) + 1);
  }
  return [...seen].filter(([, n]) => n > 1).map(([k]) => k);
}

const OVERLOADS_TS = `import { scale } from "./scale";

/** Retry delay in ms (or a label). */
export function retryDelayMs(attempt: number): number;
// string attempts are labels
export function retryDelayMs(attempt: string): string;
export function retryDelayMs(attempt: number | string): number | string {
  return typeof attempt === "number" ? scale(attempt) : attempt;
}

export declare function ambient(a: number): void;
export declare function ambient(a: string): void;

export default function pick(a: number): number;
export default function pick(a: string): string;
export default function pick(a: number | string): number | string {
  return a;
}

export class Clock {
  tick(n: number): number;
  tick(n: string): string;
  tick(n: number | string): number | string {
    return n;
  }
  constructor(a: number);
  constructor(a: string);
  constructor(public a: number | string) {}
}
`;

const OVERLOAD_FILES: Record<string, string> = {
  "tsconfig.json": JSON.stringify({ compilerOptions: { strict: true, module: "esnext", moduleResolution: "bundler" } }),
  "src/scale.ts": "export function scale(n: number): number {\n  return n * 2;\n}\n",
  "src/retry.ts": OVERLOADS_TS,
  "src/use.ts": `import { retryDelayMs } from "./retry";\nexport function go(): number {\n  return retryDelayMs(1);\n}\n`,
};

test("issue #78: overload signatures + implementation are ONE symbol with exact text, first line and every signature (full + streaming)", () => {
  const dir = tree78("overloads", OVERLOAD_FILES);
  for (const [mode, snap] of importBothModes78(dir)) {
    assert.deepEqual(scopeCollisions78(snap), [], mode);
    const retry = named78(snap, "src/retry.ts", "retryDelayMs");
    const start = OVERLOADS_TS.indexOf("/** Retry delay");
    const end = OVERLOADS_TS.indexOf("\n\nexport declare");
    assert.equal(retry.body, OVERLOADS_TS.slice(start, end), mode);
    assert.equal(lineOf78(retry), 4, mode);
    assert.equal(retry.kind, "function", mode);
    assert.equal(retry.visibility, "exported", mode);
    assert.equal(retry.doc, "Retry delay in ms (or a label).", mode);
    for (const sig of ["attempt: number", "attempt: string"]) {
      assert.ok(retry.contract.surface.includes(sig), `${mode}: ${retry.contract.surface}`);
    }
    // The implementation's call is the group's edge.
    const scale = named78(snap, "src/scale.ts", "scale");
    assert.ok(retry.refs.some((e) => e.to === scale.symbol_id && e.kind === "Calls"), `${mode}: ${JSON.stringify(retry.refs)}`);
    // Callers get exactly one edge to the group.
    const go = named78(snap, "src/use.ts", "go");
    assert.deepEqual(
      go.refs.filter((e) => e.kind === "Calls").map((e) => e.to),
      [retry.symbol_id],
      mode,
    );
    // `declare` overload runs and `export default` overloads group too.
    assert.ok(named78(snap, "src/retry.ts", "ambient").body.includes("ambient(a: string)"), mode);
    const pick = named78(snap, "src/retry.ts", "pick");
    assert.equal(lineOf78(pick), 14, mode);
    assert.ok(pick.body.startsWith("export default function pick(a: number): number;\n"), mode);
    // Overloaded methods / constructors stay inside their class symbol.
    assert.equal(membersOf78(snap, "src/retry.ts").filter((s) => s.display_name === "Clock").length, 1, mode);
    assert.equal(membersOf78(snap, "src/retry.ts").length, 4, mode);
  }
});

test("issue #78: a grouped overload symbol round-trips through project -> re-import with zero drift, and parse / analyze / rename see one declaration", () => {
  const dir = tree78("overload-roundtrip", OVERLOAD_FILES);
  const snap = importRepo(dir);
  const ctr = ctrIdOf78(snap, "src/retry.ts");
  const projected = projectContainer(snap, ctr);
  const text = projected.files["src/retry.ts"];
  assert.ok(text, "projected src/retry.ts");
  const retry = named78(snap, "src/retry.ts", "retryDelayMs");
  const span = projected.maps["src/retry.ts"]!.find((m) => m.symbol_id === retry.symbol_id);
  assert.ok(span, "map entry for the grouped symbol");
  assert.equal(Buffer.from(text).subarray(span.start_byte, span.end_byte).toString("utf8"), `${retry.body}\n\n`);

  const again = tree78("overload-roundtrip-2", { ...OVERLOAD_FILES, "src/retry.ts": text });
  const re = importRepo(again);
  const before = membersOf78(snap, "src/retry.ts").map((s) => [s.symbol_id, s.display_name, s.body, s.contract.surface]);
  const after = membersOf78(re, "src/retry.ts").map((s) => [s.symbol_id, s.display_name, s.body, s.contract.surface]);
  assert.deepEqual(after, before);

  const parsed = parseSymbol(retry.body);
  assert.equal(parsed.ok, true, JSON.stringify(parsed));
  assert.equal(parsed.display_name, "retryDelayMs");

  const analysis = analyzeSymbol(snap, retry.symbol_id);
  assert.deepEqual(
    analysis.refs.map((e) => `${e.kind}:${e.to}`).sort(),
    retry.refs.map((e) => `${e.kind}:${e.to}`).sort(),
  );
  assert.equal(analysis.contract.contract_hash, retry.contract.contract_hash);

  const renamed = renameSymbolBody(retry.body, "retryDelayMs", "backoffMs", true);
  assert.equal(renamed.replacements, 3);
  assert.ok(!renamed.body.includes("retryDelayMs"));
});

test("issue #78: legal declaration merging never yields colliding scope keys, and every merged declaration stays reachable", () => {
  const files: Record<string, string> = {
    "tsconfig.json": JSON.stringify({ compilerOptions: { strict: true, module: "esnext", moduleResolution: "bundler" } }),
    "src/merge.ts": [
      "export interface Foo { a: number }",
      "export const between = 1;",
      "export interface Foo { b: string }",
      "export function Foo2(): number { return Foo2.v; }",
      "export namespace Foo2 { export const v = 1; }",
      "export const Cfg = 1;",
      "export type Cfg = number;",
      "export enum E { A }",
      "export enum E { B = 2 }",
      "export class Box { x = 1 }",
      "export interface Box { y: number }",
      "",
    ].join("\n"),
    "src/use.ts": 'import type { Foo, Cfg } from "./merge";\nexport function read(f: Foo, c: Cfg): number { return f.a + f.b.length + c; }\n',
  };
  const dir = tree78("decl-merge", files);
  for (const [mode, snap] of importBothModes78(dir)) {
    assert.deepEqual(scopeCollisions78(snap), [], mode);
    const foo = named78(snap, "src/merge.ts", "Foo");
    const foo1 = named78(snap, "src/merge.ts", "Foo#1");
    assert.equal(foo1.body, "export interface Foo { b: string }", mode);
    named78(snap, "src/merge.ts", "E#1");
    const read = named78(snap, "src/use.ts", "read");
    const typeRefs = read.refs.filter((e) => e.kind === "TypeRef").map((e) => e.to);
    for (const id of [foo.symbol_id, foo1.symbol_id]) assert.ok(typeRefs.includes(id), `${mode}: ${JSON.stringify(read.refs)}`);
    // Projection imports the binding name once, never the `#N` display name.
    const text = projectContainer(snap, ctrIdOf78(snap, "src/use.ts")).files["src/use.ts"] ?? "";
    assert.ok(!text.includes("Foo#1"), text);
    assert.match(text, /import type \{[^}]*\bFoo\b[^}]*\} from "\.\/merge"|import type \{ Cfg, Foo \} from "\.\/merge"/, text);
  }
});

test("issue #78: `import type { Route } from \"./+types/x\"` resolves through tsconfig rootDirs (typegen present or not yet generated) instead of an Unresolved edge", () => {
  const route =
    'import type { Route } from "./+types/home";\nimport { helper } from "./missing";\nexport function loader({ params }: Route.LoaderArgs) {\n  return helper(params);\n}\n';
  const withRootDirs = {
    "tsconfig.json": JSON.stringify({ compilerOptions: { strict: true, module: "esnext", moduleResolution: "bundler", rootDirs: [".", "./.react-router/types"] } }),
    "app/routes/home.tsx": route,
  };
  const unresolved = (snap: Snapshot): string[] =>
    named78(snap, "app/routes/home.tsx", "loader")
      .refs.filter((e) => e.kind === "Unresolved")
      .map((e) => e.to)
      .sort();

  // Typegen not run yet: the `.react-router/types` root dir does not exist. A genuinely missing
  // non-typegen module (`./missing`) is still `Unresolved` even with rootDirs configured.
  for (const [mode, snap] of importBothModes78(tree78("route-nogen", withRootDirs))) {
    assert.deepEqual(unresolved(snap), ["./missing#helper"], mode);
  }
  // Typegen output on disk.
  const generated = {
    ...withRootDirs,
    ".react-router/types/app/routes/+types/home.ts": "export namespace Route {\n  export type LoaderArgs = { params: Record<string, string> };\n}\n",
  };
  for (const [mode, snap] of importBothModes78(tree78("route-gen", generated))) {
    assert.deepEqual(unresolved(snap), ["./missing#helper"], mode);
  }
  // Control: without rootDirs the missing module is still reported.
  const noRootDirs = { ...withRootDirs, "tsconfig.json": JSON.stringify({ compilerOptions: { strict: true } }) };
  for (const [mode, snap] of importBothModes78(tree78("route-control", noRootDirs))) {
    assert.deepEqual(unresolved(snap), ["./+types/home#Route", "./missing#helper"], mode);
  }
});

