import { spawnSync } from "node:child_process";
import fs from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

// Deterministic, zero-npm-dependency bundler for the embedded SACE dashboard.
//
//   node crates/sace-server/ui/build.mjs           type-check src/*.ts and write dist/app.js
//   node crates/sace-server/ui/build.mjs --check   type-check and fail if dist/app.js is stale
//
// `tsc` (strict) type-checks and emits ES2022 modules into a temp dir; the modules are then stripped of
// their local `import` / `export` statements and concatenated in MODULES order into a single IIFE.
// `cargo build` never runs this: the checked-in dist/app.js is embedded with `include_str!`.
const UI_DIR = path.dirname(fileURLToPath(import.meta.url));

const REPO_ROOT = path.resolve(UI_DIR, "..", "..", "..");

const OUT_FILE = path.join(UI_DIR, "dist", "app.js");

// Topological order: a module may only import from modules listed before it.
const MODULES = ["types", "core", "inspector", "graph", "server", "workbench", "modals", "main"];

const IMPORT_LINE = /^import \{ ([\w, ]+) \} from "\.\/(\w+)\.js";$/;

const EXPORT_DECL = /^export (async function|function|const|class) (\w+)\b/;

function fail(message) {
  console.error("ui build: " + message);
  process.exit(1);
}

// Prefer the repo's pinned TypeScript (adapters/ts), then a `tsc` on PATH.
function findTsc() {
  const pinned = path.join(REPO_ROOT, "adapters", "ts", "node_modules", "typescript", "bin", "tsc");
  if (fs.existsSync(pinned)) return pinned;
  for (const dir of (process.env.PATH || "").split(path.delimiter)) {
    const candidate = path.join(dir, "tsc");
    if (dir && fs.existsSync(candidate)) return fs.realpathSync(candidate);
  }
  return fail("TypeScript not found: run `npm ci` in adapters/ts or put `tsc` on PATH");
}

function loadTypescript(tsc) {
  const lib = path.join(path.dirname(tsc), "..", "lib", "typescript.js");
  if (!fs.existsSync(lib)) fail("cannot locate the TypeScript library next to " + tsc);
  return createRequire(import.meta.url)(lib);
}

// Type-checks the project (strict, from tsconfig.json) and emits one ES2022 module per source file.
function compile(tsc) {
  const outDir = fs.mkdtempSync(path.join(os.tmpdir(), "sace-ui-"));
  try {
    const args = [tsc, "-p", path.join(UI_DIR, "tsconfig.json"), "--noEmit", "false", "--noEmitOnError", "true",
      "--outDir", outDir, "--rootDir", path.join(UI_DIR, "src"), "--pretty", "false"];
    const run = spawnSync(process.execPath, args, { encoding: "utf8" });
    if (run.status !== 0) fail("tsc failed\n" + run.stdout + run.stderr);
    return Object.fromEntries(MODULES.map(name => {
      const file = path.join(outDir, name + ".js");
      if (!fs.existsSync(file)) fail("tsc did not emit " + name + ".js");
      return [name, fs.readFileSync(file, "utf8")];
    }));
  } finally {
    fs.rmSync(outDir, { recursive: true, force: true });
  }
}

function topLevelNames(ts, name, code) {
  const source = ts.createSourceFile(name + ".js", code, ts.ScriptTarget.ES2022, false, ts.ScriptKind.JS);
  const names = [];
  for (const statement of source.statements) {
    if ((ts.isFunctionDeclaration(statement) || ts.isClassDeclaration(statement)) && statement.name) {
      names.push(statement.name.text);
    } else if (ts.isVariableStatement(statement)) {
      for (const declaration of statement.declarationList.declarations) {
        if (!ts.isIdentifier(declaration.name)) fail(name + ".ts: destructuring at module scope is not supported");
        names.push(declaration.name.text);
      }
    } else if (ts.isImportDeclaration(statement) || ts.isExportDeclaration(statement)) {
      fail(name + ".ts: unsupported module syntax: " + statement.getText(source).split("\n")[0]);
    }
  }
  return names;
}

// Strips `import { a, b } from "./x.js"` and `export` keywords, validating every cross-module edge.
function strip(name, code, exportsByModule) {
  const position = MODULES.indexOf(name);
  const exported = new Set();
  const kept = [];
  for (const line of code.split("\n")) {
    if (line === "export {};") continue;
    const imported = IMPORT_LINE.exec(line);
    if (imported) {
      const [, names, from] = imported;
      if (!(MODULES.indexOf(from) >= 0 && MODULES.indexOf(from) < position)) {
        fail(name + ".ts imports ./" + from + ".js, which is not an earlier module in " + MODULES.join(" -> "));
      }
      for (const symbol of names.split(", ")) {
        if (!exportsByModule.get(from)?.has(symbol)) fail(name + ".ts imports " + symbol + " which " + from + ".ts does not export");
      }
      continue;
    }
    if (/^\s*import\b/.test(line) || /\bimport\(/.test(line)) fail(name + ".ts: unsupported import: " + line);
    const declaration = EXPORT_DECL.exec(line);
    if (declaration) {
      exported.add(declaration[2]);
      kept.push(line.slice("export ".length));
      continue;
    }
    if (/^\s*export\b/.test(line)) fail(name + ".ts: unsupported export (use export function/const/class): " + line);
    kept.push(line);
  }
  exportsByModule.set(name, exported);
  while (kept.length && kept.at(-1) === "") kept.pop();
  return kept.join("\n");
}

function bundle(ts, emitted) {
  const exportsByModule = new Map();
  const owners = new Map();
  const sections = [];
  for (const name of MODULES) {
    const body = strip(name, emitted[name], exportsByModule);
    for (const symbol of topLevelNames(ts, name, body)) {
      if (owners.has(symbol)) fail("top-level name `" + symbol + "` is declared in both " + owners.get(symbol) + ".ts and " + name + ".ts");
      owners.set(symbol, name);
    }
    if (body.trim()) sections.push("// ---- " + name + ".ts\n" + body + "\n");
  }
  // The bundle ends with one blank line: that is how SACE projects a TypeScript-adapter container,
  // so `--check` is byte-for-byte stable in both SACE workspaces and Git checkouts.
  const output = "(() => {\n\"use strict\";\n" + sections.join("\n") + "})();\n\n";
  if (output.includes("#")) fail("bundle contains a '#' character; the embedded script must stay hash-free");
  return output;
}

function syntaxCheck(output) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "sace-ui-check-"));
  try {
    const file = path.join(dir, "app.js");
    fs.writeFileSync(file, output);
    const run = spawnSync(process.execPath, ["--check", file], { encoding: "utf8" });
    if (run.status !== 0) fail("node --check rejected the bundle\n" + run.stderr);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function firstDifference(expected, actual) {
  let index = 0;
  while (index < expected.length && expected[index] === actual[index]) index++;
  const context = text => JSON.stringify(text.slice(Math.max(0, index - 60), index + 60));
  return "first difference at byte " + index + "\n  built:   " + context(expected) + "\n  on disk: " + context(actual);
}

function main(argv) {
  const check = argv.includes("--check");
  const tsc = findTsc();
  const output = bundle(loadTypescript(tsc), compile(tsc));
  syntaxCheck(output);
  if (check) {
    const current = fs.existsSync(OUT_FILE) ? fs.readFileSync(OUT_FILE, "utf8") : "";
    if (current !== output) {
      fail("dist/app.js is out of date with src/*.ts; run `node crates/sace-server/ui/build.mjs`\n"
        + firstDifference(output, current));
    }
    console.log("ui build: dist/app.js is up to date (" + output.length + " chars)");
    return;
  }
  fs.mkdirSync(path.dirname(OUT_FILE), { recursive: true });
  fs.writeFileSync(OUT_FILE, output);
  console.log("ui build: wrote " + path.relative(REPO_ROOT, OUT_FILE) + " (" + output.length + " chars)");
}

main(process.argv.slice(2));

