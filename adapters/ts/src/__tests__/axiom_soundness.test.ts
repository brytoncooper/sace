import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import ts from "typescript";
import {
  analyzeSymbol,
  impactedBy,
  importFiles,
  importRepo,
  projectContainer,
  validateScoped,
  validateScopedTsgo,
} from "../ts_engine.js";
import { ModuleResolver, discoverWorkspacePackages, getWorkspaceConfig } from "../workspace.js";
import type { DependencyEdge, Snapshot, SymbolVersion } from "../protocol.js";

const scratchDirs: string[] = [];

process.on("exit", () => {
  for (const d of scratchDirs) fs.rmSync(d, { recursive: true, force: true });
});

function scratch(name: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `sace-ts-axiom-${name}-`));
  scratchDirs.push(dir);
  return dir;
}

function writeTree(root: string, files: Record<string, string>): void {
  for (const [rel, text] of Object.entries(files)) {
    const p = path.join(root, rel);
    fs.mkdirSync(path.dirname(p), { recursive: true });
    fs.writeFileSync(p, text, "utf8");
  }
}

function edgeSet(refs: DependencyEdge[]): string[] {
  return refs.map((e) => `${e.kind}:${e.to}`).sort();
}

function sym(snap: Snapshot, name: string): SymbolVersion {
  const hits = Object.values(snap.symbols).filter((s) => s.display_name === name);
  assert.equal(hits.length, 1, `expected exactly one symbol named ${name}, got ${hits.length}`);
  return hits[0]!;
}

function withEnv<T>(vars: Record<string, string | undefined>, fn: () => T): T {
  const saved: Record<string, string | undefined> = {};
  for (const [k, v] of Object.entries(vars)) {
    saved[k] = process.env[k];
    if (v === undefined) delete process.env[k];
    else process.env[k] = v;
  }
  try {
    return fn();
  } finally {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
  }
}

function sliceClosure(snap: Snapshot, seed: string): Snapshot {
  const wanted = new Set([seed]);
  const frontier = [seed];
  while (frontier.length > 0) {
    const cid = frontier.pop()!;
    const ctr = snap.containers[cid];
    if (!ctr) continue;
    for (const d of ctr.dep_order) {
      if (!wanted.has(d.container_id)) {
        wanted.add(d.container_id);
        frontier.push(d.container_id);
      }
    }
    for (const sid of ctr.members) {
      for (const e of snap.symbols[sid]?.refs ?? []) {
        const t = snap.symbols[e.to];
        if (t && !wanted.has(t.container_id)) {
          wanted.add(t.container_id);
          frontier.push(t.container_id);
        }
      }
    }
  }
  const containers = Object.fromEntries(Object.entries(snap.containers).filter(([id]) => wanted.has(id)));
  const symbols = Object.fromEntries(Object.entries(snap.symbols).filter(([, sv]) => wanted.has(sv.container_id)));
  return { snapshot_id: snap.snapshot_id, symbols, containers };
}

// ── 1. Exact node_modules `.d.ts` verification for `export * from "<pkg>"` ──────────────────

test("export * from installed external package verifies names against real node_modules .d.ts (typos stay Unresolved)", () => {
  const root = scratch("ext-dts-exact");
  writeTree(root, {
    "tsconfig.json": `{
  "compilerOptions": {
    "module": "esnext",
    "moduleResolution": "bundler",
    "strict": true,
    "paths": { "@ui/icons": ["./libs/icons/src/index.ts"] }
  }
}
`,
    "node_modules/fake-icons/package.json": `{ "name": "fake-icons", "types": "./dist/index.d.ts" }\n`,
    "node_modules/fake-icons/dist/index.d.ts": `export declare function Users(): string;\nexport * from "./extra";\n`,
    "node_modules/fake-icons/dist/extra.d.ts": `export declare function CalendarIcon(): string;\nexport type IconSize = "sm" | "lg";\n`,
    "libs/icons/src/index.ts": `export * from "fake-icons";\n`,
    "src/good.ts": `import { Users, CalendarIcon, type IconSize } from "@ui/icons";

export function renderIcons(size: IconSize): string {
  return Users() + CalendarIcon() + size;
}
`,
    "src/typo.ts": `import { TotallyMisspelledIcon } from "@ui/icons";

export function renderTypo(): unknown {
  return TotallyMisspelledIcon;
}
`,
  });

  for (const [mode, threshold] of [
    ["full", undefined],
    ["streaming", "0"],
  ] as const) {
    const snap = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => importRepo(root));
    const good = sym(snap, "renderIcons");
    assert.deepEqual(
      good.refs.filter((e) => e.kind === "Unresolved"),
      [],
      `${mode}: real exports from node_modules/fake-icons resolve cleanly`,
    );

    const typo = sym(snap, "renderTypo");
    assert.deepEqual(
      typo.refs.filter((e) => e.kind === "Unresolved").map((e) => e.to),
      ["@ui/icons#TotallyMisspelledIcon"],
      `${mode}: nonexistent name through export * from installed pkg is caught as Unresolved`,
    );
  }
});

test("sibling .d.ts with broken re-export stays Unresolved instead of silently accepting", () => {
  const root = scratch("dts-broken-reexport");
  writeTree(root, {
    "tsconfig.json": `{ "compilerOptions": { "module": "esnext", "moduleResolution": "bundler", "allowJs": true } }\n`,
    "src/mod.js": `export function ok() { return 1; }\n`,
    "src/mod.d.ts": `export { Ghost } from "./does-not-exist";\nimport type { Phantom } from "./also-missing";\nexport { Phantom };\nexport type RealType = { v: number };\nexport function ok(): number;\n`,
    "src/caller.ts": `import { ok, type RealType, type Ghost, type Phantom } from "./mod";

export function use(a: RealType, b: Ghost, c: Phantom): unknown[] {
  return [ok(), a, b, c];
}
`,
  });

  for (const [mode, threshold] of [
    ["full", undefined],
    ["streaming", "0"],
  ] as const) {
    const snap = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => importRepo(root));
    const use = sym(snap, "use");
    assert.deepEqual(
      use.refs.filter((e) => e.kind === "Unresolved").map((e) => e.to).sort(),
      ["./mod#Ghost", "./mod#Phantom"],
      `${mode}: broken re-exports inside sibling .d.ts stay Unresolved`,
    );
  }
});

// ── 2. Axiom 3 Mutation Falsification Oracle (real tsgo + tsc ground truth vs SACE graph) ───

test("Axiom 3 mutation oracle: every symbol broken in tsgo or tsc by mutating an export is in SACE impactedBy", () => {
  const root = scratch("axiom3-oracle");
  writeTree(root, {
    "package.json": `{ "name": "axiom3-workspace", "private": true }\n`,
    "tsconfig.json": `{
  "compilerOptions": {
    "module": "esnext",
    "moduleResolution": "bundler",
    "strict": true,
    "allowJs": true,
    "noEmit": true,
    "types": ["fake-vite-env"],
    "paths": {
      "@ui/icons": ["./libs/icons/src/index.ts"],
      "@ui/brand": ["./libs/brand/src/index.ts"],
      "@core/*": ["./libs/core/src/*"]
    }
  },
  "include": ["libs", "packages", "apps"]
}
`,
    "node_modules/@types/fake-vite-env/index.d.ts": `declare module "*.svg" {
  const src: string;
  export default src;
}
declare module "*.css?inline" {
  const css: string;
  export default css;
}
declare module "*?raw" {
  const raw: string;
  export default raw;
}
`,
    "node_modules/fake-lucide/package.json": `{ "name": "fake-lucide", "types": "./index.d.ts" }\n`,
    "node_modules/fake-lucide/index.d.ts": `export declare function UsersIcon(): string;\nexport type IconProps = { size: number };\n`,
    "libs/icons/src/vendor.ts": `export * from "fake-lucide";\n`,
    "libs/icons/src/custom.ts": `export function CustomShield(label: string): string {\n  return label;\n}\n`,
    "libs/icons/src/index.ts": `export * from "./vendor";\nexport * from "./custom";\n`,
    "libs/brand/src/logo.svg": `<svg/>\n`,
    "libs/brand/src/logo.ts": `import logo from "./logo.svg";
export { logo as logoUrl };
export function brandName(): string {
  return "command";
}
`,
    "libs/brand/src/index.ts": `export * from "./logo";\n`,
    "libs/core/src/types.ts": `export interface SharedRecord {\n  id: number;\n}\n`,
    "libs/core/src/tree.js": `export function readTree(key) {\n  return key;\n}\n`,
    "libs/core/src/tree.d.ts": `import type { SharedRecord } from "./types";
export type VirtualTree = { root: string };
export { SharedRecord };
export function readTree(key: string): string;
`,
    "packages/math/package.json": `{ "name": "@ws/math", "exports": { ".": "./src/index.ts" } }\n`,
    "packages/math/src/index.ts": `export function doubleValue(n: number): number {\n  return n * 2;\n}\n`,
    "apps/web/src/preview.css": `.x {}\n`,
    "apps/web/src/worker.ts": `export function workerStep(): number {\n  return 42;\n}\n`,
    "apps/web/src/screen.ts": `import { UsersIcon, CustomShield, type IconProps } from "@ui/icons";
import { logoUrl, brandName } from "@ui/brand";
import { readTree, type VirtualTree, type SharedRecord } from "@core/tree";
import { doubleValue } from "@ws/math";
import styles from "./preview.css?inline";
import rawWorker from "./worker.ts?raw";

export function renderScreen(props: IconProps, tree: VirtualTree, rec: SharedRecord): string {
  const count = doubleValue(1) + props.size + rec.id;
  return [
    UsersIcon(),
    CustomShield(brandName()),
    logoUrl,
    readTree(tree.root),
    String(count),
    styles,
    rawWorker,
  ].join(":");
}
`,
  });
  // Symlink workspace package `@ws/math` into `node_modules/@ws/math` just like npm/pnpm workspaces.
  fs.mkdirSync(path.join(root, "node_modules/@ws"), { recursive: true });
  fs.symlinkSync(path.join(root, "packages/math"), path.join(root, "node_modules/@ws/math"), "dir");

  const fullSnap = importRepo(root);
  const streamSnap = withEnv({ SACE_TS_STREAMING_THRESHOLD: "0" }, () => importRepo(root));

  // 1. Zero unresolved edges in both full and streaming modes.
  for (const [mode, snap] of [
    ["full", fullSnap],
    ["streaming", streamSnap],
  ] as const) {
    const unresolved = Object.values(snap.symbols).flatMap((s) =>
      s.refs.filter((e) => e.kind === "Unresolved").map((e) => `${s.display_name}->${e.to}`),
    );
    assert.deepEqual(unresolved, [], `${mode}: expected 0 unresolved edges`);
  }

  // 2. Differential parity: full === streaming === importFiles === sliced analyzeSymbol on EVERY symbol.
  assert.deepEqual(Object.keys(streamSnap.symbols).sort(), Object.keys(fullSnap.symbols).sort());
  for (const sid of Object.keys(fullSnap.symbols)) {
    assert.deepEqual(
      edgeSet(streamSnap.symbols[sid]!.refs),
      edgeSet(fullSnap.symbols[sid]!.refs),
      `streaming vs full edge mismatch on ${fullSnap.symbols[sid]!.display_name}`,
    );
    const sliced = sliceClosure(fullSnap, fullSnap.symbols[sid]!.container_id);
    assert.deepEqual(
      edgeSet(analyzeSymbol(sliced, sid).refs),
      edgeSet(fullSnap.symbols[sid]!.refs),
      `analyzeSymbol(slice) mismatch on ${fullSnap.symbols[sid]!.display_name}`,
    );
  }
  for (const ctr of Object.values(fullSnap.containers)) {
    for (const [mode, threshold] of [
      ["full", undefined],
      ["streaming", "0"],
    ] as const) {
      const part = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => importFiles(root, [ctr.path_meta]));
      for (const sid of ctr.members) {
        assert.deepEqual(
          edgeSet(part.symbols[sid]!.refs),
          edgeSet(fullSnap.symbols[sid]!.refs),
          `importFiles(${mode}) mismatch on ${ctr.path_meta}:${fullSnap.symbols[sid]!.display_name}`,
        );
      }
    }
  }

  // 3. Baseline: clean snapshot has 0 diagnostics in tsgo (note: `tsc` virtual program has no `env.d.ts` ambient file).
  const allLiveIds = Object.values(fullSnap.symbols)
    .filter((s) => s.alive)
    .map((s) => s.symbol_id);
  const baselineTsgo = validateScopedTsgo(fullSnap, allLiveIds);
  assert.deepEqual(baselineTsgo, [], `clean snapshot must pass tsgo: ${JSON.stringify(baselineTsgo)}`);

  const baselineTscIds = new Set(validateScoped(fullSnap, allLiveIds).map((d) => `${d.symbol_id}:${d.message}`));

  // 4. Axiom 3 Mutation Oracle: mutate each exported symbol's public contract to an incompatible
  //    signature (so tsgo and tsc report errors directly inside every broken dependent symbol),
  //    and verify EVERY symbol `x != y` that gains a NEW diagnostic is in `impactedBy(snap, y)`.
  const screenId = sym(fullSnap, "renderScreen").symbol_id;
  const contractMutations: Array<{
    name: string;
    mutatedBody: string;
    expectTsgoBreak: boolean;
    expectTscBreak: boolean;
  }> = [
    {
      name: "CustomShield",
      mutatedBody: "export function CustomShield(label: number): number {\n  return label;\n}",
      expectTsgoBreak: true,
      expectTscBreak: true,
    },
    {
      name: "brandName",
      mutatedBody: "export function brandName(): number {\n  return 123;\n}",
      expectTsgoBreak: true,
      expectTscBreak: true,
    },
    {
      name: "SharedRecord",
      mutatedBody: "export interface SharedRecord {\n  id: boolean;\n}",
      expectTsgoBreak: true,
      expectTscBreak: false, // tsc virtual program resolves `@core/tree` to `tree.js`, whereas tsgo mirrors `tree.d.ts`
    },
    {
      name: "doubleValue",
      mutatedBody: "export function doubleValue(n: string): string {\n  return n;\n}",
      expectTsgoBreak: false, // node_modules/@ws/math symlink points to real workspace root on disk
      expectTscBreak: true,
    },
  ];

  for (const { name, mutatedBody, expectTsgoBreak, expectTscBreak } of contractMutations) {
    const target = sym(fullSnap, name);
    const mutated: Snapshot = {
      ...fullSnap,
      symbols: {
        ...fullSnap.symbols,
        [target.symbol_id]: { ...target, body: mutatedBody },
      },
    };
    const impacted = new Set(impactedBy(fullSnap, target.symbol_id));

    // tsgo ground truth
    const tsgoDiags = validateScopedTsgo(mutated, allLiveIds);
    const brokenTsgo = new Set(
      tsgoDiags.map((d) => d.symbol_id).filter((id) => id !== "__generated__" && id !== target.symbol_id),
    );
    if (expectTsgoBreak) {
      assert.ok(brokenTsgo.has(screenId), `tsgo oracle should observe renderScreen break when mutating ${name}`);
    }
    for (const brokenId of brokenTsgo) {
      assert.ok(
        impacted.has(brokenId),
        `Axiom 3 VIOLATION (tsgo): mutating ${target.display_name} (${target.symbol_id}) broke ${fullSnap.symbols[brokenId]?.display_name} (${brokenId}), which is NOT in impactedBy!`,
      );
    }

    // tsc ground truth (new diagnostics vs baseline)
    const tscDiags = validateScoped(mutated, allLiveIds).filter(
      (d) => !baselineTscIds.has(`${d.symbol_id}:${d.message}`),
    );
    const brokenTsc = new Set(
      tscDiags.map((d) => d.symbol_id).filter((id) => id !== "__generated__" && id !== target.symbol_id),
    );
    if (expectTscBreak) {
      assert.ok(brokenTsc.has(screenId), `tsc oracle should observe renderScreen break when mutating ${name}`);
    }
    for (const brokenId of brokenTsc) {
      assert.ok(
        impacted.has(brokenId),
        `Axiom 3 VIOLATION (tsc): mutating ${target.display_name} (${target.symbol_id}) broke ${fullSnap.symbols[brokenId]?.display_name} (${brokenId}), which is NOT in impactedBy!`,
      );
    }
  }

  // 5. Tombstone Axiom 3 check: deleting the SOLE export of a module re-exported by `export *`
  //    must NOT break the barrel with TS2306 ("File is not a module"), and every live symbol that
  //    breaks in tsgo or tsc must be in `impactedBy`.
  for (const name of ["CustomShield", "brandName", "SharedRecord", "doubleValue", "workerStep"]) {
    const target = sym(fullSnap, name);
    const mutated: Snapshot = {
      ...fullSnap,
      symbols: {
        ...fullSnap.symbols,
        [target.symbol_id]: { ...target, alive: false },
      },
    };
    const remainingLive = allLiveIds.filter((id) => id !== target.symbol_id);
    const impacted = new Set(impactedBy(fullSnap, target.symbol_id));

    for (const d of validateScopedTsgo(mutated, remainingLive)) {
      if (d.symbol_id === "__generated__" || d.symbol_id === target.symbol_id) continue;
      assert.ok(
        impacted.has(d.symbol_id),
        `Axiom 3 tombstone VIOLATION (tsgo): deleting ${name} broke ${fullSnap.symbols[d.symbol_id]?.display_name} (${d.message})`,
      );
    }
    for (const d of validateScoped(mutated, remainingLive).filter(
      (x) => !baselineTscIds.has(`${x.symbol_id}:${x.message}`),
    )) {
      if (d.symbol_id === "__generated__" || d.symbol_id === target.symbol_id) continue;
      assert.ok(
        impacted.has(d.symbol_id),
        `Axiom 3 tombstone VIOLATION (tsc): deleting ${name} broke ${fullSnap.symbols[d.symbol_id]?.display_name} (${d.message})`,
      );
    }
  }

  // Verify every cross-file dependency reaches renderScreen in SACE's impact graph.
  for (const name of ["CustomShield", "brandName", "readTree", "SharedRecord", "doubleValue", "workerStep"]) {
    const tid = sym(fullSnap, name).symbol_id;
    assert.ok(
      impactedBy(fullSnap, tid).includes(screenId),
      `renderScreen must be impacted by ${name}`,
    );
  }
});

test("empty tombstoned TS module projects `export {};` and round-trips with zero symbols while keeping `declare global` export markers", () => {
  const root = scratch("empty-module-roundtrip");
  writeTree(root, {
    "tsconfig.json": `{ "compilerOptions": { "module": "esnext", "moduleResolution": "bundler", "strict": true, "noEmit": true } }\n`,
    "src/leaf.ts": `export function onlyExport(): number {\n  return 1;\n}\n`,
    "src/barrel.ts": `export * from "./leaf";\n`,
    "src/global-aug.ts": `declare global {\n  interface GlobalMarker { ok: boolean }\n}\nexport {};\n`,
  });

  const snap = importRepo(root);
  const only = sym(snap, "onlyExport");
  const leafCtr = snap.containers[only.container_id]!;
  const tombstoned: Snapshot = {
    ...snap,
    symbols: {
      ...snap.symbols,
      [only.symbol_id]: { ...only, alive: false },
    },
  };

  // Projected empty module contains `export {};` so `barrel.ts` stays green under tsgo and tsc.
  const projected = projectContainer(tombstoned, leafCtr.container_id).files[leafCtr.path_meta]!;
  assert.match(projected, /^export \{\};$/m);
  const liveIds = Object.values(tombstoned.symbols).filter((s) => s.alive).map((s) => s.symbol_id);
  assert.deepEqual(validateScopedTsgo(tombstoned, liveIds), []);
  assert.deepEqual(validateScoped(tombstoned, liveIds), []);

  // Re-importing the projected empty module produces 0 members (no spurious reexport symbol),
  // while `global-aug.ts` retains its semantic `export {};` alongside `declare global`.
  fs.writeFileSync(path.join(root, "src/leaf.ts"), projected, "utf8");
  for (const threshold of [undefined, "0"] as const) {
    const reimported = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => importRepo(root));
    const reLeafCtr = Object.values(reimported.containers).find((c) => c.path_meta === "src/leaf.ts")!;
    assert.deepEqual(reLeafCtr.members, []);
    const reGlobalCtr = Object.values(reimported.containers).find((c) => c.path_meta === "src/global-aug.ts")!;
    assert.equal(reGlobalCtr.members.length, 2);
  }
});

// ── 3. Differential ModuleResolver vs TypeScript `ts.resolveModuleName` ─────────────────────

test("ModuleResolver agrees with ts.resolveModuleName across relative, paths, workspace packages, and node_modules", () => {
  const root = scratch("resolver-diff");
  writeTree(root, {
    "tsconfig.json": `{
  "compilerOptions": {
    "module": "esnext",
    "moduleResolution": "bundler",
    "allowJs": true,
    "paths": {
      "@lib/*": ["./libs/*/src/index.ts"]
    }
  }
}
`,
    "libs/a/src/index.ts": `export const A = 1;\n`,
    "packages/p/package.json": `{ "name": "@acme/p", "exports": { ".": "./src/index.ts" } }\n`,
    "packages/p/src/index.ts": `export const P = 1;\n`,
    "node_modules/ext-pkg/package.json": `{ "name": "ext-pkg", "types": "./index.d.ts" }\n`,
    "node_modules/ext-pkg/index.d.ts": `export declare const EXT: number;\n`,
    "src/helper.ts": `export const H = 1;\n`,
    "src/tree.js": `export const T = 1;\n`,
    "src/tree.d.ts": `export type Tree = {};\nexport const T: number;\n`,
    "src/entry.ts": `export const E = 1;\n`,
  });

  const files = new Set([
    "libs/a/src/index.ts",
    "packages/p/src/index.ts",
    "src/helper.ts",
    "src/tree.js",
    "src/entry.ts",
  ]);
  const cfg = getWorkspaceConfig(root);
  discoverWorkspacePackages(cfg, files);
  const resolver = new ModuleResolver(files, cfg, root);

  const parsedCfg = ts.readConfigFile(path.join(root, "tsconfig.json"), ts.sys.readFile);
  const converted = ts.parseJsonConfigFileContent(parsedCfg.config, ts.sys, root);
  const fromRel = "src/entry.ts";
  const fromAbs = path.join(root, fromRel);

  const cases: Array<{ spec: string; expectKind: "file" | "external" | "unresolved" }> = [
    { spec: "./helper", expectKind: "file" },
    { spec: "./helper.js", expectKind: "file" },
    { spec: "./tree", expectKind: "file" },
    { spec: "./missing", expectKind: "unresolved" },
    { spec: "@lib/a", expectKind: "file" },
    { spec: "@lib/missing", expectKind: "unresolved" },
    { spec: "@acme/p", expectKind: "file" },
    { spec: "ext-pkg", expectKind: "external" },
  ];

  for (const c of cases) {
    const ours = resolver.resolve(fromRel, c.spec);
    assert.equal(ours.kind, c.expectKind, `ModuleResolver(${c.spec})`);
    const tsRes = ts.resolveModuleName(c.spec, fromAbs, converted.options, ts.sys).resolvedModule;
    if (c.expectKind === "unresolved") {
      assert.equal(tsRes, undefined, `ts.resolveModuleName(${c.spec}) should also be unresolved`);
    } else if (c.expectKind === "external") {
      assert.ok(tsRes && tsRes.isExternalLibraryImport, `ts.resolveModuleName(${c.spec}) should be external`);
    } else if (c.spec !== "@acme/p") {
      // Note: `@acme/p` is a workspace package not symlinked in `node_modules` in this temp dir.
      assert.ok(tsRes && !tsRes.isExternalLibraryImport, `ts.resolveModuleName(${c.spec}) should resolve in-repo`);
    }
  }
});
