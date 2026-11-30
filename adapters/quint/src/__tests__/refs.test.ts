import assert from "node:assert/strict";
import { test } from "node:test";

import {
  type QuintEdge,
  type QuintSnapshotLike,
  type QuintSymbolLike,
  buildQuintIndex,
  computeImpacted,
  extractAllRefs,
  extractRefs,
} from "../refs.js";

interface Decl {
  id: string;
  kind: string;
  name: string;
  body: string;
  parent?: string | null;
  ctr?: string;
}

function snap(files: Record<string, string>, decls: Decl[]): QuintSnapshotLike {
  const containers: QuintSnapshotLike["containers"] = {};
  for (const [cid, path] of Object.entries(files)) containers[cid] = { container_id: cid, path_meta: path };
  const symbols: Record<string, QuintSymbolLike> = {};
  for (const d of decls) {
    symbols[d.id] = {
      symbol_id: d.id,
      alive: true,
      kind: d.kind,
      display_name: d.name,
      container_id: d.ctr ?? "c1",
      parent_id: d.parent === undefined ? null : d.parent,
      body: d.body,
    };
  }
  return { symbols, containers };
}

const edges = (s: QuintSnapshotLike, id: string): QuintEdge[] => extractRefs(s, id).edges;
const has = (es: QuintEdge[], to: string, kind: string): boolean => es.some((e) => e.to === to && e.kind === kind);

const single = snap({ c1: "models/m.qnt" }, [
  { id: "M", kind: "module", name: "M", body: "module M {" },
  { id: "Phase", kind: "type", name: "Phase", body: "type Phase = Idle | Busy(int)", parent: "M" },
  { id: "N", kind: "const", name: "N", body: "const N: int", parent: "M" },
  { id: "x", kind: "var", name: "x", body: "var x: int", parent: "M" },
  { id: "ph", kind: "var", name: "ph", body: "var ph: Phase", parent: "M" },
  { id: "inc", kind: "pure_def", name: "inc", body: "pure def inc(v: int): int = v + 1", parent: "M" },
  {
    id: "step",
    kind: "action",
    name: "step",
    body: [
      "action step = all {",
      "  // inc(x) in comment must not count; nor \"inc\" in strings",
      "  val x2 = inc(x)",
      "  x' = x2,",
      "  ph' = match ph { | Idle => Busy(N) | Busy(n) => Idle },",
      "}",
    ].join("\n"),
    parent: "M",
  },
  {
    id: "shadow",
    kind: "pure_def",
    name: "shadow",
    body: "pure def shadow(x: int): Set[int] = Set(1).map(N => N + x).filter(v => v.inc() > 0)",
    parent: "M",
  },
  { id: "rec", kind: "pure_val", name: "rec", body: "pure val rec = { x: 1, N: 2 }.x", parent: "M" },
  { id: "t1", kind: "run", name: "t1", body: "run t1 = step.then(step)", parent: "M" },
  { id: "t2", kind: "run", name: "t2", body: "run t2 = step.expect(x == 2)", parent: "M" },
]);

test("intra-module edges: kinds, comments/strings, lambdas, match arms, locals", () => {
  const es = edges(single, "step");
  assert.ok(has(es, "inc", "Calls"));
  assert.ok(has(es, "x", "References"));
  assert.ok(has(es, "ph", "References"));
  assert.ok(has(es, "N", "References"));
  assert.ok(has(es, "Phase", "Instantiates")); // Idle / Busy constructors
  assert.ok(!es.some((e) => e.to === "step"), "no self edge");
  assert.ok(has(edges(single, "ph"), "Phase", "TypeRef"));

  // `x` is a parameter and `N` a lambda parameter: neither may resolve to the module members.
  const sh = edges(single, "shadow");
  assert.ok(!sh.some((e) => e.to === "x" || e.to === "N"), JSON.stringify(sh));
  assert.ok(has(sh, "inc", "Calls"), "UFCS `v.inc()`");

  // Record labels and field access are not references.
  assert.deepEqual(edges(single, "rec"), []);
  assert.deepEqual(edges(single, "N"), []);
});

test("run witnesses are leaves: impact of one never includes another", () => {
  assert.deepEqual(computeImpacted(single, "t1"), []);
  assert.deepEqual(computeImpacted(single, "step"), ["t1", "t2"]);
  assert.deepEqual(computeImpacted(single, "inc"), ["shadow", "step"]);
  assert.deepEqual(computeImpacted(single, "inc", { transitive: true }), ["shadow", "step", "t1", "t2"]);
  // Module children are structurally impacted by the module symbol.
  assert.ok(computeImpacted(single, "M").includes("Phase"));
});

const multi = snap({ c1: "models/a.qnt", c2: "models/lib/b.qnt", c3: "models/other/b.qnt" }, [
  // models/lib/b.qnt
  { id: "B", kind: "module", name: "B", body: "module B {", ctr: "c2" },
  { id: "B.K", kind: "const", name: "K", body: "const K: int", parent: "B", ctr: "c2" },
  { id: "B.f", kind: "pure_def", name: "f", body: "pure def f(a: int): int = a * K", parent: "B", ctr: "c2" },
  { id: "B.g", kind: "pure_def", name: "g", body: "pure def g(a: int): int = a", parent: "B", ctr: "c2" },
  { id: "B.T", kind: "type", name: "T", body: "type T = int", parent: "B", ctr: "c2" },
  { id: "Util", kind: "module", name: "Util", body: "module Util {", ctr: "c2" },
  { id: "Util.h", kind: "pure_def", name: "h", body: "pure def h: int = 0", parent: "Util", ctr: "c2" },
  { id: "B.exp", kind: "export", name: "Util", body: "export Util.*", parent: "B", ctr: "c2" },
  // models/other/b.qnt: same module name, different file
  { id: "B2", kind: "module", name: "B", body: "module B {", ctr: "c3" },
  { id: "B2.f", kind: "pure_def", name: "f", body: "pure def f(a: int): int = a", parent: "B2", ctr: "c3" },
  // models/a.qnt
  { id: "A", kind: "module", name: "A", body: "module A {", ctr: "c1" },
  { id: "A.i1", kind: "import", name: "B", body: 'import B.* from "./lib/b"', parent: "A", ctr: "c1" },
  { id: "A.i2", kind: "import", name: "B", body: 'import B(K = 3) as B3 from "./lib/b.qnt"', parent: "A", ctr: "c1" },
  { id: "A.i3", kind: "import", name: "Missing", body: "import Missing.*", parent: "A", ctr: "c1" },
  { id: "A.i4", kind: "import", name: "B", body: 'import B.g from "./lib/b"', parent: "A", ctr: "c1" },
  { id: "A.use", kind: "pure_def", name: "use", body: "pure def use(v: T): int = f(v) + h + B3::f(v) + q(v)", parent: "A", ctr: "c1" },
  { id: "A.only", kind: "pure_val", name: "only", body: "pure val only: int = B3::g(1)", parent: "A", ctr: "c1" },
]);

test("cross-module edges: wildcard, from-path disambiguation, instances, aliases, re-exports", () => {
  const es = edges(multi, "A.use");
  assert.ok(has(es, "B.f", "Calls"), JSON.stringify(es));
  assert.ok(!es.some((e) => e.to === "B2.f"), "from-path picks models/lib/b.qnt, not models/other/b.qnt");
  assert.ok(has(es, "B.T", "TypeRef"));
  assert.ok(has(es, "Util.h", "Calls"), "re-exported through `export Util.*`");
  assert.ok(has(es, "B.exp", "References"), "edge to the export statement it flowed through");
  assert.ok(has(es, "A.i1", "References"), "edge to the import statement");
  assert.ok(has(es, "A.i2", "References"), "qualified B3::f flows through the instance import");
  assert.ok(has(es, "quint:Missing#q", "Unresolved"), "unknown name under an unresolved wildcard import");
  assert.ok(!es.some((e) => e.to === "A.i4"), "selective import of g is not used by `use`");

  const imp = edges(multi, "A.i2");
  assert.ok(has(imp, "B", "References"));
  assert.ok(has(imp, "B.K", "References"), "instance override names the const");
  assert.deepEqual(edges(multi, "A.i3"), [{ to: "quint:Missing", kind: "Unresolved" }]);
  assert.ok(has(edges(multi, "A.i4"), "B.g", "References"));
});

test("cross-module reverse impact is exact", () => {
  assert.deepEqual(computeImpacted(multi, "B.f"), ["A.use"]);
  assert.deepEqual(computeImpacted(multi, "B2.f"), []);
  assert.deepEqual(computeImpacted(multi, "B.g"), ["A.i4", "A.only"]);
  assert.deepEqual(computeImpacted(multi, "A.i2"), ["A.only", "A.use"]);
  assert.deepEqual(computeImpacted(multi, "B.exp"), ["A.use"]);
  assert.deepEqual(computeImpacted(multi, "Util.h"), ["A.use"]);
  // K is read by f (intra) and overridden by the instance import (cross).
  assert.deepEqual(computeImpacted(multi, "B.K"), ["A.i2", "B.f"]);
});

test("stored refs are trusted unless recompute is requested", () => {
  const s = snap({ c1: "m.qnt" }, [
    { id: "a", kind: "pure_val", name: "a", body: "pure val a: int = 1" },
    { id: "b", kind: "pure_val", name: "b", body: "pure val b: int = a" },
  ]);
  const b = s.symbols["b"];
  assert.ok(b);
  b.refs = [];
  assert.deepEqual(computeImpacted(s, "a"), []);
  assert.deepEqual(computeImpacted(s, "a", { recompute: true }), ["b"]);
});

test("container-level declarations without a module symbol still resolve", () => {
  const s = snap({ c1: "m.qnt" }, [
    { id: "a", kind: "pure_val", name: "a", body: "pure val a: int = 1" },
    { id: "b", kind: "pure_val", name: "b", body: "pure val b: int = a" },
  ]);
  assert.deepEqual(edges(s, "b"), [{ to: "a", kind: "References" }]);
});

test("embedded imports in a module body are honoured when not split into symbols", () => {
  const s = snap({ c1: "m.qnt" }, [
    { id: "L", kind: "module", name: "L", body: "module L {" },
    { id: "L.k", kind: "pure_val", name: "k", body: "pure val k: int = 1", parent: "L" },
    { id: "R", kind: "module", name: "R", body: "module R {\n  import L.*\n  pure val z: int = k\n}" },
    { id: "R.z", kind: "pure_val", name: "z", body: "pure val z: int = k", parent: "R" },
  ]);
  assert.ok(has(edges(s, "R.z"), "L.k", "References"));
});

test("extractAllRefs is deterministic and index reuse matches", () => {
  const idx = buildQuintIndex(multi);
  const all = extractAllRefs(multi);
  for (const [id, r] of all) assert.deepEqual(r, extractRefs(multi, id, idx));
  assert.deepEqual(JSON.stringify([...extractAllRefs(multi)]), JSON.stringify([...all]));
});
