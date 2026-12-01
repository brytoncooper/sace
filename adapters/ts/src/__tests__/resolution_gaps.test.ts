import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { analyzeSymbol, importFiles, importRepo, projectContainer } from "../ts_engine.js";
import { ExportGraph } from "../workspace.js";
import type { DependencyEdge, Snapshot, SymbolVersion } from "../protocol.js";
import type { ModuleExports } from "../workspace.js";

const scratchDirs: string[] = [];

process.on("exit", () => {
  for (const d of scratchDirs) fs.rmSync(d, { recursive: true, force: true });
});

function scratch(name: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `sace-ts-res-${name}-`));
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

function sym(snap: Snapshot, name: string): SymbolVersion {
  const hits = Object.values(snap.symbols).filter((s) => s.display_name === name);
  assert.equal(hits.length, 1, `expected exactly one symbol named ${name}, got ${hits.length}`);
  return hits[0]!;
}

function ctrByPath(snap: Snapshot, rel: string) {
  const c = Object.values(snap.containers).find((x) => x.path_meta === rel);
  assert.ok(c, `container ${rel} missing`);
  return c;
}

function edgeSet(refs: DependencyEdge[]): string[] {
  return refs.map((e) => `${e.kind}:${e.to}`).sort();
}

function unresolvedTargets(snap: Snapshot): string[] {
  const out: string[] = [];
  for (const s of Object.values(snap.symbols)) {
    for (const e of s.refs) {
      if (e.kind === "Unresolved") out.push(e.to);
    }
  }
  return out.sort();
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

// ── 1. External-package barrel re-exports ───────────────────────────────────────────────────

test("external-package barrel re-exports (star, named, namespace, local value/type) resolve without unresolved edges", () => {
  const root = scratch("ext-barrel");
  writeTree(root, {
    "tsconfig.json": `{
  "compilerOptions": {
    "module": "esnext",
    "moduleResolution": "bundler",
    "strict": true,
    "baseUrl": ".",
    "paths": {
      "@ui/icons": ["libs/icons/src/index.ts"],
      "@ui/overlays": ["libs/overlays/src/index.ts"],
      "@ui/elements": ["libs/elements/src/index.ts"]
    }
  }
}
`,
    // `export * from "<pkg>"` + local sibling star in a barrel (external star listed first).
    "libs/icons/src/vendor.ts": `export * from "lucide-react";\nexport * as lucideNs from "lucide-react";\n`,
    "libs/icons/src/custom.ts": `export function CustomBadge(): string {\n  return "badge";\n}\n`,
    "libs/icons/src/index.ts": `export * from "./vendor";\nexport * from "./custom";\n`,
    // Local re-export of an imported external value alongside a local symbol (`sonner.tsx` pattern).
    "libs/overlays/src/sonner.ts": `import { toast } from "sonner";\nexport function Toaster(): string {\n  return "toaster";\n}\nexport { toast };\n`,
    // Named re-export directly from an external package (`pdfjs-viewer.ts` pattern).
    "libs/overlays/src/pdfjs-viewer.ts": `export { EventBus, PDFViewer } from "pdfjs-dist/legacy/web/pdf_viewer.mjs";\n`,
    "libs/overlays/src/index.ts": `export * from "./sonner";\nexport * from "./pdfjs-viewer";\n`,
    // Type-only re-export of an imported external type (`calendar.tsx` pattern).
    "libs/elements/src/calendar.ts": `import { type DateRange } from "@daypicker/react";\nexport type { DateRange };\nexport function Calendar(): string {\n  return "cal";\n}\n`,
    "libs/elements/src/index.ts": `export * from "./calendar";\n`,
    // Valid caller hitting every external re-export pattern + real local symbols.
    "apps/web/src/page.ts": `import { Users, lucideNs, CustomBadge } from "@ui/icons";
import { Toaster, toast, EventBus, PDFViewer } from "@ui/overlays";
import { Calendar, type DateRange } from "@ui/elements";

export function renderPage(range: DateRange): unknown[] {
  return [Users, lucideNs, CustomBadge(), Toaster(), toast, EventBus, PDFViewer, Calendar(), range];
}
`,
    // Negative cases: `export *` must never satisfy `default`, and an unexported name from a
    // barrel without an external star must remain `Unresolved`.
    "apps/web/src/broken.ts": `import defaultIcon from "@ui/icons";
import { notExportedAtAll } from "@ui/overlays";

export function brokenCalls(): unknown[] {
  return [defaultIcon, notExportedAtAll];
}
`,
  });

  for (const [mode, threshold] of [
    ["full", undefined],
    ["streaming", "0"],
  ] as const) {
    const snap = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => importRepo(root));
    const page = sym(snap, "renderPage");
    const customBadge = sym(snap, "CustomBadge");
    const toaster = sym(snap, "Toaster");
    const calendar = sym(snap, "Calendar");

    // Zero unresolved edges on the valid caller.
    const pageUnresolved = page.refs.filter((e) => e.kind === "Unresolved");
    assert.deepEqual(pageUnresolved, [], `${mode}: unexpected unresolved edges on renderPage`);

    // Real local symbols behind barrels that also contain `export * from "lucide-react"` keep their edges.
    const edges = edgeSet(page.refs);
    assert.ok(edges.includes(`Calls:${customBadge.symbol_id}`), `${mode}: CustomBadge edge lost: ${edges}`);
    assert.ok(edges.includes(`Calls:${toaster.symbol_id}`), `${mode}: Toaster edge lost: ${edges}`);
    assert.ok(edges.includes(`Calls:${calendar.symbol_id}`), `${mode}: Calendar edge lost: ${edges}`);

    // Genuine unresolved imports remain reported.
    const broken = sym(snap, "brokenCalls");
    assert.deepEqual(
      broken.refs.filter((e) => e.kind === "Unresolved").map((e) => e.to).sort(),
      ["@ui/icons#default", "@ui/overlays#notExportedAtAll"],
      `${mode}: negative cases`,
    );

    // Incremental importFiles and sliced analyzeSymbol agree.
    const part = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () =>
      importFiles(root, ["apps/web/src/page.ts"]),
    );
    assert.deepEqual(edgeSet(sym(part, "renderPage").refs), edges, `${mode}: importFiles`);

    const sliced = sliceClosure(snap, page.container_id);
    assert.deepEqual(edgeSet(analyzeSymbol(sliced, page.symbol_id).refs), edges, `${mode}: analyzeSymbol(slice)`);
  }
});

test("ExportGraph does not poison memo cache when an external star re-export meets a cyclic barrel", () => {
  const mods = new Map<string, ModuleExports>();
  const mk = (local: Record<string, string>, reexports: ModuleExports["reexports"]): ModuleExports => ({
    local: new Map(Object.entries(local).map(([k, id]) => [k, [{ id, ns: "value" }]])),
    decls: new Map(Object.entries(local).map(([k, id]) => [k, [{ id, ns: "value" }]])),
    reexports,
    imports: new Map(),
  });
  const star = (targetRel: string) => ({ spec: targetRel, external: false, targetRel, star: true, nsName: null, names: [] });
  const extStar = (spec: string) => ({ spec, external: true, targetRel: null, star: true, nsName: null, names: [] });

  // `a` cycles through `b` AND also re-exports `*` from an external package; `b` also re-exports `real`.
  mods.set("a", mk({}, [star("b"), extStar("lucide-react")]));
  mods.set("b", mk({}, [star("a"), star("real")]));
  mods.set("real", mk({ Widget: "sym_Widget" }, []));

  const g = new ExportGraph((rel) => mods.get(rel));
  // Resolving `b` first enters `a` while `b` is in progress: `a` must NOT memoize `[]` for `Widget`.
  assert.equal(g.resolveExport("b", "Widget")?.[0]?.id, "sym_Widget");
  assert.equal(g.resolveExport("a", "Widget")?.[0]?.id, "sym_Widget");
  // External icon resolves to `[]` (not null), while `default` stays `null`.
  assert.deepEqual(g.resolveExport("a", "Users"), []);
  assert.deepEqual(g.resolveExport("b", "Users"), []);
  assert.equal(g.resolveExport("a", "default"), null);
});

// ── 2. Sibling `.d.ts` / `.d.mts` / `.d.cts` declarations beside `.js` / `.mjs` / `.cjs` ────

test("sibling .d.ts / .d.mts / .d.cts declarations beside JS modules resolve imported types without losing JS symbol edges", () => {
  const root = scratch("sibling-dts");
  writeTree(root, {
    "tsconfig.json": `{
  "compilerOptions": {
    "module": "esnext",
    "moduleResolution": "bundler",
    "allowJs": true,
    "strict": true
  }
}
`,
    "src/shared-types.ts": `export interface SharedConfig {\n  name: string;\n}\n`,
    // CommonJS `.js` + sibling `.d.ts` (`tree.js` + `tree.d.ts` pattern).
    "src/tree.js": `class MemoryTree {
  read(p) {
    return p;
  }
}

function readJson(tree, filePath) {
  return tree.read(filePath);
}

module.exports = { MemoryTree, readJson };
`,
    "src/tree.d.ts": `import type { SharedConfig } from "./shared-types";
export type FileChange = { path: string };
export type Tree = { read(filePath: string): string };
export declare class MemoryTree implements Tree {
  read(filePath: string): string;
}
export declare function readJson(tree: Tree, filePath: string): string;
export { SharedConfig };
`,
    // ESM `.mjs` + sibling `.d.mts` (`scripts/typecheck-project.mjs` + `.d.mts` pattern).
    "scripts/typecheck-project.mjs": `export function runTypecheck(args) {
  return args.length;
}
`,
    "scripts/typecheck-project.d.mts": `export type TypecheckDependencies = { workspaceRoot: string };
export function runTypecheck(args: readonly string[], deps?: TypecheckDependencies): number;
`,
    // CommonJS `.cjs` + sibling `.d.cts` with `export =` + namespace.
    "scripts/legacy.cjs": `function format(v) {
  return String(v);
}
module.exports = { format };
`,
    "scripts/legacy.d.cts": `declare namespace legacy {
  export type FormatResult = string;
  export function format(v: unknown): FormatResult;
}
export = legacy;
`,
    "src/consumer.ts": `import { type Tree, type FileChange, type SharedConfig, MemoryTree, readJson } from "./tree";
import { type TypecheckDependencies, runTypecheck } from "../scripts/typecheck-project.mjs";
import { type FormatResult, format } from "../scripts/legacy.cjs";

export function useAll(
  tree: Tree,
  change: FileChange,
  cfg: SharedConfig,
  deps: TypecheckDependencies,
): FormatResult {
  const mem = new MemoryTree();
  const text = readJson(tree, change.path + cfg.name + mem.read("x"));
  const code = runTypecheck([text, deps.workspaceRoot]);
  return format(code);
}
`,
    // Negative case: a name in NEITHER `.js` NOR `.d.ts` must stay unresolved.
    "src/bad-consumer.ts": `import { type MissingFromBoth } from "./tree";
import { type MissingMtsType } from "../scripts/typecheck-project.mjs";

export function bad(a: MissingFromBoth, b: MissingMtsType): unknown[] {
  return [a, b];
}
`,
  });

  for (const [mode, threshold] of [
    ["full", undefined],
    ["streaming", "0"],
  ] as const) {
    const snap = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => importRepo(root));
    const useAll = sym(snap, "useAll");
    const memoryTree = sym(snap, "MemoryTree");
    const readJson = sym(snap, "readJson");
    const runTypecheck = sym(snap, "runTypecheck");
    const format = sym(snap, "format");
    const sharedConfig = sym(snap, "SharedConfig");

    assert.deepEqual(
      useAll.refs.filter((e) => e.kind === "Unresolved"),
      [],
      `${mode}: no unresolved edges on valid JS+d.ts consumer`,
    );

    const edges = edgeSet(useAll.refs);
    assert.ok(edges.includes(`Calls:${memoryTree.symbol_id}`), `${mode}: MemoryTree edge: ${edges}`);
    assert.ok(edges.includes(`Calls:${readJson.symbol_id}`), `${mode}: readJson edge: ${edges}`);
    assert.ok(edges.includes(`Calls:${runTypecheck.symbol_id}`), `${mode}: runTypecheck edge: ${edges}`);
    assert.ok(edges.includes(`Calls:${format.symbol_id}`), `${mode}: format edge: ${edges}`);
    assert.ok(edges.includes(`TypeRef:${sharedConfig.symbol_id}`), `${mode}: re-exported SharedConfig edge: ${edges}`);

    const bad = sym(snap, "bad");
    assert.deepEqual(
      bad.refs.filter((e) => e.kind === "Unresolved").map((e) => e.to).sort(),
      ["../scripts/typecheck-project.mjs#MissingMtsType", "./tree#MissingFromBoth"],
      `${mode}: missing names stay unresolved`,
    );

    // Projection preserves the verbatim import containing sibling `.d.ts` types.
    const consumerCtr = ctrByPath(snap, "src/consumer.ts");
    const projected = projectContainer(snap, consumerCtr.container_id).files[consumerCtr.path_meta] ?? "";
    assert.ok(projected.includes(`type Tree`), `${mode}: projected consumer keeps Tree import`);
    assert.ok(projected.includes(`type TypecheckDependencies`), `${mode}: projected consumer keeps TypecheckDependencies import`);

    // Incremental importFiles and sliced analyzeSymbol agree.
    const part = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () =>
      importFiles(root, ["src/consumer.ts"]),
    );
    assert.deepEqual(edgeSet(sym(part, "useAll").refs), edges, `${mode}: importFiles`);

    const sliced = sliceClosure(snap, consumerCtr.container_id);
    assert.deepEqual(edgeSet(analyzeSymbol(sliced, useAll.symbol_id).refs), edges, `${mode}: analyzeSymbol(slice)`);
  }
});

// ── 3. Re-exported static asset imports & 4. Vite/bundler query-string asset imports ────────

test("re-exported static assets and Vite query/hash asset imports resolve without unresolved edges", () => {
  const root = scratch("assets-query");
  writeTree(root, {
    "tsconfig.json": `{
  "compilerOptions": {
    "module": "esnext",
    "moduleResolution": "bundler",
    "strict": true,
    "baseUrl": ".",
    "paths": {
      "@app/*": ["src/*"]
    }
  }
}
`,
    "src/brand/command-logo.svg": `<svg xmlns="http://www.w3.org/2000/svg"></svg>\n`,
    "src/brand/command-logo.ts": `import wordmarkOnLight from "./command-logo.svg";
export { wordmarkOnLight as commandWordmarkOnLightUrl };
export { default as directWordmarkUrl } from "./command-logo.svg";
export function CommandLogo(): string {
  return wordmarkOnLight;
}
`,
    "src/brand/index.ts": `export * from "./command-logo";\n`,
    "src/preview/kiosk-screen-preview.css": `.kiosk { color: red; }\n`,
    "src/preview/worker.ts": `export function runWorker(): number {\n  return 1;\n}\n`,
    "src/preview/kiosk-screen-preview.ts": `import kioskStyles from "./kiosk-screen-preview.css?inline";
import aliasedStyles from "@app/preview/kiosk-screen-preview.css?inline";
import spriteIcon from "../brand/command-logo.svg#mark";
import rawWorker from "./worker.ts?raw";
import { commandWordmarkOnLightUrl, directWordmarkUrl, CommandLogo } from "../brand";

export { kioskStyles as exportedKioskStyles };

export function previewMarkup(): string {
  return [kioskStyles, aliasedStyles, spriteIcon, rawWorker, commandWordmarkOnLightUrl, directWordmarkUrl, CommandLogo()].join("|");
}
`,
    "src/preview/reexport-consumer.ts": `import { exportedKioskStyles } from "./kiosk-screen-preview";

export function readExportedStyles(): string {
  return exportedKioskStyles;
}
`,
    // Negative cases: missing disk assets (with or without `?inline`) and re-exports of missing
    // assets MUST remain `Unresolved`.
    "src/broken-assets.ts": `import missingSvg from "./missing-logo.svg";
import missingCss from "./missing.css?inline";
import missingAliasedCss from "@app/missing.css?inline";
export { missingSvg as brokenSvgUrl };

export function useMissing(): string {
  return [missingSvg, missingCss, missingAliasedCss].join("");
}
`,
    "src/broken-reexport-consumer.ts": `import { brokenSvgUrl } from "./broken-assets";

export function readBroken(): string {
  return brokenSvgUrl;
}
`,
  });

  for (const [mode, threshold] of [
    ["full", undefined],
    ["streaming", "0"],
  ] as const) {
    const snap = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => importRepo(root));
    const preview = sym(snap, "previewMarkup");
    const commandLogo = sym(snap, "CommandLogo");
    const runWorker = sym(snap, "runWorker");
    const readExported = sym(snap, "readExportedStyles");

    assert.deepEqual(
      preview.refs.filter((e) => e.kind === "Unresolved"),
      [],
      `${mode}: no unresolved edges on previewMarkup`,
    );
    assert.deepEqual(
      readExported.refs.filter((e) => e.kind === "Unresolved"),
      [],
      `${mode}: no unresolved edges on re-exported ?inline asset`,
    );
    assert.ok(
      edgeSet(preview.refs).includes(`Calls:${commandLogo.symbol_id}`),
      `${mode}: CommandLogo call edge preserved`,
    );
    assert.ok(
      edgeSet(preview.refs).includes(`References:${runWorker.symbol_id}`),
      `${mode}: ?raw internal source file keeps impact edge to worker.ts`,
    );

    // Raw `?inline` and `?raw` imports stay verbatim in `external_imports`, and `worker.ts` stays in `dep_order`.
    const previewCtr = ctrByPath(snap, "src/preview/kiosk-screen-preview.ts");
    const workerCtr = ctrByPath(snap, "src/preview/worker.ts");
    assert.ok(
      previewCtr.external_imports?.some((l) => l.includes(`./kiosk-screen-preview.css?inline`)),
      `${mode}: ?inline import kept verbatim`,
    );
    assert.ok(
      previewCtr.external_imports?.some((l) => l.includes(`./worker.ts?raw`)),
      `${mode}: ?raw import kept verbatim`,
    );
    assert.ok(
      previewCtr.dep_order.some((d) => d.container_id === workerCtr.container_id),
      `${mode}: ?raw target stays in dep_order`,
    );

    // Negative cases: missing assets (including `?inline` and re-exported missing `.svg`) stay unresolved.
    const useMissing = sym(snap, "useMissing");
    assert.deepEqual(
      useMissing.refs.filter((e) => e.kind === "Unresolved").map((e) => e.to).sort(),
      ["./missing-logo.svg#default", "./missing.css?inline#default", "@app/missing.css?inline#default"],
      `${mode}: missing assets stay unresolved`,
    );
    const readBroken = sym(snap, "readBroken");
    assert.deepEqual(
      readBroken.refs.filter((e) => e.kind === "Unresolved").map((e) => e.to),
      ["./broken-assets#brokenSvgUrl"],
      `${mode}: re-exported missing asset stays unresolved`,
    );

    // Incremental importFiles and sliced analyzeSymbol agree.
    const part = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () =>
      importFiles(root, ["src/preview/kiosk-screen-preview.ts", "src/preview/reexport-consumer.ts"]),
    );
    assert.deepEqual(edgeSet(sym(part, "previewMarkup").refs), edgeSet(preview.refs), `${mode}: importFiles preview`);
    assert.deepEqual(edgeSet(sym(part, "readExportedStyles").refs), edgeSet(readExported.refs), `${mode}: importFiles reexport`);

    const sliced = sliceClosure(snap, preview.container_id);
    assert.deepEqual(edgeSet(analyzeSymbol(sliced, preview.symbol_id).refs), edgeSet(preview.refs), `${mode}: analyzeSymbol(slice)`);
  }

  // Sanity: a clean repo containing only valid cases has 0 unresolved edges globally.
  const cleanRoot = scratch("clean-all-four");
  writeTree(cleanRoot, {
    "tsconfig.json": `{ "compilerOptions": { "module": "esnext", "moduleResolution": "bundler", "allowJs": true } }\n`,
    "src/icons.ts": `export * from "lucide-react";\n`,
    "src/logo.svg": `<svg/>\n`,
    "src/logo.ts": `import logo from "./logo.svg";\nexport { logo as logoUrl };\n`,
    "src/styles.css": `.a {}\n`,
    "src/tree.js": `module.exports = { read() { return 1; } };\n`,
    "src/tree.d.ts": `export type Tree = { read(): number };\nexport declare function read(): number;\n`,
    "src/app.ts": `import { Users } from "./icons";
import { logoUrl } from "./logo";
import css from "./styles.css?inline";
import { type Tree, read } from "./tree";

export function main(t: Tree): unknown[] {
  return [Users, logoUrl, css, t, read()];
}
`,
  });
  for (const threshold of [undefined, "0"] as const) {
    const snap = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => importRepo(cleanRoot));
    assert.deepEqual(unresolvedTargets(snap), []);
  }
});
