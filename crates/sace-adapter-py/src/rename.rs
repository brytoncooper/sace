use crate::{
    extract::{declarations, parse, parse_body},
    scope::Uses,
};
use ruff_python_ast::{Expr, Stmt};
use ruff_text_size::{Ranged, TextRange};
use std::collections::BTreeSet;

pub(crate) fn rename(
    body: &str,
    old: &str,
    new: &str,
    is_definition: bool,
) -> Result<(String, usize), String> {
    if old.is_empty() || old == new || !body.contains(old) {
        return Ok((body.to_string(), 0));
    }
    let candidate = format!("def {new}(): ...");
    if !parse(&candidate).is_some_and(|parsed| {
        parsed.has_no_syntax_errors()
            && matches!(parsed.syntax().body.as_slice(), [Stmt::FunctionDef(node)] if node.name.as_str() == new)
    }) {
        return Err(format!("rename_symbol_body: invalid Python identifier {new:?}"));
    }
    let (source, parsed, offset) =
        parse_body(body).ok_or("Python body exceeds Ruff's byte limit")?;
    if !parsed.has_no_syntax_errors() {
        let error = parsed.errors().first().map_or_else(
            || "unsupported Python syntax".to_string(),
            ToString::to_string,
        );
        return Err(format!("rename_symbol_body: cannot parse body: {error}"));
    }
    let statements = declarations(parsed.syntax(), offset);
    let uses = Uses::for_rename(statements, new);
    let mut ranges = BTreeSet::new();
    for access in uses.accesses {
        if access.name == old
            && !access.receiver
            && access.import.is_none_or(|import| {
                import.alias.asname.is_none() && import.alias.name.as_str() == old
            })
        {
            if access.captures_replacement {
                return Err(format!(
                    "rename_symbol_body: {new:?} is bound in a scope that uses {old:?}"
                ));
            }
            ranges.insert((access.name_range.start(), access.name_range.end()));
        }
    }
    for name in uses.alias_names.into_iter().chain(uses.global_names) {
        if name.as_str() == old {
            ranges.insert((name.start(), name.end()));
        }
    }
    if is_definition {
        for statement in statements {
            if let Some(range) = declaration_name(statement, old) {
                ranges.insert((range.start(), range.end()));
            }
        }
    }
    let mut result = body.to_string();
    for &(range_start, range_end) in ranges.iter().rev() {
        let start = usize::from(range_start)
            .checked_sub(offset)
            .ok_or("invalid Python name start")?;
        let end = usize::from(range_end)
            .checked_sub(offset)
            .ok_or("invalid Python name end")?;
        if source.get(usize::from(range_start)..usize::from(range_end)) != Some(old)
            || result.get(start..end) != Some(old)
        {
            return Err("Python rename range does not cover the original name".into());
        }
        result.replace_range(start..end, new);
    }
    Ok((result, ranges.len()))
}

fn declaration_name(statement: &Stmt, name: &str) -> Option<TextRange> {
    match statement {
        Stmt::FunctionDef(node) if node.name.as_str() == name => Some(node.name.range()),
        Stmt::ClassDef(node) if node.name.as_str() == name => Some(node.name.range()),
        Stmt::TypeAlias(node) => matching_name(&node.name, name),
        Stmt::Assign(node) => node
            .targets
            .iter()
            .find_map(|target| matching_name(target, name)),
        Stmt::AnnAssign(node) => matching_name(&node.target, name),
        _ => None,
    }
}

fn matching_name(expr: &Expr, name: &str) -> Option<TextRange> {
    let node = expr.as_name_expr()?;
    (node.id.as_str() == name).then(|| node.range())
}
