//! Wire types and hashing, byte-for-byte identical to `crates/sace-core/src/model.rs` and
//! `crates/sace-core/src/adapter.rs`.
//!
//! Field order and serde derives are copied exactly, because `Container::rehash` and
//! `Snapshot::compute_id` hash `serde_json` output. Any drift here breaks hash parity with core.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EdgeKind {
    Calls,
    References,
    TypeRef,
    Instantiates,
    ChildOf,
    Implements,
    Extends,
    TraitImpl,
    DerivesContract,
    CrossLangContract,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DependencyEdge {
    pub to: String,
    pub kind: EdgeKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contract {
    pub contract_hash: String,
    pub language: String,
    pub surface: String,
}

impl Contract {
    pub fn new(language: &str, surface: &str) -> Self {
        Self {
            contract_hash: sha256_hex(format!("{language}\0{surface}").as_bytes()),
            language: language.to_string(),
            surface: surface.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolVersion {
    pub symbol_id: String,
    pub alive: bool,
    pub language: String,
    pub kind: String,
    pub display_name: String,
    pub namespace: String,
    pub container_id: String,
    pub parent_id: Option<String>,
    pub visibility: String,
    pub body: String,
    pub doc: String,
    pub contract: Contract,
    pub refs: BTreeSet<DependencyEdge>,
    pub order_rank: u64,
    pub body_hash: String,
    pub version_hash: String,
    pub body_commit: String,
    pub meta_commit: String,
    pub last_commit: String,
    pub sym_ver: u64,
}

impl SymbolVersion {
    pub fn rehash(&mut self) {
        self.body_hash = sha256_hex(format!("body:{}\0{}", self.language, self.body).as_bytes());
        let payload = format!(
            "ver:{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
            self.symbol_id,
            self.alive,
            self.body_hash,
            self.kind,
            self.display_name,
            self.namespace,
            self.container_id,
            self.parent_id.as_deref().unwrap_or(""),
            self.visibility,
            self.doc,
            self.contract.contract_hash,
            self.order_rank
        );
        self.version_hash = sha256_hex(payload.as_bytes());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepOrderEntry {
    pub container_id: String,
    pub side_effect_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
    pub container_id: String,
    pub language: String,
    pub kind: String,
    pub path_meta: String,
    pub members: Vec<String>,
    pub dep_order: Vec<DepOrderEntry>,
    #[serde(default)]
    pub external_imports: Vec<String>,
    pub ordering_sensitive: bool,
    pub order_ver: u64,
    pub container_hash: String,
}

impl Container {
    pub fn rehash(&mut self) {
        let bytes = serde_json::to_vec(&(
            &self.container_id,
            &self.language,
            &self.kind,
            &self.path_meta,
            &self.members,
            &self.dep_order,
            &self.external_imports,
            self.ordering_sensitive,
            self.order_ver,
        ))
        .expect("container serialization is infallible");
        self.container_hash = sha256_hex(&bytes);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub snapshot_id: String,
    pub symbols: BTreeMap<String, SymbolVersion>,
    pub containers: BTreeMap<String, Container>,
}

impl Snapshot {
    pub fn compute_id(&mut self) {
        let sym_roots: Vec<(&String, &String)> = self
            .symbols
            .iter()
            .map(|(id, sv)| (id, &sv.version_hash))
            .collect();
        let ctr_roots: Vec<(&String, &String)> = self
            .containers
            .iter()
            .map(|(id, c)| (id, &c.container_hash))
            .collect();
        let bytes = serde_json::to_vec(&(sym_roots, ctr_roots))
            .expect("snapshot root serialization is infallible");
        self.snapshot_id = sha256_hex(&bytes);
    }

    /// Live Rust symbols of `container_id`, in projection order `(order_rank, symbol_id)`.
    /// Uses `container_id` rather than `Container::members` because `sace-core`'s overlay adds
    /// newly staged symbols without touching `members`.
    pub fn container_symbols(&self, container_id: &str) -> Vec<&SymbolVersion> {
        let mut out: Vec<&SymbolVersion> = self
            .symbols
            .values()
            .filter(|sv| sv.alive && sv.container_id == container_id)
            .collect();
        out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        out
    }

    /// [`Snapshot::container_symbols`] for EVERY container at once, in one `O(S log S)` pass.
    /// Callers that visit many containers must use this: calling `container_symbols` per
    /// container scans every symbol each time (`O(C × S)`).
    pub fn symbols_by_container(&self) -> BTreeMap<&str, Vec<&SymbolVersion>> {
        let mut out: BTreeMap<&str, Vec<&SymbolVersion>> = BTreeMap::new();
        for sv in self.symbols.values().filter(|sv| sv.alive) {
            out.entry(sv.container_id.as_str()).or_default().push(sv);
        }
        for syms in out.values_mut() {
            syms.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub symbol_id: String,
    pub line: u32,
    pub message: String,
    pub suggestion: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolMapEntry {
    pub start_byte: usize,
    pub end_byte: usize,
    pub symbol_id: Option<String>,
    pub line_offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectedContainer {
    pub files: BTreeMap<String, String>,
    pub maps: BTreeMap<String, Vec<SymbolMapEntry>>,
}
