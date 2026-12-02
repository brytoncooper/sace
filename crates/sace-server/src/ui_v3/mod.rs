use sha2::{Digest, Sha256};
use std::sync::OnceLock;

mod base_css;
mod core_js;
mod graph_css;
mod graph_js;
mod inspector_js;
mod modals_js;
mod overlays_css;
mod pages_css;
mod server_js;
mod shell_html;

const TOKENS_CSS: &str = include_str!("../../../../assets/design-tokens/tokens.css");

pub(crate) fn script_body() -> &'static str {
    static SCRIPT: OnceLock<String> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        [
            "(() => {\n",
            core_js::JS,
            graph_js::JS,
            inspector_js::JS,
            server_js::JS,
            modals_js::JS,
            "\n})();\n",
        ]
        .concat()
    })
}

pub(crate) fn rendered_html() -> &'static str {
    static HTML: OnceLock<String> = OnceLock::new();
    HTML.get_or_init(|| {
        [
            r#"<!doctype html>
<html lang="en" data-theme="dark">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>SACE — Activity &amp; Server</title>
<link rel="icon" type="image/svg+xml" href="/favicon.svg">
<style>
"#,
            TOKENS_CSS,
            base_css::CSS,
            graph_css::CSS,
            pages_css::CSS,
            overlays_css::CSS,
            "</style>\n</head>\n<body class=\"auth-locked\">",
            shell_html::HTML_BODY,
            "<script>",
            script_body(),
            "</script>\n</body>\n</html>\n",
        ]
        .concat()
    })
}

pub(crate) fn csp_header() -> &'static str {
    static CSP: OnceLock<String> = OnceLock::new();
    CSP.get_or_init(|| {
        let digest = crate::git_clone::base64_std(&Sha256::digest(script_body().as_bytes()));
        format!(
            "default-src 'none'; connect-src 'self'; img-src 'self'; style-src 'unsafe-inline'; \
             script-src 'sha256-{digest}'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{
        TOKENS_CSS, base_css, core_js, csp_header, graph_css, graph_js, inspector_js, modals_js,
        overlays_css, pages_css, rendered_html, script_body, server_js,
    };
    use sha2::{Digest, Sha256};

    #[test]
    fn dashboard_assembles_styles_script_and_required_dom() {
        let html = rendered_html();
        assert_eq!(html.matches("<style>").count(), 1);
        assert_eq!(html.matches("<script>").count(), 1);
        let (_, style) = html.split_once("<style>\n").expect("inline style");
        let (style, _) = style.split_once("</style>").expect("style end");
        let mut remaining = style;
        for part in [
            TOKENS_CSS,
            base_css::CSS,
            graph_css::CSS,
            pages_css::CSS,
            overlays_css::CSS,
        ] {
            assert!(!part.trim().is_empty());
            remaining = remaining.strip_prefix(part).expect("ordered style module");
        }
        assert!(remaining.is_empty());

        let (_, script) = html.split_once("<script>").expect("inline script");
        let (script, _) = script.split_once("</script>").expect("script end");
        assert_eq!(script, script_body());
        let mut remaining = script.strip_prefix("(() => {\n").expect("script wrapper");
        for part in [
            core_js::JS,
            graph_js::JS,
            inspector_js::JS,
            server_js::JS,
            modals_js::JS,
        ] {
            assert!(!part.trim().is_empty());
            remaining = remaining.strip_prefix(part).expect("ordered script module");
        }
        assert_eq!(remaining, "\n})();\n");

        for id in [
            "tab-activity",
            "tab-server",
            "auth-gate",
            "graph-main-sticky",
            "inspector-drawer",
            "commit-drawer",
            "drawer-impact-strip",
            "outline-list",
            "add-dialog",
            "resolve-dialog",
            "branches-drawer",
        ] {
            assert_eq!(
                html.matches(&format!("id=\"{id}\"")).count(),
                1,
                "DOM ID {id}"
            );
        }
    }

    #[test]
    fn csp_allows_only_the_exact_script_hash() {
        let digest = crate::git_clone::base64_std(&Sha256::digest(script_body().as_bytes()));
        let expected = format!("script-src 'sha256-{digest}'");
        let actual = csp_header()
            .split(';')
            .map(str::trim)
            .find(|directive| directive.starts_with("script-src "));
        assert_eq!(actual, Some(expected.as_str()));
    }

    #[test]
    fn dashboard_uses_canonical_tokens_for_hex_colors() {
        let (before, after) = rendered_html()
            .split_once(TOKENS_CSS)
            .expect("canonical tokens");
        for markup in [before, after] {
            for (offset, _) in markup.match_indices('#') {
                let suffix = &markup[offset + 1..];
                let digits = suffix.bytes().take_while(u8::is_ascii_hexdigit).count();
                let ends_token = suffix.as_bytes().get(digits).is_none_or(|next| {
                    !next.is_ascii_alphanumeric() && !matches!(next, b'-' | b'_')
                });
                assert!(
                    !matches!(digits, 3 | 4 | 6 | 8) || !ends_token,
                    "raw hex color outside canonical tokens: #{}",
                    &suffix[..digits]
                );
            }
        }
    }
}
