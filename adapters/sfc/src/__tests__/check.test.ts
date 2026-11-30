import { test } from "node:test";
import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as path from "node:path";
import { fileURLToPath } from "node:url";
import {
  checkSfcFiles,
  checkStyleSyntax,
  checkTemplateSyntax,
  dispose,
  mapVirtualOffset,
  parseExternalOutput,
  projectVirtualTs,
  scanSfc,
  validateScoped,
} from "../check.js";
import type { SfcCheckDiagnostic, SfcSourceFile } from "../check.js";
import type { SfcContext, Snapshot, SymbolMapEntry, SymbolVersion } from "../protocol.js";

const FIXTURES = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../fixtures");
const ROOT = "/virtual/repo";

function fixture(rel: string): SfcSourceFile {
  return { path: rel, text: fs.readFileSync(path.join(FIXTURES, rel), "utf8") };
}

/** Split `text` at the given markers into symbols `<prefix>#0..n`, returning the byte map. */
function mapAt(text: string, prefix: string, cuts: readonly string[]): SymbolMapEntry[] {
  const offsets = [0];
  for (const c of cuts) {
    const at = text.indexOf(c, offsets[offsets.length - 1]);
    assert.ok(at >= 0, `cut ${JSON.stringify(c)} not found`);
    offsets.push(at);
  }
  offsets.push(text.length);
  const map: SymbolMapEntry[] = [];
  for (let i = 0; i + 1 < offsets.length; i++) {
    const s = Buffer.byteLength(text.slice(0, offsets[i]), "utf8");
    const e = Buffer.byteLength(text.slice(0, offsets[i + 1]), "utf8");
    map.push({ start_byte: s, end_byte: e, symbol_id: `${prefix}#${i}`, line_offset: 0 });
  }
  return map;
}

function check(files: SfcSourceFile[], report?: string[], extra: Parameters<typeof checkSfcFiles>[1] = {}): SfcCheckDiagnostic[] {
  return checkSfcFiles(files, { root: ROOT, useTsconfig: false, reportFiles: report, ...extra });
}

function messages(d: readonly SfcCheckDiagnostic[]): string[] {
  return d.map((x) => `${x.file}:${x.source_line} [${x.category}] ${x.message}`);
}

// ── Fixtures ────────────────────────────────────────────────────────────────────────────────────

for (const fw of ["vue", "svelte", "astro"] as const) {
  const ext = fw;
  test(`${fw}: valid parent + child fixtures are clean`, () => {
    const files = [fixture(`${fw}/valid/Parent.${ext}`), fixture(`${fw}/valid/Child.${ext}`)];
    assert.deepEqual(messages(check(files)), []);
  });

  test(`${fw}: mismatch fixture reports prop type mismatch and missing required prop`, () => {
    const parent = fixture(`${fw}/mismatch/Parent.${ext}`);
    const child = fixture(`${fw}/valid/Child.${ext}`);
    const d = check([parent, child], [parent.path]);
    const required = fw === "astro" ? "title" : "label";
    const line = fw === "vue" ? 7 : 6;
    assert.ok(d.length >= 2, messages(d).join("\n"));
    const mismatch = d.find((x) => x.code === 2322);
    assert.ok(mismatch, messages(d).join("\n"));
    assert.equal(mismatch.category, "prop");
    assert.equal(mismatch.source_line, line);
    assert.match(mismatch.message, /<Child> prop 'count': Type 'string' is not assignable to type 'number'/);
    assert.match(mismatch.suggestion ?? "", new RegExp(`Child\\.${ext}`));
    const missing = d.find((x) => x.code === 2741);
    assert.ok(missing, messages(d).join("\n"));
    assert.equal(missing.message, `TS2741: <Child> is missing required prop '${required}'`);
    assert.equal(missing.source_line, line);
    assert.ok(d.every((x) => x.file === parent.path));
  });
}

test("malformed fixtures report structural errors on the right lines", () => {
  const cases: Array<[string, RegExp, number]> = [
    ["vue/malformed/DuplicateTemplate.vue", /Duplicate <template> block/, 5],
    ["vue/malformed/UnclosedScript.vue", /Unclosed <script> block/, 1],
    ["vue/malformed/UnterminatedStyle.vue", /Unclosed block '\{' in style/, 6],
    ["svelte/malformed/UnclosedBlock.svelte", /Unclosed \{#each\} block/, 5],
    ["svelte/malformed/UnclosedScript.svelte", /Unclosed <script> block/, 1],
    ["svelte/malformed/UnterminatedStyle.svelte", /Unclosed <style> block/, 3],
    ["astro/malformed/UnterminatedFrontmatter.astro", /Unterminated frontmatter/, 1],
    ["astro/malformed/UnclosedScript.astro", /Unclosed <script> block/, 7],
    ["astro/malformed/UnterminatedStyle.astro", /Unclosed block '\{' in style/, 8],
  ];
  for (const [rel, re, line] of cases) {
    const d = check([fixture(rel)]);
    const hit = d.find((x) => re.test(x.message));
    assert.ok(hit, `${rel}: ${messages(d).join("\n")}`);
    assert.equal(hit.source_line, line, rel);
  }
});

// ── Symbol mapping ──────────────────────────────────────────────────────────────────────────────

test("type errors map to the exact symbol and 1-based line within it", () => {
  const text = `<script setup lang="ts">
const a: number = 1

function broken(): string {
  const n: number = a
  return n
}
</script>

<template><p>{{ a }}</p></template>
`;
  const map = mapAt(text, "App", ["function broken", "</script>"]);
  const d = check([{ path: "src/App.vue", text, map }]);
  assert.equal(d.length, 1, messages(d).join("\n"));
  const [x] = d;
  assert.ok(x);
  assert.equal(x.symbol_id, "App#1");
  assert.equal(x.line, 3);
  assert.equal(x.source_line, 6);
  assert.equal(x.category, "type");
  assert.match(x.message, /^TS2322: Type 'number' is not assignable to type 'string'/);
});

test("multi-byte text before a symbol keeps byte -> symbol mapping exact", () => {
  const text = `<script setup lang="ts">
// héllo wörld ✓ 🎉
const ok = 'ünïcode'
const bad: number = ok
</script>
`;
  const map = mapAt(text, "U", ["const bad", "</script>"]);
  const [x, ...rest] = check([{ path: "U.vue", text, map }]);
  assert.equal(rest.length, 0);
  assert.ok(x);
  assert.equal(x.symbol_id, "U#1");
  assert.equal(x.line, 1);
  assert.equal(x.source_line, 4);
});

test("without a map, symbol_id falls back to the file path", () => {
  const d = check([{ path: "x/Bad.svelte", text: "<div>\n<span></div>\n" }]);
  assert.ok(d.length > 0);
  assert.ok(d.every((x) => x.symbol_id === "x/Bad.svelte"));
});

// ── Vue specifics ───────────────────────────────────────────────────────────────────────────────

test("vue: runtime defineProps, kebab-case tags, v-for scope and ref unwrapping", () => {
  const child = `<script setup lang="ts">
const props = defineProps({
  size: { type: Number, required: true },
  label: String,
})
</script>
<template><b>{{ props.size }}</b></template>
`;
  const parent = `<script setup lang="ts">
import SizeBox from './SizeBox.vue'
interface Ref<T> { value: T; readonly [k: symbol]: true }
declare function ref<T>(v: T): Ref<T>
const n = ref(3)
const items = [1, 2, 3]
</script>
<template>
  <size-box :size="n" label="ok" />
  <SizeBox v-for="item in items" :key="item" :size="item" />
  <SizeBox :size="'big'" />
  <SizeBox label="no size" />
</template>
`;
  const d = check([{ path: "c/Parent.vue", text: parent }, { path: "c/SizeBox.vue", text: child }], ["c/Parent.vue"]);
  assert.deepEqual(
    d.map((x) => [x.source_line, x.code]),
    [[11, 2322], [12, 2741]],
    messages(d).join("\n"),
  );
});

test("vue: undeclared attributes fall through unless strictTemplates", () => {
  const child = `<script setup lang="ts">\ndefineProps<{ a: string }>()\n</script>\n<template><i /></template>\n`;
  const parent = `<script setup lang="ts">\nimport C from './C.vue'\n</script>\n<template><C a="x" title="t" /></template>\n`;
  const files = [{ path: "P.vue", text: parent }, { path: "C.vue", text: child }];
  assert.deepEqual(messages(check(files, ["P.vue"])), []);
  const strict = check(files, ["P.vue"], { strictTemplates: true });
  assert.equal(strict.length, 1);
  assert.equal(strict[0]?.message, "TS2353: <C> has no prop 'title'");
});

test("vue: options API props and v-model / defineModel contracts", () => {
  const child = `<script lang="ts">
export default {
  props: { count: { type: Number, required: true } },
  data() { return { x: 1 } },
  methods: { inc() { this.x++ } },
}
</script>
<template><span /></template>
`;
  const modelChild = `<script setup lang="ts">\nconst m = defineModel<string>({ required: true })\n</script>\n<template><input v-model="m" /></template>\n`;
  const parent = `<script setup lang="ts">
import Opt from './Opt.vue'
import Txt from './Txt.vue'
const num = 1
</script>
<template>
  <Opt :count="num" />
  <Opt :count="'x'" />
  <Txt v-model="num" />
  <Txt />
</template>
`;
  const d = check([{ path: "Par.vue", text: parent }, { path: "Opt.vue", text: child }, { path: "Txt.vue", text: modelChild }]);
  assert.deepEqual(d.map((x) => [x.source_line, x.code]), [[8, 2322], [9, 2322], [10, 2741]], messages(d).join("\n"));
});

test("vue: non-TS scripts only report syntax errors", () => {
  const ok = `<script setup>\nfunction f(a) { return a.b.c }\nconst n = 1; n = 2\n</script>\n<template><p /></template>\n`;
  assert.deepEqual(messages(check([{ path: "J.vue", text: ok }])), []);
  const bad = `<script setup>\nconst x = (1\n</script>\n<template><p /></template>\n`;
  const d = check([{ path: "J.vue", text: bad }]);
  assert.equal(d.length, 1);
  assert.equal(d[0]?.category, "type");
  assert.equal(d[0]?.source_line, 2);
  assert.match(d[0]?.message ?? "", /^TS1005: .\). expected/);
});

test("vue: template structure and expression syntax", () => {
  const text = `<template>
  <div>
    <span :title="a +">x</span>
    <p v-for="nope">{{ b }}</p>
    {{ unclosed
  </div>
</template>
`;
  const issues = checkTemplateSyntax(text, "vue").map((i) => i.message);
  assert.ok(issues.some((m) => /Invalid expression in ':title'/.test(m)), issues.join("\n"));
  assert.ok(issues.some((m) => /Malformed v-for expression/.test(m)), issues.join("\n"));
  assert.ok(issues.some((m) => /Unclosed interpolation/.test(m)), issues.join("\n"));
});

// ── Markup structure ────────────────────────────────────────────────────────────────────────────

test("markup: mismatched, stray and unclosed tags", () => {
  const issues = checkTemplateSyntax(`<section>\n  <div>\n  </span>\n</section>\n<ul><li>a<li>b</ul>\n<em>\n`, "svelte");
  const msgs = issues.map((i) => i.message);
  assert.ok(msgs.includes("Unexpected </span>: no matching opening tag"), msgs.join("\n"));
  assert.ok(msgs.some((m) => m.startsWith("Unclosed <div> element (found </section> first)")), msgs.join("\n"));
  assert.ok(msgs.includes("Unclosed <em> element"), msgs.join("\n"));
  // `<li>` has an optional end tag: no complaint.
  assert.ok(!msgs.some((m) => m.includes("<li>")), msgs.join("\n"));
});

test("markup: malformed attributes", () => {
  const text = `<div class="a" class="b"></div>\n<p id= ></p>\n<img alt=a"b />\n<a href="x"title="y"></a>\n<i title="never closed></i>\n`;
  const msgs = checkTemplateSyntax(text, "astro").map((i) => i.message);
  assert.ok(msgs.includes("Duplicate attribute 'class' in <div>"), msgs.join("\n"));
  assert.ok(msgs.some((m) => m.startsWith("Malformed attribute 'id' in <p>: missing value")), msgs.join("\n"));
  assert.ok(msgs.includes("Malformed unquoted value for attribute 'alt' in <img>"), msgs.join("\n"));
  assert.ok(msgs.includes("Missing whitespace between attributes of <a> after 'href'"), msgs.join("\n"));
  assert.ok(msgs.includes("Unterminated value for attribute 'title' in <i>"), msgs.join("\n"));
});

test("svelte: block structure and continuation placement", () => {
  const text = `{#if a}\n  <p>x</p>\n{:then v}\n{/if}\n{#each xs as x}\n  {x}\n{/if}\n{/each}\n{:else}\n{#bogus}\n`;
  const msgs = checkTemplateSyntax(text, "svelte").map((i) => i.message);
  assert.ok(msgs.some((m) => m.startsWith("{:then} is not allowed here")), msgs.join("\n"));
  assert.ok(msgs.includes("Unexpected {/if}: no matching opening block"), msgs.join("\n"));
  assert.ok(msgs.some((m) => m.startsWith("{:else} is not allowed here")), msgs.join("\n"));
  assert.ok(msgs.includes("Unknown block {#bogus}"), msgs.join("\n"));
});

test("svelte: export let props, snippets as props, each-scope and stores", () => {
  const child = `<script lang="ts">
  import type { Snippet } from 'svelte'
  export let name: string
  export let size = 1
  export let header: Snippet
</script>
<h1>{name}{size}</h1>
`;
  const parent = `<script lang="ts">
  import Item from './Item.svelte'
  function writable<T>(v: T) { return { subscribe(run: (value: T) => void) { run(v); return () => {} } } }
  const count = writable(0)
  const names = ['a']
</script>
{#each names as n}
  <Item name={n} size={$count}>
    {#snippet header()}<b>h</b>{/snippet}
  </Item>
{/each}
<Item name="x" size="2">{#snippet header()}x{/snippet}</Item>
<Item size={3} />
`;
  const d = check([{ path: "Par.svelte", text: parent }, { path: "Item.svelte", text: child }], ["Par.svelte"]);
  const got = d.filter((x) => x.category === "prop").map((x) => [x.source_line, x.code]);
  assert.deepEqual(got, [[12, 2322], [13, 2739]], messages(d).join("\n"));
  assert.match(d.find((x) => x.code === 2739)?.message ?? "", /missing required props: name, header/);
});

test("astro: unknown props, spreads and map() arrow scope", () => {
  const child = `---\ninterface Props { title: string }\nconst { title } = Astro.props\n---\n<h2>{title}</h2>\n`;
  const parent = `---
import Card from './Card.astro'
const rest = { title: 'r' }
const list = ['a', 'b']
---
<Card title="ok" />
<Card {...rest} />
<Card title="t" color="red" />
<ul>{list.map((item) => <li><Card title={item} /></li>)}</ul>
`;
  const d = check([{ path: "P.astro", text: parent }, { path: "Card.astro", text: child }], ["P.astro"]);
  assert.deepEqual(messages(d), ["P.astro:8 [prop] TS2353: <Card> has no prop 'color'"]);
});

test("dependents: a child edit reports prop violations in parents that use it", () => {
  const child = `<script setup lang="ts">\ndefineProps<{ n: number }>()\n</script>\n<template><i /></template>\n`;
  const parent = `<script setup lang="ts">\nimport K from './K.vue'\nconst unrelated: number = 'type error elsewhere'\n</script>\n<template><K :n="'s'" /></template>\n`;
  const files = [{ path: "P.vue", text: parent }, { path: "K.vue", text: child }];
  const d = check(files, ["K.vue"]);
  assert.deepEqual(messages(d), ["P.vue:5 [prop] TS2322: <K> prop 'n': Type 'string' is not assignable to type 'number'."]);
  const off = check(files, ["K.vue"], { reportDependents: false });
  assert.deepEqual(off, []);
});

// ── Styles ──────────────────────────────────────────────────────────────────────────────────────

test("style: braces, parens, comments, strings and declarations", () => {
  const css = `.a { color: red; }\n}\n.b { color red; width: calc(1px + 2px; }\n.c { content: "x; }\n/* open`;
  const msgs = checkStyleSyntax(css, 0, css.length, null).map((i) => i.message);
  assert.ok(msgs.includes("Unexpected '}' in style: no matching '{'"), msgs.join("\n"));
  assert.ok(msgs.includes("Malformed declaration 'color red': expected 'property: value'"), msgs.join("\n"));
  assert.ok(msgs.includes("Unclosed '(' in style"), msgs.join("\n"));
  assert.ok(msgs.includes("Unterminated string in style"), msgs.join("\n"));
  assert.ok(msgs.includes("Unclosed comment '/*' in style"), msgs.join("\n"));
});

test("style: scss nesting, variables, line comments and less mixins are fine", () => {
  const scss = `$c: red;\n.a {\n  // note: no colon here\n  &:hover { color: $c; }\n  .b { @include m(1); }\n  background: url(http://x/y.png);\n}\n`;
  assert.deepEqual(checkStyleSyntax(scss, 0, scss.length, "scss"), []);
  const less = `.m() { color: red; }\n.a { .m(); }\n`;
  assert.deepEqual(checkStyleSyntax(less, 0, less.length, "less"), []);
  assert.deepEqual(checkStyleSyntax("a\n  color red", 0, 18, "stylus"), []);
});

test("style issues map to the style symbol", () => {
  const text = `<template><p /></template>\n<style scoped lang="scss">\n.a {\n  color: red;\n  .b { width: 1px;\n}\n</style>\n`;
  const map = mapAt(text, "S", ["<style"]);
  const d = check([{ path: "S.vue", text, map }]);
  assert.deepEqual(d.map((x) => [x.symbol_id, x.line, x.category]), [["S#1", 2, "style"]], messages(d).join("\n"));
});

// ── Projection details ──────────────────────────────────────────────────────────────────────────

test("projectVirtualTs copies scripts 1:1 and maps offsets back", () => {
  const text = `<script setup lang="ts">\nconst x = 1\n</script>\n<template><p /></template>\n`;
  const mod = projectVirtualTs("/r/A.vue", text, "vue");
  assert.equal(mod.fileName, "/r/A.vue.ts");
  const at = mod.code.indexOf("const x = 1");
  assert.ok(at > 0);
  assert.equal(mapVirtualOffset(mod, at + 6)?.offset, text.indexOf("x = 1"));
  assert.match(mod.code, /export type __SfcProps = \{\};/);
  assert.match(mod.code, /export default __sfc_component;/);
});

test("scanSfc reports blocks with kinds, langs and content ranges", () => {
  const text = `<script context="module" lang="ts">export const A = 1</script>\n<script lang="ts">let b = 2</script>\n<p>{b}</p>\n<style lang="scss">.a{}</style>\n`;
  const s = scanSfc(text, "svelte");
  assert.deepEqual(s.blocks.map((b) => [b.kind, b.lang, text.slice(b.content_start, b.content_end)]), [
    ["script_module", "ts", "export const A = 1"],
    ["script", "ts", "let b = 2"],
    ["style", "scss", ".a{}"],
  ]);
  const astro = scanSfc(`---\nconst a = 1\n---\n<p>{a}</p>\n<script>console.log(1)</script>\n`, "astro");
  assert.deepEqual(astro.blocks.map((b) => b.kind), ["frontmatter", "script"]);
  assert.equal(astro.issues.length, 0);
});

// ── External checker output parsing ─────────────────────────────────────────────────────────────

test("parseExternalOutput understands vue-tsc, svelte-check and astro check", () => {
  assert.deepEqual(parseExternalOutput("vue-tsc", "src/A.vue(3,5): error TS2322: Type 'string' is not assignable to type 'number'.\nnoise"), [
    { file: "src/A.vue", line: 3, column: 5, code: "TS2322", message: "Type 'string' is not assignable to type 'number'." },
  ]);
  assert.deepEqual(parseExternalOutput("svelte-check", '1590680326283 START "/w"\n1590680326807 ERROR "src/B.svelte" 1:16 "Cannot find \\"x\\""\n1590680326807 WARNING "src/B.svelte" 2:1 "w"'), [
    { file: "src/B.svelte", line: 1, column: 16, code: null, message: 'Cannot find "x"' },
  ]);
  assert.deepEqual(parseExternalOutput("astro", "\u001b[36msrc/C.astro\u001b[0m:4:7 - error ts(2322): Bad type.\n"), [
    { file: "src/C.astro", line: 4, column: 7, code: "TS2322", message: "Bad type." },
  ]);
});

// ── validateScoped (engine contract) ───────────────────────────────────────────────────────────

function sym(id: string, container: string, rank: number, body: string, language: string): SymbolVersion {
  return {
    symbol_id: id, alive: true, language, kind: "block", display_name: id, namespace: "", container_id: container,
    parent_id: null, visibility: "public", body, doc: "", contract: { contract_hash: "", language, surface: "" }, refs: [],
    order_rank: rank, body_hash: "", version_hash: "", body_commit: "", meta_commit: "", last_commit: "", sym_ver: 1,
  };
}

function snapshotOf(files: Record<string, string[]>): Snapshot {
  const snap: Snapshot = { snapshot_id: "s", symbols: {}, containers: {} };
  for (const [rel, parts] of Object.entries(files)) {
    const language = rel.endsWith(".vue") ? "vue" : rel.endsWith(".svelte") ? "svelte" : "astro";
    const cid = `ctr:${rel}`;
    const members: string[] = [];
    parts.forEach((body, i) => {
      const id = `${rel}#${i}`;
      members.push(id);
      snap.symbols[id] = sym(id, cid, i, body, language);
    });
    snap.containers[cid] = {
      container_id: cid, language, kind: "file", path_meta: rel, members, dep_order: [], ordering_sensitive: true, order_ver: 1, container_hash: "",
    };
  }
  return snap;
}

const CTX: SfcContext = { repoRoot: null, active: ["vue", "svelte", "astro"], dialects: {} };

test("validateScoped: reports only toCheck symbols, plus prop violations in parents", () => {
  const snap = snapshotOf({
    "src/Child.svelte": [`<script lang="ts">\n  let { n }: { n: number } = $props()\n</script>\n`, `<p>{n}</p>\n`],
    "src/Parent.svelte": [
      `<script lang="ts">\n  import Child from './Child.svelte'\n  const bad: string = 1\n</script>\n`,
      `<div>\n  <Child n="x" />\n</div>\n`,
    ],
  });
  // Child script edited: the parent's template (not in toCheck) still fails on the prop contract,
  // while the parent's own unrelated script error is not reported.
  const d = validateScoped(snap, ["src/Child.svelte#0"], CTX);
  assert.deepEqual(d, [{
    symbol_id: "src/Parent.svelte#1",
    line: 2,
    message: "TS2322: <Child> prop 'n': Type 'string' is not assignable to type 'number'.",
    suggestion: "Match the props declared by ./Child.svelte",
  }]);
  const p = validateScoped(snap, ["src/Parent.svelte#0"], CTX);
  assert.deepEqual(p.map((x) => [x.symbol_id, x.line, x.message.slice(0, 7)]), [
    ["src/Parent.svelte#0", 3, "TS2322:"],
    ["src/Parent.svelte#1", 2, "TS2322:"],
  ]);
  assert.deepEqual(validateScoped(snap, [], CTX), []);
});

test("validateScoped: structural template errors land on the edited symbol", () => {
  const snap = snapshotOf({
    "a/X.vue": [`<script setup lang="ts">\nconst a = 1\n</script>\n`, `<template>\n  <div>\n    <span>{{ a }}</div>\n</template>\n`],
  });
  const d = validateScoped(snap, ["a/X.vue#1"], CTX);
  assert.deepEqual(d.map((x) => [x.symbol_id, x.line]), [["a/X.vue#1", 3]], JSON.stringify(d));
  assert.match(d[0]?.message ?? "", /Unclosed <span> element/);
  assert.deepEqual(validateScoped(snap, ["a/X.vue#0"], CTX), []);
});

test("dispose releases the service and checking works again afterwards", () => {
  dispose();
  const d = check([{ path: "Z.vue", text: `<script setup lang="ts">\nconst z: string = 2\n</script>\n` }]);
  assert.equal(d.length, 1);
  assert.equal(d[0]?.code, 2322);
});
