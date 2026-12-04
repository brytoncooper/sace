//! Python visibility and test conventions behind the `LanguageAdapter` `is_public` / `is_test`
//! / `skipped_test_markers` / `test_probe_markers` hooks.

use sace_model::SymbolVersion;

/// `SymbolVersion::visibility` values of a name importable from its module (no leading `_`).
pub const PUBLIC_VISIBILITIES: &[&str] = &["exported", "public"];

/// Body markers of a skipped or expected-to-fail test (`pytest` and `unittest`).
pub const SKIP_MARKERS: &[&str] = &["pytest.mark.skip", "xfail", "unittest.skip", "skipTest("];

/// Body substrings every test symbol contains at least one of.
pub const TEST_PROBE_MARKERS: &[&str] = &["def test", "class Test"];

/// Whether `symbol` is importable from its module.
#[must_use]
pub fn is_public(symbol: &SymbolVersion) -> bool {
    sace_engine::visibility_is_one_of(&symbol.visibility, PUBLIC_VISIBILITIES)
}

/// Whether `symbol` is a test by `pytest` / `unittest` naming: `test`, `test_*` or `Test*`
/// (the last segment of a dotted `Class.method` name).
#[must_use]
pub fn is_test(symbol: &SymbolVersion) -> bool {
    let name = symbol
        .display_name
        .rsplit('.')
        .next()
        .unwrap_or(&symbol.display_name);
    name == "test" || name.starts_with("test_") || name.starts_with("Test")
}

/// Number of skip / expected-failure markers in `symbol`'s body.
#[must_use]
pub fn skipped_test_markers(symbol: &SymbolVersion) -> usize {
    sace_engine::count_markers(&symbol.body, SKIP_MARKERS)
}

/// [`TEST_PROBE_MARKERS`] as owned strings.
#[must_use]
pub fn test_probe_markers() -> Vec<String> {
    TEST_PROBE_MARKERS.iter().map(ToString::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::{is_public, is_test, skipped_test_markers, test_probe_markers};
    use sace_model::{Contract, SymbolVersion};
    use std::collections::BTreeSet;

    fn symbol(name: &str, visibility: &str, body: &str) -> SymbolVersion {
        SymbolVersion {
            symbol_id: "s".into(),
            alive: true,
            language: crate::LANGUAGE.into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: String::new(),
            container_id: "c".into(),
            parent_id: None,
            visibility: visibility.into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new(crate::LANGUAGE, ""),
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

    #[test]
    fn exported_names_are_public() {
        for (visibility, public) in [
            ("exported", true),
            ("public", true),
            ("private", false),
            ("pub", false),
            ("", false),
        ] {
            assert_eq!(
                is_public(&symbol("f", visibility, "")),
                public,
                "{visibility}"
            );
        }
    }

    #[test]
    fn pytest_and_unittest_names_are_tests() {
        for name in [
            "test",
            "test_add",
            "TestMath",
            "TestMath.test_add",
            "Suite.test",
        ] {
            assert!(is_test(&symbol(name, "exported", "")), "{name}");
        }
        for name in ["testing", "attest", "helper", "Suite.helper", "contest_x"] {
            assert!(!is_test(&symbol(name, "exported", "")), "{name}");
        }
    }

    #[test]
    fn skip_and_xfail_markers_raise_the_count() {
        let original = "def test_check():\n    assert valid()";
        assert_eq!(
            skipped_test_markers(&symbol("test_check", "exported", original)),
            0
        );
        for marker in [
            "@pytest.mark.skip\n",
            "@pytest.mark.skipif(True, reason='x')\n",
            "@pytest.mark.xfail\n",
            "@unittest.skip('later')\n",
        ] {
            let after = format!("{marker}{original}");
            assert!(
                skipped_test_markers(&symbol("test_check", "exported", &after)) > 0,
                "{marker}"
            );
        }
        let skip_test = "def test_check(self):\n    self.skipTest('later')";
        assert_eq!(
            skipped_test_markers(&symbol("test_check", "exported", skip_test)),
            1
        );
        assert_eq!(test_probe_markers(), ["def test", "class Test"]);
    }
}
