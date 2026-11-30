import assert from "node:assert/strict";
import { PassThrough } from "node:stream";
import { test } from "node:test";
import { QuintAdapterServer, serve } from "../index.js";
import type { ModuleLoader } from "../index.js";
import type { AdapterResponse, Contract, QuintModules, Snapshot, SymbolVersion } from "../protocol.js";

const noModules: ModuleLoader = async () => null;

function withModules(mods: Partial<{ [K in keyof QuintModules]: Partial<QuintModules[K]> }>): ModuleLoader {
  return async (name) => (mods[name] ?? null) as never;
}

function contract(surface: string): Contract {
  return { contract_hash: `h:${surface}`, language: "quint", surface };
}

function sym(id: string, refs: SymbolVersion["refs"], parent: string | null = null): SymbolVersion {
  return {
    symbol_id: id,
    alive: true,
    language: "quint",
    kind: "pure_def",
    display_name: id,
    namespace: "M",
    container_id: "c",
    parent_id: parent,
    visibility: "public",
    body: "",
    doc: "",
    contract: contract(id),
    refs,
    order_rank: 0,
    body_hash: "",
    version_hash: "",
    body_commit: "",
    meta_commit: "",
    last_commit: "",
    sym_ver: 0,
  };
}

const snapshot: Snapshot = {
  snapshot_id: "s",
  containers: {},
  symbols: {
    a: sym("a", []),
    b: sym("b", [{ to: "a", kind: "Calls" }]),
    c: sym("c", [{ to: "a", kind: "Unresolved" }]),
    d: sym("d", [], "a"),
  },
};

test("initialize reports identity and absent modules", async () => {
  const res = await new QuintAdapterServer(noModules).handleRequest({ id: 1, method: "initialize", params: {} });
  assert.equal(res.ok, true);
  const r = res.result as { language: string; soundness_mode: string; modules: Record<string, boolean>; methods: string[] };
  assert.equal(r.language, "quint");
  assert.equal(r.soundness_mode, "StaticSound");
  assert.equal(r.modules["extract"], false);
  assert.ok(r.methods.includes("plan_move_containers"));
});

test("missing owner module fails closed with a clear error", async () => {
  const res = await new QuintAdapterServer(noModules).handleRequest({
    id: 2,
    method: "analyze_symbol",
    params: { snapshot, symbol_id: "a" },
  });
  assert.equal(res.ok, false);
  assert.match(res.error ?? "", /analyzeSymbol.*src\/refs\.ts/);
});

test("unknown method and malformed JSON", async () => {
  const server = new QuintAdapterServer(noModules);
  const res = await server.handleRequest({ id: 3, method: "nope" as never, params: {} });
  assert.equal(res.ok, false);
  assert.match(res.error ?? "", /unknown method: nope/);
  const bad = await server.handleLine("{not json");
  assert.equal(bad?.id, 0);
  assert.equal(bad?.ok, false);
  assert.equal(await server.handleLine("   "), null);
});

test("fallbacks: classify_compat, impacted, compute_derived_writes", async () => {
  const server = new QuintAdapterServer(noModules);
  const same = await server.dispatch("classify_compat", { old: contract("x"), new: contract("x") });
  assert.deepEqual(same, { compat: "Identical" });
  const diff = await server.dispatch("classify_compat", { old: contract("x"), new: contract("y") });
  assert.deepEqual(diff, { compat: "Breaking" });
  assert.deepEqual(await server.dispatch("impacted", { snapshot, target: "a" }), { impacted: ["b", "d"] });
  assert.deepEqual(await server.dispatch("compute_derived_writes", { snapshot, writes: {} }), { derived_writes: {} });
});

test("dispatches to owner modules with wire-shaped replies", async () => {
  const server = new QuintAdapterServer(
    withModules({
      refs: { analyzeSymbol: (_s, id) => ({ refs: [], contract: contract(id) }), impacted: async () => ["z"] },
      check: { validateScoped: (_s, ids) => ids.map((id) => ({ symbol_id: id, line: 1, message: "bad", suggestion: null })) },
      rename: { renameSymbolBody: (body, o, n) => ({ body: body.replace(new RegExp(`\\b${o}\\b`), n), replacements: 1 }) },
      contracts: { classifyCompat: () => "Compatible" },
    }),
  );
  assert.deepEqual(await server.dispatch("extract_contract", { snapshot, symbol_id: "a" }), { contract: contract("a") });
  assert.deepEqual(await server.dispatch("impacted", { snapshot, target: "a" }), { impacted: ["z"] });
  const v = (await server.dispatch("validate_scoped", { snapshot, to_check: ["a"] })) as { diagnostics: unknown[] };
  assert.equal(v.diagnostics.length, 1);
  assert.deepEqual(await server.dispatch("rename_symbol_body", { body: "def f = 1", old_name: "f", new_name: "g" }), {
    body: "def g = 1",
    replacements: 1,
  });
  assert.deepEqual(await server.dispatch("classify_compat", { old: contract("x"), new: contract("y") }), {
    compat: "Compatible",
  });
});

test("serve answers line by line in request order and echoes jsonrpc", async () => {
  const slow = withModules({
    rename: {
      renameSymbolBody: async (body) => {
        await new Promise((r) => setTimeout(r, 20));
        return { body, replacements: 0 };
      },
    },
  });
  const input = new PassThrough();
  const output = new PassThrough();
  const chunks: string[] = [];
  output.on("data", (c: Buffer) => chunks.push(c.toString()));
  const done = serve(input, output, new QuintAdapterServer(slow));
  input.write(`${JSON.stringify({ id: 1, method: "rename_symbol_body", params: { body: "x" } })}\n\n`);
  input.write(`${JSON.stringify({ jsonrpc: "2.0", id: 2, method: "initialize", params: {} })}\n`);
  input.end();
  await done;
  const lines = chunks.join("").trim().split("\n").map((l) => JSON.parse(l) as AdapterResponse);
  assert.deepEqual(lines.map((l) => l.id), [1, 2]);
  assert.equal(lines[0]?.jsonrpc, undefined);
  assert.equal(lines[1]?.jsonrpc, "2.0");
  assert.ok(lines.every((l) => l.ok));
});

test("aliases and composed analyze_symbol / parse_symbol use owner building blocks", async () => {
  const loader: ModuleLoader = async (name) =>
    (({
      refs: { extractRefs: (_s: Snapshot, id: string) => ({ edges: [{ to: `${id}-dep`, kind: "Calls" }], unknownNames: [] }), computeImpacted: () => ["q"] },
      contracts: { extractContract: (body: string) => contract(`face:${body}`) },
      extract: { parseSymbol: (body: string) => ({ ok: true, kind: "pure_def", display_name: body, doc: "d" }) },
      project: { projectQuintContainer: (_s: Snapshot, cid: string) => ({ files: { [cid]: "x" }, maps: {} }) },
    }) as Record<string, unknown>)[name] as never ?? null;
  const server = new QuintAdapterServer(loader);
  const snap: Snapshot = { ...snapshot, symbols: { ...snapshot.symbols, a: { ...sym("a", []), body: "pure def a = 1" } } };
  assert.deepEqual(await server.dispatch("analyze_symbol", { snapshot: snap, symbol_id: "a" }), {
    refs: [{ to: "a-dep", kind: "Calls" }],
    contract: contract("face:pure def a = 1"),
    doc: "d",
  });
  assert.deepEqual(await server.dispatch("impacted", { snapshot, target: "a" }), { impacted: ["q"] });
  assert.deepEqual(await server.dispatch("project_container", { snapshot, container_id: "c" }), { files: { c: "x" }, maps: {} });
  const parsed = (await server.dispatch("parse_symbol", { body: "b" })) as { contract?: unknown; doc?: string };
  assert.deepEqual(parsed.contract, contract("face:b"));
  const missing = await new QuintAdapterServer(noModules).handleRequest({ id: 9, method: "import_repo", params: {} });
  assert.match(missing.error ?? "", /importRepo.*src\/extract\.ts/);
});

