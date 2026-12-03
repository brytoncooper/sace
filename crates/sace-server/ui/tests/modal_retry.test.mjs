import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const modals = readFileSync(new URL("../dist/app.js", import.meta.url), "utf8")
  .split("// ---- modals.ts\n")[1]
  .split("// ---- main.ts\n")[0];

const now = Date.parse("Wed, 02 Dec 2026 15:00:00 GMT");

function limited(retryAfter) {
  return new Response(null, { status: 429, headers: retryAfter ? { "Retry-After": retryAfter } : {} });
}

function mockModalRequests(replies) {
  const calls = [];
  const delays = [];
  const notices = [];
  const clearedTimers = [];
  const modal = runInNewContext(modals + "\n({ request, putChunk })", {
    authHeaders: () => ({}),
    fetch: async (path, init) => {
      calls.push({ path, init });
      const reply = replies.shift();
      assert.ok(reply, "unexpected request");
      return reply;
    },
    Date: { parse: Date.parse, now: () => now },
    setTimeout: (callback, delay) => {
      delays.push(delay);
      queueMicrotask(callback);
      return delays.length;
    },
    clearTimeout: timer => clearedTimers.push(timer),
  });
  return { ...modal, calls, delays, notices, clearedTimers, onRetry: delay => notices.push(delay) };
}

test("retries rate-limited JSON and streaming chunks with the same request", async () => {
  const post = mockModalRequests([limited("2"), new Response('{"ok":true}')]);
  const reply = await post.request("/repos", "POST", { repo: "fixture" }, undefined, post.onRetry);
  assert.equal(reply.ok, true);
  assert.deepEqual(post.delays, [2000]);
  assert.deepEqual(post.notices, [2000, null]);
  assert.equal(post.calls[0].init, post.calls[1].init);
  assert.equal(post.calls[1].init.body, '{"repo":"fixture"}');

  const put = mockModalRequests([
    limited("Wed, 02 Dec 2026 15:00:03 GMT"),
    new Response(null, { status: 204 }),
  ]);
  const chunk = new Blob(["chunk"]);
  const path = "/upload?offset=10";
  await put.putChunk(path, chunk, new AbortController().signal, put.onRetry);
  assert.deepEqual(put.delays, [3000]);
  assert.equal(put.calls[1].path, path);
  assert.equal(put.calls[1].init.body, chunk);
});

test("backs off at most three times and leaves longer waits to the caller", async () => {
  const repeated = mockModalRequests([limited("invalid"), limited(), limited(), limited()]);
  await assert.rejects(repeated.request("/repos"), error => error.status === 429);
  assert.deepEqual(repeated.delays, [1000, 2000, 4000]);
  assert.equal(repeated.calls.length, 4);

  const longWait = mockModalRequests([limited("60")]);
  await assert.rejects(longWait.request("/repos"), error => error.status === 429);
  assert.deepEqual(longWait.delays, []);
  assert.equal(longWait.calls.length, 1);

  const unavailable = mockModalRequests([new Response(null, { status: 503 })]);
  await assert.rejects(unavailable.request("/repos"), error => error.status === 503);
  assert.equal(unavailable.calls.length, 1);
});

test("cancelling an upload clears the pending retry and notice", async () => {
  const pending = mockModalRequests([limited("1")]);
  const upload = new AbortController();
  await assert.rejects(
    pending.putChunk("/upload", new Blob(), upload.signal, delay => {
      pending.onRetry(delay);
      if (delay !== null) queueMicrotask(() => upload.abort());
    }),
    { name: "AbortError" },
  );
  assert.deepEqual(pending.delays, [1000]);
  assert.deepEqual(pending.clearedTimers, [1]);
  assert.deepEqual(pending.notices, [1000, null]);
  assert.equal(pending.calls.length, 1);
});

test("export PR helpers filter non-exportable refs and reject unsafe URLs", () => {
  const helpers = runInNewContext(modals + "\n({ safeHttpUrl, exportableBranches })", {
    URL,
  });
  assert.equal(helpers.safeHttpUrl("https://github.com/org/repo/pull/42"), "https://github.com/org/repo/pull/42");
  assert.equal(helpers.safeHttpUrl("http://localhost:3000/pr/1"), "http://localhost:3000/pr/1");
  assert.equal(helpers.safeHttpUrl("javascript:alert(1)"), null);
  assert.equal(helpers.safeHttpUrl("not-a-url"), null);
  assert.deepEqual(
    Array.from(helpers.exportableBranches([
      { name: "origin-main", is_tracking: true },
      { name: "backup/main-1", is_backup: true },
      { name: "feat/ui", is_default: false },
      { name: "main", is_default: true },
    ], "feat/ui")),
    ["feat/ui", "main"],
  );
  assert.deepEqual(Array.from(helpers.exportableBranches([])), ["main"]);
});

