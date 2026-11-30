import assert from "node:assert/strict";
import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { QuintCheckMirror, loadQuintApi, validateScoped } from "../check.js";
import { collectQuintFiles, importFiles, importRepo, parseSymbol, quintBodyHash } from "../extract.js";
import { QuintAdapterServer } from "../index.js";
import { planMoveContainers, projectQuintContainer } from "../project.js";
import type { Snapshot, SymbolVersion } from "../protocol.js";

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
const skipNoQuint = loadQuintApi() !== null ? false : "@informalsystems/quint not loadable (set SACE_QUINT_MODULE)";

const BANK = `// -*- mode: Bluespec; -*-

/// Bank fixture.
module bank {
  pure val ACCOUNTS = Set("alice", "bob")

  var balances: str -> int

  /// Credit \`amt\` to \`a\`.
  pure def credit(b: str -> int, a: str, amt: int): str -> int = b.set(a, b.get(a) + amt)

  action init = balances' = ACCOUNTS.mapBy(_ => 0)

  val noNegative = ACCOUNTS.forall(a => balances.get(a) >= 0)
}
`;

const BANK_TESTS = `// Cross-file import.
module bankTests {
  import bank.* from "./bank"

  run initTest = init.then(all { assert(noNegative), balances' = balances })
}
`;

function tmpRepo(files: Record<string, string>): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "sace-quint-import-"));
  for (const [rel, text] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(dir, rel)), { recursive: true });
    fs.writeFileSync(path.join(dir, rel), text);
  }
  return dir;
}

function byName(snap: Snapshot, path_meta: string, name: string): SymbolVersion {
  const hits = Object.values(snap.symbols).filter(
    (s) => s.display_name === name && snap.containers[s.container_id]?.path_meta === path_meta,
  );
  assert.equal(hits.length, 1, `${path_meta}: ${name}`);
  return hits[0] as SymbolVersion;
}

function sha256(s: string): string {
  return crypto.createHash("sha256").update(s, "utf8").digest("hex");
}

test("importRepo: every models/*.qnt projects back byte-for-byte", () => {
  const snap = importRepo(MODELS);
  const files = collectQuintFiles(MODELS);
  assert.ok(files.length >= 18, `models: ${files.join(", ")}`);
  assert.equal(Object.keys(snap.containers).length, files.length);
  for (const [cid, c] of Object.entries(snap.containers)) {
    const projected = projectQuintContainer(snap, cid);
    assert.equal(projected.files[c.path_meta], fs.readFileSync(path.join(MODELS, c.path_meta), "utf8"), c.path_meta);
    assert.equal(c.language, "quint");
    assert.equal(c.kind, "quint_file");
    assert.deepEqual(
      c.members,
      Object.values(snap.symbols)
        .filter((s) => s.container_id === cid)
        .sort((a, b) => a.order_rank - b.order_rank)
        .map((s) => s.symbol_id),
    );
  }
});

test("importRepo: wire records are sealed like the Rust model and stable across imports", () => {
  const repo = tmpRepo({ "bank.qnt": BANK, "tests/bank_tests.qnt": BANK_TESTS.replace("./bank", "../bank") });
  const a = importRepo(repo);
  const b = importRepo(repo);
  assert.deepEqual(a, b);
  for (const sv of Object.values(a.symbols)) {
    assert.equal(sv.body_hash, quintBodyHash(sv.body));
    assert.equal(sv.body_hash, sha256(`body:quint\0${sv.body}`));
    assert.equal(sv.contract.contract_hash, sha256(`quint\0${sv.contract.surface}`));
    assert.equal(sv.language, "quint");
  }
  const mod = byName(a, "bank.qnt", "bank");
  assert.equal(mod.kind, "module");
  assert.equal(mod.parent_id, null);
  assert.equal(mod.doc, "Bank fixture.");
  const credit = byName(a, "bank.qnt", "credit");
  assert.equal(credit.kind, "pure_def");
  assert.equal(credit.namespace, "bank::value");
  assert.equal(credit.parent_id, mod.symbol_id);
  assert.equal(credit.doc, "Credit `amt` to `a`.");
  assert.equal(credit.source_line, 10);
  // Imported member bodies re-parse as one declaration with the same metadata.
  const reparsed = parseSymbol(credit.body);
  assert.equal(reparsed.ok, true);
  assert.equal(reparsed.kind, credit.kind);
  assert.equal(reparsed.display_name, credit.display_name);
  // Cross-file edges and dep_order.
  const initTest = byName(a, "tests/bank_tests.qnt", "initTest");
  const init = byName(a, "bank.qnt", "init");
  assert.ok(initTest.refs.some((e) => e.to === init.symbol_id), JSON.stringify(initTest.refs));
  const testsCtr = a.containers[initTest.container_id];
  assert.deepEqual(testsCtr?.dep_order, [{ container_id: init.container_id, side_effect_only: false }]);
});

test("importFiles: only the requested .qnt files, with the importRepo ids", () => {
  const repo = tmpRepo({ "bank.qnt": BANK, "bank_tests.qnt": BANK_TESTS, "README.md": "# x\n" });
  const full = importRepo(repo);
  const sub = importFiles(repo, ["./bank.qnt", "README.md", "missing.qnt"]);
  assert.deepEqual(
    Object.values(sub.containers).map((c) => c.path_meta),
    ["bank.qnt"],
  );
  for (const [id, sv] of Object.entries(sub.symbols)) assert.equal(full.symbols[id]?.body_hash, sv.body_hash);
  assert.deepEqual(importFiles(repo, []).symbols, {});
});

test("importRepo rejects a .qnt file that cannot round-trip (fail closed)", () => {
  const repo = tmpRepo({ "bad.qnt": "val x = 1\n" });
  assert.throws(() => importRepo(repo), /bad\.qnt/);
});

test("validateScoped: clean import is valid; type and mode errors are attributed", { skip: skipNoQuint }, () => {
  const repo = tmpRepo({ "bank.qnt": BANK, "bank_tests.qnt": BANK_TESTS });
  const snap = importRepo(repo);
  const mirror = new QuintCheckMirror();
  try {
    assert.deepEqual(validateScoped(snap, Object.keys(snap.symbols), mirror), []);
    const credit = byName(snap, "bank.qnt", "credit");
    const effectBad: Snapshot = {
      ...snap,
      symbols: { ...snap.symbols, [credit.symbol_id]: { ...credit, body: credit.body.replace("b.get(a) + amt", "balances.get(a) + amt") } },
    };
    const diags = validateScoped(effectBad, [credit.symbol_id], mirror);
    assert.ok(diags.some((d) => d.symbol_id === credit.symbol_id && /QNT200/.test(d.message)), JSON.stringify(diags));
    const noNeg = byName(snap, "bank.qnt", "noNegative");
    const typeBad: Snapshot = {
      ...snap,
      symbols: { ...snap.symbols, [noNeg.symbol_id]: { ...noNeg, body: noNeg.body.replace(">= 0", '>= "zero"') } },
    };
    const tdiags = validateScoped(typeBad, [noNeg.symbol_id], mirror);
    assert.ok(tdiags.some((d) => d.symbol_id === noNeg.symbol_id && /QNT000/.test(d.message)), JSON.stringify(tdiags));
    // Back to the clean snapshot: the mirror follows it.
    assert.deepEqual(validateScoped(snap, Object.keys(snap.symbols), mirror), []);
    // A container that cannot be projected fails its symbols instead of passing silently.
    const mod = byName(snap, "bank.qnt", "bank");
    const broken: Snapshot = { ...snap, symbols: { ...snap.symbols, [mod.symbol_id]: { ...mod, body: "module bank" } } };
    const pdiags = validateScoped(broken, [mod.symbol_id], mirror);
    assert.ok(pdiags.some((d) => d.symbol_id === mod.symbol_id && /cannot project/.test(d.message)), JSON.stringify(pdiags));
  } finally {
    mirror.dispose();
  }
});

test("planMoveContainers rewrites `from` paths in moved files and their importers", () => {
  const repo = tmpRepo({
    "bank.qnt": BANK,
    "bank_tests.qnt": BANK_TESTS,
    "lib/util.qnt": 'module util {\n  import bank.* from "../bank.qnt"\n}\n',
  });
  const snap = importRepo(repo);
  const plan = planMoveContainers(snap, [{ from_path: "bank.qnt", to_path: "spec/bank.qnt" }]);
  assert.deepEqual(
    plan.container_renames.map((r) => [r.from_path, r.to_path, r.symbol_rewrites?.length]),
    [["bank.qnt", "spec/bank.qnt", 0]],
  );
  const rewrites = Object.fromEntries(plan.file_rewrites.map((f) => [f.path, f.symbol_rewrites?.map((r) => r.body.trim())]));
  assert.deepEqual(rewrites, {
    "bank_tests.qnt": ['import bank.* from "./spec/bank"'],
    "lib/util.qnt": ['import bank.* from "../spec/bank.qnt"'],
  });

  // Moving the importer instead rewrites its own import relative to its new directory.
  const plan2 = planMoveContainers(snap, [{ from_path: "bank_tests.qnt", to_path: "t/deep/bank_tests.qnt" }]);
  assert.deepEqual(plan2.file_rewrites, []);
  assert.deepEqual(
    plan2.container_renames[0]?.symbol_rewrites?.map((r) => r.body.trim()),
    ['import bank.* from "../../bank"'],
  );
  assert.throws(() => planMoveContainers(snap, [{ from_path: "nope.qnt", to_path: "x.qnt" }]), /no container/);
  assert.throws(() => planMoveContainers(snap, [{ from_path: "bank.qnt", to_path: "bank_tests.qnt" }]), /already exists/);
});

test("the real dispatcher serves all four import / check / move methods", { skip: skipNoQuint }, async () => {
  const repo = tmpRepo({ "bank.qnt": BANK, "bank_tests.qnt": BANK_TESTS });
  const srv = new QuintAdapterServer();
  const call = async (method: string, params: Record<string, unknown>): Promise<unknown> => {
    const res = await srv.handleRequest({ id: 1, method: method as never, params });
    assert.equal(res.ok, true, `${method}: ${res.error}`);
    return res.result;
  };
  const snap = (await call("import_repo", { repo_root: repo })) as Snapshot;
  assert.equal(Object.keys(snap.containers).length, 2);
  const sub = (await call("import_files", { repo_root: repo, files: ["bank.qnt"] })) as Snapshot;
  assert.equal(Object.keys(sub.containers).length, 1);
  const v = (await call("validate_scoped", { snapshot: snap, to_check: Object.keys(snap.symbols) })) as { diagnostics: unknown[] };
  assert.deepEqual(v.diagnostics, []);
  const plan = (await call("plan_move_containers", {
    snapshot: snap,
    moves: [{ from_path: "bank.qnt", to_path: "x/bank.qnt" }],
  })) as { file_rewrites: unknown[] };
  assert.equal(plan.file_rewrites.length, 1);
});
