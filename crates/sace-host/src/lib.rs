//! # `sace-host` — host OS and toolchain portability
//!
//! The process and filesystem details every SACE component that starts an external tool needs,
//! in ONE place (#221), so adapters, `sace-mcp` and `sace-server` stop re-implementing them
//! without the fixes:
//!
//! - [`plain_path`]: no verbatim `\\?\` path is ever handed to a child process (`cmd.exe`, which
//!   runs every `.cmd` shim, silently falls back to `C:\Windows` for one).
//! - [`link_any`]: a symlink, or on Windows without symlink privilege (os error 1314) an NTFS
//!   junction for a directory and a copy for a file.
//! - [`resolve_program`]: a project's own `node_modules/.bin` / `.venv` tools first, then
//!   `PATH`, through `PATHEXT` on Windows (`npm`, `tsc`, `pyright` are `.cmd` shims there).
//! - [`spawn_bounded`]: a non-interactive child with a deadline whose whole process tree is
//!   killed on expiry (POSIX `kill -s KILL -- -<pgid>`, Windows `taskkill /T /F`).
//!
//! Std-only and `unsafe`-free. Unlike `sace-engine`, this crate exists to touch the host: it is
//! never a dependency of `sace-model` or `sace-engine`.

pub use link::{junction, link_any};
pub use path::{canonical_plain, home_dir, home_dir_from, plain_path, strip_verbatim_drive};
pub use program::{ProjectBins, find_program, program_command, resolve_program};
pub use spawn::{
};
    BoundedExit, kill_group_args, kill_tree, spawn_bounded, spawn_in_group,
    spawn_in_group_with_stdin, timeout_from_env, timeout_from_value, wait_bounded,

mod link;
mod path;
mod program;
mod spawn;
