//! The SACE wire types the Rust adapter works on, re-exported from [`sace_model`].

pub(crate) use sace_model::{
    Container, Contract, DepOrderEntry, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolMapEntry, SymbolVersion, sha256_hex,
};
