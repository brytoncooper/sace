//! Deterministic one-way projection of a Rust container to `.rs` source + byte-exact SymbolMap.
//!
//! Layout: `external_imports` (inner attributes, `use`, `extern crate`) one per line, a blank
//! line, then every live symbol body in `(order_rank, symbol_id)` order separated by blank lines.
//! Re-importing the projection yields the same snapshot (fixed point).

use crate::model::{ProjectedContainer, Snapshot, SymbolMapEntry, SymbolVersion};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct Projection {
    pub path: String,
    pub text: String,
    pub map: Vec<SymbolMapEntry>,
}

pub fn project(snap: &Snapshot, container_id: &str) -> Result<Projection, String> {
    project_with(snap, container_id, &snap.container_symbols(container_id))
}

/// [`project`] with the container's live symbols already grouped (see
/// [`Snapshot::symbols_by_container`]), so projecting every container stays `O(S log S)`.
pub fn project_with(
    snap: &Snapshot,
    container_id: &str,
    syms: &[&SymbolVersion],
) -> Result<Projection, String> {
    let ctr = snap
        .containers
        .get(container_id)
        .ok_or_else(|| format!("container not found: {container_id}"))?;
    let elements = layout(&ctr.external_imports, syms);
    let mut text = String::new();
    let mut map = Vec::with_capacity(elements.len());
    for (i, el) in elements.iter().enumerate() {
        let sep = elements.get(i + 1).map_or("\n", |next| separator(el, next));
        let start = text.len();
        let symbol_id = match el {
            Element::Symbol(sv) => {
                text.push_str(&sv.body);
                Some(sv.symbol_id.clone())
            }
            Element::Inner(t) => {
                text.push_str(t);
                None
            }
            Element::Import(t) => {
                let (_, source) = split_import_gap(t);
                text.push_str(source);
                None
            }
        };
        text.push_str(sep);
        map.push(SymbolMapEntry {
            start_byte: start,
            end_byte: text.len(),
            line_offset: u32::from(symbol_id.is_some()),
            symbol_id,
        });
    }
    Ok(Projection {
        path: ctr.path_meta.clone(),
        text,
        map,
    })
}

pub fn project_container(
    snap: &Snapshot,
    container_id: &str,
) -> Result<ProjectedContainer, String> {
    let p = project(snap, container_id)?;
    let mut files = BTreeMap::new();
    let mut maps = BTreeMap::new();
    files.insert(p.path.clone(), p.text);
    maps.insert(p.path, p.map);
    Ok(ProjectedContainer { files, maps })
}

/// Map a 1-based line of a projected file to `(symbol_id or container_id, line within it)`.
pub fn locate(p: &Projection, container_id: &str, line: u32) -> (String, u32) {
    let line_of = |byte: usize| {
        1 + p.text.as_bytes()[..byte.min(p.text.len())]
            .iter()
            .filter(|b| **b == b'\n')
            .count() as u32
    };
    for e in &p.map {
        let (s, t) = (line_of(e.start_byte), line_of(e.end_byte));
        if line >= s && line < t.max(s + 1) {
            return match &e.symbol_id {
                Some(sid) => (sid.clone(), line - s + 1),
                None => (container_id.to_string(), line),
            };
        }
    }
    (container_id.to_string(), line.max(1))
}

/// `order_rank` layout of an imported Rust item: bits `0..32` are the item index; bits
/// `32..44` ([`import_slots`]) count the "slot" imports (a `use` written after the first item,
/// e.g. `mod a;` / `use a::X;` / `fn f`) that the projection emits before the symbol; bits
/// `44..52` ([`trailing_imports`], read from the LAST symbol only) count the slot imports after
/// the last item (a crate root of `mod`s followed by `pub use` re-exports). Everything stays
/// below `2^53`, so the rank survives JSON consumers that use doubles.
///
/// Ranks from older imports, and from `next_order_rank` (`max + 1`), keep their high part, so
/// they never claim an import; a deleted symbol leaves a gap far below `1 << 32`, so it never
/// shifts an import past a surviving item.
pub const IMPORT_SLOT_SHIFT: u32 = 32;

/// Number of slot imports projected before a symbol of rank `order_rank`.
pub fn import_slots(order_rank: u64) -> u64 {
    (order_rank >> IMPORT_SLOT_SHIFT) & ((1 << (TRAILING_IMPORT_SHIFT - IMPORT_SLOT_SHIFT)) - 1)
}

/// `s` without leading whitespace and plain (non-inner-doc) comments.
pub fn strip_leading_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if s.starts_with("//") && !s.starts_with("//!") {
            s = s.find('\n').map_or("", |i| &s[i + 1..]);
        } else if s.starts_with("/*") && !s.starts_with("/*!") {
            s = s.find("*/").map_or("", |i| &s[i + 2..]);
        } else {
            return s;
        }
    }
}

/// Is this `external_imports` entry a shebang or an inner attribute (`#![..]`, `//!`, `/*!`)?
/// Those are always projected first, whatever their position in the list.
pub fn is_inner_entry(entry: &str) -> bool {
    let core = strip_leading_comments(entry);
    core.starts_with("#!") || core.starts_with("//!") || core.starts_with("/*!")
}

/// May this import sit between items? `extern crate` (whose `#[macro_use]` is textually
/// scoped) and inner attributes always stay in the header.
pub fn slot_eligible(entry: &str) -> bool {
    !is_inner_entry(entry) && !strip_leading_comments(entry).contains("extern crate")
}

/// One projected chunk of a container.
#[derive(Debug, Clone, Copy)]
enum Element<'a> {
    Inner(&'a str),
    Import(&'a str),
    Symbol(&'a SymbolVersion),
}

/// Separator after `a` when `b` follows. Import runs preserve recorded blank lines and
/// default to a single newline. A blank line separates inner docs (`//!`) from inner
/// attributes (`#![..]`) and follows the inner-attribute block.
/// Consecutive single-line items of one kind (`mod a;` / `mod b;`, `const`s, type aliases,
/// macro calls) are tight. Everything else is separated by one blank line.
fn separator<'a>(a: &Element<'_>, b: &Element<'a>) -> &'a str {
    let tight = match (a, b) {
        (Element::Inner(x), Element::Inner(y)) => !is_inner_doc(x) || is_inner_doc(y),
        (Element::Import(_), Element::Import(entry)) => {
            return split_import_gap(entry).0.unwrap_or("\n");
        }
        (Element::Symbol(x), Element::Symbol(y)) => {
            x.kind == y.kind && !x.body.contains('\n') && !y.body.contains('\n')
        }
        _ => false,
    };
    if tight { "\n" } else { "\n\n" }
}

/// Projection order of a container: inner attributes, header imports, then every symbol in
/// `(order_rank, symbol_id)` order, each preceded by the slot imports its rank asks for, then
/// the trailing imports (see [`IMPORT_SLOT_SHIFT`]). The slot imports are the LAST slot-eligible entries of the list; when
/// the list holds fewer than the ranks ask for (an import was removed), the earliest symbols are
/// served first, and when it holds more (an import was added) the extra ones stay in the header.
/// Either way an import only ever moves earlier, never later.
fn layout<'a>(imports: &'a [String], syms: &[&'a SymbolVersion]) -> Vec<Element<'a>> {
    let inner: Vec<bool> = imports.iter().map(|e| is_inner_entry(e)).collect();
    let eligible: Vec<bool> = imports.iter().map(|e| slot_eligible(e)).collect();
    let last = syms.iter().map(|s| s.order_rank).max().unwrap_or(0);
    let before = syms
        .iter()
        .map(|s| import_slots(s.order_rank))
        .max()
        .unwrap_or(0);
    let demand = before + trailing_imports(last);
    let slotted = demand.min(eligible.iter().filter(|e| **e).count() as u64);
    let mut is_slot = vec![false; imports.len()];
    let mut left = slotted;
    for (slot, ok) in is_slot.iter_mut().zip(&eligible) {
        if left == 0 {
            break;
        }
        if *ok {
            *slot = true;
            left -= 1;
        }
    }
    let mut out: Vec<Element<'a>> = Vec::with_capacity(imports.len() + syms.len());
    for (i, e) in imports.iter().enumerate() {
        if inner[i] {
            out.push(Element::Inner(e));
        }
    }
    for (i, e) in imports.iter().enumerate() {
        if !inner[i] && !is_slot[i] {
            out.push(Element::Import(e));
        }
    }
    let mut slots = imports
        .iter()
        .zip(&is_slot)
        .filter(|(_, s)| **s)
        .map(|(e, _)| e.as_str());
    let mut emitted = 0u64;
    for sv in syms {
        while emitted < import_slots(sv.order_rank).min(slotted) {
            if let Some(e) = slots.next() {
                out.push(Element::Import(e));
            }
            emitted += 1;
        }
        out.push(Element::Symbol(sv));
    }
    out.extend(slots.map(Element::Import));
    out
}

/// See [`IMPORT_SLOT_SHIFT`]: bit offset of the trailing-import count.
pub const TRAILING_IMPORT_SHIFT: u32 = 44;

/// Capacity of the [`import_slots`] field.
pub const MAX_SLOT_IMPORTS: u64 = (1 << (TRAILING_IMPORT_SHIFT - IMPORT_SLOT_SHIFT)) - 1;

/// Capacity of the [`trailing_imports`] field.
pub const MAX_TRAILING_IMPORTS: u64 = 0xff;

/// Number of slot imports projected after the last symbol, when `order_rank` is its rank.
pub fn trailing_imports(order_rank: u64) -> u64 {
    (order_rank >> TRAILING_IMPORT_SHIFT) & 0xff
}

/// `order_rank` of item `index` with `before` slot imports ahead of it and `trailing` slot
/// imports after it (only meaningful on the last item). Counts are clamped to their fields;
/// [`crate::extract::extract_file`] hoists the excess into the header.
pub fn encode_rank(index: u64, before: u64, trailing: u64) -> u64 {
    (index & 0xffff_ffff)
        | (before.min(MAX_SLOT_IMPORTS) << IMPORT_SLOT_SHIFT)
        | (trailing.min(MAX_TRAILING_IMPORTS) << TRAILING_IMPORT_SHIFT)
}

/// Is this entry an inner doc comment (`//!`, `/*!`)?
fn is_inner_doc(entry: &str) -> bool {
    let core = strip_leading_comments(entry);
    core.starts_with("//!") || core.starts_with("/*!")
}

/// Split the original blank-line gap from an import so projection can reuse it only
/// when the import still follows another import.
fn split_import_gap(entry: &str) -> (Option<&str>, &str) {
    let source = entry.trim_start();
    let gap = &entry[..entry.len() - source.len()];
    if gap.split('\n').nth(2).is_some() {
        (Some(gap), source)
    } else {
        (None, entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::build_snapshot;

    fn import(src: &str) -> Snapshot {
        build_snapshot(&[("src/lib.rs".to_string(), src.to_string())])
    }

    fn text(snap: &Snapshot) -> String {
        project(snap, "ctr_src_lib").unwrap().text
    }

    fn sym<'a>(snap: &'a Snapshot, name: &str) -> &'a SymbolVersion {
        snap.symbols
            .values()
            .find(|s| s.display_name == name)
            .unwrap_or_else(|| panic!("no {name}"))
    }

    /// Worth-style crate root: `mod` declarations, THEN `use` re-exports, then items. The old
    /// projection hoisted every `use` above the `mod`s and put a blank line between every item.
    const WORTH_ROOT: &str = "//! Crate docs.\n//!\n//! More docs.\n\n\
        #![allow(dead_code)]\n\n\
        pub mod a;\nmod b;\n\n\
        pub use a::Thing;\nuse std::fmt;\n\n\
        /// The answer.\npub const ANSWER: u8 = 42;\n\npub const OTHER: u8 = 1;\npub const THIRD: u8 = 2;\n\n\
        pub fn f() -> fmt::Result {\n    Ok(())\n}\n\n\
        use std::io;\n\n\
        pub fn g() -> io::Result<()> {\n    Ok(())\n}\n";

    #[test]
    fn full_projection_keeps_mod_use_interleaving_byte_exact() {
        let snap = import(WORTH_ROOT);
        assert_eq!(text(&snap), WORTH_ROOT);
        let reimported = import(&text(&snap));
        assert_eq!(reimported.snapshot_id, snap.snapshot_id, "fixed point");
        assert_eq!(sym(&snap, "a").order_rank, 0);
        assert_eq!(sym(&snap, "b").order_rank, 1);
        assert_eq!(
            sym(&snap, "ANSWER").order_rank,
            2 + (2 << IMPORT_SLOT_SHIFT)
        );
        assert_eq!(sym(&snap, "g").order_rank, 6 + (3 << IMPORT_SLOT_SHIFT));
        let map = project(&snap, "ctr_src_lib").unwrap().map;
        let t = text(&snap);
        for e in &map {
            if let Some(sid) = &e.symbol_id {
                let chunk = &t[e.start_byte..e.end_byte];
                assert!(chunk.starts_with(&snap.symbols[sid].body), "{sid}");
                assert!(
                    chunk[snap.symbols[sid].body.len()..]
                        .bytes()
                        .all(|b| b == b'\n')
                );
            }
        }
    }

    #[test]
    fn grouped_use_imports_round_trip_byte_for_byte() {
        let sources = [
            concat!(
                "use std::fmt;\n",
                "use std::{fs, path};\n",
                "\n",
                "use crate::local;\n",
                "\n",
                "fn f() {}\n",
            ),
            concat!(
                "mod local;\n",
                "\n",
                "pub use local::First;\n",
                "\n",
                "pub use local::Second;\n",
                "\n",
                "fn f() {}\n",
            ),
            concat!(
                "mod local;\n",
                "\n",
                "pub use local::First;\n",
                "\n",
                "pub use local::Second;\n",
            ),
            "use std::fmt;\n \t\n\nuse std::io;\n",
        ];
        for source in sources {
            let snapshot = import(source);
            let projected = text(&snapshot);
            assert_eq!(projected, source);
            assert_eq!(import(&projected).snapshot_id, snapshot.snapshot_id);
        }
    }

    #[test]
    fn header_only_files_keep_dense_ranks_and_hoist_late_extern_crates() {
        let src = "use std::fmt;\n\nfn a() {}\n\n#[macro_use]\nextern crate late;\n\nfn b() {}\n\nuse std::io;\n";
        let snap = import(src);
        assert_eq!(sym(&snap, "a").order_rank, 0, "header imports take no slot");
        assert_eq!(sym(&snap, "b").order_rank, encode_rank(1, 0, 1));
        assert_eq!(
            text(&snap),
            "use std::fmt;\n#[macro_use]\nextern crate late;\n\nfn a() {}\nfn b() {}\n\nuse std::io;\n"
        );
        let plain = import("use std::fmt;\n\nfn a() {}\n\nfn b() {\n    a();\n}\n");
        let ranks: Vec<u64> = ["a", "b"]
            .iter()
            .map(|n| sym(&plain, n).order_rank)
            .collect();
        assert_eq!(
            ranks,
            vec![0, 1],
            "unchanged dense ranks: no churn on re-import"
        );
    }

    /// `crates/sace-engine/src/lib.rs` shape: only `mod` declarations, then `pub use` re-exports.
    #[test]
    fn crate_root_of_mods_then_reexports_is_byte_exact() {
        let src = "//! Engine.\n\npub mod adapter;\npub mod commit;\n\npub use adapter::{\n    Clock, SimClock,\n};\npub use commit::CommitEngine;\n";
        let mut snap = import(src);
        assert_eq!(text(&snap), src);
        assert_eq!(import(&text(&snap)).snapshot_id, snap.snapshot_id);
        assert_eq!(trailing_imports(sym(&snap, "commit").order_rank), 2);
        // A new last symbol (`next_order_rank` = max + 1) keeps the re-exports at the end.
        let mut extra = sym(&snap, "commit").clone();
        extra.symbol_id = "sym_new".into();
        extra.display_name = "zeta".into();
        extra.body = "pub mod zeta;".into();
        extra.order_rank += 1;
        snap.symbols.insert(extra.symbol_id.clone(), extra);
        let t = text(&snap);
        assert!(
            t.find("pub mod zeta;").unwrap() < t.find("pub use commit").unwrap(),
            "{t}"
        );
        // Deleting the last symbol hoists the re-exports into the header: earlier, never later.
        snap.symbols.remove("sym_new");
        let commit = sym(&snap, "commit").symbol_id.clone();
        snap.symbols.get_mut(&commit).unwrap().alive = false;
        let t = text(&snap);
        assert!(
            t.find("pub use commit").unwrap() < t.find("pub mod adapter;").unwrap(),
            "{t}"
        );
        assert!(syn::parse_file(&t).is_ok(), "{t}");
    }

    #[test]
    fn import_edits_and_deletions_keep_a_valid_layout() {
        let mut snap = import(WORTH_ROOT);
        // Delete every symbol after the slot imports: the imports have nobody to precede, so
        // they go back to the header (earlier), never after a surviving item.
        for name in ["ANSWER", "OTHER", "THIRD", "f", "g"] {
            let id = sym(&snap, name).symbol_id.clone();
            snap.symbols.get_mut(&id).unwrap().alive = false;
        }
        let t = text(&snap);
        let pos = |s: &str| t.find(s).unwrap_or_else(|| panic!("{s} in {t}"));
        assert!(pos("use std::io;") < pos("pub mod a;"), "{t}");
        assert!(pos("pub use a::Thing;") < pos("pub mod a;"), "{t}");
        // An import removed from the list: the remaining slot import serves the first slot.
        let mut snap = import(WORTH_ROOT);
        let c = snap.containers.get_mut("ctr_src_lib").unwrap();
        c.external_imports.retain(|l| l != "use std::fmt;");
        // An inner attribute appended at the END of the list is still projected first.
        c.external_imports.push("#![deny(missing_docs)]".into());
        let t = text(&snap);
        assert!(t.starts_with("//! Crate docs."), "{t}");
        assert!(t.find("#![deny(missing_docs)]").unwrap() < t.find("pub mod a;").unwrap());
        let ok = syn::parse_file(&t);
        assert!(ok.is_ok(), "{t}");
        // An import appended by `update_container_imports` joins the header; the slot imports
        // keep their place after the `mod`s.
        let mut snap = import(WORTH_ROOT);
        let c = snap.containers.get_mut("ctr_src_lib").unwrap();
        c.external_imports.push("use std::mem;".into());
        let t = text(&snap);
        assert!(
            t.find("use std::mem;").unwrap() < t.find("pub mod a;").unwrap(),
            "{t}"
        );
        assert!(
            t.find("mod b;").unwrap() < t.find("pub use a::Thing;").unwrap(),
            "{t}"
        );
        assert!(
            t.find("use std::fmt;").unwrap() < t.find("/// The answer.").unwrap(),
            "{t}"
        );
        // A legacy (dense-rank) snapshot projects with every import in the header.
        let mut legacy = import(WORTH_ROOT);
        for sv in legacy.symbols.values_mut() {
            sv.order_rank &= (1 << IMPORT_SLOT_SHIFT) - 1;
        }
        let t = text(&legacy);
        assert!(
            t.find("use std::io;").unwrap() < t.find("pub mod a;").unwrap(),
            "{t}"
        );
    }

    #[test]
    fn docs_are_extracted_into_doc_and_kept_in_the_body() {
        let src = "/// Hello\n///   indented\n/// world\n#[derive(Debug)]\npub struct S;\n\n\
            /**\n * Block doc.\n *\n * Second paragraph.\n */\npub fn b() {}\n\n\
            #[doc = \"Attr doc.\"]\n#[doc(hidden)]\npub fn c() {}\n\n\
            // plain comment\npub fn d() {}\n\n\
            /// Outer.\npub mod m {\n    //! Inner.\n}\n";
        let snap = import(src);
        assert_eq!(sym(&snap, "S").doc, "Hello\n  indented\nworld");
        assert!(sym(&snap, "S").body.starts_with("/// Hello\n"));
        assert_eq!(sym(&snap, "b").doc, "Block doc.\n\nSecond paragraph.");
        assert_eq!(sym(&snap, "c").doc, "Attr doc.");
        assert_eq!(sym(&snap, "d").doc, "");
        assert_eq!(sym(&snap, "m").doc, "Outer.\nInner.");
        assert_eq!(
            text(&snap),
            src,
            "docs stay in the bodies: projection is byte-exact"
        );
        assert_eq!(
            crate::extract::doc_for("/// One.\n/// Two.\nfn x() {}"),
            "One.\nTwo."
        );
    }

    #[test]
    fn comment_and_inner_entry_classification() {
        assert_eq!(strip_leading_comments("// a\n/* b */ use x;"), "use x;");
        assert!(is_inner_entry("// SPDX\n//! Doc"));
        assert!(is_inner_entry("#![allow(x)]"));
        assert!(is_inner_entry("#!/usr/bin/env run-cargo-script"));
        assert!(!is_inner_entry("/// doc\nuse x;"));
        assert!(slot_eligible("pub use a::B;"));
        assert!(!slot_eligible("#[macro_use]\nextern crate c;"));
        assert!(!slot_eligible("//! doc"));
    }
}
