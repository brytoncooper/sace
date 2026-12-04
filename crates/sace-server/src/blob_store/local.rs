use super::sigv4::sha256_hex;
use super::{
    BlobError, BlobMeta, BlobStoreStatus, DEFAULT_STREAM_CHUNK_BYTES, MAX_STREAM_CHUNK_BYTES,
    StoredBlob, validate_sha256,
};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Zero-daemon content-addressed blob store backed by `<root>/sha256/<ab>/<hash>`.
#[derive(Debug, Clone)]
pub struct LocalBlobStore {
    root: PathBuf,
}

impl LocalBlobStore {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/sha256`: sharded content-addressed objects.
    fn objects_dir(&self) -> PathBuf {
        self.root.join("sha256")
    }

    /// `<root>/tmp`: in-flight uploads, renamed into `objects_dir` once complete.
    fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// `<root>/sha256/<ab>/<sha256>`; the hash is validated BEFORE any path is built, so no
    /// caller-supplied string can traverse outside the store.
    fn blob_path(&self, sha256: &str) -> Result<PathBuf, BlobError> {
        validate_sha256(sha256)?;
        let shard = sha256
            .get(..2)
            .ok_or_else(|| BlobError::InvalidHash(sha256.to_string()))?;
        Ok(self.objects_dir().join(shard).join(sha256))
    }

    /// Create `<root>/sha256` and `<root>/tmp`.
    pub async fn ensure_ready(&self) -> Result<(), BlobError> {
        for dir in [self.objects_dir(), self.tmp_dir()] {
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|e| io_err("create directory", &dir, &e))?;
        }
        Ok(())
    }

    /// Atomically publish a fully written + fsynced temp file at its content address.
    ///
    /// Deduplicates when an object of the same size already exists. A losing concurrent duplicate
    /// put (e.g. where `rename` refuses to replace) resolves to success once the winner is visible.
    async fn install(
        &self,
        tmp: &Path,
        sha256: &str,
        size_bytes: u64,
    ) -> Result<BlobMeta, BlobError> {
        let dest = self.blob_path(sha256)?;
        let meta = BlobMeta {
            sha256: sha256.to_string(),
            size_bytes,
        };
        if existing_size(&dest).await? == Some(size_bytes) {
            remove_quietly(tmp).await;
            return Ok(meta);
        }
        let shard_dir = dest
            .parent()
            .map_or_else(|| self.objects_dir(), Path::to_path_buf);
        if let Err(err) = tokio::fs::create_dir_all(&shard_dir).await {
            remove_quietly(tmp).await;
            return Err(io_err("create directory", &shard_dir, &err));
        }
        match tokio::fs::rename(tmp, &dest).await {
            Ok(()) => {
                sync_dir(&shard_dir).await;
                Ok(meta)
            }
            Err(err) => {
                remove_quietly(tmp).await;
                if existing_size(&dest).await? == Some(size_bytes) {
                    Ok(meta)
                } else {
                    Err(io_err("rename into", &dest, &err))
                }
            }
        }
    }

    /// Store `bytes` under their SHA-256 (deduplicated, written via temp file + atomic rename).
    pub async fn put_bytes(&self, bytes: &[u8]) -> Result<BlobMeta, BlobError> {
        let sha256 = sha256_hex(bytes);
        let size_bytes = len_u64(bytes.len())?;
        let dest = self.blob_path(&sha256)?;
        if existing_size(&dest).await? == Some(size_bytes) {
            return Ok(BlobMeta { sha256, size_bytes });
        }
        self.ensure_ready().await?;
        let (tmp, mut file) = create_unique_tmp(&self.tmp_dir(), &sha256).await?;
        let written = write_all_synced(&mut file, &tmp, bytes).await;
        drop(file);
        if let Err(err) = written {
            remove_quietly(&tmp).await;
            return Err(err);
        }
        self.install(&tmp, &sha256, size_bytes).await
    }

    /// Stream the file at `src` into the store in 64 KiB chunks, hashing incrementally (the file is
    /// never fully buffered in RAM), then atomically publish it (deduplicated).
    pub async fn put_file_from_path(&self, src: &Path) -> Result<BlobMeta, BlobError> {
        let mut reader = File::open(src).await.map_err(|e| io_err("open", src, &e))?;
        self.ensure_ready().await?;
        let (tmp, mut writer) = create_unique_tmp(&self.tmp_dir(), "upload").await?;
        let streamed = copy_hashing(&mut reader, src, &mut writer, &tmp).await;
        drop(writer);
        let (sha256, size_bytes) = match streamed {
            Ok(done) => done,
            Err(err) => {
                remove_quietly(&tmp).await;
                return Err(err);
            }
        };
        self.install(&tmp, &sha256, size_bytes).await
    }

    /// Copy blob `sha256` to `dest` (creating parent directories), verifying its SHA-256 while
    /// streaming. Bytes land in a sibling temp file and are renamed onto `dest` only after the hash
    /// matches, so a corrupt object never appears at `dest`. Returns the number of bytes written.
    pub async fn materialize_to_path(&self, sha256: &str, dest: &Path) -> Result<u64, BlobError> {
        let blob = self.blob_path(sha256)?;
        let mut reader = match File::open(&blob).await {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(BlobError::NotFound(sha256.to_string()));
            }
            Err(err) => return Err(io_err("open", &blob, &err)),
        };
        if dest.file_name().is_none() {
            return Err(BlobError::Io(format!(
                "destination {} has no file name",
                dest.display()
            )));
        }
        let parent = dest.parent().unwrap_or_else(|| Path::new(""));
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| io_err("create directory", parent, &e))?;
        }
        let (tmp, mut writer) = create_unique_tmp(parent, ".sace-blob").await?;
        let copied = copy_hashing(&mut reader, &blob, &mut writer, &tmp).await;
        drop(writer);
        let (actual, size_bytes) = match copied {
            Ok(done) => done,
            Err(err) => {
                remove_quietly(&tmp).await;
                return Err(err);
            }
        };
        if actual != sha256 {
            remove_quietly(&tmp).await;
            return Err(BlobError::Corrupt {
                expected: sha256.to_string(),
                actual,
            });
        }
        if let Err(err) = tokio::fs::rename(&tmp, dest).await {
            remove_quietly(&tmp).await;
            return Err(io_err("rename into", dest, &err));
        }
        Ok(size_bytes)
    }

    /// Metadata of blob `sha256`, or `None` when it is not stored.
    pub async fn head(&self, sha256: &str) -> Result<Option<BlobMeta>, BlobError> {
        let path = self.blob_path(sha256)?;
        Ok(existing_size(&path).await?.map(|size_bytes| BlobMeta {
            sha256: sha256.to_string(),
            size_bytes,
        }))
    }

    /// Remove blob `sha256`; idempotent when it is already absent.
    pub async fn delete(&self, sha256: &str) -> Result<(), BlobError> {
        let path = self.blob_path(sha256)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(io_err("delete", &path, &err)),
        }
    }

    /// Every blob at its canonical `<root>/sha256/<ab>/<sha256>` address, sorted by hash. Temp
    /// files, stray names and files in the wrong shard are skipped; a missing store is empty.
    pub async fn list_blobs(&self) -> Result<Vec<StoredBlob>, BlobError> {
        let objects = self.objects_dir();
        let mut shards = match tokio::fs::read_dir(&objects).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(io_err("list", &objects, &err)),
        };
        let mut blobs = Vec::new();
        while let Some(shard) = shards
            .next_entry()
            .await
            .map_err(|e| io_err("list", &objects, &e))?
        {
            let shard_path = shard.path();
            let shard_name = shard.file_name().to_string_lossy().into_owned();
            let is_dir = shard
                .file_type()
                .await
                .map_err(|e| io_err("stat", &shard_path, &e))?
                .is_dir();
            if !is_dir || shard_name.len() != 2 {
                continue;
            }
            let mut entries = tokio::fs::read_dir(&shard_path)
                .await
                .map_err(|e| io_err("list", &shard_path, &e))?;
            while let Some(entry) = entries
                .next_entry()
                .await
                .map_err(|e| io_err("list", &shard_path, &e))?
            {
                let name = entry.file_name().to_string_lossy().into_owned();
                if validate_sha256(&name).is_err() || !name.starts_with(&shard_name) {
                    continue;
                }
                let path = entry.path();
                let meta = match entry.metadata().await {
                    Ok(meta) => meta,
                    // Deleted between `read_dir` and `stat` (a concurrent GC or delete).
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) => return Err(io_err("stat", &path, &err)),
                };
                if !meta.is_file() {
                    continue;
                }
                let modified_unix_secs = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |elapsed| elapsed.as_secs());
                blobs.push(StoredBlob {
                    sha256: name,
                    size_bytes: meta.len(),
                    modified_unix_secs,
                });
            }
        }
        blobs.sort_by(|a, b| a.sha256.cmp(&b.sha256));
        Ok(blobs)
    }

    pub async fn status(&self) -> BlobStoreStatus {
        BlobStoreStatus {
            kind: "local".to_string(),
            healthy: self.ensure_ready().await.is_ok(),
            endpoint: None,
            bucket: None,
            chunk_size_bytes: DEFAULT_STREAM_CHUNK_BYTES,
            max_chunk_bytes: MAX_STREAM_CHUNK_BYTES,
            detail: Some(self.root.display().to_string()),
        }
    }
}

/// Streaming copy/hash buffer (64 KiB): bounds RAM per in-flight blob transfer regardless of blob size.
const COPY_CHUNK_BYTES: usize = 64 * 1024;

/// Process-wide sequence that makes temp-file names unique across concurrent transfers.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Upper bound on temp-name retries when a stale temp file (e.g. left by a crashed run) already exists.
const TMP_CREATE_ATTEMPTS: u32 = 64;

/// Map an I/O failure to [`BlobError::Io`] with the operation and path for diagnosis.
fn io_err(context: &str, path: &Path, err: &std::io::Error) -> BlobError {
    BlobError::Io(format!("{context} {}: {err}", path.display()))
}

/// Convert an in-memory length to the on-disk `u64` size without a lossy cast.
fn len_u64(len: usize) -> Result<u64, BlobError> {
    u64::try_from(len).map_err(|_| BlobError::Io(format!("length {len} does not fit in u64")))
}

/// Lowercase hex encoding of a finished incremental SHA-256.
fn finish_hex(hasher: Sha256) -> String {
    use std::fmt::Write as _;
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Size of the regular file at `path`, `None` when it does not exist.
async fn existing_size(path: &Path) -> Result<Option<u64>, BlobError> {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_file() => Ok(Some(meta.len())),
        Ok(_) => Err(BlobError::Io(format!(
            "{} exists but is not a regular file",
            path.display()
        ))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_err("stat", path, &err)),
    }
}

/// Best-effort removal of a temp file on an error / dedup path (a leftover is harmless garbage).
async fn remove_quietly(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}

/// Best-effort fsync of a directory so a completed rename survives a crash (Unix only).
async fn sync_dir(dir: &Path) {
    if cfg!(unix)
        && let Ok(handle) = File::open(dir).await
    {
        let _ = handle.sync_all().await;
    }
}

/// Create a brand-new temp file `<dir>/<prefix>.<pid>-<seq>.tmp`, never clobbering an existing one.
///
/// Stale names from a crashed earlier process (same PID after a container restart, counter reset)
/// are skipped by retrying with the next sequence number.
async fn create_unique_tmp(dir: &Path, prefix: &str) -> Result<(PathBuf, File), BlobError> {
    let pid = std::process::id();
    let mut last_path = dir.to_path_buf();
    for _ in 0..TMP_CREATE_ATTEMPTS {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{prefix}.{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
        {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => last_path = path,
            Err(err) => return Err(io_err("create temp file", &path, &err)),
        }
    }
    Err(BlobError::Io(format!(
        "could not allocate a unique temp file after {TMP_CREATE_ATTEMPTS} attempts (last: {})",
        last_path.display()
    )))
}

/// Write `bytes` to `file`, then flush and fsync so a later rename publishes durable content.
async fn write_all_synced(file: &mut File, path: &Path, bytes: &[u8]) -> Result<(), BlobError> {
    file.write_all(bytes)
        .await
        .map_err(|e| io_err("write", path, &e))?;
    file.flush().await.map_err(|e| io_err("flush", path, &e))?;
    file.sync_all().await.map_err(|e| io_err("fsync", path, &e))
}

/// Stream `reader` into `writer` in 64 KiB chunks (never buffering the whole file), hashing as it
/// goes; flushes and fsyncs `writer`. Returns the lowercase hex SHA-256 and the byte count.
async fn copy_hashing(
    reader: &mut File,
    src: &Path,
    writer: &mut File,
    dst: &Path,
) -> Result<(String, u64), BlobError> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; COPY_CHUNK_BYTES];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| io_err("read", src, &e))?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        hasher.update(chunk);
        writer
            .write_all(chunk)
            .await
            .map_err(|e| io_err("write", dst, &e))?;
        total = total
            .checked_add(len_u64(n)?)
            .ok_or_else(|| BlobError::Io(format!("{} exceeds u64 bytes", src.display())))?;
    }
    writer.flush().await.map_err(|e| io_err("flush", dst, &e))?;
    writer
        .sync_all()
        .await
        .map_err(|e| io_err("fsync", dst, &e))?;
    Ok((finish_hex(hasher), total))
}

#[cfg(test)]
mod tests {
    use super::{COPY_CHUNK_BYTES, LocalBlobStore};
    use crate::blob_store::sigv4::sha256_hex;
    use crate::blob_store::{BlobError, DEFAULT_STREAM_CHUNK_BYTES, MAX_STREAM_CHUNK_BYTES};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Self-cleaning per-test scratch directory (no `tempfile` dev-dependency).
    #[derive(Debug)]
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "sace-blob-local-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn store(&self) -> LocalBlobStore {
            LocalBlobStore::new(&self.0.join("blobs"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn patterned(len: usize) -> Vec<u8> {
        (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
    }

    fn entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn object_path(store: &LocalBlobStore, sha256: &str) -> PathBuf {
        store.root().join("sha256").join(&sha256[..2]).join(sha256)
    }

    #[tokio::test]
    async fn put_bytes_stores_content_addressed_and_dedups() {
        let scratch = Scratch::new("put-bytes");
        let store = scratch.store();
        let data = b"hello content-addressed world";

        let meta = store.put_bytes(data).await.unwrap();
        assert_eq!(meta.sha256, sha256_hex(data));
        assert_eq!(meta.size_bytes, u64::try_from(data.len()).unwrap());
        let path = object_path(&store, &meta.sha256);
        assert_eq!(std::fs::read(&path).unwrap(), data);

        let again = store.put_bytes(data).await.unwrap();
        assert_eq!(again, meta);
        assert_eq!(
            entry_names(path.parent().unwrap()),
            vec![meta.sha256.clone()]
        );
        assert!(entry_names(&store.root().join("tmp")).is_empty());

        let empty = store.put_bytes(b"").await.unwrap();
        assert_eq!(empty.sha256, sha256_hex(b""));
        assert_eq!(empty.size_bytes, 0);
    }

    #[tokio::test]
    async fn put_bytes_self_heals_truncated_object() {
        let scratch = Scratch::new("heal");
        let store = scratch.store();
        let data = patterned(1000);
        let meta = store.put_bytes(&data).await.unwrap();
        let path = object_path(&store, &meta.sha256);
        std::fs::write(&path, &data[..10]).unwrap();

        assert_eq!(store.put_bytes(&data).await.unwrap(), meta);
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }

    #[tokio::test]
    async fn put_file_from_path_streams_multi_chunk_round_trip() {
        let scratch = Scratch::new("put-file");
        let store = scratch.store();
        let data = patterned(COPY_CHUNK_BYTES * 3 + 17);
        let src = scratch.0.join("src.bin");
        std::fs::write(&src, &data).unwrap();

        let meta = store.put_file_from_path(&src).await.unwrap();
        assert_eq!(meta.sha256, sha256_hex(&data));
        assert_eq!(meta.size_bytes, u64::try_from(data.len()).unwrap());
        assert_eq!(
            std::fs::read(object_path(&store, &meta.sha256)).unwrap(),
            data
        );
        assert!(entry_names(&store.root().join("tmp")).is_empty());

        // Same content via either path dedups to the same object; a second file put leaves no temp.
        assert_eq!(store.put_bytes(&data).await.unwrap(), meta);
        assert_eq!(store.put_file_from_path(&src).await.unwrap(), meta);
        assert!(entry_names(&store.root().join("tmp")).is_empty());

        let dest = scratch.0.join("checkout").join("nested").join("out.bin");
        let written = store
            .materialize_to_path(&meta.sha256, &dest)
            .await
            .unwrap();
        assert_eq!(written, meta.size_bytes);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(
            entry_names(dest.parent().unwrap()),
            vec!["out.bin".to_string()]
        );
    }

    #[tokio::test]
    async fn put_file_from_path_missing_source_is_io_error() {
        let scratch = Scratch::new("missing-src");
        let store = scratch.store();
        let err = store
            .put_file_from_path(&scratch.0.join("nope.bin"))
            .await
            .unwrap_err();
        assert!(matches!(err, BlobError::Io(_)), "{err:?}");
    }

    #[tokio::test]
    async fn materialize_overwrites_existing_destination_byte_exact() {
        let scratch = Scratch::new("overwrite");
        let store = scratch.store();
        let data = patterned(4096);
        let meta = store.put_bytes(&data).await.unwrap();
        let dest = scratch.0.join("out.bin");
        std::fs::write(
            &dest,
            b"stale previous contents that are longer than nothing",
        )
        .unwrap();

        assert_eq!(
            store
                .materialize_to_path(&meta.sha256, &dest)
                .await
                .unwrap(),
            4096
        );
        assert_eq!(std::fs::read(&dest).unwrap(), data);
    }

    #[tokio::test]
    async fn materialize_rejects_corrupt_blob_without_touching_destination() {
        let scratch = Scratch::new("corrupt");
        let store = scratch.store();
        let data = patterned(COPY_CHUNK_BYTES + 5);
        let meta = store.put_bytes(&data).await.unwrap();
        let mut tampered = data.clone();
        tampered[7] ^= 0xff;
        std::fs::write(object_path(&store, &meta.sha256), &tampered).unwrap();

        let out_dir = scratch.0.join("out");
        let dest = out_dir.join("asset.bin");
        let err = store
            .materialize_to_path(&meta.sha256, &dest)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            BlobError::Corrupt {
                expected: meta.sha256.clone(),
                actual: sha256_hex(&tampered),
            }
        );
        assert!(!dest.exists());
        assert!(entry_names(&out_dir).is_empty(), "temp file leaked");
    }

    #[tokio::test]
    async fn materialize_missing_blob_is_not_found() {
        let scratch = Scratch::new("not-found");
        let store = scratch.store();
        store.ensure_ready().await.unwrap();
        let missing = sha256_hex(b"never stored");
        let dest = scratch.0.join("out.bin");
        let err = store
            .materialize_to_path(&missing, &dest)
            .await
            .unwrap_err();
        assert_eq!(err, BlobError::NotFound(missing));
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn invalid_hashes_and_traversal_are_rejected_before_touching_disk() {
        let scratch = Scratch::new("invalid");
        let store = scratch.store();
        let upper = "A".repeat(64);
        let short = "a".repeat(63);
        let long = "a".repeat(65);
        let traversal_64 = format!("../{}", "a".repeat(61));
        let bad = [
            "",
            "../../etc/passwd",
            "aa/../../../../etc/passwd",
            upper.as_str(),
            short.as_str(),
            long.as_str(),
            traversal_64.as_str(),
        ];
        let dest = scratch.0.join("out").join("x.bin");
        for hash in bad {
            assert!(
                matches!(store.head(hash).await, Err(BlobError::InvalidHash(_))),
                "{hash}"
            );
            assert!(
                matches!(store.delete(hash).await, Err(BlobError::InvalidHash(_))),
                "{hash}"
            );
            assert!(
                matches!(
                    store.materialize_to_path(hash, &dest).await,
                    Err(BlobError::InvalidHash(_))
                ),
                "{hash}"
            );
        }
        // Nothing was created: not the store root, not the destination directory.
        assert_eq!(entry_names(&scratch.0), Vec::<String>::new());
    }

    #[tokio::test]
    async fn head_and_delete_are_consistent_and_idempotent() {
        let scratch = Scratch::new("head-delete");
        let store = scratch.store();
        let data = b"head me";
        let sha = sha256_hex(data);
        assert_eq!(store.head(&sha).await.unwrap(), None);
        store.delete(&sha).await.unwrap();

        let meta = store.put_bytes(data).await.unwrap();
        assert_eq!(store.head(&sha).await.unwrap(), Some(meta));

        store.delete(&sha).await.unwrap();
        assert_eq!(store.head(&sha).await.unwrap(), None);
        assert!(!object_path(&store, &sha).exists());
        store.delete(&sha).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_duplicate_puts_converge_without_temp_leaks() {
        let scratch = Scratch::new("concurrent");
        let store = scratch.store();
        let data = patterned(COPY_CHUNK_BYTES * 2 + 3);
        let src = scratch.0.join("src.bin");
        std::fs::write(&src, &data).unwrap();

        let mut handles = Vec::new();
        for i in 0..16 {
            let store = store.clone();
            let data = data.clone();
            let src = src.clone();
            handles.push(tokio::spawn(async move {
                if i % 2 == 0 {
                    store.put_bytes(&data).await
                } else {
                    store.put_file_from_path(&src).await
                }
            }));
        }
        let expected = sha256_hex(&data);
        for handle in handles {
            let meta = handle.await.unwrap().unwrap();
            assert_eq!(meta.sha256, expected);
        }
        assert_eq!(std::fs::read(object_path(&store, &expected)).unwrap(), data);
        assert!(entry_names(&store.root().join("tmp")).is_empty());
    }

    #[tokio::test]
    async fn ensure_ready_and_status_report_local_backend() {
        let scratch = Scratch::new("status");
        let store = scratch.store();
        store.ensure_ready().await.unwrap();
        assert!(store.root().join("sha256").is_dir());
        assert!(store.root().join("tmp").is_dir());

        let status = store.status().await;
        assert_eq!(status.kind, "local");
        assert!(status.healthy);
        assert_eq!(status.endpoint, None);
        assert_eq!(status.bucket, None);
        assert_eq!(status.chunk_size_bytes, DEFAULT_STREAM_CHUNK_BYTES);
        assert_eq!(status.max_chunk_bytes, MAX_STREAM_CHUNK_BYTES);
        assert_eq!(status.detail, Some(store.root().display().to_string()));
    }

    #[tokio::test]
    async fn status_is_unhealthy_when_root_is_a_file() {
        let scratch = Scratch::new("unhealthy");
        let root = scratch.0.join("not-a-dir");
        std::fs::write(&root, b"x").unwrap();
        let store = LocalBlobStore::new(&root);
        assert!(!store.status().await.healthy);
        assert!(matches!(
            store.put_bytes(b"data").await,
            Err(BlobError::Io(_))
        ));
    }

    #[tokio::test]
    async fn list_blobs_reports_canonical_objects_only() {
        let scratch = Scratch::new("list");
        let store = scratch.store();
        assert!(
            store.list_blobs().await.unwrap().is_empty(),
            "missing store is empty"
        );
        let mut metas = [
            store.put_bytes(b"alpha").await.unwrap(),
            store.put_bytes(&patterned(70_000)).await.unwrap(),
        ];
        metas.sort_by(|a, b| a.sha256.cmp(&b.sha256));
        let objects = store.root().join("sha256");
        // Stray names: wrong shard, not a hash, a temp file, a directory named like a hash.
        let misplaced = sha256_hex(b"misplaced");
        let wrong_shard = if misplaced.starts_with("00") {
            "01"
        } else {
            "00"
        };
        std::fs::create_dir_all(objects.join(wrong_shard)).unwrap();
        std::fs::write(objects.join(wrong_shard).join(&misplaced), b"x").unwrap();
        let shard = &metas[0].sha256[..2];
        std::fs::write(objects.join(shard).join("not-a-hash"), b"x").unwrap();
        std::fs::write(objects.join(shard).join(".tmp-upload"), b"x").unwrap();
        let dir_hash = format!("{shard}{}", &sha256_hex(b"dir")[2..]);
        std::fs::create_dir_all(objects.join(shard).join(dir_hash)).unwrap();
        std::fs::write(objects.join("README"), b"x").unwrap();

        let listed = store.list_blobs().await.unwrap();
        let summary: Vec<_> = listed
            .iter()
            .map(|blob| (blob.sha256.clone(), blob.size_bytes))
            .collect();
        let want: Vec<_> = metas
            .iter()
            .map(|meta| (meta.sha256.clone(), meta.size_bytes))
            .collect();
        assert_eq!(summary, want);
        assert!(listed.iter().all(|blob| blob.modified_unix_secs > 0));
    }
}
