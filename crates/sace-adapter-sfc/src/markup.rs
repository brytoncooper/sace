use std::ops::Range;

use sace_adapter_html::Dialect;
use sace_adapter_html::lexer::{Kind, Lexed};
use sace_model::EdgeKind;

use crate::SfcDialect;
use crate::blocks::{Tag, brace_end, quoted_end, raw_close, scan_tag};
use crate::identifiers::expression_identifiers;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rewrite {
    Identifier,
    ObjectShorthand,
    ShortAttribute,
    VueBinding,
    SvelteBinding,
    Component,
}

#[derive(Debug)]
pub(crate) struct MarkupUse {
    pub name: String,
    pub range: Range<usize>,
    pub kind: EdgeKind,
    pub rewrite: Rewrite,
}

pub(crate) fn uses(source: &str, dialect: SfcDialect) -> Vec<MarkupUse> {
    let mut uses = Vec::new();
    for token in tokens(source, dialect) {
        match token {
            MarkupToken::Tag(tag) => tag_uses(source, tag, dialect, &mut uses),
            MarkupToken::Braces(range) => brace_uses(source, range, dialect, false, &mut uses),
        }
    }
    uses
}

fn tag_uses(source: &str, tag: Tag<'_>, dialect: SfcDialect, uses: &mut Vec<MarkupUse>) {
    let name = tag.name.split('.').next().unwrap_or(tag.name);
    if name.starts_with(char::is_uppercase) || (dialect == SfcDialect::Vue && name.contains('-')) {
        let start = tag.start + if tag.closing { 2 } else { 1 };
        uses.push(MarkupUse {
            name: name.to_owned(),
            range: start..start + name.len(),
            kind: EdgeKind::Instantiates,
            rewrite: Rewrite::Component,
        });
    }
    if tag.closing {
        return;
    }
    if dialect == SfcDialect::Vue {
        vue_attributes(source, tag, uses);
    } else {
        brace_attributes(source, tag, dialect, uses);
    }
}

fn vue_attributes(source: &str, tag: Tag<'_>, uses: &mut Vec<MarkupUse>) {
    let opening = &source[tag.start..tag.end];
    let lexed = Lexed::new(opening, Dialect::Html);
    for token in lexed.tokens {
        let Kind::StartTag { attrs, .. } = token.kind else {
            continue;
        };
        for attr in attrs {
            let name = attr.name.as_str();
            let dynamic = name.starts_with([':', '@', '#']) || name.starts_with("v-");
            if !dynamic {
                continue;
            }
            if let Some(open) = name.find('[')
                && let Some(close) = name.rfind(']').filter(|close| *close > open)
            {
                let start = tag.start + attr.start;
                append_expression(source, start + open + 1..start + close, false, uses);
            }
            let after_name = tag.start + attr.start + name.len();
            if let Some(value) = attr.value {
                let suffix = &source[after_name..tag.end];
                let value_start = suffix.len() - suffix.trim_start().len();
                let Some(value_tail) = suffix[value_start..].strip_prefix('=') else {
                    continue;
                };
                let leading = value_tail.len() - value_tail.trim_start().len();
                let start = after_name + value_start + 1 + leading + usize::from(attr.quoted);
                let end = start + value.len();
                if name == "v-for" {
                    if let Some(found) = value.find(" in ").or_else(|| value.find(" of ")) {
                        append_expression(source, start + found + 4..end, false, uses);
                    }
                } else if name.starts_with('#') || name.starts_with("v-slot") {
                    // Slot destructuring patterns introduce bindings.
                    pattern_uses(source, start..end, uses);
                } else {
                    append_expression(source, start..end, false, uses);
                }
            } else if let Some(binding) = name.strip_prefix(':')
                && !binding.contains(['[', '.'])
                && !binding.is_empty()
            {
                uses.push(MarkupUse {
                    name: binding.to_owned(),
                    range: after_name - binding.len()..after_name,
                    kind: EdgeKind::References,
                    rewrite: Rewrite::VueBinding,
                });
            }
        }
    }
}

fn brace_attributes(source: &str, tag: Tag<'_>, dialect: SfcDialect, uses: &mut Vec<MarkupUse>) {
    let mut at = tag.start + 1 + tag.name.len();
    while at < tag.end {
        let rest = &source[at..tag.end];
        let Some(ch) = rest.chars().next() else { break };
        if matches!(ch, '\'' | '"' | '`') {
            let Some(end) = quoted_end(source.as_bytes(), at, source.as_bytes()[at], ch == '`')
            else {
                break;
            };
            let mut from = at + 1;
            while let Some(offset) = source[from..end - 1].find('{') {
                let open = from + offset;
                let Some(close) = brace_end(source.as_bytes(), open).filter(|close| *close < end)
                else {
                    break;
                };
                brace_uses(source, open..close, dialect, false, uses);
                from = close;
            }
            at = end;
        } else if ch == '{'
            && let Some(end) = brace_end(source.as_bytes(), at).filter(|end| *end <= tag.end)
        {
            let previous = source[..at].trim_end();
            brace_uses(source, at..end, dialect, !previous.ends_with('='), uses);
            at = end;
        } else {
            at += ch.len_utf8();
        }
    }
    if dialect == SfcDialect::Svelte {
        svelte_directives(source, tag, uses);
    }
}

fn svelte_directives(source: &str, tag: Tag<'_>, uses: &mut Vec<MarkupUse>) {
    let opening = &source[tag.start..tag.end];
    let lexed = Lexed::new(opening, Dialect::Html);
    for token in lexed.tokens {
        let Kind::StartTag { attrs, .. } = token.kind else {
            continue;
        };
        for attr in attrs {
            let Some((prefix, binding)) = attr.name.split_once(':') else {
                continue;
            };
            let name = binding.split('|').next().unwrap_or(binding);
            if name.is_empty() {
                continue;
            }
            let rewrite = match prefix {
                "class" | "style" | "bind" if attr.value.is_none() => Rewrite::SvelteBinding,
                "use" | "transition" | "in" | "out" | "animate" => Rewrite::Identifier,
                _ => continue,
            };
            let start = tag.start + attr.start + prefix.len() + 1;
            uses.push(MarkupUse {
                name: name.to_owned(),
                range: start..start + name.len(),
                kind: if rewrite == Rewrite::Identifier {
                    EdgeKind::Calls
                } else {
                    EdgeKind::References
                },
                rewrite,
            });
        }
    }
}

fn brace_uses(
    source: &str,
    range: Range<usize>,
    dialect: SfcDialect,
    shorthand: bool,
    uses: &mut Vec<MarkupUse>,
) {
    let braces = if dialect == SfcDialect::Vue { 2 } else { 1 };
    if range.len() < 2 * braces {
        return;
    }
    let start = range.start + braces;
    let end = range.end - braces;
    let expression = &source[start..end];
    let trimmed = expression.trim_start();
    let start = start + expression.len() - trimmed.len();
    if dialect == SfcDialect::Svelte {
        if trimmed.starts_with('/') {
            return;
        }
        if let Some(each) = trimmed.strip_prefix("#each ")
            && let Some(alias) = each.find(" as ")
        {
            let collection = start + "#each ".len();
            append_expression(source, collection..collection + alias, false, uses);
            let alias_start = collection + alias + 4;
            let alias_end = source[alias_start..end]
                .find(" (")
                .map_or(end, |offset| alias_start + offset);
            pattern_uses(source, alias_start..alias_end, uses);
            if alias_end < end {
                append_expression(source, alias_end..end, false, uses);
            }
            return;
        }
        if let Some(snippet) = trimmed.strip_prefix("#snippet ") {
            if let Some(open) = snippet.find('(').filter(|_| snippet.ends_with(')')) {
                let name_start = start + "#snippet ".len();
                let header = &snippet[..open];
                if let Some(name) = single_identifier(header.trim()) {
                    let start = name_start + header.len() - header.trim_start().len();
                    uses.push(MarkupUse {
                        name: name.to_owned(),
                        range: start..start + name.len(),
                        kind: EdgeKind::References,
                        rewrite: Rewrite::Identifier,
                    });
                }
                let params = name_start + open + 1;
                pattern_uses(source, params..end - 1, uses);
            }
            return;
        }
        if trimmed.starts_with(['#', '@', ':']) {
            let Some(separator) = trimmed.find(char::is_whitespace) else {
                return;
            };
            let part_start = start + separator;
            let part = &source[part_start..end];
            let expression_start = part
                .trim_start()
                .strip_prefix("if ")
                .map_or(part_start, |condition| end - condition.len());
            append_expression(source, expression_start..end, false, uses);
            return;
        }
    }
    if shorthand && let Some(name) = single_identifier(trimmed.trim_end()) {
        uses.push(MarkupUse {
            name: name.to_owned(),
            range,
            kind: EdgeKind::References,
            rewrite: Rewrite::ShortAttribute,
        });
    } else if trimmed.starts_with("...") {
        append_expression(source, start + 3..end, dialect == SfcDialect::Astro, uses);
    } else {
        append_expression(source, start..end, dialect == SfcDialect::Astro, uses);
    }
}

fn pattern_uses(source: &str, range: Range<usize>, uses: &mut Vec<MarkupUse>) {
    let prefix = "const ";
    let input = format!("{prefix}{} = __sace_value;", &source[range.clone()]);
    for identifier in expression_identifiers(&input, false) {
        if identifier.range.start < prefix.len()
            || identifier.range.end > prefix.len() + range.len()
        {
            continue;
        }
        uses.push(MarkupUse {
            name: identifier.name,
            range: range.start + identifier.range.start - prefix.len()
                ..range.start + identifier.range.end - prefix.len(),
            kind: EdgeKind::References,
            rewrite: if identifier.shorthand {
                Rewrite::ObjectShorthand
            } else {
                Rewrite::Identifier
            },
        });
    }
}

fn append_expression(source: &str, range: Range<usize>, astro: bool, uses: &mut Vec<MarkupUse>) {
    if range.is_empty() {
        return;
    }
    for identifier in expression_identifiers(&source[range.clone()], astro) {
        if !identifier.binding {
            uses.push(MarkupUse {
                name: identifier.name,
                range: range.start + identifier.range.start..range.start + identifier.range.end,
                kind: identifier.kind,
                rewrite: if identifier.shorthand {
                    Rewrite::ObjectShorthand
                } else {
                    Rewrite::Identifier
                },
            });
        }
    }
}

pub(crate) fn single_identifier(source: &str) -> Option<&str> {
    let mut characters = source.chars();
    let start = characters.next()?;
    (matches!(start, '$' | '_') || start.is_alphabetic())
        .then_some(())
        .filter(|()| characters.all(|ch| matches!(ch, '$' | '_') || ch.is_alphanumeric()))
        .map(|()| source)
}

enum MarkupToken<'a> {
    Tag(Tag<'a>),
    Braces(Range<usize>),
}

fn tokens(source: &str, dialect: SfcDialect) -> impl Iterator<Item = MarkupToken<'_>> {
    let mut cursor = 0;
    std::iter::from_fn(move || {
        while let Some(offset) = source[cursor..].find(['{', '<']) {
            let start = cursor + offset;
            let tail = &source[start..];
            if let Some(comment) = tail.strip_prefix("<!--") {
                cursor = comment
                    .find("-->")
                    .map_or(source.len(), |end| start + 4 + end + 3);
            } else if tail.starts_with('<')
                && let Some(tag) = scan_tag(source, start)
            {
                cursor = if !tag.closing
                    && !tag.self_closing
                    && matches!(
                        tag.name.to_ascii_lowercase().as_str(),
                        "script" | "style" | "textarea"
                    ) {
                    raw_close(source, tag.end, tag.name).map_or(source.len(), |close| close.end)
                } else {
                    tag.end
                };
                return Some(MarkupToken::Tag(tag));
            } else if tail.starts_with('{')
                && (dialect != SfcDialect::Vue || tail.starts_with("{{"))
                && let Some(end) = brace_end(source.as_bytes(), start)
            {
                cursor = end;
                return Some(MarkupToken::Braces(start..end));
            } else {
                cursor = start + 1;
            }
        }
        None
    })
}

#[derive(Debug)]
pub(crate) struct Snippet {
    pub range: Range<usize>,
    pub name: String,
    pub signature: String,
}

pub(crate) fn snippets(source: &str) -> Vec<Snippet> {
    let mut snippets = Vec::new();
    let mut open = Vec::new();
    for token in tokens(source, SfcDialect::Svelte) {
        let MarkupToken::Braces(range) = token else {
            continue;
        };
        let expression = source[range.start + 1..range.end - 1].trim();
        if let Some(signature) = expression.strip_prefix("#snippet ")
            && let Some((name, _)) = signature.split_once('(')
            && let Some(name) = single_identifier(name.trim())
        {
            open.push(Snippet {
                range: range.start..range.end,
                name: name.to_owned(),
                signature: signature.to_owned(),
            });
        } else if expression == "/snippet"
            && let Some(mut snippet) = open.pop()
            && open.is_empty()
        {
            snippet.range.end = range.end;
            snippets.push(snippet);
        }
    }
    snippets
}
