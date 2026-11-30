//! Zero-downtime reload of admin-edited metadata files (`tokens.json`, `registry.json`).
//!
//! `sace-server token create/revoke` and `sace-server repo register` rewrite these files with an
//! atomic rename while `serve` runs. A running server notices the change by comparing a cheap
//! [`FileFingerprint`] (length + mtime + inode) instead of re-parsing on every request, and swaps
//! the new content in atomically. A corrupt file is rejected and logged once; the live state is
//! never wiped by a bad edit.

use std::path::Path;
use std::time::SystemTime;

/// Cheap identity of one on-disk file version. Atomic rewrites (`write tmp` + `rename`) always
/// change the inode on Unix, so even a same-length, same-mtime-granule rewrite is detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFingerprint {
    pub len: u64,
    pub modified: Option<SystemTime>,
    pub inode: u64,
}

impl FileFingerprint {
    /// Fingerprint of `path` (`Ok(None)` when it does not exist).
    pub fn of(path: &Path) -> std::io::Result<Option<Self>> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                inode: inode_of(&meta),
            })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(unix)]
fn inode_of(meta: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(meta)
}

#[cfg(not(unix))]
fn inode_of(_meta: &std::fs::Metadata) -> u64 {
    0
}

/// Fingerprint bookkeeping for one watched file: the version last APPLIED, and the version last
/// ATTEMPTED (so a corrupt file is parsed and logged once, not on every tick).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchState {
    pub applied: Option<FileFingerprint>,
    pub attempted: Option<FileFingerprint>,
    /// Why the last attempted version was rejected (cleared once a version applies), so a
    /// rejection first seen by an on-demand (auth / repo miss) reload is never lost.
    pub last_error: Option<String>,
}

impl WatchState {
    /// Compare `current` against the applied / attempted versions; `force` skips the comparison
    /// (admin `POST /v1/admin/reload`). A missing file is never "changed": deleting the file
    /// must not wipe the live state.
    pub fn check(&mut self, current: Option<&FileFingerprint>, force: bool) -> bool {
        let Some(current) = current else {
            return false;
        };
        if !force
            && (self.applied.as_ref() == Some(current) || self.attempted.as_ref() == Some(current))
        {
            return false;
        }
        self.attempted = Some(current.clone());
        true
    }

    /// Record that `fingerprint` is now the live version (after a successful swap or after this
    /// process wrote the file itself).
    pub fn applied(&mut self, fingerprint: Option<FileFingerprint>) {
        self.attempted.clone_from(&fingerprint);
        self.applied = fingerprint;
        self.last_error = None;
    }

    /// Record that the attempted version was rejected.
    pub fn rejected(&mut self, error: impl std::fmt::Display) {
        self.last_error = Some(error.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::{FileFingerprint, WatchState};

    #[test]
    fn watch_state_detects_rewrites_and_ignores_missing_or_seen_versions() {
        let dir = std::env::temp_dir().join(format!("sace-reload-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("watched.json");
        let mut watch = WatchState::default();
        assert_eq!(FileFingerprint::of(&path).unwrap(), None);
        assert!(!watch.check(None, true), "missing file is never a change");

        std::fs::write(&path, b"{}").unwrap();
        let v1 = FileFingerprint::of(&path).unwrap();
        assert!(watch.check(v1.as_ref(), false));
        watch.applied(v1.clone());
        assert!(
            !watch.check(v1.as_ref(), false),
            "applied version is unchanged"
        );
        assert!(watch.check(v1.as_ref(), true), "force always re-reads");

        // Atomic replace (new inode) with a rejected (corrupt) version: attempted once only.
        let tmp = dir.join("watched.json.tmp");
        std::fs::write(&tmp, b"{bad").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let v2 = FileFingerprint::of(&path).unwrap();
        assert_ne!(v1, v2);
        assert!(watch.check(v2.as_ref(), false));
        assert!(
            !watch.check(v2.as_ref(), false),
            "a rejected version is not retried"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
