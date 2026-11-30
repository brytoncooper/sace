import { test } from "node:test";
import assert from "node:assert/strict";

import { renameFragment, renameMarkup, renameScript, renameSfc, renameSymbolBody, sniffDialect } from "../rename.js";
import type { SfcContext } from "../protocol.js";

const CTX: SfcContext = { repoRoot: null, active: ["vue", "svelte", "astro"], dialects: {} };

// ── Vue ──────────────────────────────────────────────────────────────────────────────────────────

test("vue: renames script setup + every template binding form, leaves comments/strings/members", () => {
  const src = [
    '<script setup lang="ts">',
    "// foo is the counter",
    "import { ref } from 'vue'",
    "const foo = ref(0) /* foo */",
    "const label = 'foo' + \"foo\" + `foo ${foo.value}`",
    "const obj = { foo, foo: 1, bar: foo, foobar: 2, foo_: 3 }",
    "const { foo: other } = obj; obj.foo; obj?.foo",
    "const re = /foo/g",
    "function inc(): void { foo.value++ }",
    "</script>",
    "",
    "<template>",
    "  <!-- foo stays in comments -->",
    '  <div class="foo" title="foo" :title="foo" v-bind:id="foo + 1" @click="foo++" v-on:keyup="inc(foo)">',
    '    <p v-if="foo > 1" v-for="(x, i) in foo" :key="i">{{ foo }} foo {{ `${foo}` }}</p>',
    '    <Child :[foo]="1" :foo v-model="foo" #default="{ foo }">{{ foo.bar }}</Child>',
    "  </div>",
    "</template>",
    "",
    "<style scoped>",
    "/* v-bind(foo) in a comment */",
    ".a { color: v-bind(foo); width: v-bind('foo.w'); content: \"foo\" }",
    "</style>",
    "",
  ].join("\n");
  const expected = [
    '<script setup lang="ts">',
    "// foo is the counter",
    "import { ref } from 'vue'",
    "const count = ref(0) /* foo */",
    "const label = 'foo' + \"foo\" + `foo ${count.value}`",
    "const obj = { foo: count, foo: 1, bar: count, foobar: 2, foo_: 3 }",
    "const { foo: other } = obj; obj.foo; obj?.foo",
    "const re = /foo/g",
    "function inc(): void { count.value++ }",
    "</script>",
    "",
    "<template>",
    "  <!-- foo stays in comments -->",
    '  <div class="foo" title="foo" :title="count" v-bind:id="count + 1" @click="count++" v-on:keyup="inc(count)">',
    '    <p v-if="count > 1" v-for="(x, i) in count" :key="i">{{ count }} foo {{ `${count}` }}</p>',
    '    <Child :[count]="1" :foo="count" v-model="count" #default="{ foo: count }">{{ count.bar }}</Child>',
    "  </div>",
    "</template>",
    "",
    "<style scoped>",
    "/* v-bind(foo) in a comment */",
    ".a { color: v-bind(count); width: v-bind('count.w'); content: \"foo\" }",
    "</style>",
    "",
  ].join("\n");
  const r = renameSfc(src, "vue", "foo", "count");
  assert.equal(r.body, expected);
  assert.equal(r.replacements, r.edits.length);
  assert.deepEqual(
    [...new Set(r.edits.map((e) => e.region))].sort(),
    ["script", "style", "template"],
  );
  // Edit coordinates point at the original text, in bytes and lines.
  const buf = Buffer.from(src, "utf8");
  for (const e of r.edits) {
    assert.equal(buf.subarray(e.start_byte, e.end_byte).toString("utf8"), e.old_text);
    assert.equal(src.slice(0, e.start).split("\n").length, e.line);
  }
});

test("vue: options-API script, pug templates and custom blocks", () => {
  const src = '<script>\nexport default { data() { return { n: foo } } }\n</script>\n<template lang="pug">\np {{ foo }}\n</template>\n<i18n>{"foo": 1}</i18n>\n';
  const r = renameSfc(src, "vue", "foo", "bar");
  assert.equal(r.body, src.replace("n: foo", "n: bar"));
  assert.equal(r.replacements, 1);
});

// ── Svelte ───────────────────────────────────────────────────────────────────────────────────────

test("svelte: scripts, stores, blocks, shorthand attrs and directives", () => {
  const src = [
    '<script context="module" lang="ts">',
    "  export const foo = writable(0) // foo",
    "</script>",
    "",
    "<script lang=\"ts\">",
    "  import Child from './Child.svelte'",
    "  $: doubled = $foo * 2",
    "  const s = 'foo'",
    "  function foo2() { return foo }",
    "</script>",
    "",
    "<!-- foo -->",
    '<p class="foo" title="n={foo} {"foo"}" class:foo style:foo bind:foo use:foo transition:foo|local>',
    "  {foo} {$foo} foo {foo.length} {@html foo}",
    "</p>",
    "{#if foo > 1}<Child {foo} {...foo} on:click={() => foo.set(1)} bind:value={foo} />{:else if foo}x{/if}",
    "{#each foo as { foo, id } (id)}{foo}{/each}",
    "",
    "<style>",
    "  .foo { color: red }",
    "</style>",
    "",
  ].join("\n");
  const expected = [
    '<script context="module" lang="ts">',
    "  export const store = writable(0) // foo",
    "</script>",
    "",
    "<script lang=\"ts\">",
    "  import Child from './Child.svelte'",
    "  $: doubled = $store * 2",
    "  const s = 'foo'",
    "  function foo2() { return store }",
    "</script>",
    "",
    "<!-- foo -->",
    '<p class="foo" title="n={store} {"foo"}" class:foo={store} style:foo={store} bind:foo={store} use:store transition:store|local>',
    "  {store} {$store} foo {store.length} {@html store}",
    "</p>",
    "{#if store > 1}<Child foo={store} {...store} on:click={() => store.set(1)} bind:value={store} />{:else if store}x{/if}",
    "{#each store as { foo: store, id } (id)}{store}{/each}",
    "",
    "<style>",
    "  .foo { color: red }",
    "</style>",
    "",
  ].join("\n");
  assert.equal(renameSfc(src, "svelte", "foo", "store").body, expected);
});

test("svelte: component tags follow a renamed import", () => {
  const src = "<script>\n  import Child from './Child.svelte'\n</script>\n<Child.Item/><Child a={1}>Child</Child><Children/>\n";
  const r = renameSfc(src, "svelte", "Child", "Kid");
  assert.equal(r.body, "<script>\n  import Kid from './Child.svelte'\n</script>\n<Kid.Item/><Kid a={1}>Child</Kid><Children/>\n");
  assert.equal(r.replacements, 4);
});

// ── Astro ────────────────────────────────────────────────────────────────────────────────────────

test("astro: frontmatter, JSX expressions and attributes; client scripts and styles untouched", () => {
  const src = [
    "---",
    "import Card from './Card.astro'",
    "const items = ['items']",
    "// items",
    "---",
    '<ul class="items" data-x=`n-${items.length}`>',
    "  {items.map((item) => <li title={items[0]} data-items=\"items\">{item} items {items.length}</li>)}",
    "</ul>",
    "<Card {items} {...items} list={items} />",
    '<style is:global define:vars={{ items }}>.items { color: red }</style>',
    "<script>\n  const items = document.querySelectorAll('li')\n</script>",
    "",
  ].join("\n");
  const expected = [
    "---",
    "import Card from './Card.astro'",
    "const entries = ['items']",
    "// items",
    "---",
    '<ul class="items" data-x=`n-${entries.length}`>',
    "  {entries.map((item) => <li title={entries[0]} data-items=\"items\">{item} items {entries.length}</li>)}",
    "</ul>",
    "<Card items={entries} {...entries} list={entries} />",
    '<style is:global define:vars={{ items: entries }}>.items { color: red }</style>',
    "<script>\n  const items = document.querySelectorAll('li')\n</script>",
    "",
  ].join("\n");
  assert.equal(renameSfc(src, "astro", "items", "entries").body, expected);
  const withClient = renameSfc(src, "astro", "items", "entries", { includeAstroClientScripts: true }).body;
  assert.ok(withClient.includes("const entries = document.querySelectorAll('li')"));
});

// ── JS details ───────────────────────────────────────────────────────────────────────────────────

test("script: class / interface / enum members and keys are not bindings", () => {
  const src = [
    "class A { foo = foo; static foo() { return foo } get foo() { return this.foo } }",
    "interface I { foo: Foo; foo?(): void }",
    "type T = { foo: typeof foo }",
    "enum E { foo, bar = foo }",
    "const o = { foo() {}, get foo() { return 1 }, async foo() {}, [foo]: foo, ...foo }",
    "label: for (const foo of foo) break label",
    "x = a ? foo : b",
  ].join("\n");
  const expected = [
    "class A { foo = bar; static foo() { return bar } get foo() { return this.foo } }",
    "interface I { foo: Foo; foo?(): void }",
    "type T = { foo: typeof bar }",
    "enum E { foo, bar = bar }",
    "const o = { foo() {}, get foo() { return 1 }, async foo() {}, [bar]: bar, ...bar }",
    "label: for (const bar of bar) break label",
    "x = a ? bar : b",
  ].join("\n");
  assert.equal(renameScript(src, "foo", "bar").body, expected);
});

test("script: imports/exports, unicode identifiers, svelte-only $store handling", () => {
  assert.equal(
    renameScript("import { foo, x as foo2 } from 'm'\nexport { foo }\nconst $foo = 1", "foo", "bar").body,
    "import { bar, x as foo2 } from 'm'\nexport { bar }\nconst $foo = 1",
  );
  assert.equal(renameScript("const $foo = foo", "foo", "bar", "svelte").body, "const $bar = bar");
  assert.equal(renameScript("const café = 1; cafés + café", "café", "naïve").body, "const naïve = 1; cafés + naïve");
});

test("rename rejects invalid identifiers and is a no-op for identical names", () => {
  assert.throws(() => renameSfc("<p/>", "vue", "foo", "1bad"), /not a valid identifier/);
  assert.throws(() => renameScript("x", "a-b", "c"), /not a valid identifier/);
  const same = renameSfc("<script>foo</script>", "vue", "foo", "foo");
  assert.deepEqual(same, { body: "<script>foo</script>", replacements: 0, edits: [] });
});

test("rename is reversible when no shorthand expansion happens", () => {
  const src = '<script setup>\nconst foo = 1\n</script>\n<template><p :a="foo">{{ foo }}</p></template>\n';
  const there = renameSfc(src, "vue", "foo", "qux").body;
  assert.equal(renameSfc(there, "vue", "qux", "foo").body, src);
});

// ── rename_symbol_body over symbol-shaped fragments ─────────────────────────────────────────────

test("renameSymbolBody handles statement, block and markup symbol bodies", () => {
  // A script statement symbol (leading trivia included).
  assert.deepEqual(renameSymbolBody("\n  // total\n  let total = $state(3)\n", "total", "sum", true, "svelte", CTX), {
    body: "\n  // total\n  let sum = $state(3)\n",
    replacements: 1,
  });
  // A whole Vue template block symbol.
  assert.deepEqual(renameSymbolBody('<template>\n  <Child :count="total" />\n</template>\n', "total", "sum", false, "vue", CTX), {
    body: '<template>\n  <Child :count="sum" />\n</template>\n',
    replacements: 1,
  });
  // A bare Vue template fragment (not starting with a top-level block).
  assert.equal(renameSymbolBody('\n<div v-if="total">{{ total }}</div>', "total", "sum", false, "vue", CTX).body, '\n<div v-if="sum">{{ sum }}</div>');
  // A Svelte markup region / snippet symbol.
  assert.equal(
    renameSymbolBody("{#snippet icon()}<b>{total}</b>{/snippet}", "total", "sum", false, "svelte", CTX).body,
    "{#snippet icon()}<b>{sum}</b>{/snippet}",
  );
  // A Svelte script_open tag symbol: nothing to rename.
  assert.equal(renameSymbolBody('<script lang="ts">', "total", "sum", false, "svelte", CTX).replacements, 0);
  // Astro frontmatter symbol with an unknown dialect (sniffed).
  assert.equal(renameSymbolBody("---\nconst total = 3\n---\n", "total", "sum", true, null, CTX).body, "---\nconst sum = 3\n---\n");
  // Astro `frontmatter_open` symbol: opening fence + first statement, no closing fence.
  assert.deepEqual(renameSymbolBody("---\nimport Child from './Child.astro'\n", "Child", "Kid", false, "astro", CTX), {
    body: "---\nimport Kid from './Child.astro'\n",
    replacements: 1,
  });
  assert.equal(renameSymbolBody("---\n", "Child", "Kid", false, "astro", CTX).replacements, 0);
  // Astro markup with an unknown dialect.
  assert.equal(renameFragment("<p>{total}</p>", null, "total", "sum").body, "<p>{sum}</p>");
  assert.equal(renameMarkup("<p>{{ total }}</p>", "vue", "total", "sum").body, "<p>{{ sum }}</p>");
});

test("sniffDialect", () => {
  assert.equal(sniffDialect("---\nx\n---"), "astro");
  assert.equal(sniffDialect("{#if a}{/if}"), "svelte");
  assert.equal(sniffDialect('<p v-if="a">{{ a }}</p>'), "vue");
  assert.equal(sniffDialect("const a = 1"), "astro");
});

test("rename on the real fixtures renames every use and keeps everything else byte-identical", () => {
  const vue = [
    '<script setup lang="ts">',
    "import Child from './Child.vue'",
    "const total = ref(3)",
    "function onSelect(id: number): void {",
    "  total.value = id + 1",
    "}",
    "</script>",
    "<template>",
    '  <Child label="Apples" :count="total" tone="warn" @select="onSelect"><template #icon><span>*</span></template></Child>',
    "</template>",
  ].join("\n");
  const r = renameSfc(vue, "vue", "total", "sum");
  assert.equal(r.replacements, 3);
  assert.equal(r.body, vue.replaceAll("total", "sum"));
  const k = renameSfc(vue, "vue", "Child", "Kid");
  assert.equal(k.body, vue.replace("import Child", "import Kid").replace("<Child ", "<Kid ").replace("</Child>", "</Kid>"));
});
