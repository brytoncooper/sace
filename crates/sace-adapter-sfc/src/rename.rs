use std::collections::BTreeMap;
use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_span::SourceType;
use sace_adapter_html::lexer::Lexed;

use crate::blocks::quoted_end;
use crate::identifiers::{expression_identifiers, identifiers};
use crate::markup::{self, MarkupUse, Rewrite};
use crate::script::{parse_program, source_type};
use crate::{BlockKind, SfcDialect, scan_blocks};

pub(crate) fn rename(
    language: &str,
    source: &str,
    old_name: &str,
    new_name: &str,
) -> Result<(String, usize), String> {
    let allocator = Allocator::default();
    for name in [old_name, new_name] {
        if markup::single_identifier(name).is_none()
            || parse_program(
                &allocator,
                &format!("const {name} = 0;"),
                SourceType::ts(),
                false,
            )
            .is_err()
        {
            return Err(format!("`{name}` is not a valid identifier"));
        }
    }
    if old_name == new_name {
        return Ok((source.to_owned(), 0));
    }
    let dialect =
        SfcDialect::from_language(language).unwrap_or_else(|| dialect_of_fragment(source));
    let trimmed = source.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    let mut edits = BTreeMap::new();
    if trimmed.starts_with("---") && dialect == SfcDialect::Astro {
        if let Ok(blocks) = scan_blocks("rename.astro", source) {
            rename_blocks(source, dialect, &blocks, old_name, new_name, &mut edits)?;
        } else if let Some(newline) = source.find('\n') {
            let start = newline + 1;
            script_edits(
                &source[start..],
                start,
                SourceType::ts(),
                dialect,
                old_name,
                new_name,
                &mut edits,
            )?;
        }
    } else if trimmed.starts_with(['<', '{']) {
        match scan_blocks(&format!("rename.{}", dialect.language()), source) {
            Ok(blocks)
                if dialect != SfcDialect::Vue
                    || blocks.iter().any(|block| {
                        block.kind != BlockKind::Trivia
                            && (block.kind != BlockKind::Custom
                                || block
                                    .tag
                                    .as_deref()
                                    .is_some_and(|tag| matches!(tag, "i18n" | "docs" | "route")))
                    }) =>
            {
                rename_blocks(source, dialect, &blocks, old_name, new_name, &mut edits)?;
            }
            _ => add_markup_edits(
                markup::uses(source, dialect),
                0,
                dialect,
                old_name,
                new_name,
                &mut edits,
            ),
        }
    } else {
        // Split declarations carry no enclosing lang attribute, so try both JS/TS syntaxes.
        script_edits(
            source,
            0,
            SourceType::ts(),
            dialect,
            old_name,
            new_name,
            &mut edits,
        )?;
    }
    let replacements = edits.len();
    let mut rewritten = source.to_owned();
    for (start, (end, replacement)) in edits.into_iter().rev() {
        rewritten.replace_range(start..end, &replacement);
    }
    Ok((rewritten, replacements))
}

fn dialect_of_fragment(source: &str) -> SfcDialect {
    if source.contains("{#") || source.contains("{@render") {
        SfcDialect::Svelte
    } else if source.contains("{{") || source.contains(" v-") || source.contains("<template") {
        SfcDialect::Vue
    } else {
        SfcDialect::Astro
    }
}

fn rename_blocks(
    source: &str,
    dialect: SfcDialect,
    blocks: &[crate::SfcBlock],
    old: &str,
    new: &str,
    edits: &mut BTreeMap<usize, (usize, String)>,
) -> Result<(), String> {
    for block in blocks {
        let start = block.content.start;
        let body = &source[block.content.clone()];
        match block.kind {
            BlockKind::Script
            | BlockKind::ScriptSetup
            | BlockKind::ScriptModule
            | BlockKind::Frontmatter => {
                if block.kind != BlockKind::Script || dialect != SfcDialect::Astro {
                    let lang = Lexed::static_attr(&block.attributes, "lang");
                    if lang.is_none_or(|lang| {
                        matches!(
                            lang,
                            "js" | "javascript"
                                | "ts"
                                | "typescript"
                                | "jsx"
                                | "tsx"
                                | "mjs"
                                | "mts"
                                | "cjs"
                                | "cts"
                        )
                    }) && Lexed::static_attr(&block.attributes, "type").is_none_or(|kind| {
                        matches!(
                            kind,
                            "module"
                                | "text/javascript"
                                | "application/javascript"
                                | "text/typescript"
                        )
                    }) {
                        script_edits(
                            body,
                            start,
                            source_type(dialect, lang),
                            dialect,
                            old,
                            new,
                            edits,
                        )?;
                    }
                }
            }
            BlockKind::Template
                if Lexed::static_attr(&block.attributes, "lang")
                    .is_none_or(|lang| lang == "html") =>
            {
                add_markup_edits(markup::uses(body, dialect), start, dialect, old, new, edits);
            }
            BlockKind::Style if dialect == SfcDialect::Vue => {
                add_markup_edits(css_bindings(body), start, dialect, old, new, edits);
            }
            BlockKind::Style if dialect == SfcDialect::Astro => {
                let opener = &source[block.range.start..start];
                add_markup_edits(
                    markup::uses(opener, dialect),
                    block.range.start,
                    dialect,
                    old,
                    new,
                    edits,
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn script_edits(
    source: &str,
    offset: usize,
    source_type: SourceType,
    dialect: SfcDialect,
    old: &str,
    new: &str,
    edits: &mut BTreeMap<usize, (usize, String)>,
) -> Result<(), String> {
    let allocator = Allocator::default();
    let program = parse_program(&allocator, source, source_type, true)
        .or_else(|_| parse_program(&allocator, source, SourceType::tsx(), true))?;
    for identifier in identifiers(&program) {
        let Some(replacement) = renamed_name(&identifier.name, dialect, old, new) else {
            continue;
        };
        let replacement = if identifier.shorthand {
            format!("{}: {replacement}", identifier.name)
        } else {
            replacement
        };
        edits.insert(
            offset + identifier.range.start,
            (offset + identifier.range.end, replacement),
        );
    }
    Ok(())
}

fn add_markup_edits(
    uses: Vec<MarkupUse>,
    offset: usize,
    dialect: SfcDialect,
    old: &str,
    new: &str,
    edits: &mut BTreeMap<usize, (usize, String)>,
) {
    for reference in uses {
        let replacement = if reference.rewrite == Rewrite::Component
            && reference.name != old
            && dialect == SfcDialect::Vue
            && reference.name == kebab_case(old)
        {
            kebab_case(new)
        } else {
            let Some(replacement) = renamed_name(&reference.name, dialect, old, new) else {
                continue;
            };
            replacement
        };
        let replacement = match reference.rewrite {
            Rewrite::Identifier | Rewrite::Component => replacement,
            Rewrite::ObjectShorthand => format!("{}: {replacement}", reference.name),
            Rewrite::ShortAttribute | Rewrite::SvelteBinding => {
                format!("{}={{{replacement}}}", reference.name)
            }
            Rewrite::VueBinding => format!("{}=\"{replacement}\"", reference.name),
        };
        edits.insert(
            offset + reference.range.start,
            (offset + reference.range.end, replacement),
        );
    }
}

fn renamed_name(name: &str, dialect: SfcDialect, old: &str, new: &str) -> Option<String> {
    if name == old {
        return Some(new.to_owned());
    }
    if dialect == SfcDialect::Svelte
        && name.strip_prefix('$') == Some(old)
        && !matches!(
            name,
            "$state" | "$derived" | "$effect" | "$props" | "$bindable" | "$inspect" | "$host"
        )
    {
        return Some(format!("${new}"));
    }
    None
}

pub(crate) fn kebab_case(name: &str) -> String {
    let mut kebab = String::new();
    for (index, ch) in name.chars().enumerate() {
        if ch.is_uppercase() {
            if index > 0 {
                kebab.push('-');
            }
            kebab.extend(ch.to_lowercase());
        } else {
            kebab.push(ch);
        }
    }
    kebab
}

pub(crate) fn css_bindings(source: &str) -> Vec<MarkupUse> {
    let mut uses = Vec::new();
    let mut at = 0;
    while let Some(ch) = source[at..].chars().next() {
        let tail = &source[at..];
        if let Some(comment) = tail.strip_prefix("/*") {
            at = comment.find("*/").map_or(source.len(), |end| at + end + 4);
        } else if matches!(ch, '\'' | '"') {
            at = quoted_end(source.as_bytes(), at, source.as_bytes()[at], true)
                .unwrap_or(source.len());
        } else if tail.starts_with("v-bind(")
            && source[..at]
                .chars()
                .next_back()
                .is_none_or(|previous| !previous.is_alphanumeric() && previous != '-')
        {
            let start = at + "v-bind(".len();
            let argument = &source[start..];
            let value = argument.trim_start();
            let start = start + argument.len() - value.len();
            let range = css_expression_range(source, start);
            if let Some((range, end)) = range {
                for reference in expression_identifiers(&source[range.clone()], false) {
                    if !reference.binding {
                        uses.push(MarkupUse {
                            name: reference.name,
                            range: range.start + reference.range.start
                                ..range.start + reference.range.end,
                            kind: reference.kind,
                            rewrite: if reference.shorthand {
                                Rewrite::ObjectShorthand
                            } else {
                                Rewrite::Identifier
                            },
                        });
                    }
                }
                at = end;
            } else {
                at += "v-bind(".len();
            }
        } else {
            at += ch.len_utf8();
        }
    }
    uses
}

fn css_expression_range(source: &str, start: usize) -> Option<(Range<usize>, usize)> {
    let text = &source[start..];
    let quote = *text.as_bytes().first()?;
    if matches!(quote, b'\'' | b'"') {
        let end = quoted_end(source.as_bytes(), start, quote, true)?;
        let after = &source[end..];
        let suffix = after.trim_start().strip_prefix(')')?;
        Some((start + 1..end - 1, source.len() - suffix.len()))
    } else {
        let end = start + text.find(')')?;
        Some((start..end, end + 1))
    }
}
