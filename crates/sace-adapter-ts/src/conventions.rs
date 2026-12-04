//! TypeScript / JavaScript visibility and test conventions behind the `LanguageAdapter`
//! `is_public` / `is_test` / `skipped_test_markers` / `test_probe_markers` hooks.

use sace_model::SymbolVersion;

/// `SymbolVersion::visibility` values of a declaration visible outside its module: exported
/// top-level declarations (`exported`) and public class members (`public`).
pub const PUBLIC_VISIBILITIES: &[&str] = &["export", "exported", "public"];

/// Statement prefixes of a test-framework call (`node:test`, Jest, Vitest, Mocha, Jasmine).
pub const TEST_CALL_PREFIXES: &[&str] = &[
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
];

/// Body markers of a skipped test: `.skip(` modifiers and the `x`-prefixed disabled forms.
pub const SKIP_MARKERS: &[&str] = &[".skip(", "xit(", "xtest(", "xdescribe("];

/// Body substrings every test symbol contains at least one of.
pub const TEST_PROBE_MARKERS: &[&str] = &["test(", "it(", "function test"];

/// Whether `symbol` is exported / public.
#[must_use]
pub fn is_public(symbol: &SymbolVersion) -> bool {
    sace_engine::visibility_is_one_of(&symbol.visibility, PUBLIC_VISIBILITIES)
}

/// Whether `symbol` is a test: an adapter-classified `test` symbol or a test-framework call.
#[must_use]
pub fn is_test(symbol: &SymbolVersion) -> bool {
    let body = symbol.body.trim_start();
    symbol.kind.eq_ignore_ascii_case("test")
        || TEST_CALL_PREFIXES
            .iter()
            .any(|prefix| body.starts_with(prefix))
}

/// Number of skip markers in `symbol`'s body.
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

    fn symbol(kind: &str, visibility: &str, body: &str) -> SymbolVersion {
        SymbolVersion {
            symbol_id: "s".into(),
            alive: true,
            language: crate::LANGUAGE.into(),
            kind: kind.into(),
            display_name: "s".into(),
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
    fn exported_and_public_members_are_public() {
        for (visibility, public) in [
            ("exported", true),
            ("public", true),
            (" Export ", true),
            ("private", false),
            ("protected", false),
            ("pub", false),
            ("", false),
        ] {
            assert_eq!(
                is_public(&symbol("function", visibility, "")),
                public,
                "{visibility}"
            );
        }
    }

    #[test]
    fn test_calls_and_test_kinds_are_tests() {
        for body in [
            "it('adds', () => {})",
            "  test('adds', () => {})",
            "describe('suite', () => {})",
            "test.each([1])('x', f)",
            "describe.skip('suite', f)",
            "xit('later', f)",
            "fdescribe('focus', f)",
        ] {
            assert!(is_test(&symbol("expression", "private", body)), "{body}");
        }
        assert!(is_test(&symbol("Test", "private", "whatever")));
        for body in [
            "function testHelper() {}",
            "const it = 1;",
            "export function add() {}",
        ] {
            assert!(!is_test(&symbol("function", "exported", body)), "{body}");
        }
    }

    #[test]
    fn skip_markers_raise_the_count() {
        let original = "it('adds', () => { expect(add(1, 1)).toBe(2); })";
        let before = skipped_test_markers(&symbol("expression", "private", original));
        assert_eq!(before, 0);
        for marker in [
            "it.skip(",
            "describe.skip(",
            "test.skip(",
            "xit(",
            "xtest(",
            "xdescribe(",
        ] {
            let after = format!("{marker}'x', f); {original}");
            assert!(
                skipped_test_markers(&symbol("expression", "private", &after)) > before,
                "{marker}"
            );
        }
        assert_eq!(
            skipped_test_markers(&symbol("expression", "private", "it.skip(a); it.skip(b);")),
            2
        );
        assert_eq!(test_probe_markers(), ["test(", "it(", "function test"]);
    }
}
