import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import * as engine from "../ts_engine.js";
test("monorepo imports use each source project's paths and baseUrl", (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "sace-ts-monorepo-"));
  const previousThreshold = process.env["SACE_TS_STREAMING_THRESHOLD"];
  t.after(() => {
    fs.rmSync(root, { recursive: true, force: true });
    if (previousThreshold === undefined) delete process.env["SACE_TS_STREAMING_THRESHOLD"];
    else process.env["SACE_TS_STREAMING_THRESHOLD"] = previousThreshold;
  });

  const files = {
    "configs/base.json": JSON.stringify({
      compilerOptions: { moduleResolution: "bundler", paths: { "@/*": ["*"] } },
    }),
    "apps/a/tsconfig.json": JSON.stringify({ extends: "../../configs/base.json", compilerOptions: { baseUrl: "./src" } }),
    "apps/b/tsconfig.json": JSON.stringify({
      compilerOptions: { baseUrl: ".", paths: { "@/*": ["src/*"] } },
    }),
    "apps/a/src/value.ts": "export function value(): string { return 'a'; }",
    "apps/b/src/value.ts": "export function value(): string { return 'b'; }",
    "apps/b/src/alternate/value.ts": "export function value(): string { return 'alternate'; }",
    "apps/a/src/use.ts": 'import { value } from "@/value"; export function useA(): string { return value(); }',
    "apps/a/src/use-base-url.ts": 'import { value } from "value"; export function useBaseUrl(): string { return value(); }',
    "apps/b/src/use.ts": 'import { value } from "@/value"; export function useB(): string { return value(); }',
  };
  for (const [rel, body] of Object.entries(files)) {
    const file = path.join(root, rel);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, body);
  }

  const assertCall = (
    snapshot: ReturnType<typeof engine.importRepo>,
    caller: string,
    targetId: string,
  ): void => {
    const symbol = Object.values(snapshot.symbols).find((entry) => entry.display_name === caller);
    assert.ok(symbol);
    assert.deepEqual(symbol.refs, [{ kind: "Calls", to: targetId }], caller);
  };

  for (const threshold of ["1000", "0"]) {
    process.env["SACE_TS_STREAMING_THRESHOLD"] = threshold;
    const snapshot = engine.importRepo(root);
    const targetId = (rel: string): string => {
      const target = Object.values(snapshot.symbols).find(
        (entry) => entry.display_name === "value" && snapshot.containers[entry.container_id]?.path_meta === rel,
      );
      assert.ok(target, rel);
      return target.symbol_id;
    };
    const first = targetId("apps/a/src/value.ts");
    const second = targetId("apps/b/src/value.ts");
    const alternate = targetId("apps/b/src/alternate/value.ts");
    assertCall(snapshot, "useA", first);
    assertCall(snapshot, "useB", second);
    assertCall(snapshot, "useBaseUrl", first);

    const imports = ["apps/a/src/use.ts", "apps/b/src/use.ts"];
    const selected = engine.importFiles(root, imports);
    assertCall(selected, "useA", first);
    assertCall(selected, "useB", second);

    fs.writeFileSync(path.join(root, "apps/b/tsconfig.json"), JSON.stringify({
      compilerOptions: { baseUrl: "./src/alternate", paths: { "@/*": ["*"] } },
    }));
    assertCall(engine.importFiles(root, imports), "useB", alternate);

    // A solution config can direct a package to a named child project in the same directory.
    fs.writeFileSync(path.join(root, "tsconfig.json"), JSON.stringify({
      files: [],
      references: [{ path: "./apps/a" }, { path: "./apps/b" }],
    }));
    fs.writeFileSync(path.join(root, "apps/b/tsconfig.json"), JSON.stringify({
      files: [],
      references: [{ path: "./tsconfig.app.json" }],
    }));
    fs.writeFileSync(path.join(root, "apps/b/tsconfig.app.json"), JSON.stringify({
      include: ["src"],
      compilerOptions: { baseUrl: "./src", paths: { "@/*": ["*"] } },
    }));
    const reconfigured = engine.importFiles(root, imports);
    assertCall(reconfigured, "useA", first);
    assertCall(reconfigured, "useB", second);
    fs.rmSync(path.join(root, "tsconfig.json"));
    fs.rmSync(path.join(root, "apps/b/tsconfig.app.json"));
    fs.writeFileSync(path.join(root, "apps/b/tsconfig.json"), files["apps/b/tsconfig.json"]);
  }
});
