//! Deterministic synthetic TypeScript-like corpus shared by `storage_and_tsgo_bench.rs`.
//!
//! IDs have the same shape as the real TS adapter's (`sym_` / `ctr_` + 12 hex chars), so index
//! tables are sized realistically. This file only uses the public `sace-engine` API that also
//! existed before zstd compression, so the SAME generator can be compiled against an older build
//! to produce/measure legacy databases (see `tests/fixtures/README.md`).

use sace_engine::ObjectStore;
use sace_model::{
    Commit, Container, Contract, DepOrderEntry, DependencyEdge, EdgeKind, Snapshot, SymbolId,
    SymbolVersion,
};
use sace_store_sqlite::SqliteStore;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Dims {
    pub containers: usize,
    pub per_container: usize,
    /// Symbols rewritten by each delta commit.
    pub syms_per_delta: usize,
}

pub(crate) fn fake_commit_hash(label: &str) -> String {
    sace_model::sha256_hex(label.as_bytes())
}

pub(crate) fn symbol_id(c: usize, i: usize) -> SymbolId {
    format!("sym_{}", &fake_commit_hash(&format!("sym:{c}:{i}"))[..12])
}

pub(crate) fn container_id(c: usize) -> String {
    format!("ctr_{}", &fake_commit_hash(&path_meta(c))[..12])
}

pub(crate) fn path_meta(c: usize) -> String {
    format!("src/mod{c}/service{c}.ts")
}

pub(crate) fn display_name(c: usize, i: usize) -> String {
    format!("handleOrder{c}_{i}")
}

pub(crate) fn ts_body(c: usize, i: usize, rev: usize) -> String {
    let name = display_name(c, i);
    match i % 4 {
        0 => format!(
            r#"export async function {name}(input: OrderInput, ctx: RequestContext): Promise<OrderResult> {{
  const validated = validateOrderInput(input);
  if (!validated.ok) {{
    ctx.logger.warn("order validation failed", {{ reason: validated.reason, rev: {rev} }});
    return {{ status: "rejected", reason: validated.reason }};
  }}
  const priced = await priceLineItems(validated.value.items, ctx.currency);
  const taxed = applyRegionalTax(priced, ctx.region, {threshold});
  await ctx.events.publish("order.accepted", {{ orderId: input.orderId, total: taxed.total }});
  return {{ status: "accepted", total: taxed.total, lines: taxed.lines.length }};
}}"#,
            threshold = 100 + c * 7 + i
        ),
        1 => format!(
            r#"export function {name}(items: ReadonlyArray<LineItem>, discountPct: number): Money {{
  let subtotal = 0;
  for (const item of items) {{
    if (item.quantity <= 0) continue;
    subtotal += item.unitPriceCents * item.quantity;
  }}
  const discount = Math.round(subtotal * Math.min(discountPct, {cap}) / 100);
  // revision {rev}: keep rounding consistent with the billing service
  return {{ cents: subtotal - discount, currency: "USD" }};
}}"#,
            cap = 30 + (c + i) % 20
        ),
        2 => format!(
            r#"export interface {name}Options {{
  readonly retries: number;
  readonly timeoutMs: number;
  readonly backoff: "linear" | "exponential";
  readonly onRetry?: (attempt: number, err: unknown) => void;
  readonly label: "{name}-r{rev}";
  readonly maxBatch: {batch};
}}"#,
            batch = 10 + (c * 3 + i) % 50
        ),
        _ => format!(
            r#"export class {name}Repository {{
  constructor(private readonly db: Database, private readonly cache: Cache<string, Order>) {{}}

  async findById(id: string): Promise<Order | undefined> {{
    const hit = this.cache.get(id);
    if (hit) return hit;
    const row = await this.db.query("SELECT * FROM orders_{c} WHERE id = $1 AND rev >= {rev}", [id]);
    const order = row ? mapOrderRow(row) : undefined;
    if (order) this.cache.set(id, order);
    return order;
  }}
}}"#
        ),
    }
}

pub(crate) fn make_ts_symbol(
    d: Dims,
    c: usize,
    i: usize,
    rev: usize,
    commit: &str,
) -> SymbolVersion {
    let mut refs = std::collections::BTreeSet::new();
    for k in 1..=3usize {
        let tc = (c + k * 17) % d.containers;
        let ti = (i + k * 5) % d.per_container;
        refs.insert(DependencyEdge {
            to: symbol_id(tc, ti),
            kind: if k == 3 {
                EdgeKind::TypeRef
            } else {
                EdgeKind::Calls
            },
        });
    }
    let name = display_name(c, i);
    let mut sv = SymbolVersion {
        symbol_id: symbol_id(c, i),
        alive: true,
        language: "typescript".into(),
        kind: ["function", "function", "interface", "class"][i % 4].into(),
        display_name: name.clone(),
        namespace: if i % 4 == 2 {
            "type".into()
        } else {
            "value".into()
        },
        container_id: container_id(c),
        parent_id: None,
        visibility: "exported".into(),
        body: ts_body(c, i, rev),
        doc: format!("/** Handles order flow step {i} of module {c}. */"),
        contract: Contract::new(
            "typescript",
            format!("function {name}: (input: OrderInput) => Promise<OrderResult>"),
        ),
        refs,
        order_rank: i as u64 + 1,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: commit.to_string(),
        meta_commit: commit.to_string(),
        last_commit: commit.to_string(),
        sym_ver: rev as u64,
        source_line: None,
    };
    sv.rehash();
    sv
}

pub(crate) fn make_ts_container(d: Dims, c: usize, order_ver: u64) -> Container {
    let mut ctr = Container::new(container_id(c), "typescript", "module", path_meta(c), false);
    ctr.members = (0..d.per_container).map(|i| symbol_id(c, i)).collect();
    ctr.dep_order = vec![
        DepOrderEntry {
            container_id: container_id((c + 17) % d.containers),
            side_effect_only: false,
        },
        DepOrderEntry {
            container_id: container_id((c + 34) % d.containers),
            side_effect_only: false,
        },
    ];
    ctr.external_imports = vec![
        r#"import type { Database, Cache } from "@acme/platform";"#.into(),
        r#"import { z } from "zod";"#.into(),
    ];
    ctr.order_ver = order_ver;
    ctr.rehash();
    ctr
}

pub(crate) fn root_snapshot(d: Dims) -> Snapshot {
    let commit = fake_commit_hash("root-import");
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    for c in 0..d.containers {
        let ctr = make_ts_container(d, c, 0);
        containers.insert(ctr.container_id.clone(), ctr);
        for i in 0..d.per_container {
            let sv = make_ts_symbol(d, c, i, 0, &commit);
            symbols.insert(sv.symbol_id.clone(), sv);
        }
    }
    Snapshot::from_maps(symbols, containers)
}

/// Delta written by commit number `step` (1-based): `syms_per_delta` rewritten symbols, plus one
/// container edit every 3rd step.
pub(crate) fn delta_for_step(
    d: Dims,
    step: usize,
) -> (
    BTreeMap<SymbolId, SymbolVersion>,
    BTreeMap<String, Container>,
) {
    let commit = fake_commit_hash(&format!("delta-{step}"));
    let mut syms = BTreeMap::new();
    for k in 0..d.syms_per_delta {
        let c = (step * 13 + k * 31) % d.containers;
        let i = (step + k * 7) % d.per_container;
        let sv = make_ts_symbol(d, c, i, step, &commit);
        syms.insert(sv.symbol_id.clone(), sv);
    }
    let mut ctrs = BTreeMap::new();
    if step.is_multiple_of(3) {
        let ctr = make_ts_container(d, step % d.containers, step as u64);
        ctrs.insert(ctr.container_id.clone(), ctr);
    }
    (syms, ctrs)
}

/// Expected HEAD after `steps` delta commits on top of `root_snapshot(d)`.
pub(crate) fn expected_head(d: Dims, steps: usize) -> Snapshot {
    let mut head = root_snapshot(d);
    for step in 1..=steps {
        let (syms, ctrs) = delta_for_step(d, step);
        head.symbols.extend(syms);
        head.containers.extend(ctrs);
    }
    head.compute_id();
    head
}

/// Apply delta commits `steps` to `ref_name` through `ObjectStore::commit_delta`.
pub(crate) fn commit_steps(
    store: &mut SqliteStore,
    d: Dims,
    head: &mut Snapshot,
    steps: std::ops::RangeInclusive<usize>,
) {
    for step in steps {
        let (syms, ctrs) = delta_for_step(d, step);
        let parent_snapshot_id = head.snapshot_id.clone();
        let parent_commit_id = store.get_ref("main").unwrap();
        head.symbols.extend(syms.clone());
        head.containers.extend(ctrs.clone());
        head.compute_id();
        let commit = Commit::new(
            vec![parent_commit_id.clone()],
            head.snapshot_id.clone(),
            "bench-agent",
            step as u64,
            syms.keys().cloned().collect(),
        );
        store
            .commit_delta(
                "main",
                &parent_commit_id,
                &parent_snapshot_id,
                head.snapshot_id.clone(),
                commit,
                &syms,
                &ctrs,
            )
            .unwrap();
    }
}

/// The legacy fixture recipe (also used to regenerate it with an older build):
/// root + pin, deltas 1..=6, `gc_sweep`, deltas 7..=9.
pub(crate) const LEGACY_DIMS: Dims = Dims {
    containers: 6,
    per_container: 8,
    syms_per_delta: 3,
};

pub(crate) const LEGACY_PIN: &str = "legacy-history";

#[expect(
    dead_code,
    reason = "only called by the out-of-tree regeneration recipe in tests/fixtures/README.md"
)]
pub(crate) fn build_legacy_recipe(store: &mut SqliteStore) -> Snapshot {
    let d = LEGACY_DIMS;
    let root = root_snapshot(d);
    store.ensure_root(root.clone(), "main").unwrap();
    store
        .pin_snapshot(LEGACY_PIN, root.snapshot_id.clone())
        .unwrap();
    let mut head = root;
    commit_steps(store, d, &mut head, 1..=6);
    store.gc_sweep();
    commit_steps(store, d, &mut head, 7..=9);
    head
}
