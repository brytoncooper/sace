import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  analyzeSvelte,
  contractSurface,
  extractSvelte,
  extractSvelteContracts,
  partitionSvelte,
  reassembleSvelte,
  splitSvelteBlocks,
  svelteContainerId,
  svelteDialect,
  svelteSymbolId,
} from "../svelte.js";
import type { SvelteSymbol } from "../svelte.js";
import { impactedBy } from "../index.js";
import type { SfcContext, Snapshot } from "../protocol.js";

// Svelte (.svelte) extractor & contracts (issue #13).

const FIXTURES = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../fixtures/svelte");
const CTX: SfcContext = { repoRoot: null, active: ["svelte"], dialects: {} };

const scratchDirs: string[] = [];
process.on("exit", () => {
  for (const d of scratchDirs) fs.rmSync(d, { recursive: true, force: true });
});

function scratchRepo(files: Record<string, string>): string {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "sace-sfc-svelte-test-")));
  scratchDirs.push(dir);
  for (const [rel, text] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(dir, rel)), { recursive: true });
    fs.writeFileSync(path.join(dir, rel), text);
  }
  return dir;
}

function fixture(rel: string): string {
  return fs.readFileSync(path.join(FIXTURES, rel), "utf8");
}

function byId(symbols: SvelteSymbol[], id: string): SvelteSymbol {
  const s = symbols.find((x) => x.id === id);
  assert.ok(s, `missing symbol ${id}; have ${symbols.map((x) => x.id).join(", ")}`);
  return s;
}

/** 1-based line of the first occurrence of `needle` in `src`. */
function lineOf(src: string, needle: string): number {
  const at = src.indexOf(needle);
  assert.ok(at >= 0, `needle not found: ${needle}`);
  return src.slice(0, at).split("\n").length;
}

function assertLossless(src: string): SvelteSymbol[] {
  const { symbols } = partitionSvelte(src);
  assert.equal(reassembleSvelte(symbols), src);
  let cur = 0;
  for (const s of symbols) {
    assert.equal(s.start, cur, `gap/overlap before ${s.id}`);
    assert.equal(s.text, src.slice(s.start, s.end));
    assert.ok(s.source_line >= 1 && s.source_line <= s.end_line, `${s.id}: ${s.source_line}..${s.end_line}`);
    cur = s.end;
  }
  assert.equal(cur, src.length);
  assert.equal(new Set(symbols.map((s) => s.id)).size, symbols.length, "symbol ids must be unique");
  return symbols;
}

const SVELTE5 = `<script module lang="ts">
  export const VARIANTS = ['a', 'b'] as const;
  export { row };
</script>

<script lang="ts" generics="T extends { id: number }">
  import type { Snippet } from 'svelte';
  import Button from './Button.svelte';
  import * as UI from '$lib/ui';

  interface Props {
    items: T[];
    /** Selected id. */
    selected?: number;
    header?: Snippet<[string]>;
  }

  let { items, selected = $bindable(0), header, ...rest }: Props = $props();

  let count = $state(0);
  const doubled = $derived(count * 2);

  /** Bump the counter. */
  function bump(by: number): void {
    count += by;
  }

  $effect(() => {
    console.log(doubled);
  });
</script>

<svelte:options runes />

{#snippet row(item: T, index: number)}
  <li class:active={item.id === selected}>{index}: {item.id}</li>
{/snippet}

<ul {...rest}>
  {#each items as item, i (item.id)}
    {@render row(item, i)}
  {/each}
</ul>
<Button onclick={() => bump(1)} use:tooltip>
  {#snippet children()}Bump {count}{/snippet}
</Button>
<UI.Card />
<svelte:component this={UI.Dialog} />
<svelte:self items={[]} />

<style lang="scss" global>
  ul { li { color: red; } }
</style>
`;

const SVELTE4 = `<script context="module">
  export function helper() { return 1 }
</script>

<script>
  import { createEventDispatcher } from 'svelte';
  import Child from './Child.svelte';
  export let name;
  export let size = 'md';
  let klass = '';
  export { klass as class };
  export const VERSION = 2;
  export function focus() {}
  const dispatch = createEventDispatcher();
  $: upper = name.toUpperCase();
  $: console.log(upper);
</script>

<div class={klass} {...$$restProps}>
  <Child {name} on:click={() => dispatch('hit')} />
</div>

<style>
  div { color: blue; }
</style>
`;

// ── Lossless partition ───────────────────────────────────────────────────────────────────────

test("partition is lossless and contiguous for every fixture", () => {
  for (const dir of ["valid", "malformed", "mismatch"]) {
    for (const f of fs.readdirSync(path.join(FIXTURES, dir))) assertLossless(fixture(`${dir}/${f}`));
  }
  assertLossless(SVELTE5);
  assertLossless(SVELTE4);
});

test("partition is lossless for degenerate inputs", () => {
  for (const src of [
    "",
    "   \n\n",
    "﻿<p>bom</p>\n",
    "<script>\r\n  let a = 1;\r\n</script>\r\n<p>{a}</p>\r\n",
    "<script></script>",
    "<script lang=\"ts\">;;</script>",
    "<script />\n<p/>",
    "<style></style>",
    "plain text only",
    "{#snippet a()}{#snippet b()}x{/snippet}{/snippet}",
    "{/snippet}{#snippet}",
    "<!-- <script>let hidden = 1</script> -->\n<p>x</p>",
    "<div>\n<script>let nested = 1</script>\n</div>",
    "{#if x}<script>let inBlock = 1</script>{/if}",
    "<p title=\"{'}'}\">{`${'{'}`}</p>",
    "<script>const s = '</scr' + 'ipt>';</script>",
  ]) {
    assertLossless(src);
  }
});

test("hostile random inputs never throw and always round-trip", () => {
  const atoms = [
    "<script>", "</script>", "<script module>", "<style lang=\"less\">", "</style>", "{#snippet s(a)}", "{/snippet}",
    "{#if a}", "{/if}", "{", "}", "<", ">", "<div>", "</div>", "<Foo/>", "\"", "'", "`", "${", "/*", "*/", "//",
    "\n", " ", "let x = 1;", "export let y;", "<!--", "-->", "{@render s(1)}", "<svelte:options runes/>", "\r\n",
  ];
  let seed = 0x5eed;
  const rand = (n: number): number => {
    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
    return seed % n;
  };
  for (let iter = 0; iter < 400; iter++) {
    let src = "";
    const len = rand(40);
    for (let k = 0; k < len; k++) src += atoms[rand(atoms.length)];
    const a = analyzeSvelte(src);
    assert.equal(reassembleSvelte(a.symbols), src, JSON.stringify(src));
    assert.equal(a.analyses.length, a.symbols.length);
  }
});

// ── Symbols & exact source lines ─────────────────────────────────────────────────────────────

test("Svelte 5: scripts decompose into per-declaration symbols with exact lines", () => {
  const symbols = assertLossless(SVELTE5);
  const expect: [string, string, string][] = [
    ["module/<script>", "script_open", "<script module"],
    ["module/VARIANTS", "variable", "export const VARIANTS"],
    ["module/export{row}", "export", "export { row }"],
    ["module/</script>", "script_close", "</script>"],
    ["instance/<script>", "script_open", "<script lang=\"ts\" generics"],
    ["instance/import:svelte", "import", "import type { Snippet }"],
    ["instance/import:./Button.svelte", "import", "import Button"],
    ["instance/import:$lib/ui", "import", "import * as UI"],
    ["instance/Props", "interface", "interface Props"],
    ["instance/$props", "variable", "let { items"],
    ["instance/count", "variable", "let count"],
    ["instance/doubled", "variable", "const doubled"],
    ["instance/bump", "function", "function bump"],
    ["instance/$effect()", "effect", "$effect(() =>"],
    ["options/svelte:options", "options", "<svelte:options"],
    ["markup/row", "snippet", "{#snippet row"],
    ["markup/markup", "markup", "<ul {...rest}>"],
    ["markup/children", "snippet", "{#snippet children()}"],
    ["markup/markup#2", "markup", "</Button>"],
    ["style/style", "style", "<style lang=\"scss\""],
  ];
  for (const [id, kind, needle] of expect) {
    const s = byId(symbols, id);
    assert.equal(s.kind, kind, id);
    assert.equal(s.source_line, lineOf(SVELTE5, needle), `${id} source_line`);
  }
  // The instance `</script>` follows the `$effect` block.
  assert.equal(byId(symbols, "instance/</script>").source_line, lineOf(SVELTE5, "</script>\n\n<svelte:options"));
  // JSDoc is part of the statement's text but `source_line` points at the declaration keyword.
  const bump = byId(symbols, "instance/bump");
  assert.ok(bump.text.includes("/** Bump the counter. */"));
  assert.equal(bump.source_line, lineOf(SVELTE5, "function bump"));
  // Sections.
  assert.equal(byId(symbols, "module/VARIANTS").section, "module");
  assert.equal(byId(symbols, "instance/count").section, "instance");
  assert.equal(byId(symbols, "module/VARIANTS").exported, true);
  assert.equal(byId(symbols, "instance/count").exported, false);
});

test("Svelte 4: context=\"module\", export let, reactive statements", () => {
  const symbols = assertLossless(SVELTE4);
  assert.equal(byId(symbols, "module/<script>").attrs?.["context"], "module");
  assert.equal(byId(symbols, "module/helper").kind, "function");
  assert.equal(byId(symbols, "instance/name").exported, true);
  assert.equal(byId(symbols, "instance/$:upper").kind, "reactive");
  assert.equal(byId(symbols, "instance/$:upper").source_line, lineOf(SVELTE4, "$: upper"));
  assert.equal(byId(symbols, "instance/$:").source_line, lineOf(SVELTE4, "$: console.log"));
  assert.equal(byId(symbols, "instance/export{class}").kind, "export");
  assert.equal(byId(symbols, "instance/dispatch").source_line, lineOf(SVELTE4, "const dispatch"));
});

test("style blocks keep lang and other attributes", () => {
  const symbols = assertLossless(SVELTE5);
  const style = byId(symbols, "style/style");
  assert.equal(style.lang, "scss");
  assert.deepEqual(style.attrs, { lang: "scss", global: true });
  assert.ok(style.text.endsWith("</style>\n"), "trailing file whitespace attaches to the last symbol");
  const plain = byId(assertLossless(SVELTE4), "style/style");
  assert.equal(plain.lang, undefined);
  assert.equal(byId(symbols, "instance/<script>").lang, "ts");
});

test("only top-level <script>/<style> become blocks; nested and commented ones stay markup", () => {
  const src = "<!-- <script>let a</script> -->\n<svelte:head>\n  <style>p{}</style>\n</svelte:head>\n{#if ok}<script>let b</script>{/if}\n";
  const symbols = assertLossless(src);
  assert.deepEqual(symbols.map((s) => s.kind), ["markup"]);
});

test("editing one declaration changes exactly one symbol (no cross-edit collisions)", () => {
  const before = partitionSvelte(SVELTE5).symbols;
  const edited = SVELTE5.replace("count += by;", "count += by * 2;\n    console.log(count);");
  const after = partitionSvelte(edited).symbols;
  assert.deepEqual(after.map((s) => s.id), before.map((s) => s.id));
  const changed = after.filter((s, k) => s.text !== before[k]?.text).map((s) => s.id);
  assert.deepEqual(changed, ["instance/bump"]);
  // Lines after the edit shift by exactly one; lines before are untouched.
  assert.equal(byId(after, "instance/count").source_line, byId(before, "instance/count").source_line);
  assert.equal(byId(after, "style/style").source_line, byId(before, "style/style").source_line + 1);
});

test("snippets: outermost snippets become symbols, nested ones keep signatures", () => {
  const src = `<Table>
  {#snippet row(item: Item, i: number)}
    {#snippet cell(v)}<td>{v}</td>{/snippet}
    {@render cell(item.name)}
  {/snippet}
</Table>
{#snippet footer()}<p>end</p>{/snippet}
`;
  const symbols = assertLossless(src);
  assert.deepEqual(
    symbols.map((s) => s.id),
    ["markup/markup", "markup/row", "markup/markup#2", "markup/footer"],
  );
  // Repeated pieces get distinct display names: two live `markup` symbols in one container would
  // be a (container, namespace, name) scope collision at commit.
  assert.deepEqual(
    symbols.map((s) => s.name),
    ["markup", "row", "markup#2", "footer"],
  );
  assert.equal(byId(symbols, "markup/row").source_line, 2);
  assert.equal(byId(symbols, "markup/footer").source_line, 7);
  const c = extractSvelteContracts(src);
  assert.deepEqual(
    c.snippets.map((s) => [s.name, s.params, s.top_level, s.source_line]),
    [
      ["row", "(item: Item, i: number)", false, 2],
      ["cell", "(v)", false, 3],
      ["footer", "()", true, 7],
    ],
  );
});

// ── Contracts ────────────────────────────────────────────────────────────────────────────────

test("Svelte 5 contracts: $props, $bindable, rest, generics, exports, exported snippets", () => {
  const c = extractSvelteContracts(SVELTE5);
  assert.equal(c.runes, true);
  assert.equal(c.props_type, "Props");
  assert.equal(c.generics, "T extends { id: number }");
  assert.equal(c.rest_props, "rest");
  assert.deepEqual(
    c.props.map((p) => [p.name, p.type, p.optional, p.bindable, p.default, p.source_line]),
    [
      ["items", "T[]", false, false, null, lineOf(SVELTE5, "let { items")],
      ["selected", "number", true, true, "0", lineOf(SVELTE5, "let { items")],
      ["header", "Snippet<[string]>", true, false, null, lineOf(SVELTE5, "let { items")],
    ],
  );
  assert.deepEqual(
    c.exports.map((e) => `${e.scope}:${e.name}`),
    ["module:VARIANTS", "module:row"],
  );
  const row = c.snippets.find((s) => s.name === "row");
  assert.deepEqual(row && [row.params, row.top_level, row.exported], ["(item: T, index: number)", true, true]);
  assert.equal(c.snippets.find((s) => s.name === "children")?.top_level, false);
  assert.match(c.surface, /^svelte runes\ngenerics T extends \{ id: number \}\n/);
  assert.match(c.surface, /prop selected\?:number bindable/);
  assert.match(c.surface, /snippet row\(item: T, index: number\)/);
});

test("$props with renamed and inline-typed bindings", () => {
  const src = `<script lang="ts">
  let { class: klass = '', value = $bindable(), onchange }: { class?: string; value: string; onchange(v: string): void } = $props();
</script>`;
  const c = extractSvelteContracts(src);
  assert.deepEqual(
    c.props.map((p) => [p.name, p.local, p.type, p.optional, p.bindable]),
    [
      ["class", "klass", "string", true, false],
      ["value", "value", "string", true, true],
      ["onchange", "onchange", "(v: string): void", false, false],
    ],
  );
  const whole = extractSvelteContracts("<script>\n  const props = $props();\n</script>");
  assert.equal(whole.rest_props, "props");
  assert.equal(whole.runes, true);
});

test("Svelte 4 contracts: export let, export { x as y }, instance and module exports, $$restProps", () => {
  const c = extractSvelteContracts(SVELTE4);
  assert.equal(c.runes, false);
  assert.deepEqual(
    c.props.map((p) => [p.name, p.local, p.optional, p.bindable, p.default, p.origin, p.source_line]),
    [
      ["name", "name", false, true, null, "export_let", lineOf(SVELTE4, "export let name")],
      ["size", "size", true, true, "'md'", "export_let", lineOf(SVELTE4, "export let size")],
      ["class", "klass", true, true, null, "export_let", lineOf(SVELTE4, "export { klass")],
    ],
  );
  assert.deepEqual(
    c.exports.map((e) => `${e.scope}:${e.name}`),
    ["module:helper", "instance:VERSION", "instance:focus"],
  );
  assert.equal(c.rest_props, "$$restProps");
});

test("svelte:options runes={false} overrides rune detection", () => {
  const c = extractSvelteContracts("<svelte:options runes={false} />\n<script>let a = $state(1);</script>");
  assert.equal(c.runes, false);
});

test("cross-component references resolve against imports", () => {
  const { contracts: c, symbols } = extractSvelte(SVELTE5);
  const refs = c.references.map((r) => [r.kind, r.name, r.source, r.imported, r.source_line, r.symbol]);
  assert.deepEqual(refs, [
    ["render", "row", null, null, lineOf(SVELTE5, "{@render row"), "markup/markup"],
    ["component", "Button", "./Button.svelte", "default", lineOf(SVELTE5, "<Button"), "markup/markup"],
    ["component", "UI.Card", "$lib/ui", "Card", lineOf(SVELTE5, "<UI.Card"), "markup/markup#2"],
    ["dynamic", "UI.Dialog", "$lib/ui", "Dialog", lineOf(SVELTE5, "<svelte:component"), "markup/markup#2"],
    ["self", "svelte:self", null, null, lineOf(SVELTE5, "<svelte:self"), "markup/markup#2"],
  ]);
  assert.ok(symbols.length > 0);
});

test("contract surface ignores bodies and defaults but tracks prop types", () => {
  const base = extractSvelteContracts(SVELTE5).surface;
  assert.equal(extractSvelteContracts(SVELTE5.replace("count += by;", "count -= by;")).surface, base);
  assert.equal(extractSvelteContracts(SVELTE5.replace("$bindable(0)", "$bindable(5)")).surface, base);
  assert.notEqual(extractSvelteContracts(SVELTE5.replace("selected?: number;", "selected?: string;")).surface, base);
  assert.notEqual(extractSvelteContracts(SVELTE5.replace("$bindable(0)", "0")).surface, base);
  // Order-insensitive.
  const a = contractSurface({ runes: false, props: [], rest_props: null, props_type: null, generics: null, exports: [], snippets: [] });
  assert.equal(a, "svelte");
});

test("malformed fixtures yield diagnostics with lines and still partition", () => {
  const unclosedBlock = extractSvelte(fixture("malformed/UnclosedBlock.svelte"));
  assert.deepEqual(unclosedBlock.diagnostics, [{ line: 5, message: "unclosed {#each} block" }]);
  const style = extractSvelte(fixture("malformed/UnterminatedStyle.svelte"));
  assert.deepEqual(style.diagnostics, [{ line: 3, message: "unclosed <style> element" }]);
  const script = extractSvelte(fixture("malformed/UnclosedScript.svelte"));
  assert.equal(script.diagnostics[0]?.line, 1);
  assert.equal(script.diagnostics[0]?.message, "unclosed <script> element");
  assert.ok(script.diagnostics.length >= 2, "the TS parse of the swallowed markup also reports");
});

// ── Per-symbol analysis ─────────────────────────────────────────────────────────────────────

test("per-symbol analysis: declarations, uses, surfaces", () => {
  const a = analyzeSvelte(SVELTE5);
  const of = (id: string) => {
    const k = a.symbols.findIndex((s) => s.id === id);
    const an = a.analyses[k];
    assert.ok(an, id);
    return an;
  };
  assert.deepEqual(of("instance/$props").declares, ["items", "selected", "header", "rest"]);
  assert.ok(of("instance/$props").uses.some((u) => u.name === "Props" && u.kind === "TypeRef"));
  assert.equal(of("instance/$props").visibility, "exported");
  assert.ok(of("instance/doubled").uses.some((u) => u.name === "count"));
  assert.ok(of("instance/$effect()").uses.some((u) => u.name === "doubled"));
  assert.deepEqual(of("instance/bump").doc, "/** Bump the counter. */");
  assert.ok(of("markup/markup").uses.some((u) => u.name === "row" && u.kind === "Calls"));
  assert.ok(of("markup/markup").uses.some((u) => u.name === "Button" && u.kind === "Instantiates"));
  assert.ok(of("markup/markup").uses.some((u) => u.name === "tooltip"));
  assert.ok(of("markup/markup").uses.some((u) => u.name === "rest"));
  assert.deepEqual(of("markup/markup").instantiates, ["./Button.svelte"]);
  assert.equal(of("markup/row").surface, "snippet row(item: T, index: number)");
  assert.equal(of("markup/row").visibility, "exported");
  assert.equal(of("instance/<script>").surface, "script instance lang=ts generics=T extends { id: number }");
  assert.equal(of("instance/bump").surface, "");
  assert.equal(of("module/VARIANTS").surface, "export module:VARIANTS\ndecl export const VARIANTS = ['a', 'b'] as const;");
  // Store auto-subscription `$name` references `name`.
  const store = analyzeSvelte("<script>\n  import { writable } from 'svelte/store';\n  const n = writable(0);\n</script>\n<p>{$n}</p>\n");
  assert.ok(store.analyses[store.analyses.length - 1]?.uses.some((u) => u.name === "n"));
});

// ── SfcDialect ───────────────────────────────────────────────────────────────────────────────

test("svelteDialect.splitBlocks lists scripts, markup, options and styles", () => {
  const blocks = svelteDialect.splitBlocks(SVELTE5);
  assert.deepEqual(
    blocks.map((b) => [b.kind, b.tag, b.lang, b.content_line]),
    [
      ["script_module", "script", "ts", 1],
      ["script", "script", "ts", 6],
      ["custom", "svelte:options", null, lineOf(SVELTE5, "<svelte:options")],
      // The markup region starts on the newline right after `<svelte:options runes />`.
      ["template", "template", null, lineOf(SVELTE5, "<svelte:options")],
      ["style", "style", "scss", lineOf(SVELTE5, "<style")],
    ],
  );
  const style = blocks[blocks.length - 1];
  assert.ok(style);
  assert.equal(SVELTE5.slice(style.content_start, style.content_end), "\n  ul { li { color: red; } }\n");
  assert.deepEqual(splitSvelteBlocks(""), []);
});

test("svelteDialect.importFiles builds containers, ordered members and edges", () => {
  const root = scratchRepo({
    "src/Child.svelte": fixture("valid/Child.svelte"),
    "src/Parent.svelte": fixture("valid/Parent.svelte"),
  });
  const snap = svelteDialect.importFiles(root, ["src/Child.svelte", "src/Gone.svelte", "src/Parent.svelte"], CTX);
  const childCtr = snap.containers[svelteContainerId("src/Child.svelte")];
  const parentCtr = snap.containers[svelteContainerId("src/Parent.svelte")];
  assert.ok(childCtr && parentCtr);
  assert.equal(Object.keys(snap.containers).length, 2, "missing files are skipped");
  assert.equal(childCtr.language, "svelte");
  assert.equal(childCtr.ordering_sensitive, true);
  assert.deepEqual(childCtr.external_imports, ["svelte"]);
  assert.deepEqual(parentCtr.dep_order, [{ container_id: childCtr.container_id, side_effect_only: false }]);

  // Members concatenate back to the file, byte for byte.
  const text = childCtr.members.map((id) => snap.symbols[id]?.body ?? "").join("");
  assert.equal(text, fixture("valid/Child.svelte"));

  const sym = (rel: string, local: string) => {
    const s = snap.symbols[svelteSymbolId(rel, local)];
    assert.ok(s, `${rel} ${local}`);
    return s;
  };
  const props = sym("src/Child.svelte", "instance/$props");
  assert.equal(props.language, "svelte");
  assert.equal(props.namespace, "instance");
  assert.equal(props.visibility, "exported");
  assert.match(props.contract.surface, /prop count:number/);
  assert.ok(props.refs.some((e) => e.to === sym("src/Child.svelte", "instance/Props").symbol_id && e.kind === "TypeRef"));

  const shown = sym("src/Child.svelte", "instance/shown");
  assert.ok(shown.refs.some((e) => e.to === sym("src/Child.svelte", "instance/formatLabel").symbol_id && e.kind === "Calls"));
  assert.ok(shown.refs.some((e) => e.to === props.symbol_id && e.kind === "References"));

  // <Child> in Parent's markup -> Child's props contract.
  const parentMarkup = sym("src/Parent.svelte", "markup/markup");
  assert.ok(parentMarkup.refs.some((e) => e.to === props.symbol_id && e.kind === "Instantiates"));
  // ... and directly to the `interface Props` that `$props()` is typed with, so a required prop
  // added to `Props` re-checks Parent (one hop, not parent -> `$props()` -> `Props`).
  const propsIface = sym("src/Child.svelte", "instance/Props");
  assert.ok(parentMarkup.refs.some((e) => e.to === propsIface.symbol_id && e.kind === "Instantiates"));
  assert.ok(impactedBy(snap, propsIface.symbol_id).includes(parentMarkup.symbol_id));
  // Unrelated in-file declarations `Props` names (`TONES`, the `Snippet` import) are not targets.
  assert.ok(!parentMarkup.refs.some((e) => e.to === sym("src/Child.svelte", "module/TONES").symbol_id));
  // The nested `{#snippet icon()}` splits Parent's markup: the halves never share a display name.
  assert.equal(sym("src/Parent.svelte", "markup/markup#2").display_name, "markup#2");
  assert.ok(parentMarkup.refs.some((e) => e.to === sym("src/Parent.svelte", "import:./Child.svelte".replace(/^/, "instance/")).symbol_id));
  assert.ok(parentMarkup.refs.some((e) => e.to === sym("src/Parent.svelte", "instance/onSelect").symbol_id));

  // Deterministic.
  const again = svelteDialect.importFiles(root, ["src/Child.svelte", "src/Parent.svelte"], CTX);
  assert.deepEqual(again, snap);
});

function editBody(snap: Snapshot, id: string, body: string): Snapshot {
  const s = snap.symbols[id];
  assert.ok(s);
  return { ...snap, symbols: { ...snap.symbols, [id]: { ...s, body } } };
}

test("svelteDialect.analyzeSymbol re-extracts refs and contract after an edit", () => {
  const root = scratchRepo({
    "Child.svelte": fixture("valid/Child.svelte"),
    "Parent.svelte": fixture("valid/Parent.svelte"),
  });
  const snap = svelteDialect.importFiles(root, ["Child.svelte", "Parent.svelte"], CTX);
  const propsId = svelteSymbolId("Child.svelte", "instance/$props");
  const original = snap.symbols[propsId];
  assert.ok(original);

  // Unchanged body: analysis matches import.
  const same = svelteDialect.analyzeSymbol(snap, propsId, CTX);
  assert.deepEqual(same.refs, original.refs);
  assert.deepEqual(same.contract, original.contract);

  // Making `count` bindable changes the contract.
  const edited = editBody(snap, propsId, original.body.replace("count,", "count = $bindable(0),"));
  const after = svelteDialect.analyzeSymbol(edited, propsId, CTX);
  assert.notEqual(after.contract.contract_hash, original.contract.contract_hash);
  assert.match(after.contract.surface, /prop count\?:number bindable/);

  // Markup edit that drops <Child> drops the Instantiates edge.
  const markupId = svelteSymbolId("Parent.svelte", "markup/markup");
  const markup = snap.symbols[markupId];
  assert.ok(markup?.refs.some((e) => e.kind === "Instantiates" && e.to === propsId));
  // Re-analysis keeps the direct edge to Child's `interface Props`.
  const ifaceId = svelteSymbolId("Child.svelte", "instance/Props");
  assert.ok(svelteDialect.analyzeSymbol(snap, markupId, CTX).refs.some((e) => e.kind === "Instantiates" && e.to === ifaceId));
  const noChild = editBody(snap, markupId, "\n\n<section class=\"parent\">\n  <p>{total}</p>\n");
  const res = svelteDialect.analyzeSymbol(noChild, markupId, CTX);
  assert.ok(!res.refs.some((e) => e.kind === "Instantiates"));
  assert.ok(res.refs.some((e) => e.to === svelteSymbolId("Parent.svelte", "instance/total")));

  assert.throws(() => svelteDialect.analyzeSymbol(snap, "sym_missing", CTX), /unknown symbol/);
});

test("svelteDialect.parseSymbol classifies single symbol bodies", () => {
  const ok = (body: string) => {
    const r = svelteDialect.parseSymbol(body, CTX);
    assert.equal(r.ok, true, `${body}: ${JSON.stringify(r)}`);
    return r;
  };
  assert.deepEqual(
    [ok("\n\n  function f(a: number) { return a }").kind, ok("\n  let { a = $bindable() } = $props();").kind],
    ["function", "variable"],
  );
  assert.equal(ok("\n  let { a = $bindable() } = $props();").display_name, "$props");
  assert.match(ok("\n  let { a = $bindable() } = $props();").contract?.surface ?? "", /prop a\?:any bindable/);
  assert.equal(ok("\n  import X from './X.svelte'").kind, "import");
  assert.equal(ok("\n  $: doubled = n * 2").kind, "reactive");
  assert.equal(ok("\n  $effect(() => { go() })").kind, "effect");
  assert.equal(ok("\n  onMount(() => {})").kind, "statement");
  assert.equal(ok("<script lang=\"ts\">").kind, "script_open");
  assert.equal(ok("\n</script>").kind, "script_close");
  assert.equal(ok("<style lang=\"postcss\">p{}</style>").kind, "style");
  assert.equal(ok("{#snippet s(x)}<b>{x}</b>{/snippet}").kind, "snippet");
  assert.equal(ok("\n<p>Hello</p>\n").kind, "markup");
  assert.equal(ok("Hello").kind, "markup");
  assert.equal(ok("<svelte:options runes />").kind, "options");

  const bad = svelteDialect.parseSymbol("\n  function f( {", CTX);
  assert.equal(bad.ok, false);
  assert.equal(bad.syntax_error?.line, 2);
  const two = svelteDialect.parseSymbol("let a = 1;\nlet b = 2;", CTX);
  assert.equal(two.ok, false);
  assert.match(two.syntax_error?.message ?? "", /exactly one/);
  const unclosed = svelteDialect.parseSymbol("{#if a}\n<p/>", CTX);
  assert.equal(unclosed.ok, false);
  assert.equal(unclosed.syntax_error?.line, 1);
});

test("svelteDialect satisfies the SfcDialect shape", () => {
  assert.equal(svelteDialect.id, "svelte");
  for (const fn of ["splitBlocks", "importFiles", "parseSymbol", "analyzeSymbol"] as const) {
    assert.equal(typeof svelteDialect[fn], "function");
  }
});
