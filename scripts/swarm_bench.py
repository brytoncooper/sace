#!/usr/bin/env python3
"""Live 5-agent SACE swarm benchmark over real `sace-mcp` processes (MCP JSON-RPC 2.0 on stdio).

Spawns FIVE release `sace-mcp` servers (one per agent, so each agent has its own MCP session and
warning cursor) sharing ONE SQLite WAL database, each with its own real `tsgo` adapter sidecar.

Phases (fixture mode, the default):
  A. Concurrent swarm from one HEAD: same-file parallel edits, a breaking signature change with
     caller updates, the piggybacked stale-contract warning + `rebase_tx`, and a stale call site
     that real `tsgo` rejects (exact `symbol_id:line` recovered via an advisory re-stage).
  B. 4 branches (`feat/tax`, `feat/discount`, `feat/inventory`, `feat/rename-helper`) built in
     parallel, `preview_merge` + one N=4 `merge_branches`, `export_git`, and a `tsgo` compile of
     the exported tree.
  C. Load: N commits from 5 agent threads truly concurrently (default 50).
  D. GC: an open pinned transaction survives `gc_sweep`, then commits; a final sweep compacts
     storage back to one snapshot.

With `--repo <dir>` the fixture-specific phases A and B are skipped; C and D run against
function symbols picked from that repository.

Usage:
  cargo build --release -p sace-mcp
  (cd adapters/ts && npm ci && npm run build)
  python3 scripts/swarm_bench.py [--repo DIR] [--load-commits 50] [--cache-cap 4] [--keep]

Stdlib only. Exits non-zero if any correctness check fails.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
AGENTS = ["agent-1", "agent-2", "agent-3", "agent-4", "agent-5"]
BRANCHES = ["feat/tax", "feat/discount", "feat/inventory", "feat/rename-helper"]
REQUIRED_TOOLS = {
    "head", "list_containers", "search_symbols", "read_symbol", "read_container", "callers",
    "begin_tx", "write_symbol", "replace_in_symbol", "rename_symbol", "move_symbol", "rebase_tx",
    "commit", "abort", "merge_branches", "preview_merge", "export_git", "gc_sweep",
}

FIXTURE = {
    "src/types.ts": """export interface Money {
  cents: number;
  currency: "USD";
}

export interface LineItem {
  sku: string;
  qty: number;
  unitCents: number;
}

export interface Order {
  id: string;
  items: LineItem[];
  loyaltyTier: number;
}
""",
    "src/util.ts": """export function clamp(value: number, lo: number, hi: number): number {
  return Math.min(hi, Math.max(lo, value));
}
""",
    "src/pricing.ts": """import type { LineItem, Money } from "./types.js";

export function roundCents(value: number): number {
  return Math.round(value);
}

export function lineTotal(item: LineItem): number {
  return roundCents(item.qty * item.unitCents);
}

export function subtotal(items: LineItem[]): Money {
  let cents = 0;
  for (const item of items) {
    cents += lineTotal(item);
  }
  return { cents, currency: "USD" };
}

export function formatCents(cents: number): string {
  return `$${(cents / 100).toFixed(2)}`;
}
""",
    "src/tax.ts": """import type { Money } from "./types.js";

export function calculateTax(amount: Money, rate: number): number {
  return Math.round(amount.cents * rate);
}
""",
    "src/inventory.ts": """import type { LineItem } from "./types.js";

export function available(sku: string): number {
  return sku.startsWith("sku-") ? 10 : 0;
}

export function canFulfil(item: LineItem): boolean {
  return available(item.sku) >= item.qty;
}
""",
    "src/discounts.ts": """import type { Money } from "./types.js";
import { clamp } from "./util.js";
import { roundCents } from "./pricing.js";

export function applyDiscount(price: Money, pct: number): Money {
  const p = clamp(pct, 0, 1);
  return { cents: roundCents(price.cents * (1 - p)), currency: price.currency };
}

export function loyaltyPct(tier: number): number {
  return clamp(tier * 0.05, 0, 0.25);
}
""",
    "src/orders.ts": """import type { Order } from "./types.js";
import { subtotal } from "./pricing.js";
import { calculateTax } from "./tax.js";
import { canFulfil } from "./inventory.js";

export function orderTaxCents(order: Order): number {
  return calculateTax(subtotal(order.items), 0.08);
}

export function describeTax(order: Order): string {
  const tax = calculateTax(subtotal(order.items), 0.08);
  return `tax=${JSON.stringify(tax)}`;
}

export function isFulfillable(order: Order): boolean {
  return order.items.every((item) => canFulfil(item));
}
""",
    "src/checkout.ts": """import type { Money, Order } from "./types.js";
import { formatCents, subtotal } from "./pricing.js";
import { calculateTax } from "./tax.js";
import { applyDiscount, loyaltyPct } from "./discounts.js";

export function checkoutTotal(order: Order): Money {
  const sub = applyDiscount(subtotal(order.items), loyaltyPct(order.loyaltyTier));
  const tax = calculateTax(sub, 0.08);
  return { cents: sub.cents + tax, currency: sub.currency };
}

export function taxSnapshot(order: Order): unknown {
  return calculateTax(subtotal(order.items), 0.08);
}

export function receipt(order: Order): string {
  return `total ${formatCents(checkoutTotal(order).cents)}`;
}
""",
}


class CheckFailed(Exception):
    pass


def check(cond: bool, msg: str) -> None:
    if not cond:
        raise CheckFailed(msg)


# ───────────────────────────────────────────── MCP client ─────────────────────────────────────────────


class McpAgent:
    """One agent = one `sace-mcp` process = one MCP session (own warning cursor + tsgo sidecar)."""

    def __init__(self, name: str, args: list[str], log_dir: Path):
        self.name = name
        self.log = open(log_dir / f"{name}.stderr.log", "w")
        self.proc = subprocess.Popen(
            args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.log,
            text=True,
            bufsize=1,
        )
        self.next_id = 1
        self.commit_latencies_ms: list[float] = []

    def rpc(self, method: str, params: dict) -> dict:
        rid = self.next_id
        self.next_id += 1
        msg = {"jsonrpc": "2.0", "id": rid, "method": method, "params": params}
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise CheckFailed(f"{self.name}: sace-mcp exited (see {self.log.name})")
        resp = json.loads(line)
        check(resp.get("id") == rid, f"{self.name}: response id mismatch: {resp}")
        check("error" not in resp, f"{self.name}: jsonrpc error: {resp}")
        return resp["result"]

    def notify(self, method: str, params: dict) -> None:
        assert self.proc.stdin
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method, "params": params}) + "\n")
        self.proc.stdin.flush()

    def call(self, tool: str, **arguments) -> dict:
        """`tools/call` -> decoded ToolResponse {ok, warnings, result}."""
        started = time.perf_counter()
        res = self.rpc("tools/call", {"name": tool, "arguments": arguments})
        elapsed_ms = (time.perf_counter() - started) * 1000
        resp = json.loads(res["content"][0]["text"])
        check(res["isError"] == (not resp["ok"]), f"{self.name}: isError mismatch: {res}")
        if tool == "commit" and resp["ok"]:
            self.commit_latencies_ms.append(elapsed_ms)
        return resp

    def ok(self, tool: str, **arguments) -> dict:
        resp = self.call(tool, **arguments)
        check(resp["ok"], f"{self.name}: {tool}({arguments}) failed: {resp}")
        return resp["result"]

    def write_clean(self, tool: str, **arguments) -> None:
        res = self.ok(tool, **arguments)
        diags = res.get("advisory_diagnostics", [])
        check(not diags, f"{self.name}: unexpected tsgo diagnostics from {tool}: {diags}")

    def close(self) -> None:
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
            self.proc.wait(timeout=10)
        except Exception:
            self.proc.kill()
            self.proc.wait()
        self.log.close()


def warned(resp: dict) -> set[str]:
    return {w["symbol_id"] for w in resp["warnings"]["shown"]}


# ───────────────────────────────────────────── measurement ─────────────────────────────────────────────


def process_tree(pid: int) -> list[int]:
    out = [pid]
    try:
        kids = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True).stdout.split()
    except FileNotFoundError:
        kids = []
    for k in kids:
        out.extend(process_tree(int(k)))
    return out


def rss_kb(pids: list[int]) -> int:
    if not pids:
        return 0
    out = subprocess.run(
        ["ps", "-o", "rss=", "-p", ",".join(str(p) for p in pids)], capture_output=True, text=True
    ).stdout
    return sum(int(x) for x in out.split() if x.strip().isdigit())


class RssSampler(threading.Thread):
    def __init__(self, agents: list[McpAgent]):
        super().__init__(daemon=True)
        self.agents = agents
        self.stop_flag = threading.Event()
        self.peak_total_kb = 0
        self.peak_server_kb = 0

    def sample(self) -> tuple[int, int]:
        servers = [a.proc.pid for a in self.agents]
        tree = [p for s in servers for p in process_tree(s)]
        return rss_kb(tree), rss_kb(servers)

    def run(self) -> None:
        while not self.stop_flag.is_set():
            total, servers = self.sample()
            self.peak_total_kb = max(self.peak_total_kb, total)
            self.peak_server_kb = max(self.peak_server_kb, servers)
            self.stop_flag.wait(0.1)


def db_size_bytes(db: Path) -> int:
    return sum(p.stat().st_size for p in (db, Path(f"{db}-wal"), Path(f"{db}-shm")) if p.exists())


def db_counts(db: Path) -> dict[str, int]:
    con = sqlite3.connect(db, timeout=10)
    try:
        counts = {
            t: con.execute(f"SELECT COUNT(*) FROM {t}").fetchone()[0]
            for t in ("snapshots", "symbol_blobs", "commits", "gc_pins", "refs")
        }
        counts["free_bytes"] = (
            con.execute("PRAGMA freelist_count").fetchone()[0] * con.execute("PRAGMA page_size").fetchone()[0]
        )
        counts["ref_snapshots"] = con.execute(
            "SELECT COUNT(DISTINCT json_extract(c.payload, '$.snapshot_id')) "
            "FROM refs r JOIN commits c ON c.commit_id = r.commit_id"
        ).fetchone()[0]
        return counts
    finally:
        con.close()


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return float("nan")
    s = sorted(values)
    k = max(0, min(len(s) - 1, int(round(pct / 100 * len(s) + 0.5)) - 1))
    return s[k]


def tsgo_compile(dir_: Path, tsgo: Path) -> tuple[bool, str]:
    (dir_ / "tsconfig.json").write_text(
        json.dumps(
            {
                "compilerOptions": {
                    "target": "ES2022",
                    "module": "NodeNext",
                    "moduleResolution": "NodeNext",
                    "strict": True,
                    "noEmit": True,
                    "skipLibCheck": True,
                },
                "include": ["src/**/*.ts"],
            },
            indent=2,
        )
    )
    proc = subprocess.run(
        [str(tsgo), "--noEmit", "--pretty", "false", "-p", "tsconfig.json"],
        cwd=dir_,
        capture_output=True,
        text=True,
    )
    return proc.returncode == 0, proc.stdout + proc.stderr


# ───────────────────────────────────────────── helpers ─────────────────────────────────────────────


def sym(agent: McpAgent, name: str) -> str:
    hits = [
        m
        for m in agent.ok("search_symbols", query=name)["matches"]
        if m["name"] == name and m["namespace"] == "value"
    ]
    check(len(hits) == 1, f"expected exactly one `{name}`, got {hits}")
    return hits[0]["symbol_id"]


def body(agent: McpAgent, sid: str) -> str:
    return agent.ok("read_symbol", symbol_id=sid)["symbol"]["body"]


def revised(original: str, tag: str) -> str:
    first, rest = original.split("\n", 1)
    return f"{first}\n  // {tag}\n{rest}"


# ───────────────────────────────────────────── phases ─────────────────────────────────────────────


def phase_a_concurrent_swarm(ag: dict[str, McpAgent], results: list[str]) -> None:
    a1, a2, a3, a4, a5 = (ag[n] for n in AGENTS)
    line_total, subtotal_id = sym(a1, "lineTotal"), sym(a2, "subtotal")
    calc_tax, order_tax, checkout_total = sym(a3, "calculateTax"), sym(a3, "orderTaxCents"), sym(a3, "checkoutTotal")
    describe_tax, tax_snapshot = sym(a4, "describeTax"), sym(a5, "taxSnapshot")

    r1 = a1.ok("read_symbol", symbol_id=line_total)
    r2 = a2.ok("read_symbol", symbol_id=subtotal_id)
    check(r1["symbol"]["container_id"] == r2["symbol"]["container_id"], "agent-1/2 targets must share a file")
    surface = a3.ok("read_symbol", symbol_id=calc_tax)["symbol"]["contract"]["surface"]
    a4.ok("read_symbol", symbol_id=describe_tax)
    a5.ok("read_symbol", symbol_id=tax_snapshot)

    head0 = a1.ok("head")["commit_id"]
    tx = {n: ag[n].ok("begin_tx")["tx_id"] for n in AGENTS}

    a1.write_clean("replace_in_symbol", tx_id=tx["agent-1"], symbol_id=line_total,
                   old="roundCents(item.qty * item.unitCents)", new="roundCents(Math.max(0, item.qty) * item.unitCents)")
    a2.write_clean("replace_in_symbol", tx_id=tx["agent-2"], symbol_id=subtotal_id,
                   old="cents += lineTotal(item);", new="cents += item.qty > 0 ? lineTotal(item) : 0;")
    new_surface = surface.replace("=> number", "=> Money")
    check(new_surface != surface, f"unexpected calculateTax contract surface: {surface}")
    a3.write_clean("write_symbol", tx_id=tx["agent-3"], symbol_id=calc_tax, contract_surface=new_surface,
                   body="export function calculateTax(amount: Money, rate: number): Money {\n"
                        "  return { cents: Math.round(amount.cents * rate), currency: amount.currency };\n}")
    a3.write_clean("replace_in_symbol", tx_id=tx["agent-3"], symbol_id=order_tax, old="0.08);", new="0.08).cents;")
    a3.write_clean("replace_in_symbol", tx_id=tx["agent-3"], symbol_id=checkout_total,
                   old="sub.cents + tax,", new="sub.cents + tax.cents,")
    a4.write_clean("write_symbol", tx_id=tx["agent-4"], symbol_id=describe_tax,
                   body="export function describeTax(order: Order): string {\n"
                        "  const tax = calculateTax(subtotal(order.items), 0.08);\n"
                        "  return `tax=${tax.toFixed(2)}`;\n}")
    stale_body = ("export function taxSnapshot(order: Order): unknown {\n"
                  "  const tax: number = calculateTax(subtotal(order.items), 0.08);\n"
                  "  return tax * 2;\n}")
    a5.write_clean("write_symbol", tx_id=tx["agent-5"], symbol_id=tax_snapshot, body=stale_body)

    c1 = a1.ok("commit", tx_id=tx["agent-1"])["commit_id"]
    c2 = a2.ok("commit", tx_id=tx["agent-2"])["commit_id"]
    check("Math.max(0, item.qty)" in body(a1, line_total) and "item.qty > 0 ?" in body(a1, subtotal_id),
          "same-file edits must both survive")
    results.append(f"same-file concurrent edits: agent-1 + agent-2 both landed in src/pricing.ts ({c1[:10]}, {c2[:10]})")
    c3 = a3.ok("commit", tx_id=tx["agent-3"])["commit_id"]
    results.append(f"breaking signature change calculateTax(..): number -> Money + 2 callers landed ({c3[:10]})")

    probe = a4.call("list_containers")
    check(calc_tax in warned(probe), f"agent-4 must receive the piggybacked warning: {probe['warnings']}")
    rb = a4.ok("rebase_tx", tx_id=tx["agent-4"])
    check(rb["new_base_commit"] == c3, "rebase must land on agent-3's commit")
    anchors = [(d["symbol_id"], d["line"], d["message"]) for d in rb["advisory_diagnostics"]]
    check(any(s == describe_tax and ln == 3 for s, ln, _ in anchors), f"rebase advisory diags: {anchors}")
    a4.write_clean("write_symbol", tx_id=tx["agent-4"], symbol_id=describe_tax,
                   body="export function describeTax(order: Order): string {\n"
                        "  const tax = calculateTax(subtotal(order.items), 0.08);\n"
                        "  return `tax=${tax.cents.toFixed(2)}`;\n}")
    c4 = a4.ok("commit", tx_id=tx["agent-4"])["commit_id"]
    results.append(f"agent-4 warned on an unrelated call, rebase_tx flagged describeTax:3, fixed + landed ({c4[:10]})")

    rejected = a5.call("commit", tx_id=tx["agent-5"])
    check(not rejected["ok"] and "validation failed" in rejected["result"]["error"],
          f"stale call site must be rejected by tsgo: {rejected}")
    check(calc_tax in warned(rejected), "agent-5 was warned and committed anyway")
    check(a1.ok("head")["commit_id"] == c4, "rejected commit must not move main")
    probe_tx = a5.ok("begin_tx")["tx_id"]
    diags = a5.ok("write_symbol", tx_id=probe_tx, symbol_id=tax_snapshot, body=stale_body)["advisory_diagnostics"]
    a5.ok("abort", tx_id=probe_tx)
    exact = [d for d in diags if d["symbol_id"] == tax_snapshot and d["line"] == 2]
    check(bool(exact), f"expected taxSnapshot:2 diagnostic, got {diags}")
    results.append(f"agent-5 stale call site REJECTED by tsgo: {tax_snapshot}:2 {exact[0]['message']}")
    check(head0 != c4, "main advanced")


def phase_b_branch_merge(ag: dict[str, McpAgent], db: Path, work: Path, tsgo: Path, results: list[str]) -> None:
    a1, a2, a3, a4, _ = (ag[n] for n in AGENTS)
    fork = a1.ok("head")["commit_id"]
    # No MCP tool creates refs, so fork the 4 branches from `main` directly in the shared WAL db.
    con = sqlite3.connect(db, timeout=10)
    with con:
        for b in BRANCHES:
            con.execute("INSERT INTO refs(name, commit_id) SELECT ?, commit_id FROM refs WHERE name = 'main'", (b,))
    con.close()
    for b in BRANCHES:
        check(a1.ok("head", ref=b)["commit_id"] == fork, f"branch {b} must fork from main")

    calc_tax, round_cents = sym(a1, "calculateTax"), sym(a1, "roundCents")
    apply_discount, available = sym(a2, "applyDiscount"), sym(a3, "available")
    format_cents, receipt = sym(a4, "formatCents"), sym(a4, "receipt")
    ctrs = {c["path"]: c["container_id"] for c in a4.ok("list_containers")["containers"]}

    work_on = dict(zip(BRANCHES, [a1, a2, a3, a4]))
    tx = {b: work_on[b].ok("begin_tx", ref=b)["tx_id"] for b in BRANCHES}
    a1.write_clean("replace_in_symbol", tx_id=tx["feat/tax"], symbol_id=calc_tax,
                   old="Math.round(amount.cents * rate)", new="Math.ceil(amount.cents * rate)")
    a1.write_clean("replace_in_symbol", tx_id=tx["feat/tax"], symbol_id=round_cents,
                   old="Math.round(value)", new="Math.round(value + Number.EPSILON)")
    a2.write_clean("replace_in_symbol", tx_id=tx["feat/discount"], symbol_id=apply_discount,
                   old="clamp(pct, 0, 1)", new="clamp(pct, 0, 0.9)")
    a3.write_clean("replace_in_symbol", tx_id=tx["feat/inventory"], symbol_id=available, old="? 10 : 0", new="? 25 : 0")
    t = tx["feat/rename-helper"]
    a4.write_clean("move_symbol", tx_id=t, symbol_id=round_cents, container_id=ctrs["src/util.ts"])
    a4.ok("rename_symbol", tx_id=t, symbol_id=format_cents, new_name="formatMoney")
    surface = a4.ok("read_symbol", symbol_id=format_cents)["symbol"]["contract"]["surface"]
    a4.write_clean("write_symbol", tx_id=t, symbol_id=format_cents,
                   contract_surface=surface.replace("formatCents", "formatMoney"),
                   body="export function formatMoney(cents: number): string {\n  return `$${(cents / 100).toFixed(2)}`;\n}")
    a4.write_clean("replace_in_symbol", tx_id=t, symbol_id=receipt, old="formatCents(", new="formatMoney(")

    tips = [work_on[b].ok("commit", tx_id=tx[b])["commit_id"] for b in BRANCHES]
    check(len(set(tips)) == 4 and a1.ok("head")["commit_id"] == fork, "4 distinct branch tips, main untouched")
    results.append("4 branches committed in parallel (body edits + rename formatCents->formatMoney + move roundCents)")

    preview = a1.ok("preview_merge", commits=tips)
    check(preview["ok"] is True, f"preview_merge conflicts: {preview}")
    merged = a1.ok("merge_branches", commits=tips, target_ref="main")
    check("conflicts" not in merged, f"merge conflicts: {merged}")
    check(set(merged["parents"]) == set(tips) | {fork}, f"merge parents: {merged['parents']}")
    rc = a1.ok("read_symbol", symbol_id=round_cents)["symbol"]
    check(rc["container_id"] == ctrs["src/util.ts"] and "Number.EPSILON" in rc["body"],
          "orthogonal body edit + move of roundCents must combine")
    results.append(f"preview_merge + merge_branches: one commit joins all 4 tips "
                   f"({len(merged['parents'])} parents incl. main's fork point) {merged['commit_id'][:10]}")

    export_dir = work / "export"
    exp = a1.ok("export_git", out_dir=str(export_dir))
    ok, out = tsgo_compile(export_dir, tsgo)
    check(ok, f"exported TypeScript failed to compile:\n{out}")
    results.append(f"export_git wrote {len(exp['files_written'])} files; tsgo compile of export: 0 errors")


def pick_load_symbols(agent: McpAgent, count: int) -> list[str]:
    """Generic: `{`-terminated top-level functions, round-robin across modules, until `count`."""
    per_module: list[list[str]] = []
    for ctr in agent.ok("list_containers")["containers"]:
        eligible = []
        for item in agent.ok("read_container", container_id=ctr["container_id"])["outline"]:
            if item["kind"] != "function" or item["namespace"] != "value":
                continue
            b = body(agent, item["symbol_id"])
            if "\n" in b and b.split("\n", 1)[0].rstrip().endswith("{"):
                eligible.append(item["symbol_id"])
            if len(eligible) >= count:
                break
        if eligible:
            per_module.append(eligible)
        # Every read grows this session's warning read set, so stop once there are enough.
        if sum(len(m) for m in per_module) >= count:
            break
    picked: list[str] = []
    depth = 0
    while len(picked) < count and any(depth < len(m) for m in per_module):
        picked.extend(m[depth] for m in per_module if depth < len(m))
        depth += 1
    check(len(picked) >= count, f"need {count} editable top-level functions, found {len(picked)}")
    return picked[:count]


def phase_c_load(ag: dict[str, McpAgent], owned: dict[str, str], n_commits: int) -> dict:
    originals = {n: body(ag[n], owned[n]) for n in AGENTS}
    quota = {n: n_commits // len(AGENTS) + (1 if i < n_commits % len(AGENTS) else 0) for i, n in enumerate(AGENTS)}
    stats = {"landed": 0, "failed_attempts": 0, "errors": []}
    lock = threading.Lock()

    def worker(name: str) -> None:
        a = ag[name]
        done = 0
        attempts = 0
        while done < quota[name]:
            attempts += 1
            if attempts > quota[name] * 4:
                with lock:
                    stats["errors"].append(f"{name}: too many failed attempts")
                return
            txid = a.ok("begin_tx")["tx_id"]
            staged = a.ok("write_symbol", tx_id=txid, symbol_id=owned[name],
                          body=revised(originals[name], f"bench load {name} rev {done}"))
            resp = a.call("commit", tx_id=txid)
            with lock:
                if resp["ok"]:
                    stats["landed"] += 1
                    done += 1
                elif any(m in resp["result"].get("error", "") for m in ("retries exhausted", "CAS failed")):
                    # Lost the ref CAS race more often than the server's retry budget (2): the
                    # engine surfaces RetriesExhausted or Store(CasFailed); the agent just retries.
                    stats["failed_attempts"] += 1
                else:
                    advisory = [f"{d['symbol_id']}:{d['line']} {d['message']}" for d in staged["advisory_diagnostics"]]
                    stats["errors"].append(f"{name}: commit rejected: {resp['result']} advisory={advisory[:3]}")
                    return

    threads = [threading.Thread(target=worker, args=(n,)) for n in AGENTS]
    started = time.perf_counter()
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    stats["wall_s"] = time.perf_counter() - started
    check(not stats["errors"], f"load phase errors: {stats['errors']}")
    check(stats["landed"] == n_commits, f"expected {n_commits} load commits, got {stats['landed']}")
    return stats


def phase_d_gc(ag: dict[str, McpAgent], owned: dict[str, str], pin_target: str, db: Path, results: list[str]) -> dict:
    a1, a5 = ag["agent-1"], ag["agent-5"]
    # Pin keys are `tx:<n>` per process (they collide across processes), so GC runs only while
    # every other agent is idle and the pinned tx lives in the same process as the commits below.
    holder = a5.ok("begin_tx")["tx_id"]
    pinned_snap = a5.ok("head")["snapshot_id"]
    a5.write_clean("write_symbol", tx_id=holder, symbol_id=pin_target,
                   body=revised(body(a5, pin_target), "pinned tx edit"))
    original = body(a5, owned["agent-5"])
    for i in range(3):
        t = a5.ok("begin_tx")["tx_id"]
        a5.ok("write_symbol", tx_id=t, symbol_id=owned["agent-5"], body=revised(original, f"post-pin rev {i}"))
        a5.ok("commit", tx_id=t)
    before = db_counts(db)
    size_before = db_size_bytes(db)
    check(before["gc_pins"] == 1, f"exactly the pinned tx must hold a pin, got {before}")
    gc1 = a1.ok("gc_sweep")
    mid = db_counts(db)
    check(gc1["reclaimed_snapshots"] > 0, "gc must reclaim unpinned snapshots")
    check(mid["symbol_blobs"] < before["symbol_blobs"], "gc must reclaim dead blobs")
    con = sqlite3.connect(db, timeout=10)
    pinned_alive = con.execute("SELECT COUNT(*) FROM snapshots WHERE snapshot_id = ?", (pinned_snap,)).fetchone()[0]
    con.close()
    check(pinned_alive == 1, "pinned snapshot must survive gc")
    a5.ok("commit", tx_id=holder)
    check("pinned tx edit" in body(a5, pin_target), "pinned tx must commit after gc")
    gc2 = a1.ok("gc_sweep")
    after = db_counts(db)
    # Every live ref (main + any branches) keeps exactly one compacted standalone snapshot.
    check(after["snapshots"] == after["ref_snapshots"] and after["gc_pins"] == 0,
          f"final gc must compact to one snapshot per live ref: {after}")
    results.append(
        f"gc_sweep with open pinned tx: reclaimed {gc1['reclaimed_snapshots']} snapshots + "
        f"{before['symbol_blobs'] - mid['symbol_blobs']} dead blobs; pinned snapshot survived and its tx committed"
    )
    results.append(
        f"final gc_sweep: reclaimed {gc2['reclaimed_snapshots']} -> {after['snapshots']} snapshot(s) "
        f"(1 per live ref: {after['refs']} refs), {after['symbol_blobs']} blobs, {after['gc_pins']} pins"
    )
    return {"size_before": size_before, "size_after": db_size_bytes(db), "before": before, "after": after}


# ───────────────────────────────────────────── main ─────────────────────────────────────────────


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--repo", type=Path, help="existing TypeScript repo (skips fixture-specific phases A/B)")
    ap.add_argument("--bin", type=Path, default=ROOT / "target/release/sace-mcp")
    ap.add_argument("--adapter", type=Path, default=ROOT / "adapters/ts/dist/index.js")
    ap.add_argument("--load-commits", type=int, default=50)
    ap.add_argument("--cache-cap", type=int, default=4)
    ap.add_argument("--keep", action="store_true", help="keep the temp work dir")
    args = ap.parse_args()

    tsgo = ROOT / "adapters/ts/node_modules/.bin/tsgo"
    for p, hint in [(args.bin, "cargo build --release -p sace-mcp"),
                    (args.adapter, "cd adapters/ts && npm ci && npm run build"),
                    (tsgo, "cd adapters/ts && npm ci")]:
        if not p.exists():
            print(f"missing {p}\n  -> run: {hint}", file=sys.stderr)
            return 2

    work = Path(tempfile.mkdtemp(prefix="sace-swarm-bench-"))
    fixture_mode = args.repo is None
    if fixture_mode:
        repo = work / "repo"
        for rel, text in FIXTURE.items():
            (repo / rel).parent.mkdir(parents=True, exist_ok=True)
            (repo / rel).write_text(text)
    else:
        repo = args.repo.resolve()
    db = work / "swarm.sace.db"
    logs = work / "logs"
    logs.mkdir()

    def server_args(first: bool) -> list[str]:
        a = [str(args.bin), "--db", str(db), "--adapter-cmd", "node", "--adapter-arg", str(args.adapter),
             "--cache-cap", str(args.cache_cap),
             # Raw canonical tools: opt out of the enforced default `sgp` profile.
             "--tool-profile", "full"]
        return a + (["--import", str(repo)] if first else ["--repo-root", str(repo)])

    agents: dict[str, McpAgent] = {}
    results: list[str] = []
    skipped: list[str] = []
    sampler: RssSampler | None = None
    exit_code = 0
    t_start = time.perf_counter()
    try:
        t0 = time.perf_counter()
        agents["agent-1"] = McpAgent("agent-1", server_args(True), logs)
        init = agents["agent-1"].rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                                    "clientInfo": {"name": "swarm-bench", "version": "0.1.0"}})
        check(init["serverInfo"]["name"] == "sace-mcp", f"bad initialize: {init}")
        import_s = time.perf_counter() - t0
        for name in AGENTS[1:]:
            agents[name] = McpAgent(name, server_args(False), logs)
        for a in agents.values():
            if a.name != "agent-1":
                a.rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {}})
            a.notify("notifications/initialized", {})
            listed = {t["name"] for t in a.rpc("tools/list", {})["tools"]}
            missing = REQUIRED_TOOLS - listed
            check(not missing, f"sace-mcp is missing tools: {sorted(missing)}")
        sampler = RssSampler(list(agents.values()))
        sampler.start()
        n_symbols = db_counts(db)["symbol_blobs"]
        results.append(f"5 sace-mcp servers up on one WAL db; import {import_s * 1000:.0f} ms ({n_symbols} symbols)")

        if fixture_mode:
            phase_a_concurrent_swarm(agents, results)
            phase_b_branch_merge(agents, db, work, tsgo, results)
            owned_names = ["clamp", "roundCents", "available", "loyaltyPct", "isFulfillable"]
            owned = {n: sym(agents[n], s) for n, s in zip(AGENTS, owned_names)}
            pin_target = sym(agents["agent-5"], "subtotal")
        else:
            skipped = ["A: concurrent swarm (fixture-specific symbols)", "B: 4-branch merge (fixture-specific edits)"]
            picked = pick_load_symbols(agents["agent-1"], len(AGENTS) + 1)
            owned = dict(zip(AGENTS, picked[: len(AGENTS)]))
            pin_target = picked[len(AGENTS)]

        offsets = {n: len(a.commit_latencies_ms) for n, a in agents.items()}
        load = phase_c_load(agents, owned, args.load_commits)
        load_latencies = [ms for n, a in agents.items() for ms in a.commit_latencies_ms[offsets[n]:]]
        results.append(
            f"load: {load['landed']} commits from 5 concurrent agents in {load['wall_s']:.2f} s "
            f"({load['failed_attempts']} attempts lost the CAS race and were retried by the agent)"
        )
        gc = phase_d_gc(agents, owned, pin_target, db, results)

        if fixture_mode:
            final_export = work / "final-export"
            agents["agent-1"].ok("export_git", out_dir=str(final_export))
            ok, out = tsgo_compile(final_export, tsgo)
            check(ok, f"final main failed to compile:\n{out}")
            results.append("final main exported + compiled with tsgo: 0 errors")

        all_commit_ms = [ms for a in agents.values() for ms in a.commit_latencies_ms]
        total_commits = len(all_commit_ms)
        total_wall = time.perf_counter() - t_start
        final_rss_total, final_rss_servers = sampler.sample()
        sampler.stop_flag.set()

        print()
        print("SACE live swarm benchmark — 5 x sace-mcp (release) + 5 x tsgo sidecars, one SQLite WAL db")
        print(f"repo: {'generated 8-module TS fixture' if fixture_mode else repo}   work dir: {work}")
        print()
        for r in results:
            print(f"  [PASS] {r}")
        for s in skipped:
            print(f"  [SKIP] {s}")
        print()
        rows = [
            ("total commits (all phases)", f"{total_commits}"),
            ("load commits / wall time", f"{load['landed']} / {load['wall_s']:.2f} s"),
            ("load throughput (5 concurrent agents)", f"{load['landed'] / load['wall_s']:.1f} commits/s"),
            ("overall throughput (incl. validation phases)", f"{total_commits / total_wall:.1f} commits/s"),
            ("commit latency p50 / p95 (all commits)",
             f"{percentile(all_commit_ms, 50):.1f} ms / {percentile(all_commit_ms, 95):.1f} ms"),
            ("commit latency p50 / p95 (load phase)",
             f"{percentile(load_latencies, 50):.1f} ms / {percentile(load_latencies, 95):.1f} ms"),
            ("lost-CAS commit attempts (agent retried)", f"{load['failed_attempts']}"),
            ("peak RSS: 5 sace-mcp servers", f"{sampler.peak_server_kb / 1024:.1f} MiB"),
            ("peak RSS: servers + node/tsgo sidecars", f"{sampler.peak_total_kb / 1024:.1f} MiB"),
            ("final RSS: servers / total", f"{final_rss_servers / 1024:.1f} / {final_rss_total / 1024:.1f} MiB"),
            ("DB size before GC (db+wal+shm)", f"{gc['size_before'] / 1024:.0f} KiB "
             f"({gc['before']['snapshots']} snapshots, {gc['before']['symbol_blobs']} blobs)"),
            ("DB size after GC (db+wal+shm)", f"{gc['size_after'] / 1024:.0f} KiB "
             f"({gc['after']['snapshots']} snapshot(s), {gc['after']['symbol_blobs']} blobs, "
             f"{gc['after']['commits']} commits)"),
            ("SQLite pages freed by GC (reusable, no VACUUM)",
             f"{max(0, gc['after']['free_bytes'] - gc['before']['free_bytes']) / 1024:.0f} KiB"),
            ("RAM snapshot cache cap per server", f"{args.cache_cap}"),
        ]
        width = max(len(k) for k, _ in rows)
        print(f"  {'metric'.ljust(width)}  value")
        print(f"  {'-' * width}  {'-' * 30}")
        for k, v in rows:
            print(f"  {k.ljust(width)}  {v}")
        print()
    except CheckFailed as e:
        print(f"\n[FAIL] {e}\n  logs: {logs}", file=sys.stderr)
        exit_code = 1
    finally:
        if sampler:
            sampler.stop_flag.set()
        for a in agents.values():
            a.close()
        if not args.keep and exit_code == 0:
            shutil.rmtree(work, ignore_errors=True)
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
