import { test } from "node:test";
import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as path from "node:path";
import { fileURLToPath } from "node:url";

import {
  SourceIndex,
  lexJs,
  orderedMembers,
  projectContainer,
  projectParts,
  projectSource,
  splitSfc,
  utf8Length,
  verifyRoundTrip,
} from "../project.js";
import type { SfcRegion, SfcSplit } from "../project.js";
import type { Container, Snapshot, SfcContext, SfcDialectId, SymbolMapEntry, SymbolVersion } from "../protocol.js";

const CTX: SfcContext = { repoRoot: null, active: ["vue", "svelte", "astro"], dialects: {} };

/** `adapters/sfc/fixtures`, found by walking up from this file (works from `src/` or `dist/`). */
function fixturesDir(): string | null {
  let dir = path.dirname(fileURLToPath(import.meta.url));
  for (let k = 0; k < 6; k++) {
    const cand = path.join(dir, "fixtures");
    if (fs.existsSync(cand) && fs.existsSync(path.join(dir, "package.json"))) return cand;
    dir = path.dirname(dir);
  }
  for (const cand of [path.join(process.cwd(), "fixtures"), path.join(process.cwd(), "adapters", "sfc", "fixtures")]) {
    if (fs.existsSync(cand)) return cand;
  }
  return null;
}

function walk(dir: string): string[] {
  const out: string[] = [];
  for (const e of fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) out.push(...walk(p));
    else if (/\.(vue|svelte|astro)$/.test(e.name)) out.push(p);
  }
  return out;
}

function flavorOf(p: string): SfcDialectId {
  return p.endsWith(".vue") ? "vue" : p.endsWith(".svelte") ? "svelte" : "astro";
}

/** Maps tile `text` exactly, in order, with correct UTF-8 byte ends and 1-based start lines. */
function assertMapsTile(text: string, maps: readonly SymbolMapEntry[]): void {
  const buf = Buffer.from(text, "utf8");
  let at = 0;
  for (const m of maps) {
    assert.equal(m.start_byte, at, "maps must be contiguous");
    assert.ok(m.end_byte >= m.start_byte);
    const expectedLine = buf.subarray(0, m.start_byte).toString("utf8").split("\n").length;
    assert.equal(m.line_offset, expectedLine, `line_offset at byte ${m.start_byte}`);
    at = m.end_byte;
  }
  assert.equal(at, buf.length, "maps must end at the file's byte length");
}

function assertSplitInvariants(split: SfcSplit): void {
  let at = 0;
  const names = new Set<string>();
  for (const r of split.regions) {
    assert.equal(r.start, at, `region ${r.name} must start where the previous ended`);
    assert.ok(r.start <= r.contentStart && r.contentStart <= r.contentEnd && r.contentEnd <= r.end, `region ${r.name} bounds`);
    assert.ok(!names.has(r.name), `duplicate region name ${r.name}`);
    names.add(r.name);
    at = r.end;
  }
  assert.equal(at, split.source.length);
}

function region(split: SfcSplit, name: string): SfcRegion {
  const r = split.regions.find((x) => x.name === name);
  assert.ok(r, `missing region ${name}; have ${split.regions.map((x) => x.name).join(", ")}`);
  return r;
}

function content(split: SfcSplit, name: string): string {
  const r = region(split, name);
  return split.source.slice(r.contentStart, r.contentEnd);
}

// ── Fixture round-trips ──────────────────────────────────────────────────────────────────────────

test("every adapter fixture round-trips byte-for-byte with tiling maps", () => {
  const dir = fixturesDir();
  assert.ok(dir, "fixtures directory not found");
  const files = walk(dir);
  assert.ok(files.length >= 9, `expected fixtures, found ${files.length}`);
  for (const file of files) {
    const source = fs.readFileSync(file, "utf8");
    const flavor = flavorOf(file);
    const rt = verifyRoundTrip(source, flavor);
    assert.ok(rt.ok, `${file}: mismatch at ${rt.mismatchAt}`);
    const proj = projectSource(file, source);
    assert.equal(proj.text, source, file);
    assert.ok(Buffer.from(proj.text, "utf8").equals(fs.readFileSync(file)), `${file}: bytes differ`);
    assertMapsTile(proj.text, proj.maps);
    assertSplitInvariants(splitSfc(source, flavor));
  }
});

// ── Vue ──────────────────────────────────────────────────────────────────────────────────────────

const VUE = [
  "﻿<!-- leading comment: <template> is not a block here -->\r\n",
  '<script lang="ts">\r\nexport default { name: "Ü" } // </scrip\r\n</script>\r\n',
  '<script setup lang="ts">\r\nconst msg = "</template>"\r\nconst emoji = "🎉"\r\n</script>\r\n\r\n',
  '<template>\r\n  <div v-if="ok" :title="\'a > b\'">\r\n    <template v-for="x in xs" :key="x"><b>{{ x }}</b></template>\r\n',
  "    <!-- </template> inside a comment -->\r\n  </div>\r\n</template>\r\n",
  '<i18n lang="json">{ "en": { "hi": "</template>" } }</i18n>\r\n',
  '<style scoped lang="scss">\r\n.a { color: v-bind(color); } /* 🎨 */\r\n</style>\r\n',
  "<style module>\n.b{}\n</style>\n  ",
].join("");

test("vue: blocks, attributes, nested templates, comments, CRLF, BOM and emoji round-trip", () => {
  const split = splitSfc(VUE, "vue");
  assertSplitInvariants(split);
  const named = split.regions.filter((r) => r.kind !== "text").map((r) => `${r.kind}:${r.name}`);
  assert.deepEqual(named, [
    "comment:comment#1",
    "script:script",
    "script_setup:script_setup",
    "template:template",
    "custom:i18n",
    "style:style",
    "style:style#2",
  ]);
  assert.equal(region(split, "script").lang, "ts");
  assert.equal(region(split, "script_setup").lang, "ts");
  assert.equal(region(split, "style").lang, "scss");
  assert.ok(region(split, "style").attrs.some((a) => a.name === "scoped" && a.value === null));
  assert.ok(region(split, "style#2").attrs.some((a) => a.name === "module"));
  // The nested <template v-for> and the `</template>` in a comment / string do not end the block.
  assert.ok(content(split, "template").includes("</template></b>") === false);
  assert.ok(content(split, "template").includes("<template v-for"));
  assert.ok(content(split, "template").endsWith("</div>\r\n"));
  assert.ok(content(split, "script_setup").includes('"</template>"'));
  assert.equal(content(split, "i18n"), '{ "en": { "hi": "</template>" } }');

  const proj = projectSource("Comp.vue", VUE);
  assert.equal(proj.text, VUE);
  assertMapsTile(VUE, proj.maps);
  // Content byte spans locate exactly the block bodies.
  const buf = Buffer.from(VUE, "utf8");
  for (const s of proj.spans) {
    const r = region(split, s.name);
    assert.equal(buf.subarray(s.start_byte, s.end_byte).toString("utf8"), VUE.slice(r.start, r.end));
    assert.equal(buf.subarray(s.content_start_byte, s.content_end_byte).toString("utf8"), VUE.slice(r.contentStart, r.contentEnd));
  }
  const tpl = proj.spans.find((s) => s.name === "template");
  assert.ok(tpl);
  assert.equal(tpl.start_line, 10);
  assert.equal(tpl.content_start_line, 10);
  assert.equal(tpl.end_line, 15);
});

test("vue: unknown flavors are rejected and malformed sources still round-trip", () => {
  assert.throws(() => projectSource("x.txt", "<template></template>"));
  for (const src of [
    "<template><div>",
    "<script setup>\nconst a = 1",
    "<style scoped>.a{",
    "<template><template v-if='a'></template>",
    "<",
    "</template>",
    "<!-- open",
    "<script/>\n<template/>",
    "<template lang=\"pug\">\ndiv\n  template\n</template>",
  ]) {
    assert.ok(verifyRoundTrip(src, "vue").ok, JSON.stringify(src));
    assertSplitInvariants(splitSfc(src, "vue"));
  }
});

// ── Svelte ───────────────────────────────────────────────────────────────────────────────────────

const SVELTE = [
  '<script context="module" lang="ts">\n  export const prerender = true\n</script>\n\n',
  '<script lang="ts">\n  let count = $state(0)\n  const tag = "<style>"\n</script>\n\n',
  "<svelte:head>\n  <script>window.x = '</div>'</script>\n</svelte:head>\n",
  '<!-- markup comment <style> -->\n<p class:big={count > 3} title="{count > 1 ? \'}\' : \'>\'}">{count > 2 ? "<b>" : `}`}</p>\n',
  "{#if count > 1}<br>{:else if count}<hr/>{/if}\n",
  "<style>\n  :global(body) { margin: 0 }\n</style>\n",
].join("");

test("svelte: module/instance scripts, svelte:head scripts, tricky expressions, style", () => {
  const split = splitSfc(SVELTE, "svelte");
  assertSplitInvariants(split);
  const named = split.regions.filter((r) => r.kind !== "text").map((r) => `${r.kind}:${r.name}`);
  assert.deepEqual(named, ["script_module:script_module", "script:script", "template:template", "style:style"]);
  assert.equal(region(split, "script_module").attrs.find((a) => a.name === "context")?.value, "module");
  assert.ok(content(split, "template").startsWith("<svelte:head>"));
  assert.ok(content(split, "template").endsWith("{/if}"));
  assert.ok(content(split, "style").includes(":global(body)"));
  const proj = projectSource("C.svelte", SVELTE);
  assert.equal(proj.text, SVELTE);
  assertMapsTile(SVELTE, proj.maps);

  const svelte5 = "<script module>\nexport const a = 1\n</script>\n<script>let b = 2</script>\n<p>{b}</p>";
  const s5 = splitSfc(svelte5, "svelte");
  assert.deepEqual(s5.regions.filter((r) => r.kind !== "text").map((r) => r.name), ["script_module", "script", "template"]);
});

// ── Astro ────────────────────────────────────────────────────────────────────────────────────────

const ASTRO = [
  "---\nimport Card from '../Card.astro'\nconst items = ['a', 'b']\nconst sep = `---`\n---\n",
  "<ul>\n  {items.map((item) => <li data-x={item}>{item} it's <b>{'}'}</b></li>)}\n</ul>\n",
  "<Card title=`x ${items.length}` {...Astro.props} />\n",
  "<style is:global>\n  body { margin: 0 }\n</style>\n",
  '<script>\n  document.title = "</style>"\n</script>\n',
  "<style define:vars={{ color: 'red' }}>p { color: var(--color) }</style>",
].join("");

test("astro: frontmatter, JSX expressions, is:global style, client script, define:vars", () => {
  const split = splitSfc(ASTRO, "astro");
  assertSplitInvariants(split);
  const named = split.regions.filter((r) => r.kind !== "text").map((r) => `${r.kind}:${r.name}`);
  assert.deepEqual(named, ["frontmatter:frontmatter", "template:template", "style:style", "script:script", "style:style#2"]);
  assert.equal(content(split, "frontmatter"), "import Card from '../Card.astro'\nconst items = ['a', 'b']\nconst sep = `---`\n");
  assert.ok(region(split, "style").attrs.some((a) => a.name === "is:global"));
  assert.ok(region(split, "style#2").attrs.some((a) => a.name === "define:vars" && a.quote === "{"));
  assert.equal(content(split, "script"), '\n  document.title = "</style>"\n');
  const proj = projectSource("P.astro", ASTRO);
  assert.equal(proj.text, ASTRO);
  assertMapsTile(ASTRO, proj.maps);
  const fm = proj.spans.find((s) => s.name === "frontmatter");
  assert.ok(fm);
  assert.deepEqual([fm.start_line, fm.end_line, fm.content_start_line], [1, 5, 2]);

  // Unterminated frontmatter is not a frontmatter block, and still round-trips.
  for (const src of ["---\nconst a = 1\n<p/>", "  \n---\na\n---\n<p>{a</p>", "<style>", "{x.map(() => <li>)}"]) {
    assert.ok(verifyRoundTrip(src, "astro").ok, JSON.stringify(src));
  }
});

// ── Randomised round-trip ────────────────────────────────────────────────────────────────────────

function mulberry32(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

test("randomised splices of SFC fragments always round-trip and never throw", () => {
  const pieces = [
    "<template>", "</template>", "<script setup lang=\"ts\">", "<script context=\"module\">", "</script>", "<style scoped>", "</style>",
    "---\n", "{", "}", "{{", "}}", "<!--", "-->", "`", "${", "'", '"', "/", "/*", "*/", "//", "\n", "\r\n", "<", ">", "/>",
    "{#if a}", "{/if}", "<p>", "</p>", "<Foo {...x} a={b > c} />", "🎉", "Ü", "x = 1;", " ", "<br>", "</", "=",
  ];
  const rand = mulberry32(0x5ace);
  for (let iter = 0; iter < 600; iter++) {
    const n = 1 + Math.floor(rand() * 24);
    let src = "";
    for (let k = 0; k < n; k++) src += pieces[Math.floor(rand() * pieces.length)];
    for (const flavor of ["vue", "svelte", "astro"] as const) {
      const rt = verifyRoundTrip(src, flavor);
      assert.ok(rt.ok, `${flavor} ${JSON.stringify(src)} @${rt.mismatchAt}`);
      const proj = projectSource(`x.${flavor}`, src);
      assertMapsTile(src, proj.maps);
    }
  }
});

test("projection is deterministic", () => {
  for (const [p, s] of [["a.vue", VUE], ["b.svelte", SVELTE], ["c.astro", ASTRO]] as const) {
    assert.deepEqual(projectSource(p, s), projectSource(p, s));
  }
});

// ── projectContainer ─────────────────────────────────────────────────────────────────────────────

function sv(id: string, ctr: string, body: string, rank: number, alive = true): SymbolVersion {
  return {
    symbol_id: id, alive, language: "vue", kind: "block", display_name: id, namespace: "", container_id: ctr,
    parent_id: null, visibility: "public", body, doc: "", contract: { contract_hash: "", language: "vue", surface: "" },
    refs: [], order_rank: rank, body_hash: "", version_hash: "", body_commit: "", meta_commit: "", last_commit: "", sym_ver: 0,
  };
}

function snapshotFor(pathMeta: string, source: string, flavor: SfcDialectId): { snap: Snapshot; ids: string[] } {
  const split = splitSfc(source, flavor);
  const ids = split.regions.map((r, k) => `s${String(k).padStart(3, "0")}:${r.name}`);
  const symbols: Record<string, SymbolVersion> = {};
  split.regions.forEach((r, k) => {
    const id = ids[k] as string;
    symbols[id] = sv(id, "ctr1", source.slice(r.start, r.end), k * 10);
  });
  // Members deliberately shuffled + duplicated: order comes from (order_rank, symbol_id).
  const members = [...ids].reverse().concat(ids[0] ?? []);
  const container: Container = {
    container_id: "ctr1", language: flavor, kind: "file", path_meta: pathMeta, members, dep_order: [],
    ordering_sensitive: true, order_ver: 0, container_hash: "",
  };
  return { snap: { snapshot_id: "snap", symbols, containers: { ctr1: container } }, ids };
}

test("projectContainer reproduces each file byte-for-byte with exact symbol maps", () => {
  for (const [p, s, f] of [["src/A.vue", VUE, "vue"], ["src/B.svelte", SVELTE, "svelte"], ["src/C.astro", ASTRO, "astro"]] as const) {
    const { snap, ids } = snapshotFor(p, s, f);
    const out = projectContainer(snap, "ctr1", CTX);
    assert.deepEqual(Object.keys(out.files), [p]);
    assert.equal(out.files[p], s);
    const maps = out.maps[p] ?? [];
    assert.deepEqual(maps.map((m) => m.symbol_id), ids);
    assertMapsTile(s, maps);
    assert.deepEqual(projectContainer(snap, "ctr1", CTX), out, "deterministic");
  }
});

test("projectContainer skips dead / foreign / missing members and ties break on symbol_id", () => {
  const symbols: Record<string, SymbolVersion> = {
    b: sv("b", "c", "<style>\n.x{}\n</style>\n", 5),
    a: sv("a", "c", "<template><p/></template>\n", 5),
    dead: sv("dead", "c", "<i18n>{}</i18n>\n", 1, false),
    foreign: sv("foreign", "other", "<docs/>\n", 0),
    slot: { ...sv("slot", "c", "<slot/>", 5), kind: "vue_slot", parent_id: "a" },
    first: sv("first", "c", '<script setup lang="ts">\nconst é = "😀"\n</script>\n', 0),
  };
  const snap: Snapshot = {
    snapshot_id: "s",
    symbols,
    containers: {
      c: {
        container_id: "c", language: "vue", kind: "file", path_meta: "X.vue", members: ["b", "dead", "missing", "foreign", "a", "slot", "first", "a"],
        dep_order: [], ordering_sensitive: true, order_ver: 0, container_hash: "",
      },
    },
  };
  assert.deepEqual(orderedMembers(snap, "c").map((s) => s.symbol_id), ["first", "a", "b"]);
  const out = projectContainer(snap, "c", CTX);
  const text = '<script setup lang="ts">\nconst é = "😀"\n</script>\n<template><p/></template>\n<style>\n.x{}\n</style>\n';
  assert.equal(out.files["X.vue"], text);
  assert.deepEqual(out.maps["X.vue"], [
    { start_byte: 0, end_byte: 53, symbol_id: "first", line_offset: 1 },
    { start_byte: 53, end_byte: 79, symbol_id: "a", line_offset: 4 },
    { start_byte: 79, end_byte: 101, symbol_id: "b", line_offset: 5 },
  ]);
  assertMapsTile(text, out.maps["X.vue"] ?? []);
  assert.deepEqual(projectContainer(snap, "nope", CTX), { files: {}, maps: {} });
});

// ── Low-level helpers ────────────────────────────────────────────────────────────────────────────

test("utf8Length / SourceIndex agree with Buffer for multi-byte text", () => {
  const s = "aÜ€😀\r\nb\n\nz";
  assert.equal(utf8Length(s), Buffer.byteLength(s, "utf8"));
  const idx = new SourceIndex(s);
  for (let i = 0; i <= s.length; i++) {
    if (i > 0 && i < s.length && s.charCodeAt(i) >= 0xdc00 && s.charCodeAt(i) <= 0xdfff) continue;
    assert.equal(idx.byteAt(i), Buffer.byteLength(s.slice(0, i), "utf8"), `byteAt(${i})`);
    assert.equal(idx.lineAt(i), s.slice(0, i).split("\n").length, `lineAt(${i})`);
  }
  const parts = projectParts([{ symbol_id: "x", text: "a\nb\n" }, { symbol_id: null, text: "" }, { symbol_id: "y", text: "c" }]);
  assert.deepEqual(parts.spans.map((p) => [p.start_line, p.end_line]), [[1, 2], [3, 3], [3, 3]]);
});

test("lexJs skips strings, comments, regexes and template text; stops at an unmatched brace", () => {
  const src = "a + '}' /* } */ + /}/g.test(`}${ {b: 1}.b }`) // }\n}tail";
  const idents: string[] = [];
  const stop = lexJs(src, 0, { stopAtUnmatchedBrace: true, expression: true, onToken: (t) => t.type === "ident" && idents.push(t.value) });
  assert.equal(src.slice(stop), "}tail");
  assert.deepEqual(idents, ["a", "test", "b", "b"]);
});
