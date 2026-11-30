import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  astroContainerId,
  astroDialect,
  astroSymbolId,
  classifyAstroBody,
  extractAstro,
  extractAstroContracts,
  partitionAstro,
  reassembleAstro,
  splitAstroBlocks,
  type AstroSymbol,
} from "../astro.js";
import type { SfcContext, SymbolVersion } from "../protocol.js";

const here = path.dirname(fileURLToPath(import.meta.url));
const fixtures = path.resolve(here, "../../fixtures/astro");
const read = (rel: string): string => fs.readFileSync(path.join(fixtures, rel), "utf8");
const ctx: SfcContext = { repoRoot: fixtures, active: ["astro"], dialects: {} };

/** 1-based line of the first line containing `needle` (exact `source_line` oracle). */
function lineOf(src: string, needle: string): number {
  const idx = src.indexOf(needle);
  assert.ok(idx >= 0, `needle not found: ${needle}`);
  return src.slice(0, idx).split("\n").length;
}

function byKey(symbols: readonly AstroSymbol[], key: string): AstroSymbol {
  const s = symbols.find((x) => x.key === key);
  assert.ok(s, `missing symbol ${key}; have ${symbols.map((x) => x.key).join(", ")}`);
  return s;
}

function assertLossless(src: string): AstroSymbol[] {
  const { symbols } = partitionAstro(src);
  assert.equal(reassembleAstro(symbols), src);
  let pos = 0;
  for (const s of symbols) {
    assert.equal(s.start, pos, `gap/overlap before ${s.key}`);
    assert.equal(src.slice(s.start, s.end), s.text);
    assert.ok(s.source_line >= s.start_line && s.source_line <= s.end_line, `${s.key} source_line out of range`);
    pos = s.end;
  }
  assert.equal(pos, src.length);
  assert.equal(new Set(symbols.map((s) => s.key)).size, symbols.length, "keys are unique");
  return symbols;
}

// ── Partition ───────────────────────────────────────────────────────────────────────────────

test("Child fixture: frontmatter is decomposed per declaration with exact source lines", () => {
  const src = read("valid/Child.astro");
  const symbols = assertLossless(src);
  assert.deepEqual(
    symbols.map((s) => [s.key, s.kind, s.source_line]),
    [
      ["frontmatter:open", "frontmatter_open", 1],
      ["type:Props", "props", lineOf(src, "export interface Props")],
      ["value:title,count,tone", "props_binding", lineOf(src, "const { title")],
      ["value:formatTitle", "function", lineOf(src, "function formatTitle")],
      ["value:nextCount", "function", lineOf(src, "function nextCount")],
      ["value:shown", "variable", lineOf(src, "const shown")],
      ["frontmatter:close", "frontmatter_close", 19],
      ["template", "template", lineOf(src, "<article")],
      ["style", "style", lineOf(src, "<style>")],
      ["script", "script", lineOf(src, "<script>")],
    ],
  );
  const props = byKey(symbols, "type:Props");
  assert.equal(props.exported, true);
  assert.equal(props.namespace, "type");
  assert.ok(props.text.startsWith("export interface Props {"));
  assert.ok(byKey(symbols, "frontmatter:close").text.startsWith("---"));
});

test("Parent fixture: imports live in the frontmatter header", () => {
  const src = read("valid/Parent.astro");
  const symbols = assertLossless(src);
  const header = byKey(symbols, "frontmatter:open");
  assert.equal(header.text, "---\nimport Child from './Child.astro'\n");
  assert.deepEqual(header.names, ["Child"]);
  const total = byKey(symbols, "value:total");
  assert.equal(total.source_line, 4);
  assert.equal(total.text, "\nconst total: number = 3\n");
  assert.deepEqual(
    symbols.map((s) => s.key),
    ["frontmatter:open", "value:total", "frontmatter:close", "template", "style"],
  );
});

test("frontmatter: JSDoc, trailing comments, overloads, later imports, statements, exports", () => {
  const src = [
    "---", // 1
    "import Card from '../components/Card.astro';", // 2
    "import type { HTMLAttributes } from 'astro/types'; // types", // 3
    "import { getCollection } from 'astro:content';", // 4
    "", // 5
    "/** Page props. */", // 6
    "type Props = HTMLAttributes<'section'> & {", // 7
    "  /** heading */", // 8
    "  heading: string;", // 9
    "  readonly items?: string[];", // 10
    "  onPick(id: number): void;", // 11
    "};", // 12
    "", // 13
    "export const prerender = true;", // 14
    "export async function getStaticPaths() { return []; }", // 15
    "", // 16
    "/**", // 17
    " * Formats.", // 18
    " */", // 19
    "function fmt(v: string): string;", // 20
    "function fmt(v: number): string;", // 21
    "function fmt(v: unknown): string { return String(v); }", // 22
    "const { heading, items = [], ...rest } = Astro.props as Props;", // 23
    "import Extra from './Extra.astro';", // 24
    "if (!Astro.slots.has('footer')) { console.log(heading) }", // 25
    "const posts = await getCollection('blog'), n = posts.length; // tail", // 26
    "if (n === 0) return Astro.redirect('/404');", // 27
    "// trailing comment", // 28
    "---", // 29
    "<Card title={fmt(heading)} {...rest}><slot name=\"footer\">fallback</slot></Card>", // 30
    "",
  ].join("\n");
  const { symbols, diagnostics } = partitionAstro(src);
  assert.equal(reassembleAstro(symbols), src);
  assert.deepEqual(diagnostics, []);
  assert.deepEqual(
    symbols.map((s) => [s.key, s.kind, s.source_line]),
    [
      ["frontmatter:open", "frontmatter_open", 1],
      ["type:Props", "props", 7],
      ["value:prerender", "variable", 14],
      ["value:getStaticPaths", "function", 15],
      ["value:fmt", "function", 20],
      ["value:heading,items,rest", "props_binding", 23],
      ["import:./Extra.astro", "import", 24],
      ["stmt:1", "statement", 25],
      ["value:posts,n", "variable", 26],
      ["stmt:2", "statement", 27],
      ["frontmatter:close", "frontmatter_close", 29],
      ["template", "template", 30],
    ],
  );
  assert.ok(byKey(symbols, "frontmatter:open").text.includes("// types\n"));
  assert.ok(byKey(symbols, "value:posts,n").text.endsWith("// tail\n"));
  assert.ok(byKey(symbols, "frontmatter:close").text.startsWith("// trailing comment\n---"));
  assert.ok(byKey(symbols, "value:fmt").text.includes("unknown"), "overloads grouped with implementation");
  assert.equal(byKey(symbols, "value:prerender").exported, true);

  const c = extractAstroContracts(src);
  assert.equal(c.props.source, "type");
  assert.deepEqual(c.props.extends, ["HTMLAttributes<'section'>"]);
  assert.deepEqual(
    c.props.fields.map((f) => [f.name, f.type, f.optional, f.readonly, f.source_line]),
    [
      ["heading", "string", false, false, 9],
      ["items", "string[]", true, true, 10],
      ["onPick", "(id: number) => void", false, false, 11],
    ],
  );
  assert.deepEqual(
    c.astro_props.bindings.map((b) => [b.key, b.local, b.default]),
    [
      ["heading", "heading", null],
      ["items", "items", "[]"],
    ],
  );
  assert.equal(c.astro_props.rest, "rest");
  assert.deepEqual(c.slot_checks.map((s) => [s.name, s.method, s.source_line]), [["footer", "has", 25]]);
  assert.deepEqual(c.slots.map((s) => [s.name, s.has_fallback, s.source_line]), [["footer", true, 30]]);
  assert.deepEqual(c.exports.map((e) => e.name).sort(), ["getStaticPaths", "prerender"]);
  assert.deepEqual(
    c.imports.map((i) => [i.source, i.kind, i.source_line, i.symbol, i.type_only]),
    [
      ["../components/Card.astro", "astro", 2, "frontmatter:open", false],
      ["astro/types", "module", 3, "frontmatter:open", true],
      ["astro:content", "module", 4, "frontmatter:open", false],
      ["./Extra.astro", "astro", 24, "import:./Extra.astro", false],
    ],
  );
  assert.equal(c.components.length, 1);
  assert.deepEqual(
    { ...c.components[0] },
    {
      tag: "Card",
      local: "Card",
      source: "../components/Card.astro",
      import_kind: "astro",
      imported: "default",
      builtin: false,
      local_decl: false,
      resolved: true,
      directives: [],
      self_closing: false,
      source_line: 30,
      symbol: "template",
    },
  );
});

test("markup: style/script attributes, comments, expressions, directives, multiple blocks", () => {
  const src = [
    "---", // 1
    "import UI from '../ui';", // 2
    "import Counter from '../Counter.tsx';", // 3
    "const items = [1, 2];", // 4
    "const color = 'red';", // 5
    "---", // 6
    "<!-- <style>not a block</style> <Fake /> -->", // 7
    "<head>", // 8
    "  <style is:global lang=\"scss\">", // 9
    "    body { margin: 0 }", // 10
    "  </style>", // 11
    "</head>", // 12
    "<ul>{items.map((i) => <UI.Item value={i} client:visible />)}</ul>", // 13
    "<Counter client:load client:media=\"(max-width: 50em)\" count={items.length} />", // 14
    "<Fragment set:html={'<b>x</b>'} />", // 15
    "<slot name={Astro.props.slotName} />", // 16
    "<script is:inline define:vars={{ color }}>", // 17
    "  console.log(color)", // 18
    "</script>", // 19
    "<script>", // 20
    "  import { start } from '../client/start.ts';", // 21
    "  start();", // 22
    "</script>", // 23
    "<script type=\"application/ld+json\" set:html={JSON.stringify({})} />", // 24
    "<footer>bye</footer>", // 25
  ].join("\n");
  const symbols = assertLossless(src);
  assert.deepEqual(
    symbols.map((s) => [s.key, s.source_line]),
    [
      ["frontmatter:open", 1],
      ["value:items", 4],
      ["value:color", 5],
      ["frontmatter:close", 6],
      ["template", 7],
      ["style", 9],
      ["template#2", 12],
      ["script", 17],
      ["script#2", 20],
      ["script#3", 24],
      ["template#3", 25],
    ],
  );
  const style = byKey(symbols, "style");
  assert.deepEqual(style.attrs, { "is:global": true, lang: "scss" });
  assert.equal(style.lang, "scss");
  assert.equal(style.content_line, 9);
  assert.ok(style.text.startsWith("  <style"), "leading indentation belongs to the block");
  assert.deepEqual(byKey(symbols, "script").attrs, { "is:inline": true, "define:vars": "{{ color }}" });
  assert.equal(byKey(symbols, "script#3").text, "<script type=\"application/ld+json\" set:html={JSON.stringify({})} />\n");

  const c = extractAstroContracts(src);
  assert.deepEqual(
    c.components.map((x) => [x.tag, x.local, x.source, x.directives, x.resolved, x.builtin, x.source_line, x.symbol]),
    [
      ["UI.Item", "UI", "../ui", ["client:visible"], true, false, 13, "template#2"],
      ["Counter", "Counter", "../Counter.tsx", ["client:load", "client:media"], true, false, 14, "template#2"],
      ["Fragment", "Fragment", null, [], true, true, 15, "template#2"],
    ],
  );
  assert.equal(c.imports.find((i) => i.source === "../Counter.tsx")?.kind, "framework");
  assert.deepEqual(c.slots.map((s) => [s.name, s.dynamic, s.has_fallback]), [["{Astro.props.slotName}", true, false]]);
  assert.deepEqual(c.astro_props.accesses, ["slotName"]);
  assert.equal(c.props.source, "inferred");
  assert.deepEqual(c.props.fields.map((f) => [f.name, f.optional]), [["slotName", true]]);
  assert.deepEqual(
    c.client_imports.map((i) => [i.source, i.scope, i.source_line, i.symbol]),
    [["../client/start.ts", "client", 21, "script#2"]],
  );
});

test("slot fills and component usages in the Parent fixture", () => {
  const c = extractAstroContracts(read("valid/Parent.astro"));
  assert.deepEqual(c.slot_fills.map((f) => [f.name, f.tag, f.source_line]), [["icon", "span", 9]]);
  assert.deepEqual(
    c.components.map((x) => [x.tag, x.source, x.imported, x.self_closing, x.source_line]),
    [["Child", "./Child.astro", "default", false, 8]],
  );
  assert.equal(c.props.source, "none");
  assert.equal(c.surface, "props none\nslots []\nexports []");
});

test("Child fixture contracts: Props, Astro.props, slots", () => {
  const c = extractAstroContracts(read("valid/Child.astro"));
  assert.equal(c.props.source, "interface");
  assert.equal(c.props.exported, true);
  assert.deepEqual(
    c.props.fields.map((f) => [f.name, f.type, f.optional, f.source_line]),
    [
      ["title", "string", false, 3],
      ["count", "number", false, 4],
      ["tone", "'info' | 'warn'", true, 5],
    ],
  );
  assert.deepEqual(
    c.astro_props.bindings.map((b) => [b.key, b.default, b.source_line]),
    [
      ["title", null, 8],
      ["count", null, 8],
      ["tone", "'info'", 8],
    ],
  );
  assert.deepEqual(c.slots.map((s) => [s.name, s.has_fallback, s.source_line]), [
    ["icon", false, 22],
    ["default", false, 24],
  ]);
  assert.equal(c.surface, "props {count: number; title: string; tone?: 'info' | 'warn'} (interface)\nslots [default, icon]\nexports [Props]");
  // Reordering Props members does not change the contract surface.
  const reordered = read("valid/Child.astro").replace("  title: string\n  count: number\n", "  count: number\n  title: string\n");
  assert.equal(extractAstroContracts(reordered).surface, c.surface);
});

// ── Malformed and edge inputs ─────────────────────────────────────────────────────────────────

test("malformed fixtures stay lossless and report diagnostics", () => {
  const unterminated = read("malformed/UnterminatedFrontmatter.astro");
  const a = extractAstro(unterminated);
  assert.equal(reassembleAstro(a.symbols), unterminated);
  assert.deepEqual(a.symbols.map((s) => s.kind), ["template"]);
  assert.match(a.diagnostics[0]?.message ?? "", /unterminated frontmatter/);
  assert.equal(a.diagnostics[0]?.line, 1);

  const script = read("malformed/UnclosedScript.astro");
  const b = extractAstro(script);
  assert.equal(reassembleAstro(b.symbols), script);
  assert.equal(b.symbols[b.symbols.length - 1]?.kind, "script");
  assert.deepEqual(b.diagnostics.map((d) => [d.line, d.symbol]), [[lineOf(script, "<script>"), "script"]]);

  const style = read("malformed/UnterminatedStyle.astro");
  const c = extractAstro(style);
  assert.equal(reassembleAstro(c.symbols), style);
  assert.match(c.diagnostics[0]?.message ?? "", /unterminated <style>/);
});

test("files without frontmatter, CRLF, BOM and hostile inputs are lossless and never throw", () => {
  const inputs = [
    "",
    "\n",
    "---",
    "---\n",
    "---\n---",
    "---\n---\n",
    "  \n---\nconst a = 1\n---\n<p>{a}</p>",
    "﻿---\r\nimport A from './A.astro'\r\nconst x = 1\r\n---\r\n<A>{x}</A>\r\n<style>\r\np{}\r\n</style>\r\n",
    "<p>no frontmatter</p>\n<style>p{}</style>",
    "<style",
    "<script src=x />",
    "{",
    "<",
    "<A {...{",
    "---\nconst s = `${'---'}`\nfunction (\n---\n<p>",
    "---\nconst re = /---/; const t = `a${`b${1}`}`\n---\n{`}`}<B/>",
    "<p>{a < b ? <X/> : 'it\\'s'}</p><slot",
    "<!-- unterminated comment <style>",
    "---\n---\n---\n",
    "<STYLE>x</STYLE><Script>y</sCRIPT>",
  ];
  for (const src of inputs) {
    assertLossless(src);
    extractAstro(src);
    splitAstroBlocks(src);
  }
  const crlf = assertLossless(inputs[7] ?? "");
  assert.deepEqual(
    crlf.map((s) => [s.key, s.source_line]),
    [
      ["frontmatter:open", 1],
      ["value:x", 3],
      ["frontmatter:close", 4],
      ["template", 5],
      ["style", 6],
    ],
  );
  assert.deepEqual(assertLossless(inputs[8] ?? "").map((s) => s.key), ["template", "style"]);
  assert.deepEqual(assertLossless(inputs[19] ?? "").map((s) => s.key), ["style", "script"]);
});

test("randomized splicing of fixture fragments is always lossless", () => {
  const parts = [
    ...read("valid/Child.astro").split(/(?<=\n)/),
    ...read("valid/Parent.astro").split(/(?<=\n)/),
    "<style>",
    "</script>",
    "{",
    "}",
    "`",
    "'",
    "/*",
    "<!--",
    "-->",
  ];
  let seed = 1234567;
  const rand = (n: number): number => {
    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
    return seed % n;
  };
  for (let iter = 0; iter < 300; iter++) {
    let src = "";
    const len = 1 + rand(25);
    for (let i = 0; i < len; i++) src += parts[rand(parts.length)] ?? "";
    assertLossless(src);
    extractAstro(src);
  }
});

// ── Blocks and dialect ───────────────────────────────────────────────────────────────────────

test("splitBlocks returns frontmatter, template, style and script blocks in order", () => {
  const src = read("valid/Child.astro");
  const blocks = astroDialect.splitBlocks(src);
  assert.deepEqual(
    blocks.map((b) => [b.kind, b.tag, b.content_line]),
    [
      ["frontmatter", "---", 2],
      ["template", "template", lineOf(src, "<article")],
      ["style", "style", lineOf(src, "<style>")],
      ["script", "script", lineOf(src, "<script>")],
    ],
  );
  const fm = blocks[0];
  assert.ok(fm);
  assert.ok(src.slice(fm.content_start, fm.content_end).startsWith("export interface Props"));
  const style = blocks[2];
  assert.ok(style);
  assert.ok(src.slice(style.start, style.end).startsWith("<style>"));
  assert.ok(src.slice(style.content_start, style.content_end).includes(".child {"));
});

test("importFiles builds records with source_line, cross-component and local refs", () => {
  const snap = astroDialect.importFiles(fixtures, ["valid/Child.astro", "valid/Parent.astro", "valid/Missing.astro"], ctx);
  const childCtr = snap.containers[astroContainerId("valid/Child.astro")];
  const parentCtr = snap.containers[astroContainerId("valid/Parent.astro")];
  assert.ok(childCtr && parentCtr);
  assert.equal(Object.keys(snap.containers).length, 2);
  assert.deepEqual(parentCtr.dep_order, [{ container_id: childCtr.container_id, side_effect_only: false }]);
  assert.equal(parentCtr.language, "astro");

  const childSrc = read("valid/Child.astro");
  const members = childCtr.members.map((id) => snap.symbols[id] as SymbolVersion & { source_line: number });
  assert.equal(members.map((m) => m.body).join(""), childSrc, "members concatenate to the file");
  assert.deepEqual(
    members.map((m) => m.order_rank),
    members.map((_, i) => i + 1),
  );
  const sid = (rel: string, key: string): string => astroSymbolId(rel, key);
  const props = snap.symbols[sid("valid/Child.astro", "type:Props")] as SymbolVersion & { source_line: number };
  assert.equal(props.source_line, 2);
  assert.equal(props.visibility, "exported");
  assert.equal(props.contract.language, "astro");
  assert.match(props.contract.surface, /^props \{count: number; title: string; tone\?: 'info' \| 'warn'\}$/);
  assert.match(props.body_hash, /^[0-9a-f]{64}$/);

  const shown = snap.symbols[sid("valid/Child.astro", "value:shown")];
  assert.ok(shown);
  const edges = (sv: SymbolVersion | undefined): string[] => (sv?.refs ?? []).map((e) => `${e.to}:${e.kind}`);
  assert.deepEqual(
    edges(shown).sort(),
    [
      `${sid("valid/Child.astro", "value:formatTitle")}:Calls`,
      `${sid("valid/Child.astro", "value:nextCount")}:Calls`,
      `${sid("valid/Child.astro", "value:title,count,tone")}:References`,
    ].sort(),
  );
  const childTemplate = snap.symbols[sid("valid/Child.astro", "template")];
  assert.ok(edges(childTemplate).includes(`${sid("valid/Child.astro", "value:shown")}:References`));
  assert.ok(edges(childTemplate).includes(`${sid("valid/Child.astro", "value:title,count,tone")}:References`));

  const parentTemplate = snap.symbols[sid("valid/Parent.astro", "template")];
  assert.deepEqual(
    edges(parentTemplate).sort(),
    [
      `${sid("valid/Child.astro", "template")}:References`,
      `${props.symbol_id}:Instantiates`,
      `${sid("valid/Parent.astro", "frontmatter:open")}:References`,
      `${sid("valid/Parent.astro", "value:total")}:References`,
    ].sort(),
  );
});

test("parseSymbol classifies free-standing bodies and rejects broken ones", () => {
  const fn = astroDialect.parseSymbol("/** Doubles. */\nfunction double(n: number): number {\n  return n * 2\n}\n", ctx);
  assert.equal(fn.ok, true);
  assert.equal(fn.kind, "function");
  assert.equal(fn.display_name, "double");
  assert.equal(fn.doc, "Doubles.");
  assert.equal(fn.contract?.surface, "function double(n: number): number");

  const props = astroDialect.parseSymbol("interface Props { a?: string }\n", ctx);
  assert.equal(props.kind, "props");
  assert.equal(props.contract?.surface, "props {a?: string}");

  const style = astroDialect.parseSymbol("<style is:global>\np{}\n</style>\n", ctx);
  assert.equal(style.kind, "style");
  assert.equal(style.contract?.surface, "style is:global");

  assert.equal(astroDialect.parseSymbol("<div><slot name=\"x\"/></div>\n", ctx).contract?.surface, "template slots[x]");
  assert.equal(astroDialect.parseSymbol("<style>\np{", ctx).ok, false);
  const broken = astroDialect.parseSymbol("const = 1\n", ctx);
  assert.equal(broken.ok, false);
  assert.equal(broken.syntax_error?.line, 1);

  assert.equal(classifyAstroBody("---\nimport A from './A.astro'\n"), "frontmatter_open");
  assert.equal(classifyAstroBody("\n---\n"), "frontmatter_close");
  assert.equal(classifyAstroBody("const { a } = Astro.props\n"), "props_binding");
  assert.equal(classifyAstroBody("import B from './B.astro'\n"), "import");
  assert.equal(classifyAstroBody("<script>\nx()\n</script>\n"), "script");
  assert.equal(classifyAstroBody("<p>{x}</p>\n"), "template");
});

test("analyzeSymbol re-derives refs and contract for an edited body", () => {
  const snap = astroDialect.importFiles(fixtures, ["valid/Child.astro", "valid/Parent.astro"], ctx);
  const id = astroSymbolId("valid/Child.astro", "value:shown");
  const sv = snap.symbols[id];
  assert.ok(sv);
  const edited = { ...snap, symbols: { ...snap.symbols, [id]: { ...sv, body: "\nexport const shown: string = formatTitle(title)\n" } } };
  const res = astroDialect.analyzeSymbol(edited, id, ctx);
  assert.deepEqual(
    res.refs.map((e) => `${e.to}:${e.kind}`).sort(),
    [
      `${astroSymbolId("valid/Child.astro", "value:formatTitle")}:Calls`,
      `${astroSymbolId("valid/Child.astro", "value:title,count,tone")}:References`,
    ].sort(),
  );
  assert.equal(res.contract.surface, "export const shown: string = formatTitle(title)");

  const propsId = astroSymbolId("valid/Child.astro", "type:Props");
  const propsSv = snap.symbols[propsId];
  assert.ok(propsSv);
  const before = astroDialect.analyzeSymbol(snap, propsId, ctx).contract.contract_hash;
  const widened = { ...snap, symbols: { ...snap.symbols, [propsId]: { ...propsSv, body: propsSv.body.replace("count: number", "count: number | string") } } };
  assert.notEqual(astroDialect.analyzeSymbol(widened, propsId, ctx).contract.contract_hash, before);
  const commented = { ...snap, symbols: { ...snap.symbols, [propsId]: { ...propsSv, body: propsSv.body.replace("title: string", "/** t */ title: string") } } };
  assert.equal(astroDialect.analyzeSymbol(commented, propsId, ctx).contract.contract_hash, before, "comments never change a contract");
});
