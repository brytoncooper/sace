//! Per-language source conventions of external sidecar languages: which `visibility` values are
//! public, which bodies are tests, which markers disable a test, and which substrings probe a
//! snapshot for tests. Answered locally from this table (never a per-symbol RPC) for
//! [`sace_engine::LanguageAdapter::is_public`], [`sace_engine::LanguageAdapter::is_test`],
//! [`sace_engine::LanguageAdapter::skipped_test_markers`] and
//! [`sace_engine::LanguageAdapter::test_probe_markers`].
//!
//! A language missing from the table keeps the conventions the engine applied to every
//! language before these hooks existed ([`LEGACY`]), so an unknown sidecar behaves exactly as
//! it did.

use sace_engine::{count_markers, visibility_is_one_of};
use sace_model::SymbolVersion;

/// How a body is recognized as a test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestRule {
    /// Never a test by syntax.
    None,
    /// The body starts (after leading whitespace) with one of these prefixes.
    BodyStartsWith(&'static [&'static str]),
    /// Some line of the body starts (after leading whitespace) with one of these prefixes.
    AnyLineStartsWith(&'static [&'static str]),
    /// The body contains one of these substrings.
    BodyContains(&'static [&'static str]),
    /// Rust: an outer attribute of the item (before its first non-attribute, non-comment line)
    /// is a test attribute: `#[test]`, `#[cfg(test)]`, `#[tokio::test]`, `#[rstest]`, ...
    RustAttributes,
    /// Python: the symbol's name is a test name ([`is_python_test_name`]).
    PythonNames,
}

/// The conventions of one language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Conventions {
    /// `visibility` values meaning "visible outside its module / package" (exact, trimmed,
    /// ASCII case-insensitive).
    pub public: &'static [&'static str],
    pub test: TestRule,
    /// Test-disabling markers (skip / ignore / expected failure), counted in the body.
    pub skip_markers: &'static [&'static str],
    /// Substrings every test of the language contains one of.
    pub probe_markers: &'static [&'static str],
}

/// What the engine applied to every language before the adapter hooks: the union of the old
/// shared public-visibility list, test-disabling markers and test probe markers.
pub const LEGACY: Conventions = Conventions {
    public: &["pub", "public", "export", "exported", "open"],
    test: TestRule::None,
    skip_markers: &[
        "#[ignore]",
        ".skip(",
        "pytest.mark.skip",
        "xfail",
        "#[ignore ",
    ],
    probe_markers: &[
        "#[test]",
        "::test]",
        "::test(",
        "def test",
        "@Test",
        "test(",
        "it(",
        "function test",
        "#[Test]",
        "@test",
        "func Test",
        "func Benchmark",
        "func Fuzz",
        "func Example",
    ],
};

/// Rust: `pub` only (`pub(crate)` / `pub(super)` / `pub(in ..)` are not public).
pub const RUST: Conventions = Conventions {
    public: &["pub"],
    test: TestRule::RustAttributes,
    skip_markers: &["#[ignore]", "#[ignore "],
    probe_markers: &["#[test]", "::test]", "::test("],
};

/// TypeScript / JavaScript (the `adapters/ts` sidecar).
pub const JAVASCRIPT: Conventions = Conventions {
    public: &["export", "exported", "public"],
    test: TestRule::BodyStartsWith(&[
        "it(",
        "test(",
        "describe(",
        "it.",
        "test.",
        "describe.",
        "xit(",
        "xtest(",
        "xdescribe(",
        "fit(",
        "fdescribe(",
    ]),
    skip_markers: &[".skip(", "xit(", "xtest(", "xdescribe("],
    probe_markers: &["test(", "it(", "function test"],
};

/// Python (the `adapters/py` sidecar): `test_*` functions and `Test*` classes, see
/// [`is_python_test_name`].
pub const PYTHON: Conventions = Conventions {
    public: &["exported", "public"],
    test: TestRule::PythonNames,
    skip_markers: &["pytest.mark.skip", "xfail", "unittest.skip", "skipTest("],
    probe_markers: &["def test", "class Test"],
};

/// Go: `Test*` / `Benchmark*` / `Fuzz*` / `Example*` functions.
pub const GO: Conventions = Conventions {
    public: &["exported", "public"],
    test: TestRule::AnyLineStartsWith(&[
        "func Test",
        "func Benchmark",
        "func Fuzz",
        "func Example",
    ]),
    skip_markers: &[".Skip(", ".SkipNow(", ".Skipf("],
    probe_markers: &["func Test", "func Benchmark", "func Fuzz", "func Example"],
};

/// PHP (`PHPUnit`): `#[Test]`, `@test` and `test*` methods.
pub const PHP: Conventions = Conventions {
    public: &["public"],
    test: TestRule::BodyContains(&["#[Test]", "@test", "function test"]),
    skip_markers: &["markTestSkipped", "markTestIncomplete"],
    probe_markers: &["#[Test]", "@test", "function test"],
};

/// Swift: Swift Testing `@Test` and `XCTest` `test*` methods.
pub const SWIFT: Conventions = Conventions {
    public: &["public", "open"],
    test: TestRule::BodyContains(&["@Test", "func test"]),
    skip_markers: &[".disabled(", "XCTSkip"],
    probe_markers: &["@Test", "func test"],
};

/// JVM languages (`JUnit` / `TestNG`).
pub const JVM: Conventions = Conventions {
    public: &["public"],
    test: TestRule::BodyContains(&["@Test"]),
    skip_markers: &["@Disabled", "@Ignore"],
    probe_markers: &["@Test"],
};

/// Lean 4: no test syntax.
pub const LEAN: Conventions = Conventions {
    public: &["public", "export", "open"],
    test: TestRule::None,
    skip_markers: &[],
    probe_markers: &[],
};

/// Quint: `run` definitions are tests.
pub const QUINT: Conventions = Conventions {
    public: &["export", "public"],
    test: TestRule::BodyStartsWith(&["run "]),
    skip_markers: &[],
    probe_markers: &[],
};

/// The conventions of `language` ([`LEGACY`] when the table does not know it).
#[must_use]
pub fn for_language(language: &str) -> &'static Conventions {
    match language.to_ascii_lowercase().as_str() {
        "rust" => &RUST,
        "typescript" | "javascript" | "tsx" | "jsx" | "ts" | "js" => &JAVASCRIPT,
        "python" => &PYTHON,
        "go" => &GO,
        "php" => &PHP,
        "swift" => &SWIFT,
        "java" | "kotlin" | "scala" | "groovy" => &JVM,
        "lean" | "lean4" => &LEAN,
        "quint" => &QUINT,
        _ => &LEGACY,
    }
}

/// Python test names: `test`, `test_*` or `Test*` (the last `.`-separated segment).
#[must_use]
pub fn is_python_test_name(display_name: &str) -> bool {
    let name = display_name.rsplit('.').next().unwrap_or(display_name);
    name == "test" || name.starts_with("test_") || name.starts_with("Test")
}

impl Conventions {
    /// Whether `symbol.visibility` is one of [`Self::public`].
    #[must_use]
    pub fn is_public(&self, symbol: &SymbolVersion) -> bool {
        visibility_is_one_of(&symbol.visibility, self.public)
    }

    /// Whether `symbol` is a test by [`Self::test`].
    #[must_use]
    pub fn is_test(&self, symbol: &SymbolVersion) -> bool {
        let body = symbol.body.trim_start();
        match self.test {
            TestRule::None => false,
            TestRule::BodyStartsWith(prefixes) => prefixes.iter().any(|p| body.starts_with(p)),
            TestRule::AnyLineStartsWith(prefixes) => body
                .lines()
                .map(str::trim_start)
                .any(|line| prefixes.iter().any(|p| line.starts_with(p))),
            TestRule::BodyContains(needles) => needles.iter().any(|n| body.contains(n)),
            TestRule::RustAttributes => rust_has_test_attribute(body),
            TestRule::PythonNames => is_python_test_name(&symbol.display_name),
        }
    }

    /// Number of [`Self::skip_markers`] occurrences in `symbol`'s body.
    #[must_use]
    pub fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        count_markers(&symbol.body, self.skip_markers)
    }

    /// [`Self::probe_markers`], owned.
    #[must_use]
    pub fn test_probe_markers(&self) -> Vec<String> {
        self.probe_markers.iter().map(ToString::to_string).collect()
    }
}

/// Rust test attributes, by the last path segment of the attribute (`tokio::test` -> `test`).
const RUST_TEST_ATTRIBUTES: &[&str] = &[
    "test",
    "rstest",
    "test_case",
    "wasm_bindgen_test",
    "quickcheck",
    "proptest",
];

/// Whether an outer attribute of the Rust item `body` (its leading `#[..]` lines, skipping
/// comments and blank lines) is a test attribute or `#[cfg(test)]`.
fn rust_has_test_attribute(body: &str) -> bool {
    for line in body.lines().map(str::trim) {
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        let Some(attr) = line.strip_prefix("#[") else {
            return false;
        };
        let attr = attr.trim_start();
        if attr.starts_with("cfg(test)") {
            return true;
        }
        let path_end = attr
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
            .unwrap_or(attr.len());
        let last = attr[..path_end].rsplit("::").next().unwrap_or_default();
        if RUST_TEST_ATTRIBUTES.contains(&last) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{LEGACY, for_language};
    use sace_model::{Contract, SymbolVersion};
    use std::collections::BTreeSet;

    fn sym(language: &str, name: &str, visibility: &str, body: &str) -> SymbolVersion {
        SymbolVersion {
            symbol_id: name.into(),
            alive: true,
            language: language.into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: "c".into(),
            parent_id: None,
            visibility: visibility.into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new(language, ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        }
    }

    /// Exactly the engine's former shared rule for Rust: `pub` is public, every restricted
    /// form (and every other language's word) is not.
    #[test]
    fn rust_publicity_is_exact_pub() {
        let rust = for_language("rust");
        for vis in ["pub", " Pub "] {
            assert!(rust.is_public(&sym("rust", "f", vis, "")), "{vis}");
        }
        for vis in [
            "pub(crate)",
            "pub(super)",
            "pub(in crate::a)",
            "private",
            "crate",
            "",
        ] {
            assert!(!rust.is_public(&sym("rust", "f", vis, "")), "{vis}");
        }
    }

    /// Each sidecar language reports public exactly the values it emits that the engine
    /// treated as public before; restricted forms stay hidden.
    #[test]
    fn sidecar_vocabularies_preserve_former_public_values() {
        for (language, public, hidden) in [
            (
                "go",
                &["exported", "public"][..],
                &["package", "internal"][..],
            ),
            ("php", &["public"], &["private", "protected"]),
            (
                "swift",
                &["public", "open"],
                &["internal", "fileprivate", "package", "private"],
            ),
            (
                "lean",
                &["public", "export", "open"],
                &["private", "protected"],
            ),
            ("quint", &["export", "public"], &["private"]),
            (
                "typescript",
                &["export", "exported", "public"],
                &["private", "protected"],
            ),
            ("python", &["exported", "public"], &["private", "package"]),
        ] {
            let conventions = for_language(language);
            for vis in public {
                assert!(
                    conventions.is_public(&sym(language, "f", vis, "")),
                    "{language} {vis}"
                );
            }
            for vis in hidden {
                assert!(
                    !conventions.is_public(&sym(language, "f", vis, "")),
                    "{language} {vis}"
                );
            }
        }
        // An unknown sidecar language keeps the former shared list.
        let unknown = for_language("cobol");
        assert_eq!(*unknown, LEGACY);
        for vis in ["pub", "public", "export", "exported", "open"] {
            assert!(unknown.is_public(&sym("cobol", "f", vis, "")), "{vis}");
        }
        assert!(!unknown.is_public(&sym("cobol", "f", "pub(crate)", "")));
    }

    #[test]
    fn rust_tests_and_markers() {
        let rust = for_language("rust");
        for body in [
            "#[test]\nfn t() {}",
            "/// Docs.\n#[tokio::test]\nasync fn t() {}",
            "#[cfg(test)]\nmod tests {}",
            "#[rstest]\nfn case() {}",
            "#[test_case(1)]\nfn case() {}",
            "#[wasm_bindgen_test]\nfn case() {}",
            "#[quickcheck]\nfn case() {}",
            "#[inline]\n#[test]\nfn t() {}",
        ] {
            assert!(rust.is_test(&sym("rust", "t", "", body)), "{body}");
        }
        for body in [
            "fn test_like() {}",
            "#[derive(Debug)]\nstruct Testy;",
            "fn f() {\n    #[test]\n    fn inner() {}\n}",
            "#[testing]\nfn f() {}",
        ] {
            assert!(!rust.is_test(&sym("rust", "t", "", body)), "{body}");
        }
        let before = sym("rust", "t", "", "#[test]\nfn t() {}");
        let after = sym("rust", "t", "", "#[test]\n#[ignore]\nfn t() {}");
        let reason = sym("rust", "t", "", "#[test]\n#[ignore = \"slow\"]\nfn t() {}");
        assert_eq!(rust.skipped_test_markers(&before), 0);
        assert_eq!(rust.skipped_test_markers(&after), 1);
        assert_eq!(rust.skipped_test_markers(&reason), 1);
        assert!(rust.test_probe_markers().contains(&"#[test]".to_string()));
    }

    /// The test-disabling markers the engine once applied to every language now belong to
    /// the language that uses them.
    #[test]
    fn former_global_skip_markers_belong_to_their_languages() {
        let count = |language: &str, body: &str| {
            for_language(language).skipped_test_markers(&sym(language, "t", "", body))
        };
        assert_eq!(count("rust", "#[ignore] fn t() {}"), 1);
        assert_eq!(count("typescript", "it.skip('x', f)"), 1);
        assert_eq!(count("javascript", "xit('x', f)"), 1);
        assert_eq!(count("python", "@pytest.mark.skip\ndef test_x(): ..."), 1);
        assert_eq!(count("python", "@pytest.mark.xfail\ndef test_x(): ..."), 1);
        assert_eq!(count("python", "@unittest.skip('x')\ndef test_x(): ..."), 1);
        assert_eq!(count("go", "func TestX(t *testing.T) { t.Skip(\"x\") }"), 1);
        assert_eq!(count("php", "$this->markTestSkipped();"), 1);
        assert_eq!(count("swift", "@Test(.disabled(\"x\")) func t() {}"), 1);
        assert_eq!(count("java", "@Disabled @Test void t() {}"), 1);
        // Another language's marker is not this language's.
        assert_eq!(count("go", "it.skip('x', f)"), 0);
        assert_eq!(count("rust", "pytest.mark.skip"), 0);
        // Unknown languages keep the former shared markers.
        for marker in [
            "#[ignore]",
            ".skip(",
            "pytest.mark.skip",
            "xfail",
            "#[ignore ",
        ] {
            assert_eq!(count("cobol", marker), 1, "{marker}");
        }
    }

    #[test]
    fn sidecar_test_recognition() {
        let is_test = |language: &str, name: &str, body: &str| {
            for_language(language).is_test(&sym(language, name, "", body))
        };
        assert!(is_test("typescript", "x", "it('adds', () => {})"));
        assert!(is_test("javascript", "x", "describe.only('a', f)"));
        assert!(!is_test("typescript", "x", "export function test() {}"));
        assert!(is_test("python", "test_add", "def test_add(): ..."));
        assert!(is_test("python", "TestAdd", "class TestAdd: ..."));
        assert!(is_test(
            "python",
            "TestAdd.test_one",
            "def test_one(self): ..."
        ));
        assert!(!is_test(
            "python",
            "testing_utils",
            "def testing_utils(): ..."
        ));
        assert!(is_test(
            "go",
            "TestAdd",
            "// Doc.\nfunc TestAdd(t *testing.T) {}"
        ));
        assert!(!is_test("go", "Add", "func Add() {}"));
        assert!(is_test(
            "php",
            "UserTest::testA",
            "public function testA(): void {}"
        ));
        assert!(is_test("swift", "t", "@Test func adds() {}"));
        assert!(is_test("java", "t", "@Test void adds() {}"));
        assert!(is_test("quint", "run_a", "run run_a = init.then(step)"));
        assert!(!is_test("lean", "t", "theorem t : True := trivial"));
        assert!(!is_test("cobol", "t", "#[test] fn t() {}"));
    }

    /// Every former probe marker is still probed by the language that uses it, and an unknown
    /// language probes the whole former list.
    #[test]
    fn probe_markers_cover_the_former_list() {
        let mut covered: BTreeSet<String> = BTreeSet::new();
        for language in ["rust", "typescript", "python", "go", "php", "java"] {
            covered.extend(for_language(language).test_probe_markers());
        }
        for marker in LEGACY.probe_markers {
            assert!(covered.contains(*marker), "{marker}");
        }
        assert_eq!(for_language("cobol").probe_markers, LEGACY.probe_markers);
    }
}
