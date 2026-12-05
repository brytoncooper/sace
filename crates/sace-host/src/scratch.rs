//! RAII scratch directory with PID + monotonic counter uniqueness, Unix `0o700` permissions,
//! canonical plain paths, and short per-user Windows temp roots (safe under `MAX_PATH`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::canonical_plain;

/// Process-wide monotonic counter for unique scratch directory names.
static NEXT_SCRATCH_ID: AtomicU64 = AtomicU64::new(0);

/// Environment variables naming an explicit scratch root, in priority order.
const SCRATCH_ROOT_ENV_VARS: [&str; 2] = ["SACE_SCRATCH_ROOT", "SACE_SCRATCH_DIR"];

/// RAII temporary directory removed unconditionally on drop.
///
/// Created with a unique `<prefix>-<pid>-<seq>` name, `0o700` permissions on Unix, and a
/// canonical non-verbatim path so child processes and `cmd.exe` shims see the exact path.
#[derive(Debug)]
pub struct ScratchDir(PathBuf);

impl ScratchDir {
    /// Create a unique scratch directory named `<prefix>-<pid>-<seq>` under the default scratch
    /// root (`SACE_SCRATCH_ROOT` / `SACE_SCRATCH_DIR` if absolute, else a short per-user root on
    /// Windows, else [`std::env::temp_dir`]).
    pub fn new(prefix: &str) -> io::Result<Self> {
        let base = default_scratch_base();
        Self::create_in(&base, prefix)
    }

    /// Create a unique scratch directory named `<prefix>-<pid>-<seq>` directly inside `base`.
    pub fn create_in(base: &Path, prefix: &str) -> io::Result<Self> {
        for _ in 0..128 {
            let seq = NEXT_SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("{prefix}-{}-{seq}", std::process::id()));
            #[cfg_attr(
                not(unix),
                expect(unused_mut, reason = "only Unix sets the 0o700 mode")
            )]
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => {
                    // Own the directory before canonicalizing so any failure still cleans up.
                    let mut guard = Self(dir);
                    guard.0 = canonical_plain(&guard.0)?;
                    return Ok(guard);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("could not allocate a unique scratch directory for prefix `{prefix}`"),
        ))
    }

    /// Canonical, non-verbatim path to the scratch directory.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Default scratch base directory for [`ScratchDir::new`].
fn default_scratch_base() -> PathBuf {
    for key in SCRATCH_ROOT_ENV_VARS {
        if let Some(raw) = std::env::var_os(key)
            && !raw.is_empty()
        {
            let root = PathBuf::from(raw);
            if root.is_absolute() && fs::create_dir_all(&root).is_ok() {
                return root;
            }
        }
    }
    #[cfg(windows)]
    {
        static SHORT_ROOT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
        let short = SHORT_ROOT.get_or_init(|| {
            let system_drive = std::env::var_os("SystemDrive");
            let temp_dir = std::env::temp_dir().to_string_lossy().into_owned();
            short_windows_root_candidate(
                &temp_dir,
                system_drive
                    .as_deref()
                    .map(|d| d.to_string_lossy())
                    .as_deref(),
                &windows_user_identity(|key| std::env::var_os(key), &temp_dir),
            )
            .filter(|root| is_writable_dir(root))
        });
        if let Some(root) = short {
            return root.clone();
        }
    }
    std::env::temp_dir()
}

#[cfg(any(windows, test))]
fn short_windows_root_candidate(
    temp_dir: &str,
    system_drive: Option<&str>,
    user: &str,
) -> Option<PathBuf> {
    let drive_of = |raw: &str| {
        let raw = raw.strip_prefix(r"\\?\").unwrap_or(raw);
        let mut chars = raw.chars();
        match (chars.next(), chars.next()) {
            (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        }
    };
    let drive = drive_of(temp_dir).or_else(|| system_drive.and_then(drive_of))?;
    let hash = fnv1a_64(user.to_lowercase().as_bytes());
    Some(PathBuf::from(format!(r"{drive}:\.sace\{hash:08x}\t")))
}

#[cfg(any(windows, test))]
fn fnv1a_64(bytes: &[u8]) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "intentional 32-bit fold for short dir name"
    )]
    let folded = (hash ^ (hash >> 32)) as u32;
    folded
}

#[cfg(any(windows, test))]
fn windows_user_identity(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
    temp_dir: &str,
) -> String {
    let var = |key: &str| {
        get(key)
            .map(|value| value.to_string_lossy().into_owned())
            .filter(|value| !value.is_empty())
    };
    var("USERPROFILE")
        .or_else(|| {
            var("USERNAME").map(|name| match var("USERDOMAIN") {
                Some(domain) => format!(r"{domain}\{name}"),
                None => name,
            })
        })
        .unwrap_or_else(|| temp_dir.to_owned())
}

#[cfg(windows)]
fn is_writable_dir(root: &Path) -> bool {
    if fs::create_dir_all(root).is_err() {
        return false;
    }
    let probe = root.join(format!(".probe-{}", std::process::id()));
    let created = fs::File::create(&probe).is_ok();
    let _ = fs::remove_file(&probe);
    created
}

#[cfg(test)]
mod tests {
    use super::{ScratchDir, short_windows_root_candidate, windows_user_identity};
    use std::ffi::OsString;
    use std::fs;

    #[test]
    fn creates_unique_dirs_and_cleans_up_on_drop() {
        let a = ScratchDir::new("sace-host-test").expect("create scratch a");
        let b = ScratchDir::new("sace-host-test").expect("create scratch b");
        assert_ne!(a.path(), b.path());
        assert!(a.path().is_dir());
        assert!(b.path().is_dir());

        let file = a.path().join("hello.txt");
        fs::write(&file, b"hi").expect("write file inside scratch");
        let path_a = a.path().to_path_buf();
        drop(a);
        assert!(!path_a.exists(), "ScratchDir must remove directory on drop");
    }

    #[test]
    fn create_in_uses_requested_parent() {
        let parent = ScratchDir::new("sace-host-parent").expect("create parent");
        let child = ScratchDir::create_in(parent.path(), "sub").expect("create child");
        assert_eq!(child.path().parent(), Some(parent.path()));
        let child_path = child.path().to_path_buf();
        drop(child);
        assert!(!child_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn unix_mode_is_private_0700() {
        use std::os::unix::fs::PermissionsExt;
        let dir = ScratchDir::new("sace-host-mode").expect("create scratch");
        let mode = fs::metadata(dir.path()).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn windows_short_root_is_per_user_and_short() {
        let a = short_windows_root_candidate(r"C:\Users\Alice\AppData\Local\Temp", None, "alice")
            .expect("drive C");
        let b = short_windows_root_candidate(r"C:\Users\Bob\AppData\Local\Temp", None, "bob")
            .expect("drive C");
        assert_ne!(a, b);
        assert!(a.to_string_lossy().starts_with(r"C:\.sace\"));
        assert!(a.to_string_lossy().len() < 24);
        assert_eq!(
            windows_user_identity(
                |k| (k == "USERPROFILE").then(|| OsString::from(r"C:\Users\Alice")),
                r"C:\Temp"
            ),
            r"C:\Users\Alice"
        );
    }
}
