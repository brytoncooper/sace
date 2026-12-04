//! Garbage collection of unreferenced content-addressed blobs (#181).
//!
//! A blob is live while any durable reference names it: a `.sace-blobs.json` manifest in a
//! checkout, or a completed file record of a streaming upload session still in staging. Moving a
//! reference into existence (hash → dedup `HEAD` / `PUT` → session record) or from one place to
//! another (session records → checkout manifest) happens under a [`BlobLease`]; a sweep runs under
//! the [`BlobGcExclusive`] side of the same [`BlobGcGate`], so it never interleaves with such a
//! window. That closes the classic race in which GC deletes a blob that a concurrent upload just
//! deduplicated against (`models/blob_gc.qnt` `blob_gc_bug_ignores_leases`, `proofs/SACE/BlobGC.lean`).
//!
//! A grace period additionally keeps every blob younger than `grace_secs`, protecting writers
//! the gate cannot see (another server process sharing the bucket) between their `PUT` and their
//! manifest write (`blob_gc_bug_no_grace`). Reading the live set fails closed: an unreadable or corrupt
//! manifest or session record aborts the run before anything is deleted.

use super::{AnyBlobStore, BLOB_MANIFEST_FILE, BlobError, BlobManifest, validate_sha256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// Default grace period: blobs younger than one day are never collected.
pub const DEFAULT_GC_GRACE_SECS: u64 = 24 * 60 * 60;

/// Coordination between reference-creating windows ([`BlobLease`]) and sweeps
/// ([`BlobGcExclusive`]). Cheap to clone; every clone shares one lock.
#[derive(Debug, Clone, Default)]
pub struct BlobGcGate {
    lock: Arc<RwLock<()>>,
}

/// Held while an upload creates or moves a blob reference. Any number of leases coexist; a
/// sweep waits for all of them and blocks new ones until it finishes.
#[derive(Debug)]
pub struct BlobLease {
    _guard: OwnedRwLockReadGuard<()>,
}

/// Proof that no [`BlobLease`] is outstanding; required by [`collect_garbage`].
#[derive(Debug)]
pub struct BlobGcExclusive {
    _guard: OwnedRwLockWriteGuard<()>,
}

impl BlobGcGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait for any running sweep, then hold a lease until the guard drops.
    pub async fn lease(&self) -> BlobLease {
        BlobLease {
            _guard: Arc::clone(&self.lock).read_owned().await,
        }
    }

    /// Wait until every lease is released, then exclude new ones until the guard drops.
    pub async fn exclusive(&self) -> BlobGcExclusive {
        BlobGcExclusive {
            _guard: Arc::clone(&self.lock).write_owned().await,
        }
    }
}

/// A blob store together with the GC gate that its reference-creating windows lease. Cheap to
/// clone (the gate is shared; the store clones its configuration handles).
#[derive(Debug, Clone)]
pub struct GatedBlobStore {
    pub store: AnyBlobStore,
    pub gate: BlobGcGate,
}

impl GatedBlobStore {
    /// `store` with a fresh gate (tests, single-use tools); servers share one gate per store.
    pub fn new(store: AnyBlobStore) -> Self {
        Self {
            store,
            gate: BlobGcGate::new(),
        }
    }
}

/// Knobs of one collection run. `now_unix_secs` comes from the injected server clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcOptions {
    pub now_unix_secs: u64,
    pub grace_secs: u64,
    /// Report what would be deleted without deleting anything.
    pub dry_run: bool,
}

/// Outcome of one collection run (`POST /v1/blobs/gc`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub dry_run: bool,
    /// Blobs the store listed.
    pub scanned: usize,
    /// Distinct hashes the live set references.
    pub live_references: usize,
    /// Listed blobs kept because a reference names them.
    pub kept_live: usize,
    /// Unreferenced blobs kept because they are younger than the grace period.
    pub kept_young: usize,
    /// Unreferenced old blobs deleted (or, on a dry run, that would be deleted).
    pub deleted: usize,
    pub bytes_freed: u64,
    /// Hashes deleted (or deletable on a dry run), sorted.
    pub deleted_sha256: Vec<String>,
}

/// Sweep every listed blob that `live` does not reference and that is at least `grace_secs`
/// old. Deletion is idempotent, so a blob removed concurrently by an operator is not an error;
/// the first failing delete aborts the run (blobs already deleted were unreferenced).
pub async fn collect_garbage(
    store: &AnyBlobStore,
    _exclusive: &BlobGcExclusive,
    live: &BTreeSet<String>,
    options: GcOptions,
) -> Result<GcReport, BlobError> {
    let listed = store.list_blobs().await?;
    let mut report = GcReport {
        dry_run: options.dry_run,
        scanned: listed.len(),
        live_references: live.len(),
        ..GcReport::default()
    };
    for blob in listed {
        if live.contains(&blob.sha256) {
            report.kept_live += 1;
            continue;
        }
        let age = options
            .now_unix_secs
            .saturating_sub(blob.modified_unix_secs);
        if age < options.grace_secs {
            report.kept_young += 1;
            continue;
        }
        if !options.dry_run {
            store.delete(&blob.sha256).await?;
        }
        report.deleted += 1;
        report.bytes_freed = report.bytes_freed.saturating_add(blob.size_bytes);
        report.deleted_sha256.push(blob.sha256);
    }
    Ok(report)
}

/// Every hash referenced by the `.sace-blobs.json` manifests at the given checkout roots. A
/// missing root or manifest references nothing; an unreadable or corrupt manifest, or an entry
/// with an invalid hash, is an error (GC must fail closed).
pub async fn manifest_references(roots: &[PathBuf]) -> Result<BTreeSet<String>, BlobError> {
    let mut live = BTreeSet::new();
    for root in roots {
        let path = root.join(BLOB_MANIFEST_FILE);
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(BlobError::Io(format!("reading {}: {err}", path.display())));
            }
        };
        let manifest: BlobManifest = serde_json::from_slice(&bytes)
            .map_err(|err| BlobError::Io(format!("parsing {}: {err}", path.display())))?;
        for entry in manifest.entries {
            validate_sha256(&entry.sha256)?;
            live.insert(entry.sha256);
        }
    }
    Ok(live)
}

/// Every direct subdirectory of `dir` (a missing directory has none), sorted.
pub async fn child_dirs(dir: &Path) -> Result<Vec<PathBuf>, BlobError> {
    let io = |err: &std::io::Error| BlobError::Io(format!("listing {}: {err}", dir.display()));
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io(&err)),
    };
    let mut dirs = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(|err| io(&err))? {
        if entry.file_type().await.map_err(|err| io(&err))?.is_dir() {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::{
        BlobGcGate, DEFAULT_GC_GRACE_SECS, GcOptions, child_dirs, collect_garbage,
        manifest_references,
    };
    use crate::blob_store::{
        AnyBlobStore, BLOB_MANIFEST_FILE, BlobManifest, BlobManifestEntry, local::LocalBlobStore,
    };
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "sace-blob-gc-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _removed = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `now` far enough in the future that every freshly written blob is old.
    const FAR_FUTURE: u64 = 4_000_000_000;

    fn options(now_unix_secs: u64, dry_run: bool) -> GcOptions {
        GcOptions {
            now_unix_secs,
            grace_secs: DEFAULT_GC_GRACE_SECS,
            dry_run,
        }
    }

    fn store(dir: &Path) -> AnyBlobStore {
        AnyBlobStore::Local(LocalBlobStore::new(&dir.join("blobs")))
    }

    fn write_manifest(root: &Path, hashes: &[&str]) {
        std::fs::create_dir_all(root).unwrap();
        let manifest = BlobManifest {
            version: 1,
            backend: "local".into(),
            bucket: None,
            entries: hashes
                .iter()
                .map(|sha256| BlobManifestEntry {
                    path: format!("assets/{sha256}.bin"),
                    sha256: (*sha256).to_owned(),
                    size_bytes: 1,
                    is_binary: true,
                    content_type: "application/octet-stream".into(),
                })
                .collect(),
        };
        std::fs::write(
            root.join(BLOB_MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    async fn stored(store: &AnyBlobStore) -> BTreeSet<String> {
        store
            .list_blobs()
            .await
            .unwrap()
            .into_iter()
            .map(|blob| blob.sha256)
            .collect()
    }

    #[tokio::test]
    async fn deletes_only_unreferenced_old_blobs() {
        let dir = TempDir::new();
        let store = store(&dir.0);
        let live = store.put_bytes(b"referenced").await.unwrap().sha256;
        let dead = store.put_bytes(b"orphan").await.unwrap();
        let checkout = dir.0.join("checkouts").join("demo");
        write_manifest(&checkout, &[&live]);
        let refs = manifest_references(&child_dirs(&dir.0.join("checkouts")).await.unwrap())
            .await
            .unwrap();
        assert_eq!(refs, BTreeSet::from([live.clone()]));

        let gate = BlobGcGate::new();
        let exclusive = gate.exclusive().await;
        let report = collect_garbage(&store, &exclusive, &refs, options(FAR_FUTURE, false))
            .await
            .unwrap();
        assert_eq!(report.scanned, 2);
        assert_eq!(report.kept_live, 1);
        assert_eq!(report.deleted, 1);
        assert_eq!(report.bytes_freed, dead.size_bytes);
        assert_eq!(report.deleted_sha256, vec![dead.sha256.clone()]);
        assert_eq!(stored(&store).await, BTreeSet::from([live]));

        // A second run finds nothing more to do.
        let again = collect_garbage(&store, &exclusive, &refs, options(FAR_FUTURE, false))
            .await
            .unwrap();
        assert_eq!((again.scanned, again.deleted), (1, 0));
    }

    #[tokio::test]
    async fn keeps_young_blobs_inside_the_grace_period() {
        let dir = TempDir::new();
        let store = store(&dir.0);
        let young = store.put_bytes(b"just uploaded").await.unwrap().sha256;
        let modified = store.list_blobs().await.unwrap()[0].modified_unix_secs;
        let exclusive = BlobGcGate::new().exclusive().await;
        let now = modified + DEFAULT_GC_GRACE_SECS - 1;
        let report = collect_garbage(&store, &exclusive, &BTreeSet::new(), options(now, false))
            .await
            .unwrap();
        assert_eq!((report.kept_young, report.deleted), (1, 0));
        assert_eq!(stored(&store).await, BTreeSet::from([young]));

        // Exactly at the boundary the blob is old enough.
        let now = modified + DEFAULT_GC_GRACE_SECS;
        let report = collect_garbage(&store, &exclusive, &BTreeSet::new(), options(now, false))
            .await
            .unwrap();
        assert_eq!((report.kept_young, report.deleted), (0, 1));
    }

    #[tokio::test]
    async fn dry_run_reports_without_deleting() {
        let dir = TempDir::new();
        let store = store(&dir.0);
        let dead = store.put_bytes(b"orphan").await.unwrap().sha256;
        let exclusive = BlobGcGate::new().exclusive().await;
        let report = collect_garbage(
            &store,
            &exclusive,
            &BTreeSet::new(),
            options(FAR_FUTURE, true),
        )
        .await
        .unwrap();
        assert!(report.dry_run);
        assert_eq!(report.deleted_sha256, vec![dead.clone()]);
        assert_eq!(stored(&store).await, BTreeSet::from([dead]));
    }

    #[tokio::test]
    async fn corrupt_or_invalid_manifests_fail_closed() {
        let dir = TempDir::new();
        let checkouts = dir.0.join("checkouts");
        let good = checkouts.join("good");
        write_manifest(&good, &[&"a".repeat(64)]);
        let bad = checkouts.join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join(BLOB_MANIFEST_FILE), b"{ not json").unwrap();
        let roots = child_dirs(&checkouts).await.unwrap();
        assert!(manifest_references(&roots).await.is_err());

        let invalid = checkouts.join("invalid");
        write_manifest(&invalid, &["../../etc/passwd"]);
        assert!(manifest_references(&[good.clone(), invalid]).await.is_err());

        // A manifest that is a directory (unreadable as a file) is an error too.
        let odd = checkouts.join("odd");
        std::fs::create_dir_all(odd.join(BLOB_MANIFEST_FILE)).unwrap();
        assert!(manifest_references(&[odd]).await.is_err());

        // Missing roots and manifests reference nothing.
        let missing = dir.0.join("nowhere");
        assert_eq!(
            manifest_references(std::slice::from_ref(&missing))
                .await
                .unwrap(),
            BTreeSet::new()
        );
        assert!(child_dirs(&missing).await.unwrap().is_empty());
        assert_eq!(manifest_references(&[good]).await.unwrap().len(), 1);
    }

    /// The pin-vs-GC race: a sweep never overlaps a lease. An upload that holds a lease while it
    /// dedups against an old unreferenced blob and records it keeps that blob, whichever side
    /// reaches the gate first, for many interleavings.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sweeps_never_interleave_with_leased_reference_windows() {
        for schedule in 0..24u64 {
            let dir = TempDir::new();
            let store = store(&dir.0);
            let sha = store.put_bytes(b"shared asset").await.unwrap().sha256;
            let checkout = dir.0.join("checkout");
            let gate = BlobGcGate::new();

            let upload = {
                let (store, gate, checkout) = (store.clone(), gate.clone(), checkout.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_micros(schedule * 37 % 500)).await;
                    let lease = gate.lease().await;
                    // Dedup hit (the blob exists: only record a reference) or, when a sweep
                    // that ran first collected it, a fresh put.
                    let meta = match store.head(&sha).await.unwrap() {
                        Some(meta) => meta,
                        None => store.put_bytes(b"shared asset").await.unwrap(),
                    };
                    tokio::time::sleep(Duration::from_micros(schedule * 53 % 400)).await;
                    write_manifest(&checkout, &[&meta.sha256]);
                    drop(lease);
                    meta.sha256
                })
            };
            let sweep = {
                let (store, gate, checkout) = (store.clone(), gate.clone(), checkout.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_micros(schedule * 71 % 500)).await;
                    let exclusive = gate.exclusive().await;
                    let live = manifest_references(&[checkout]).await.unwrap();
                    collect_garbage(&store, &exclusive, &live, options(FAR_FUTURE, false))
                        .await
                        .unwrap()
                })
            };
            let recorded = upload.await.unwrap();
            let report = sweep.await.unwrap();
            let present = stored(&store).await.contains(&recorded);
            assert!(
                present,
                "schedule {schedule}: manifest references a deleted blob ({report:?})"
            );
            assert_eq!(
                manifest_references(&[checkout]).await.unwrap(),
                BTreeSet::from([recorded])
            );
        }
    }

    #[tokio::test]
    async fn exclusive_waits_for_leases_and_blocks_new_ones() {
        let gate = BlobGcGate::new();
        let lease = gate.lease().await;
        let waiting = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.exclusive().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished(), "sweep started under a live lease");
        drop(lease);
        let exclusive = waiting.await.unwrap();
        let blocked = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.lease().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!blocked.is_finished(), "lease granted during a sweep");
        drop(exclusive);
        drop(blocked.await.unwrap());
    }
}
