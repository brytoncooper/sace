import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

import { impactedBy } from "../index.js";
import { projectContainer } from "../project.js";
import type { SfcContext } from "../protocol.js";
import {
  analyzeVueSymbol,
  applyVueEdits,
  extractVue,
  extractVueContract,
  importVueFiles,
  mergeVueSources,
  parseVueSymbol,
  projectVueContainer,
  reconstructVue,
  splitVueBlocks,
  vueContainerContract,
  vueContainerId,
  vueDialect,
  vueSymbolId,
} from "../vue.js";

const HERE = path.dirname(fileURLToPath(import.meta.url));
/** `adapters/sfc/fixtures/vue` from `dist/__tests__` (or `src/__tests__`). */
const FIXTURES = path.resolve(HERE, "..", "..", "fixtures", "vue");
const read = (rel: string): string => fs.readFileSync(path.join(FIXTURES, rel), "utf8");
const CTX: SfcContext = { repoRoot: null, active: ["vue"], dialects: {} };

function assertPartition(source: string, rel = "X.vue"): ReturnType<typeof extractVue> {
  const ex = extractVue(source, rel);
  assert.equal(reconstructVue(ex), source, `${rel}: lossless`);
  let at = 0;
  for (const p of ex.parts) {
    assert.equal(p.start, at, `${rel}: ${p.key} starts where the previous part ended`);
    assert.equal(p.text, source.slice(p.start, p.end));
    at = p.end;
  }
  assert.equal(at, source.length);
  const keys = ex.parts.map((p) => p.key);
  assert.equal(new Set(keys).size, keys.length, `${rel}: unique keys`);
  return ex;
}

const RICH = `<!-- leading comment -->
<script lang="ts">
export default { name: 'Rich', inheritAttrs: false }
</script>

<script setup lang="ts" generic="T extends string">
import { ref, watch } from 'vue' // trailing comment
import type { Item } from './types'
import MyChild from './MyChild.vue'
import { useCounter } from '../composables/counter'

/** Number of clicks. */
const count = ref(0)
const { double, inc } = useCounter(count)
type Mode = 'a' | 'b'
enum Level { Low, High }
const props = defineProps({
  title: String,
  size: { type: Number, required: true },
  tags: { type: Array as PropType<string[]>, default: () => [] },
})
const emit = defineEmits<{ change: [id: number, label: string]; close: [] }>()
const model = defineModel<string>({ required: true })
const page = defineModel('page', { type: Number, default: 1 })
defineExpose({ count, inc })
watch(count, () => emit('change', count.value, 'x'))
function useLocal(x: T): T { return x }
class Box { v = 1 }
</script>

<template>
  <div :class="$style.root">
    <my-child :value="count" @close="inc" />
    <MyChild v-for="i in 3" :key="i" />
    <svg><clipPath id="c" /><foreignObject /></svg>
    <Transition><KeepAlive><component :is="'div'" /></KeepAlive></Transition>
    <template v-if="count > 1"><span>{{ double < 3 ? 'small' : 'big' }}</span></template>
    <slot name="header" :item="count" :index="1" />
    <slot />
    <slot :name="dyn" />
  </div>
</template>

<style module>
.root { color: red; }
</style>
<style scoped lang="scss">
.x { .y { color: blue; } }
</style>
<i18n lang="json">
{ "en": { "hi": "Hi" } }
</i18n>
`;

describe("splitVueBlocks", () => {
  it("returns blocks with exact offsets, lines and preserved attributes", () => {
    const src = read("valid/Child.vue");
    const blocks = splitVueBlocks(src);
    assert.deepEqual(
      blocks.map((b) => [b.kind, b.tag, b.lang, b.line, b.content_line, b.end_line]),
      [
        ["script_setup", "script", "ts", 1, 1, 29],
        ["template", "template", null, 31, 31, 37],
        ["style", "style", null, 39, 39, 47],
      ],
    );
    const [script, , style] = blocks;
    assert.deepEqual(script!.attrs, { setup: true, lang: "ts" });
    assert.equal(script!.open_tag, '<script setup lang="ts">');
    assert.equal(script!.setup, true);
    assert.equal(style!.scoped, true);
    assert.equal(src.slice(script!.start, script!.end).startsWith("<script setup"), true);
    assert.equal(src.slice(script!.end - 9, script!.end), "</script>");
    assert.equal(src.slice(style!.content_start, style!.content_end).trim().startsWith(".child {"), true);
  });

  it("handles generic, module, custom blocks and nested <template>", () => {
    const blocks = splitVueBlocks(RICH);
    assert.deepEqual(
      blocks.map((b) => b.kind),
      ["script", "script_setup", "template", "style", "style", "custom"],
    );
    assert.equal(blocks[1]!.attrs["generic"], "T extends string");
    assert.equal(blocks[3]!.module, "$style");
    assert.equal(blocks[4]!.lang, "scss");
    assert.equal(blocks[4]!.scoped, true);
    assert.equal(blocks[5]!.tag, "i18n");
    // The nested `<template v-if>` does not end the top-level template early.
    const tpl = blocks[2]!;
    assert.match(RICH.slice(tpl.content_start, tpl.content_end), /<slot :name="dyn" \/>/);
  });

  it("never throws and reports malformed files", () => {
    assert.deepEqual(vueDialect.splitBlocks(""), []);
    const unclosed = extractVue(read("malformed/UnclosedScript.vue"));
    assert.equal(unclosed.blocks[0]!.closed, false);
    assert.match(unclosed.diagnostics[0]!.message, /unclosed <script>/);
    const dup = extractVue(read("malformed/DuplicateTemplate.vue"));
    assert.deepEqual(dup.diagnostics, [{ line: 5, message: "duplicate <template> block" }]);
    const style = extractVue(read("malformed/UnterminatedStyle.vue"));
    assert.match(style.diagnostics[0]!.message, /unclosed <style>/);
  });
});

describe("lossless partition", () => {
  const cases: Record<string, string> = {
    rich: RICH,
    empty: "",
    textOnly: "just text, no blocks\n",
    crlf: '<script setup lang="ts">\r\nconst a = 1\r\nfunction f() {}\r\n</script>\r\n\r\n<template>\r\n  <p>{{ a }}</p>\r\n</template>\r\n',
    noTrailingNewline: "<template><p/></template><style>p{}</style>",
    oneLineScript: "<script>const a = 1; const b = 2</script>",
    emptyScript: '<script setup lang="ts"></script>\n<template><div/></template>\n',
    unicode: "<script setup>\nconst s = 'héllo 🌍'\n</script>\n<template><p>✓ {{ s }}</p></template>\n",
    trailingJunk: "<template><p/></template>\n<!-- end -->\ntrailing\n",
    srcScript: '<script src="./x.js"></script>\n<style src="./x.css" />\n',
  };
  for (const [name, src] of Object.entries(cases)) {
    it(`round-trips ${name}`, () => {
      assertPartition(src, `${name}.vue`);
    });
  }
  for (const rel of [
    "valid/Child.vue",
    "valid/Parent.vue",
    "mismatch/Parent.vue",
    "malformed/DuplicateTemplate.vue",
    "malformed/UnclosedScript.vue",
    "malformed/UnterminatedStyle.vue",
  ]) {
    it(`round-trips fixture ${rel}`, () => {
      assertPartition(read(rel), rel);
    });
  }

  it("gives one-line scripts separate statements", () => {
    const ex = assertPartition(cases["oneLineScript"]!);
    assert.deepEqual(
      ex.parts.map((p) => [p.kind, p.text]),
      [
        ["vue_script_open", "<script>"],
        ["const", "const a = 1;"],
        ["const", " const b = 2"],
        ["vue_script_close", "</script>"],
      ],
    );
  });

  it("keeps a same-line trailing comment with its statement", () => {
    const ex = extractVue(RICH);
    const imp = ex.parts.find((p) => p.key === "script_setup:import:vue")!;
    assert.equal(imp.text, "import { ref, watch } from 'vue' // trailing comment\n");
  });
});

describe("script decomposition", () => {
  it("decomposes <script setup> into top-level declarations with exact lines", () => {
    const ex = extractVue(read("valid/Child.vue"), "valid/Child.vue");
    assert.deepEqual(
      ex.parts.map((p) => [p.key, p.kind, p.display_name, p.source_line, p.end_line]),
      [
        ["script_setup:open", "vue_script_open", '<script setup lang="ts">', 1, 1],
        ["script_setup:import:vue", "import", "vue", 2, 2],
        ["script_setup:type:Props", "interface", "Props", 4, 8],
        ["script_setup:macro:defineProps", "vue_props", "props", 10, 10],
        ["script_setup:macro:defineEmits", "vue_emits", "emit", 12, 14],
        ["script_setup:value:formatLabel", "function", "formatLabel", 16, 18],
        ["script_setup:value:nextCount", "function", "nextCount", 20, 22],
        ["script_setup:value:shown", "const", "shown", 24, 24],
        ["script_setup:value:onClick", "function", "onClick", 26, 28],
        ["script_setup:close", "vue_script_close", "</script>", 29, 29],
        ["template", "vue_template", "<template>", 31, 37],
        ["style:scoped", "vue_style", "<style scoped>", 39, 47],
      ],
    );
    const fn = ex.parts.find((p) => p.display_name === "formatLabel")!;
    assert.equal(fn.text, "\nfunction formatLabel(label: string): string {\n  return label.trim().toUpperCase()\n}\n");
    assert.equal(fn.contract_surface, "function formatLabel(label: string): string");
    assert.equal(fn.symbol_id, vueSymbolId("valid/Child.vue", "script_setup:value:formatLabel"));
    const iface = ex.parts.find((p) => p.display_name === "Props")!;
    assert.equal(iface.visibility, "exported");
    assert.deepEqual(ex.parts[0]!.attrs, { setup: true, lang: "ts" });
  });

  it("classifies consts, composables, types, enums, classes, macros and statements", () => {
    const ex = extractVue(RICH, "Rich.vue");
    const byKey = new Map(ex.parts.map((p) => [p.key, p]));
    const get = (k: string) => {
      const p = byKey.get(k);
      assert.ok(p, `missing ${k}; have ${[...byKey.keys()].join(" | ")}`);
      return p;
    };
    assert.equal(get("script:export:default").kind, "export_default");
    assert.equal(get("script_setup:value:count").doc, "Number of clicks.");
    assert.equal(get("script_setup:value:count").source_line, 13);
    const comp = get("script_setup:value:double,inc");
    assert.equal(comp.composable, "useCounter");
    assert.deepEqual(comp.names, ["double", "inc"]);
    assert.equal(get("script_setup:type:Mode").kind, "type");
    assert.equal(get("script_setup:value:Level").kind, "enum");
    assert.equal(get("script_setup:value:Box").kind, "class");
    assert.equal(get("script_setup:macro:defineProps").kind, "vue_props");
    assert.equal(get("script_setup:macro:defineEmits").kind, "vue_emits");
    assert.equal(get("script_setup:macro:defineModel:modelValue").kind, "vue_model");
    assert.equal(get("script_setup:macro:defineModel:page").kind, "vue_model");
    assert.equal(get("script_setup:macro:defineExpose").kind, "vue_expose");
    assert.equal(get("script_setup:stmt:watch").kind, "statement");
    assert.equal(get("script_setup:value:useLocal").composable, "useLocal");
    assert.equal(get("script_setup:import:./MyChild.vue").kind, "import");
    assert.equal(get("style:module:$style").kind, "vue_style");
    assert.equal(get("style:scoped").attrs!["lang"], "scss");
    assert.equal(get("custom:i18n").kind, "vue_custom");
    // Leading top-level comment belongs to the first block's open tag.
    assert.ok(ex.parts[0]!.text.startsWith("<!-- leading comment -->\n<script"));
    assert.equal(ex.parts[0]!.source_line, 2);
  });
});

describe("contracts", () => {
  it("extracts type-based props with withDefaults, emits and template slots", () => {
    const c = extractVueContract(read("valid/Child.vue"));
    assert.equal(c.props_source, "type");
    assert.deepEqual(c.props, [
      { name: "label", type: "string", required: true, default: null },
      { name: "count", type: "number", required: true, default: null },
      { name: "tone", type: "'info' | 'warn'", required: false, default: "'info'" },
    ]);
    assert.deepEqual(c.emits, [{ name: "select", payload: "id: number" }]);
    assert.deepEqual(
      c.slots.map((s) => [s.name, s.line]),
      [
        ["icon", 33],
        ["default", 35],
      ],
    );
    assert.equal(
      c.surface,
      [
        "prop count: number",
        "prop label: string",
        "prop tone?: 'info' | 'warn' = 'info'",
        "emit select(id: number)",
        "slot default()",
        "slot icon()",
      ].join("\n"),
    );
    assert.match(c.contract_hash, /^[0-9a-f]{64}$/);
  });

  it("extracts runtime props, tuple emits, defineModel, exposes and slot props", () => {
    const c = extractVueContract(RICH);
    assert.equal(c.props_source, "runtime");
    assert.deepEqual(c.props, [
      { name: "title", type: "string", required: false, default: null },
      { name: "size", type: "number", required: true, default: null },
      { name: "tags", type: "string[]", required: false, default: "() => []" },
    ]);
    assert.deepEqual(c.emits, [
      { name: "change", payload: "id: number, label: string" },
      { name: "close", payload: "" },
    ]);
    assert.deepEqual(c.models, [
      { name: "modelValue", type: "string", required: true, default: null },
      { name: "page", type: "number", required: false, default: "1" },
    ]);
    assert.deepEqual(c.exposes, ["count", "inc"]);
    assert.deepEqual(
      c.slots.map((s) => [s.name, s.props]),
      [
        ["header", ["index", "item"]],
        ["default", []],
        ["[dyn]", []],
      ],
    );
  });

  it("handles array forms, call-signature unions, defineSlots and reactive destructure defaults", () => {
    const c = extractVueContract(`<script setup lang="ts">
type Ev = { (e: 'a' | 'b', n: number): void }
const { size = 'md' } = defineProps<{ size?: string; label: string }>()
const emit = defineEmits<Ev>()
defineSlots<{ row(props: { item: string }): any }>()
</script>`);
    assert.deepEqual(c.props, [
      { name: "size", type: "string", required: false, default: "'md'" },
      { name: "label", type: "string", required: true, default: null },
    ]);
    assert.deepEqual(c.emits, [
      { name: "a", payload: "n: number" },
      { name: "b", payload: "n: number" },
    ]);
    assert.deepEqual(c.slots.map((s) => [s.name, s.props, s.line]), [["row", ["{ item: string }"], 5]]);

    const arr = extractVueContract(`<script setup>\ndefineProps(['a', 'b'])\ndefineEmits(['go'])\n</script>`);
    assert.deepEqual(arr.props.map((p) => p.name), ["a", "b"]);
    assert.deepEqual(arr.emits, [{ name: "go", payload: null }]);
    assert.equal(arr.surface, "prop a?: any\nprop b?: any\nemit go(...)");
  });

  it("reports imported prop types as unresolved", () => {
    const c = extractVueContract(`<script setup lang="ts">\nimport type { P } from './p'\ndefineProps<P>()\n</script>`);
    assert.deepEqual(c.unresolved_types, ["P"]);
    assert.match(c.surface, /unresolved P/);
  });

  it("resolves interface extends between local types", () => {
    const c = extractVueContract(`<script setup lang="ts">
interface Base { id: number }
interface Props extends Base { name?: string }
defineProps<Props>()
</script>`);
    assert.deepEqual(
      c.props.map((p) => [p.name, p.type, p.required]),
      [
        ["id", "number", true],
        ["name", "string", false],
      ],
    );
  });

  it("extracts options-API props and emits", () => {
    const c = extractVueContract(`<script>
import { defineComponent } from 'vue'
export default defineComponent({
  props: { msg: { type: String, required: true } },
  emits: { save: (id) => true },
})
</script>`);
    assert.equal(c.props_source, "options");
    assert.deepEqual(c.props, [{ name: "msg", type: "string", required: true, default: null }]);
    assert.deepEqual(c.emits, [{ name: "save", payload: "id" }]);
  });

  it("is independent of declaration order and changes when the contract changes", () => {
    const a = extractVueContract(`<script setup lang="ts">\ndefineProps<{ a: string; b: number }>()\n</script>`);
    const b = extractVueContract(`<script setup lang="ts">\ndefineProps<{ b: number; a: string }>()\n</script>`);
    const c = extractVueContract(`<script setup lang="ts">\ndefineProps<{ a: string; b: string }>()\n</script>`);
    assert.equal(a.contract_hash, b.contract_hash);
    assert.notEqual(a.contract_hash, c.contract_hash);
  });

  it("puts each contract share on its symbol", () => {
    const ex = extractVue(read("valid/Child.vue"));
    const props = ex.parts.find((p) => p.kind === "vue_props")!;
    assert.equal(props.visibility, "exported");
    assert.equal(props.contract_surface, "defineProps\nprop count: number\nprop label: string\nprop tone?: 'info' | 'warn' = 'info'");
    assert.deepEqual(
      ex.slots.map((s) => [s.key, s.kind, s.source_line, s.text, s.partition]),
      [
        ["template:slot:icon", "vue_slot", 33, '<slot name="icon" />', false],
        ["template:slot:default", "vue_slot", 35, "<slot />", false],
      ],
    );
  });
});

describe("cross-component references", () => {
  it("resolves template tags (PascalCase and kebab-case) to imports", () => {
    const parent = extractVue(read("valid/Parent.vue"), "valid/Parent.vue");
    assert.deepEqual(parent.templateRefs, [
      {
        tag: "Child",
        component: "Child",
        line: 14,
        start: read("valid/Parent.vue").indexOf("<Child"),
        import: { source: "./Child.vue", local: "Child", symbol_key: "script_setup:import:./Child.vue" },
      },
    ]);
    assert.deepEqual(
      parent.imports.map((i) => [i.source, i.is_component, i.line, i.specifiers]),
      [
        ["vue", false, 2, [{ imported: "ref", local: "ref", type_only: false }]],
        ["./Child.vue", true, 3, [{ imported: "default", local: "Child", type_only: false }]],
      ],
    );
    const rich = extractVue(RICH);
    assert.deepEqual(
      rich.templateRefs.map((r) => [r.tag, r.component, r.import?.local ?? null]),
      [
        ["my-child", "MyChild", "MyChild"],
        ["MyChild", "MyChild", "MyChild"],
      ],
    );
  });

  it("imports fixtures into a snapshot with Instantiates edges and byte-exact projection", () => {
    const snap = importVueFiles(path.join(FIXTURES, "valid"), ["Child.vue", "Parent.vue", "Missing.vue"]);
    assert.deepEqual(Object.keys(snap.containers).sort(), [vueContainerId("Child.vue"), vueContainerId("Parent.vue")].sort());
    for (const rel of ["Child.vue", "Parent.vue"]) {
      const ctr = snap.containers[vueContainerId(rel)]!;
      assert.equal(ctr.language, "vue");
      assert.equal(ctr.kind, "vue_component");
      for (const id of ctr.members) assert.equal(snap.symbols[id]!.language, "vue");
      const proj = projectVueContainer(snap, ctr.container_id);
      assert.equal(proj.files[rel], read(`valid/${rel}`), `${rel} projects byte-exact`);
      const maps = proj.maps[rel]!;
      assert.equal(maps[maps.length - 1]!.end_byte, Buffer.byteLength(read(`valid/${rel}`)));
      // `line_offset` is the 1-based start line, identical to the wire `project_container`.
      const text = read(`valid/${rel}`);
      for (const m of maps) {
        const startLine = Buffer.from(text).subarray(0, m.start_byte).toString("utf8").split("\n").length;
        assert.equal(m.line_offset, startLine, `${rel}: line_offset at byte ${m.start_byte}`);
      }
      assert.deepEqual(maps, projectContainer(snap, ctr.container_id).maps[rel]);
    }
    const parent = snap.containers[vueContainerId("Parent.vue")]!;
    assert.deepEqual(parent.dep_order, [{ container_id: vueContainerId("Child.vue"), side_effect_only: false }]);

    const childSym = (key: string): string => vueSymbolId("Child.vue", key);
    const tpl = snap.symbols[vueSymbolId("Parent.vue", "template")]!;
    const inst = tpl.refs.filter((r) => r.kind === "Instantiates").map((r) => r.to).sort();
    assert.deepEqual(
      inst,
      [
        childSym("script_setup:macro:defineProps"),
        childSym("script_setup:macro:defineEmits"),
        // `defineProps<Props>()` names `interface Props`: a direct edge, so adding a required prop
        // to the interface re-checks Parent (not parent -> `defineProps` -> `Props`).
        childSym("script_setup:type:Props"),
        childSym("template:slot:icon"),
        childSym("template:slot:default"),
      ].sort(),
    );
    assert.ok(impactedBy(snap, childSym("script_setup:type:Props")).includes(tpl.symbol_id));
    assert.ok(tpl.refs.some((r) => r.to === vueSymbolId("Parent.vue", "script_setup:value:onSelect") && r.kind === "Calls"));
    assert.ok(tpl.refs.some((r) => r.to === vueSymbolId("Parent.vue", "script_setup:import:./Child.vue")));

    const shown = snap.symbols[childSym("script_setup:value:shown")]!;
    assert.deepEqual(
      shown.refs.filter((r) => r.kind === "Calls").map((r) => r.to).sort(),
      [childSym("script_setup:import:vue"), childSym("script_setup:value:formatLabel"), childSym("script_setup:value:nextCount")].sort(),
    );
    const slot = snap.symbols[childSym("template:slot:icon")]!;
    assert.equal(slot.parent_id, childSym("template"));
    assert.equal(slot.kind, "vue_slot");
    assert.equal(vueContainerContract(snap, vueContainerId("Child.vue")).surface, extractVueContract(read("valid/Child.vue")).surface);
  });

  it("marks components missing from the import set as Unresolved", () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "sace-vue-"));
    try {
      fs.copyFileSync(path.join(FIXTURES, "mismatch", "Parent.vue"), path.join(tmp, "Parent.vue"));
      const snap = vueDialect.importFiles(tmp, ["Parent.vue"], CTX);
      const tpl = snap.symbols[vueSymbolId("Parent.vue", "template")]!;
      assert.deepEqual(
        tpl.refs.filter((r) => r.kind === "Unresolved"),
        [{ to: "vue:../valid/Child.vue", kind: "Unresolved" }],
      );
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});

describe("concurrent edits", () => {
  const base = read("valid/Child.vue");
  const editFn = (src: string, key: string, from: string, to: string): string => {
    const part = extractVue(src).parts.find((p) => p.key === key)!;
    assert.ok(part.text.includes(from));
    return applyVueEdits(src, { [key]: part.text.replace(from, to) });
  };

  it("merges two agents editing two functions of one <script setup> with 0 conflicts", () => {
    const a = editFn(base, "script_setup:value:formatLabel", "toUpperCase()", "toLowerCase()");
    const b = editFn(base, "script_setup:value:nextCount", "count + 1", "count + 2");
    const r = mergeVueSources(base, a, b);
    assert.deepEqual(r.conflicts, []);
    assert.ok(r.merged!.includes("toLowerCase()") && r.merged!.includes("count + 2"));
    assert.equal(r.merged, base.replace("toUpperCase()", "toLowerCase()").replace("count + 1", "count + 2"));
  });

  it("merges script, template and style edits with 0 conflicts", () => {
    const a = editFn(base, "script_setup:value:onClick", "props.count", "props.count + 1");
    const b = editFn(base, "template", "{{ shown }}", "{{ shown }}!");
    const c = editFn(b, "style:scoped", "4px 8px", "6px 10px");
    const r = mergeVueSources(base, a, c);
    assert.deepEqual(r.conflicts, []);
    assert.equal(r.merged, base.replace("emit('select', props.count)", "emit('select', props.count + 1)").replace("{{ shown }}", "{{ shown }}!").replace("4px 8px", "6px 10px"));
  });

  it("merges an added function on one side with an edit on the other", () => {
    const fn = extractVue(base).parts.find((p) => p.key === "script_setup:value:nextCount")!;
    const a = applyVueEdits(base, { [fn.key]: `${fn.text}\nfunction reset(): number {\n  return 0\n}\n` });
    const b = editFn(base, "script_setup:value:formatLabel", "trim()", "trimStart()");
    const r = mergeVueSources(base, a, b);
    assert.deepEqual(r.conflicts, []);
    const merged = extractVue(r.merged!);
    assert.ok(merged.parts.some((p) => p.key === "script_setup:value:reset"));
    assert.ok(r.merged!.includes("trimStart()"));
  });

  it("reports a conflict only when both agents edit the same symbol differently", () => {
    const a = editFn(base, "script_setup:value:nextCount", "count + 1", "count + 2");
    const b = editFn(base, "script_setup:value:nextCount", "count + 1", "count + 3");
    assert.deepEqual(mergeVueSources(base, a, b), { merged: null, conflicts: ["script_setup:value:nextCount"] });
    assert.deepEqual(mergeVueSources(base, a, a).conflicts, []);
  });

  it("changing block attributes is isolated to the open-tag symbol", () => {
    const a = applyVueEdits(base, { "script_setup:open": '<script setup lang="tsx">\n' });
    const b = editFn(base, "script_setup:value:nextCount", "count + 1", "count + 2");
    const r = mergeVueSources(base, a, b);
    assert.deepEqual(r.conflicts, []);
    assert.ok(r.merged!.startsWith('<script setup lang="tsx">\n'));
    assert.equal(splitVueBlocks(r.merged!)[0]!.lang, "tsx");
  });
});

describe("parseSymbol / analyzeSymbol", () => {
  it("classifies script statements and blocks", () => {
    const fn = vueDialect.parseSymbol("/** Doc. */\nfunction f(a: number): string {\n  return `${a}`\n}", CTX);
    assert.equal(fn.ok, true);
    assert.equal(fn.kind, "function");
    assert.equal(fn.display_name, "f");
    assert.equal(fn.doc, "Doc.");
    assert.equal(fn.contract!.surface, "function f(a: number): string");
    assert.equal(fn.contract!.language, "vue");

    const props = parseVueSymbol("const props = defineProps<{ a: string }>()");
    assert.equal(props.kind, "vue_props");
    assert.equal(props.visibility, "exported");
    assert.equal(props.contract!.surface, "defineProps\nprop a: string");

    const style = parseVueSymbol("\n<style scoped lang=\"scss\">\n.a { b: c }\n</style>\n");
    assert.deepEqual([style.ok, style.kind, style.contract!.surface], [true, "vue_style", '<style lang="scss" scoped>']);
    const tpl = parseVueSymbol("<template><slot name=\"x\" /></template>");
    assert.equal(tpl.kind, "vue_template");
    assert.equal(tpl.contract!.surface, "<template>\nslot x()");
    assert.equal(parseVueSymbol('<script setup lang="ts">\n').kind, "vue_script_open");
    assert.equal(parseVueSymbol("</script>\n").kind, "vue_script_close");
  });

  it("reports syntax errors with body-relative lines", () => {
    const bad = parseVueSymbol("function f( {\n  return 1\n}");
    assert.equal(bad.ok, false);
    assert.ok(bad.syntax_error && bad.syntax_error.line >= 1);
    assert.equal(parseVueSymbol("const a = 1\nconst b = 2").ok, false);
    assert.equal(parseVueSymbol("<style>\n.a {}\n").ok, false);
    assert.equal(parseVueSymbol("<template></template><style></style>").ok, false);
  });

  it("re-analyses an edited symbol against the snapshot", () => {
    const snap = importVueFiles(path.join(FIXTURES, "valid"), ["Child.vue", "Parent.vue"]);
    const id = vueSymbolId("Child.vue", "script_setup:macro:defineProps");
    const before = analyzeVueSymbol(snap, id);
    assert.equal(before.contract.contract_hash, snap.symbols[id]!.contract.contract_hash);
    assert.deepEqual(before.refs, snap.symbols[id]!.refs);

    // Agent adds an extra required prop to the interface: the props symbol's contract changes.
    const ifaceId = vueSymbolId("Child.vue", "script_setup:type:Props");
    const iface = snap.symbols[ifaceId]!;
    snap.symbols[ifaceId] = { ...iface, body: iface.body.replace("  count: number\n", "  count: number\n  size: number\n") };
    const after = vueDialect.analyzeSymbol(snap, id, CTX);
    assert.match(after.contract.surface, /prop size: number/);
    assert.notEqual(after.contract.contract_hash, before.contract.contract_hash);

    // Template refs survive analysis (Parent -> Child contract symbols).
    const tplId = vueSymbolId("Parent.vue", "template");
    assert.deepEqual(analyzeVueSymbol(snap, tplId).refs, snap.symbols[tplId]!.refs);

    // Slot children analyse to their own contract.
    const slot = analyzeVueSymbol(snap, vueSymbolId("Child.vue", "template:slot:icon"));
    assert.equal(slot.contract.surface, "slot icon()");
  });

  it("exposes the dialect contract", () => {
    assert.equal(vueDialect.id, "vue");
    for (const m of ["splitBlocks", "importFiles", "parseSymbol", "analyzeSymbol"] as const) assert.equal(typeof vueDialect[m], "function");
  });
});
