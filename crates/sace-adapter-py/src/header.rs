//! Python module preamble rendering (issue #283).
//!
//! An imported module keeps its whole header (shebang, coding cookie, module docstring,
//! `from __future__` and the leading imports, up to the first other statement) as ONE
//! `external_imports` entry, projected byte-for-byte. Edits add further entries
//! (`update_container_imports`, `create_container`); rendering them by plain concatenation
//! hoisted imports above a module docstring (so `__doc__` became `None`), orphaned a new import
//! after the header's trailing blank lines (or glued it to the next statement) and put a stdlib
//! import below local ones. [`Header`] instead keeps the first entry verbatim and inserts every
//! further entry, whole lines only, at its PEP 8 place: `shebang -> coding cookie -> module
//! docstring -> from __future__ -> stdlib -> third-party -> local`, right after the last
//! statement of its group (before the header's trailing blank lines), so untouched bytes and
//! trailing comments such as `# noqa: E402` are never rewritten.

use crate::extract::{parse, statement_start};
use ruff_python_ast::{Identifier, Stmt};
use ruff_python_parser::Parsed;
use ruff_text_size::Ranged;
use sace_model::Snapshot;
use std::collections::BTreeSet;

/// Top-level modules of the Python standard library (`sys.stdlib_module_names` of `CPython` 3.12,
/// plus modules removed since 3.12 that older code still imports), sorted for binary search.
const STDLIB: &[&str] = &[
    "__future__",
    "_abc",
    "_aix_support",
    "_ast",
    "_asyncio",
    "_bisect",
    "_blake2",
    "_bz2",
    "_codecs",
    "_codecs_cn",
    "_codecs_hk",
    "_codecs_iso2022",
    "_codecs_jp",
    "_codecs_kr",
    "_codecs_tw",
    "_collections",
    "_collections_abc",
    "_compat_pickle",
    "_compression",
    "_contextvars",
    "_crypt",
    "_csv",
    "_ctypes",
    "_curses",
    "_curses_panel",
    "_datetime",
    "_dbm",
    "_decimal",
    "_elementtree",
    "_frozen_importlib",
    "_frozen_importlib_external",
    "_functools",
    "_gdbm",
    "_hashlib",
    "_heapq",
    "_imp",
    "_io",
    "_json",
    "_locale",
    "_lsprof",
    "_lzma",
    "_markupbase",
    "_md5",
    "_msi",
    "_multibytecodec",
    "_multiprocessing",
    "_opcode",
    "_operator",
    "_osx_support",
    "_overlapped",
    "_pickle",
    "_posixshmem",
    "_posixsubprocess",
    "_py_abc",
    "_pydatetime",
    "_pydecimal",
    "_pyio",
    "_pylong",
    "_queue",
    "_random",
    "_scproxy",
    "_sha1",
    "_sha2",
    "_sha3",
    "_signal",
    "_sitebuiltins",
    "_socket",
    "_sqlite3",
    "_sre",
    "_ssl",
    "_stat",
    "_statistics",
    "_string",
    "_strptime",
    "_struct",
    "_symtable",
    "_thread",
    "_threading_local",
    "_tkinter",
    "_tokenize",
    "_tracemalloc",
    "_typing",
    "_uuid",
    "_warnings",
    "_weakref",
    "_weakrefset",
    "_winapi",
    "_zoneinfo",
    "abc",
    "aifc",
    "antigravity",
    "argparse",
    "array",
    "ast",
    "asynchat",
    "asyncio",
    "asyncore",
    "atexit",
    "audioop",
    "base64",
    "bdb",
    "binascii",
    "bisect",
    "builtins",
    "bz2",
    "cProfile",
    "calendar",
    "cgi",
    "cgitb",
    "chunk",
    "cmath",
    "cmd",
    "code",
    "codecs",
    "codeop",
    "collections",
    "colorsys",
    "compileall",
    "concurrent",
    "configparser",
    "contextlib",
    "contextvars",
    "copy",
    "copyreg",
    "crypt",
    "csv",
    "ctypes",
    "curses",
    "dataclasses",
    "datetime",
    "dbm",
    "decimal",
    "difflib",
    "dis",
    "distutils",
    "doctest",
    "email",
    "encodings",
    "ensurepip",
    "enum",
    "errno",
    "faulthandler",
    "fcntl",
    "filecmp",
    "fileinput",
    "fnmatch",
    "fractions",
    "ftplib",
    "functools",
    "gc",
    "genericpath",
    "getopt",
    "getpass",
    "gettext",
    "glob",
    "graphlib",
    "grp",
    "gzip",
    "hashlib",
    "heapq",
    "hmac",
    "html",
    "http",
    "idlelib",
    "imaplib",
    "imghdr",
    "imp",
    "importlib",
    "inspect",
    "io",
    "ipaddress",
    "itertools",
    "json",
    "keyword",
    "lib2to3",
    "linecache",
    "locale",
    "logging",
    "lzma",
    "mailbox",
    "mailcap",
    "marshal",
    "math",
    "mimetypes",
    "mmap",
    "modulefinder",
    "msilib",
    "msvcrt",
    "multiprocessing",
    "netrc",
    "nis",
    "nntplib",
    "nt",
    "ntpath",
    "nturl2path",
    "numbers",
    "opcode",
    "operator",
    "optparse",
    "os",
    "ossaudiodev",
    "pathlib",
    "pdb",
    "pickle",
    "pickletools",
    "pipes",
    "pkgutil",
    "platform",
    "plistlib",
    "poplib",
    "posix",
    "posixpath",
    "pprint",
    "profile",
    "pstats",
    "pty",
    "pwd",
    "py_compile",
    "pyclbr",
    "pydoc",
    "pydoc_data",
    "pyexpat",
    "queue",
    "quopri",
    "random",
    "re",
    "readline",
    "reprlib",
    "resource",
    "rlcompleter",
    "runpy",
    "sched",
    "secrets",
    "select",
    "selectors",
    "shelve",
    "shlex",
    "shutil",
    "signal",
    "site",
    "smtpd",
    "smtplib",
    "sndhdr",
    "socket",
    "socketserver",
    "spwd",
    "sqlite3",
    "sre_compile",
    "sre_constants",
    "sre_parse",
    "ssl",
    "stat",
    "statistics",
    "string",
    "stringprep",
    "struct",
    "subprocess",
    "sunau",
    "symtable",
    "sys",
    "sysconfig",
    "syslog",
    "tabnanny",
    "tarfile",
    "telnetlib",
    "tempfile",
    "termios",
    "textwrap",
    "this",
    "threading",
    "time",
    "timeit",
    "tkinter",
    "token",
    "tokenize",
    "tomllib",
    "trace",
    "traceback",
    "tracemalloc",
    "tty",
    "turtle",
    "turtledemo",
    "types",
    "typing",
    "unicodedata",
    "unittest",
    "urllib",
    "uu",
    "uuid",
    "venv",
    "warnings",
    "wave",
    "weakref",
    "webbrowser",
    "winreg",
    "winsound",
    "wsgiref",
    "xdrlib",
    "xml",
    "xmlrpc",
    "zipapp",
    "zipfile",
    "zipimport",
    "zlib",
    "zoneinfo",
];

/// PEP 8 position of a header statement, in rendering order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    /// A `#!` interpreter line: always line 1, or it is a plain comment (#296).
    Shebang,
    /// A PEP 263 encoding declaration: line 1, or line 2 after a shebang (#296).
    Coding,
    Docstring,
    Future,
    Stdlib,
    ThirdParty,
    Local,
    /// Anything else (comments only, `try:` imports, unparsable text): after every import.
    Other,
}

/// Whether `module` (a top-level name) is part of the Python standard library.
pub(crate) fn is_stdlib(module: &str) -> bool {
    STDLIB.binary_search(&module).is_ok()
}

/// Top-level module names the repository itself provides (#296): the import roots of its
/// Python containers, i.e. the first path component, below a `src/` layout dir when there is
/// one (`pkg/sub/mod.py` and `src/pkg/mod.py` give `pkg`; a root `tool.py` gives `tool`).
/// Nested file stems are NOT top-level names: `pkg/sub/requests.py` must never make a
/// third-party `import requests` group as local.
pub(crate) fn repo_modules(snapshot: &Snapshot) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for container in snapshot.containers.values() {
        if container.language != crate::LANGUAGE {
            continue;
        }
        let path = container.path_meta.as_str();
        let path = path.strip_prefix("src/").unwrap_or(path);
        let top = match path.split_once('/') {
            Some((dir, _)) => dir,
            None => path
                .strip_suffix(".pyi")
                .or_else(|| path.strip_suffix(".py"))
                .unwrap_or(path),
        };
        if !top.is_empty() && top != "__init__" {
            names.insert(top.to_owned());
        }
    }
    names
}

fn module_group(module: &str, local: &BTreeSet<String>) -> Group {
    let top = module.split('.').next().unwrap_or_default();
    if top == "__future__" {
        Group::Future
    } else if is_stdlib(top) {
        Group::Stdlib
    } else if local.contains(top) {
        Group::Local
    } else {
        Group::ThirdParty
    }
}

/// The group of one header statement.
pub(crate) fn group_of(statement: &Stmt, local: &BTreeSet<String>) -> Group {
    match statement {
        Stmt::Expr(node) if node.value.is_string_literal_expr() => Group::Docstring,
        Stmt::ImportFrom(node) if node.level > 0 => Group::Local,
        Stmt::ImportFrom(node) => module_group(
            node.module
                .as_ref()
                .map(Identifier::as_str)
                .unwrap_or_default(),
            local,
        ),
        Stmt::Import(node) => node.names.first().map_or(Group::Other, |alias| {
            module_group(alias.name.as_str(), local)
        }),
        _ => Group::Other,
    }
}

/// The group of a whole `external_imports` entry: a leading shebang or encoding declaration
/// line (#296: such a later entry used to sink below every import as [`Group::Other`]), else
/// that of its first statement.
fn entry_group(entry: &str, local: &BTreeSet<String>) -> Group {
    let first_line = entry
        .trim_start_matches(['\n', '\r'])
        .lines()
        .next()
        .unwrap_or_default();
    if first_line.starts_with("#!") {
        return Group::Shebang;
    }
    if is_coding_declaration(first_line) {
        return Group::Coding;
    }
    parse(entry)
        .filter(Parsed::has_no_syntax_errors)
        .and_then(|parsed| {
            parsed
                .syntax()
                .body
                .first()
                .map(|statement| group_of(statement, local))
        })
        .unwrap_or(Group::Other)
}

/// Whether `line` is a PEP 263 encoding declaration: a comment matching
/// `^[ \t\f]*#.*?coding[:=][ \t]*[-\w.]+` (`# -*- coding: utf-8 -*-`,
/// `# vim: set fileencoding=utf-8 :`).
fn is_coding_declaration(line: &str) -> bool {
    let Some(comment) = line
        .trim_start_matches([' ', '\t', '\u{c}'])
        .strip_prefix('#')
    else {
        return false;
    };
    comment.match_indices("coding").any(|(at, word)| {
        comment
            .get(at + word.len()..)
            .and_then(|rest| rest.strip_prefix([':', '=']))
            .map(|value| value.trim_start_matches([' ', '\t']))
            .is_some_and(|value| {
                value.starts_with(|ch: char| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
            })
    })
}

/// Whether `body` is exactly one string-literal expression statement (a docstring).
pub(crate) fn is_docstring(body: &str) -> bool {
    parse(body)
        .filter(Parsed::has_no_syntax_errors)
        .is_some_and(|parsed| {
            matches!(
                parsed.syntax().body.as_slice(),
                [Stmt::Expr(node)] if node.value.is_string_literal_expr()
            )
        })
}

/// Start of the line holding `offset`.
fn line_start(text: &str, offset: usize) -> usize {
    text.get(..offset)
        .and_then(|before| before.rfind(['\n', '\r']))
        .map_or(0, |index| index + 1)
}

/// End of the line holding `offset`, past its line break (`\r\n`, `\n` or `\r`).
fn line_end(text: &str, offset: usize) -> usize {
    let Some(rest) = text.get(offset..) else {
        return text.len();
    };
    match rest.find(['\n', '\r']) {
        None => text.len(),
        Some(index)
            if rest
                .get(index..)
                .is_some_and(|tail| tail.starts_with("\r\n")) =>
        {
            offset + index + 2
        }
        Some(index) => offset + index + 1,
    }
}

/// End of the last non-blank line of `text`, past its line break: where whole trailing blank
/// lines start.
pub(crate) fn content_end(text: &str) -> usize {
    text.rfind(|ch: char| !ch.is_whitespace())
        .map_or(0, |last| line_end(text, last))
}

/// A header statement placed in [`Header::text`]: its whole lines and group.
#[derive(Debug, Clone, Copy)]
struct Placed {
    start: usize,
    end: usize,
    group: Group,
}

/// A module header assembled from `external_imports` (see the module docs).
#[derive(Debug)]
pub(crate) struct Header {
    pub(crate) text: String,
    placed: Vec<Placed>,
    newline: &'static str,
}

impl Header {
    /// Render `entries` in order: the first verbatim, each further one inserted at its group's
    /// place. `local` names the repository's own top-level modules ([`repo_modules`]).
    pub(crate) fn render(entries: &[String], local: &BTreeSet<String>) -> Self {
        let first = entries.first().map_or("", String::as_str);
        let newline = if first.contains("\r\n") { "\r\n" } else { "\n" };
        // Further entries follow: the first one's last line ends like every other header line.
        let mut anchor = first.to_owned();
        if entries.len() > 1 && !anchor.trim().is_empty() && !anchor.ends_with(['\n', '\r']) {
            anchor.push_str(newline);
        }
        let mut header = Self {
            text: anchor,
            placed: Vec::new(),
            newline,
        };
        if let Some(parsed) = parse(&header.text).filter(Parsed::has_no_syntax_errors) {
            for statement in &parsed.syntax().body {
                header.placed.push(Placed {
                    start: line_start(&header.text, statement_start(statement)),
                    end: line_end(&header.text, usize::from(statement.end())),
                    group: group_of(statement, local),
                });
            }
        }
        for entry in entries.iter().skip(1) {
            header.insert(entry, entry_group(entry, local));
        }
        header
    }

    /// Where a statement of `group` goes: right after the last placed statement before the first
    /// one of a later group, else in front of the first statement, else after the last non-blank
    /// line (a comment-only header).
    pub(crate) fn slot(&self, group: Group) -> usize {
        match group {
            // Only line 1 makes a shebang one; PEP 263 allows a coding declaration on line 1, or
            // on line 2 right after a shebang (#296).
            Group::Coding if self.text.starts_with("#!") => return line_end(&self.text, 0),
            Group::Shebang | Group::Coding => return 0,
            _ => {}
        }
        let later = self
            .placed
            .iter()
            .position(|placed| placed.group > group)
            .unwrap_or(self.placed.len());
        match later
            .checked_sub(1)
            .and_then(|index| self.placed.get(index))
        {
            Some(previous) => previous.end,
            None => self
                .placed
                .first()
                .map_or_else(|| content_end(&self.text), |first| first.start),
        }
    }

    /// Insert `entry` (whole lines, surrounding blank lines dropped) at its group's slot.
    fn insert(&mut self, entry: &str, group: Group) {
        let content = entry.trim_matches(['\n', '\r']).trim_end();
        if content.is_empty() {
            return;
        }
        let at = self.slot(group);
        let mut piece = String::new();
        if at > 0
            && !self
                .text
                .get(..at)
                .is_some_and(|before| before.ends_with(['\n', '\r']))
        {
            piece.push_str(self.newline);
        }
        let start = at + piece.len();
        piece.push_str(content);
        piece.push_str(self.newline);
        let added = piece.len();
        self.text.insert_str(at, &piece);
        for placed in &mut self.placed {
            if placed.start >= at {
                placed.start += added;
                placed.end += added;
            }
        }
        let index = self.placed.partition_point(|placed| placed.start < start);
        self.placed.insert(
            index,
            Placed {
                start,
                end: at + added,
                group,
            },
        );
    }
}

#[cfg(test)]
mod header_group_tests {
    use super::{Group, Header, repo_modules};
    use sace_model::{Container, Snapshot};
    use std::collections::BTreeSet;

    fn snapshot(paths: &[(&str, &str)]) -> Snapshot {
        let mut snapshot = Snapshot::default();
        for (i, (path, language)) in paths.iter().enumerate() {
            let id = format!("ctr_{i}");
            snapshot.containers.insert(
                id.clone(),
                Container::new(id, *language, "module", *path, false),
            );
        }
        snapshot
    }

    /// #296: a shebang or coding declaration added as a LATER entry is pinned to the top (line
    /// 1, coding on line 2 after a shebang), never sunk below the imports as `Group::Other`.
    #[test]
    fn later_shebang_and_coding_entries_are_pinned_at_the_top() {
        let local = BTreeSet::new();
        let header = Header::render(
            &[
                "import os\n".into(),
                "# -*- coding: utf-8 -*-".into(),
                "#!/usr/bin/env python3".into(),
                "\"\"\"Doc.\"\"\"".into(),
            ],
            &local,
        );
        assert_eq!(
            header.text,
            "#!/usr/bin/env python3\n# -*- coding: utf-8 -*-\n\"\"\"Doc.\"\"\"\nimport os\n"
        );
        let header = Header::render(
            &[
                "#!/usr/bin/env python3\nimport sys\n".into(),
                "# vim: set fileencoding=utf-8 :".into(),
            ],
            &local,
        );
        assert_eq!(
            header.text, "#!/usr/bin/env python3\n# vim: set fileencoding=utf-8 :\nimport sys\n",
            "a coding declaration goes right after an existing shebang"
        );
        assert_eq!(header.slot(Group::Shebang), 0);
        let plain = Header::render(&["# Plain comment\nimport os\n".into()], &local);
        assert_eq!(
            plain.slot(Group::Other),
            plain.text.len(),
            "an ordinary comment entry still goes last"
        );
        let header = Header::render(
            &["import os\n".into(), "# a comment about encoding\n".into()],
            &local,
        );
        assert_eq!(
            header.text, "import os\n# a comment about encoding\n",
            "a comment that only mentions coding is not a declaration"
        );
    }

    /// #296: only top-level package roots are local: a nested `pkg/sub/requests.py` must not
    /// make a third-party `import requests` group (and sort) as local.
    #[test]
    fn repo_modules_are_top_level_roots_not_nested_stems() {
        let snap = snapshot(&[
            ("pkg/__init__.py", "python"),
            ("pkg/sub/requests.py", "python"),
            ("src/srcpkg/core.py", "python"),
            ("src/single.py", "python"),
            ("tool.py", "python"),
            ("stubs.pyi", "python"),
            ("scripts/run.py", "python"),
            ("web/numpy.ts", "typescript"),
        ]);
        let local = repo_modules(&snap);
        assert_eq!(
            local,
            BTreeSet::from(
                ["pkg", "scripts", "single", "srcpkg", "stubs", "tool"].map(String::from)
            )
        );
        let header = Header::render(
            &[
                "import os\n".into(),
                "import pkg.sub".into(),
                "import requests".into(),
            ],
            &local,
        );
        assert_eq!(
            header.text, "import os\nimport requests\nimport pkg.sub\n",
            "third-party `requests` sorts before the local package"
        );
    }
}
