//! #230: surgical export asks the adapter for its [`SplicePolicy`] instead of hard-coding
//! `language == "markdown"`. A non-Markdown adapter opting into
//! [`SplicePolicy::WholeProjection`] gets exactly the Markdown behaviour (its whole projection,
//! reported as a full projection, whenever that projection covers the exact base file), the
//! default stays a member splice, routers / overlays forward the policy by language, and Markdown
//! itself is unchanged.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers abort on setup failure by design"
)]

use sace_adapter_md::{MarkdownAdapter, MarkdownOverlay};
use sace_engine::{CompatClass, LanguageAdapter, RouterAdapter, SoundnessMode, SplicePolicy};
use sace_git::{SurgicalExportReport, export_surgical};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-git-230-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A line-per-item "notes" format: each item is one symbol, items joined by `\n`, and every
/// item owns its own separator-free line. `policy` is what it reports for its language.
#[derive(Debug)]
struct Notes {
    policy: Option<SplicePolicy>,
}

const NOTES: &str = "notes";
const CTR: &str = "ctr_notes";

fn notes_snapshot(items: &[(&str, &str)]) -> Snapshot {
    let mut snap = Snapshot::default();
    let mut ctr = Container::new(CTR, NOTES, NOTES, "a.notes", true);
    for (rank, (id, body)) in (1u64..).zip(items) {
        let mut sv = SymbolVersion {
            symbol_id: (*id).to_string(),
            alive: true,
            language: NOTES.into(),
            kind: "item".into(),
            display_name: (*id).to_string(),
            namespace: "value".into(),
            container_id: CTR.into(),
            parent_id: None,
            visibility: "public".into(),
            doc: String::new(),
            body: (*body).to_string(),
            contract: Contract::new(NOTES, "item"),
            refs: BTreeSet::new(),
            order_rank: rank,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        ctr.members.push(sv.symbol_id.clone());
        snap.symbols.insert(sv.symbol_id.clone(), sv);
    }
    ctr.rehash();
    snap.containers.insert(ctr.container_id.clone(), ctr);
    snap.compute_id();
    snap
}

impl LanguageAdapter for Notes {
    fn language(&self) -> &str {
        NOTES
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
        CompatClass::Identical
    }

    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }

    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut text = String::new();
        let mut map = Vec::new();
        for sv in ctr
            .members
            .iter()
            .filter_map(|id| snapshot.symbols.get(id))
            .filter(|sv| sv.alive)
        {
            let start = text.len();
            text.push_str(&sv.body);
            text.push('\n');
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    fn splice_policy(&self, language: &str) -> SplicePolicy {
        match self.policy {
            Some(policy) if language == NOTES => policy,
            _ => SplicePolicy::default(),
        }
    }
}

fn export_over(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    rel: &str,
    base_text: &str,
) -> (SurgicalExportReport, String) {
    let checkout = scratch("checkout");
    let path = checkout.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, base_text).unwrap();
    let report = export_surgical(adapter, base, target, &checkout, &checkout).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let _ = fs::remove_dir_all(&checkout);
    (report, text)
}

#[test]
fn a_non_markdown_adapter_opting_into_whole_projection_gets_the_markdown_behaviour() {
    let base = notes_snapshot(&[("a", "alpha"), ("b", "beta")]);
    let target = notes_snapshot(&[("a", "alpha"), ("b", "BETA")]);
    let exact = "alpha\nbeta\n";

    // Default policy: a member splice.
    let (report, text) = export_over(&Notes { policy: None }, &base, &target, "a.notes", exact);
    assert_eq!(text, "alpha\nBETA\n");
    assert_eq!(report.spliced, ["a.notes"]);
    assert!(report.full_projection.is_empty());

    // Opted in, base projection == base file: the whole projection, reported as such.
    let whole = Notes {
        policy: Some(SplicePolicy::WholeProjection),
    };
    let (report, text) = export_over(&whole, &base, &target, "a.notes", exact);
    assert_eq!(text, "alpha\nBETA\n");
    assert_eq!(report.full_projection, ["a.notes"]);
    assert!(report.spliced.is_empty());

    // Opted in, but the human file differs from the projection: falls back to the member
    // splice (human bytes kept).
    let human = "# hand-written note\nalpha\nbeta\n";
    let (report, text) = export_over(&whole, &base, &target, "a.notes", human);
    assert_eq!(text, "# hand-written note\nalpha\nBETA\n");
    assert_eq!(report.spliced, ["a.notes"]);

    // Routed by language through a router: the same behaviour.
    let routed = RouterAdapter::new().with(NOTES, Box::new(whole));
    assert_eq!(routed.splice_policy(NOTES), SplicePolicy::WholeProjection);
    assert_eq!(routed.splice_policy("unknown"), SplicePolicy::MemberSplice);
    let (report, _) = export_over(&routed, &base, &target, "a.notes", exact);
    assert_eq!(report.full_projection, ["a.notes"]);
}

#[test]
fn markdown_keeps_its_whole_projection_policy_through_the_overlay() {
    assert_eq!(
        MarkdownAdapter::new().splice_policy("markdown"),
        SplicePolicy::WholeProjection
    );
    let overlay = MarkdownOverlay::new(Box::new(Notes { policy: None }), MarkdownAdapter::new());
    assert_eq!(
        overlay.splice_policy("markdown"),
        SplicePolicy::WholeProjection
    );
    assert_eq!(overlay.splice_policy(NOTES), SplicePolicy::MemberSplice);

    let root = scratch("md");
    let base_text = "# Title\n\nIntro.\n\n## Usage\n\nRun it.\n";
    fs::write(root.join("README.md"), base_text).unwrap();
    let md = MarkdownAdapter::new();
    let base = md
        .import_files(root.to_str().unwrap(), &["README.md".to_string()])
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    let mut target = base.clone();
    let usage = target
        .symbols
        .values_mut()
        .find(|sv| sv.body.contains("Run it."))
        .unwrap();
    usage.body = usage.body.replace("Run it.", "Run it twice.");
    usage.rehash();
    target.compute_id();
    let (report, text) = export_over(&md, &base, &target, "README.md", base_text);
    assert_eq!(text, base_text.replace("Run it.", "Run it twice."));
    assert_eq!(report.full_projection, ["README.md"], "{report:?}");
    assert!(report.spliced.is_empty());
}
