//! Finding the file a program name runs.

use crate::plain_path;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `PATHEXT` when the environment sets none (or an empty one).
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Where a project's own tools are searched: `start` and each of its ancestors up to and
/// including `root` (never above it: a scratch dir's ancestors include a shared `/tmp`, where
/// anyone could plant a `node_modules/.bin/tsc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectBins<'a> {
    /// The directory searched first (e.g. the directory of the project's `tsconfig.json`).
    pub start: &'a Path,
    /// The outermost directory searched (e.g. the repository root).
    pub root: &'a Path,
}

impl<'a> ProjectBins<'a> {
    /// Search `dir` alone.
    pub fn only(dir: &'a Path) -> Self {
        Self {
            start: dir,
            root: dir,
        }
    }

    /// The directories between `start` and `root` (both included), innermost first; none when
    /// `start` is not inside `root`.
    fn dirs(self) -> impl Iterator<Item = &'a Path> {
        let root = self.root;
        self.start
            .ancestors()
            .take_while(move |d| d.starts_with(root))
    }
}

/// The file `name` runs, or `None` when nothing matches (spawning `name` then reports it
/// missing, as before).
///
/// - A bare name is searched first in the project's own tool directories ([`ProjectBins`]):
///   npm's `node_modules/.bin`, then a virtualenv's `.venv/bin` (`.venv/Scripts` on Windows),
///   so a project pinned to its own `tsc` or `pyright` is checked with that one; then in `PATH`.
///   Pass `None` to search `PATH` only (for tools a project must never shadow, such as a
///   package manager).
/// - A name holding a path separator is resolved against `project.start` (or this process's
///   working directory).
/// - On Windows every candidate goes through `PATHEXT`: Rust's `Command` only appends `.exe`,
///   so `npm`, `tsc` and `pyright` (`.cmd` shims) would not be found; given the shim's full path
///   `Command` runs it through `cmd.exe` with correct argument escaping. A name that already ends
///   in a `PATHEXT` extension is taken as is.
///
/// The result is an absolute [`plain_path`] (a relative `PATH` entry would otherwise resolve
/// against the child's working directory).
pub fn resolve_program(name: &str, project: Option<ProjectBins<'_>>) -> Option<PathBuf> {
    find_program(
        name,
        project,
        std::env::var_os("PATH").as_deref(),
        std::env::var("PATHEXT").ok().as_deref(),
        cfg!(windows),
        Path::is_file,
    )
    .map(|p| plain_path(&std::path::absolute(&p).unwrap_or(p)))
}

/// A `Command` for `name` ([`resolve_program`]), else for `name` itself.
pub fn program_command(name: &str, project: Option<ProjectBins<'_>>) -> Command {
    command(resolve_program(name, project).unwrap_or_else(|| PathBuf::from(name)))
}

/// The ONE place a [`Command`] is constructed (#135, #237).
///
/// `std::process::Command::new` is a `disallowed-methods` entry in every `clippy.toml`, so every
/// external tool SACE starts goes through `sace-host`: the program is handed over as a
/// [`plain_path`] (never a verbatim `\\?\` path, which `cmd.exe` silently mis-resolves). Use
/// [`program_command`] to also resolve a bare name through a project's own tool directories and
/// `PATHEXT`, and [`crate::spawn_bounded`] / [`crate::spawn_in_group`] to run it with a deadline
/// and whole-tree kill.
#[expect(
    clippy::disallowed_methods,
    reason = "sace-host is the single sanctioned constructor of std::process::Command (#237)"
)]
pub fn command(program: impl AsRef<OsStr>) -> Command {
    Command::new(plain_path(Path::new(program.as_ref())))
}

/// [`resolve_program`] over explicit inputs: `path_var` / `pathext` are the `PATH` / `PATHEXT`
/// values, `windows` selects the Windows rules and `exists` tells whether a candidate is a file.
pub fn find_program(
    name: &str,
    project: Option<ProjectBins<'_>>,
    path_var: Option<&OsStr>,
    pathext: Option<&str>,
    windows: bool,
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let names = file_names(name, pathext, windows);
    let has_separator = name.contains('/') || (windows && name.contains('\\'));
    let dirs: Vec<PathBuf> = if has_separator || Path::new(name).is_absolute() {
        vec![project.map_or_else(PathBuf::new, |p| p.start.to_path_buf())]
    } else {
        let project = project
            .into_iter()
            .flat_map(ProjectBins::dirs)
            .flat_map(|d| {
                [
                    d.join("node_modules").join(".bin"),
                    d.join(".venv")
                        .join(if windows { "Scripts" } else { "bin" }),
                ]
            });
        let path = path_var
            .into_iter()
            .flat_map(std::env::split_paths)
            .filter(|d| !d.as_os_str().is_empty());
        project.chain(path).collect()
    };
    dirs.iter()
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|p| exists(p))
}

/// The file names `name` may have on disk: itself off Windows; on Windows itself when it already
/// ends in a `PATHEXT` extension, else `name` plus each extension in `PATHEXT` order (never the
/// extensionless name: in `node_modules/.bin` that is the `sh` script `cmd.exe` cannot run).
fn file_names(name: &str, pathext: Option<&str>, windows: bool) -> Vec<String> {
    if !windows {
        return vec![name.to_string()];
    }
    let exts: Vec<String> = pathext
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(DEFAULT_PATHEXT)
        .split(';')
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| e.starts_with('.') && e.len() > 1)
        .collect();
    let lower = name.to_ascii_lowercase();
    if exts.iter().any(|e| lower.ends_with(e.as_str())) {
        vec![name.to_string()]
    } else {
        exts.iter().map(|e| format!("{name}{e}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{ProjectBins, find_program};
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn files(paths: &[&str]) -> BTreeSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    fn path_var(dirs: &[&str]) -> OsString {
        std::env::join_paths(dirs).unwrap()
    }

    #[test]
    fn windows_cmd_shims_resolve_through_pathext_in_order() {
        let fs = files(&[
            "/bin/tool.cmd",
            "/bin/tool",
            "/bin/both.exe",
            "/bin/both.cmd",
        ]);
        let path = path_var(&["/bin"]);
        let find = |name: &str, pathext: Option<&str>| {
            find_program(name, None, Some(&path), pathext, true, |p| fs.contains(p))
        };
        assert_eq!(
            find("tool", None),
            Some(PathBuf::from("/bin/tool.cmd")),
            "never the extensionless sh script"
        );
        assert_eq!(find("both", None), Some(PathBuf::from("/bin/both.exe")));
        assert_eq!(
            find("both", Some(".CMD;.EXE")),
            Some(PathBuf::from("/bin/both.cmd")),
            "PATHEXT order"
        );
        assert_eq!(find("both.cmd", None), Some(PathBuf::from("/bin/both.cmd")));
        assert_eq!(find("absent", None), None);
        assert_eq!(find("", None), None);
    }

    #[test]
    fn project_local_bins_win_over_path_from_the_nearest_ancestor() {
        let fs = files(&[
            "/repo/node_modules/.bin/tsc",
            "/repo/app/node_modules/.bin/tsc",
            "/repo/.venv/bin/pyright",
            "/usr/bin/tsc",
            "/usr/bin/pyright",
            "/usr/bin/npm",
            "/node_modules/.bin/planted",
        ]);
        let path = path_var(&["/usr/bin"]);
        let find = |name: &str, project: Option<&str>| {
            find_program(
                name,
                project.map(|start| ProjectBins {
                    start: Path::new(start),
                    root: Path::new("/repo"),
                }),
                Some(&path),
                None,
                false,
                |p| fs.contains(p),
            )
        };
        assert_eq!(
            find("tsc", Some("/repo/app/src")),
            Some(PathBuf::from("/repo/app/node_modules/.bin/tsc"))
        );
        assert_eq!(
            find("tsc", Some("/repo")),
            Some(PathBuf::from("/repo/node_modules/.bin/tsc"))
        );
        assert_eq!(
            find("pyright", Some("/repo/pkg")),
            Some(PathBuf::from("/repo/.venv/bin/pyright"))
        );
        assert_eq!(find("tsc", None), Some(PathBuf::from("/usr/bin/tsc")));
        assert_eq!(
            find("tsc", Some("/elsewhere")),
            Some(PathBuf::from("/usr/bin/tsc")),
            "a start outside the root searches no project dir"
        );
        assert_eq!(
            find("planted", Some("/repo/app")),
            None,
            "never above the root"
        );
        assert_eq!(
            find("npm", Some("/repo")),
            Some(PathBuf::from("/usr/bin/npm"))
        );
    }

    #[test]
    fn windows_project_shims_and_venv_scripts_are_found() {
        let fs = files(&[
            "/repo/node_modules/.bin/vue-tsc",
            "/repo/node_modules/.bin/vue-tsc.cmd",
            "/repo/.venv/Scripts/pyright.exe",
        ]);
        let find = |name: &str| {
            find_program(
                name,
                Some(ProjectBins::only(Path::new("/repo"))),
                None,
                None,
                true,
                |p| fs.contains(p),
            )
        };
        assert_eq!(
            find("vue-tsc"),
            Some(PathBuf::from("/repo/node_modules/.bin/vue-tsc.cmd"))
        );
        assert_eq!(
            find("pyright"),
            Some(PathBuf::from("/repo/.venv/Scripts/pyright.exe"))
        );
    }

    #[test]
    fn names_with_a_separator_resolve_against_the_project_dir_only() {
        let fs = files(&["/repo/tools/run", "/usr/bin/run"]);
        let path = path_var(&["/usr/bin"]);
        let find = |name: &str| {
            find_program(
                name,
                Some(ProjectBins::only(Path::new("/repo"))),
                Some(&path),
                None,
                false,
                |p| fs.contains(p),
            )
        };
        assert_eq!(find("tools/run"), Some(PathBuf::from("/repo/tools/run")));
        assert_eq!(find("/usr/bin/run"), Some(PathBuf::from("/usr/bin/run")));
        assert_eq!(
            find("bin/run"),
            None,
            "PATH is not searched for a relative path"
        );
    }

    #[test]
    fn empty_path_entries_never_mean_the_working_directory() {
        let path = OsString::from(if cfg!(windows) { ";" } else { ":" });
        assert_eq!(
            find_program("tool", None, Some(&path), None, false, |_| true),
            None
        );
    }

    #[test]
    fn pathext_ignores_blank_entries_and_command_strips_verbatim_prefix() {
        let fs = files(&["/bin/tool.bat", "/bin/tool.com", "/bin/upper.CMD"]);
        let path = path_var(&["/bin"]);
        let find = |name: &str, pathext: Option<&str>| {
            find_program(name, None, Some(&path), pathext, true, |p| fs.contains(p))
        };
        assert_eq!(
            find("tool", Some(" ; ; .BAT ; .COM ")),
            Some(PathBuf::from("/bin/tool.bat"))
        );
        assert_eq!(
            find("tool", None),
            Some(PathBuf::from("/bin/tool.com")),
            "default PATHEXT tries .COM before .BAT"
        );
        assert_eq!(
            find("tool", Some("   ")),
            Some(PathBuf::from("/bin/tool.com")),
            "whitespace-only PATHEXT falls back to DEFAULT_PATHEXT"
        );
        assert_eq!(
            find("upper.CMD", Some(".cmd")),
            Some(PathBuf::from("/bin/upper.CMD")),
            "case-insensitive PATHEXT suffix match keeps caller name"
        );

        let cmd = super::command(r"\\?\C:\tools\rustc.exe");
        let expected = if cfg!(windows) {
            r"C:\tools\rustc.exe"
        } else {
            r"\\?\C:\tools\rustc.exe"
        };
        assert_eq!(cmd.get_program(), expected);
    }
}
