use std::collections::{BTreeMap, BTreeSet};

use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{BindingPattern, Statement},
};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType, Span};

fn is_identifier(name: &str) -> bool {
    let allocator = Allocator::default();
    let source = format!("let {name};");
    let parsed = Parser::new(&allocator, &source, SourceType::ts().with_module(true)).parse();
    let [Statement::VariableDeclaration(declaration)] = parsed.program.body.as_slice() else {
        return false;
    };
    let [variable] = declaration.declarations.as_slice() else {
        return false;
    };
    parsed.diagnostics.is_empty()
        && matches!(&variable.id, BindingPattern::BindingIdentifier(id)
            if id.name == name && id.span.start == 4 && id.span.end as usize == 4 + name.len())
}

fn renamed_bindings(
    semantic: &Semantic<'_>,
    old_name: &str,
    is_definition: bool,
) -> BTreeSet<SymbolId> {
    let scoping = semantic.scoping();
    semantic
        .nodes()
        .iter()
        .filter_map(|node| {
            let local = match node.kind() {
                AstKind::ImportSpecifier(specifier)
                    if specifier.imported.span() == specifier.local.span =>
                {
                    &specifier.local
                }
                AstKind::ImportDefaultSpecifier(specifier) => &specifier.local,
                AstKind::ImportNamespaceSpecifier(specifier) => &specifier.local,
                AstKind::BindingIdentifier(binding) if is_definition => {
                    if matches!(
                        semantic.nodes().parent_kind(node.id()),
                        AstKind::ImportSpecifier(_)
                    ) {
                        return None;
                    }
                    binding
                }
                _ => return None,
            };
            let symbol = local.symbol_id.get()?;
            (local.name == old_name && scoping.symbol_scope_id(symbol) == scoping.root_scope_id())
                .then_some(symbol)
        })
        .collect()
}

fn rename_edits(
    semantic: &Semantic<'_>,
    old_name: &str,
    new_name: &str,
    is_definition: bool,
) -> Result<BTreeMap<(usize, usize), String>, String> {
    let bindings = renamed_bindings(semantic, old_name, is_definition);
    let scoping = semantic.scoping();
    let nodes = semantic.nodes();
    let mut edits = BTreeMap::new();
    let mut add = |span: Span, shorthand: bool| {
        let replacement = if shorthand {
            format!("{old_name}: {new_name}")
        } else {
            new_name.to_owned()
        };
        edits.insert((span.start as usize, span.end as usize), replacement);
    };
    for node in nodes.iter() {
        match node.kind() {
            AstKind::BindingIdentifier(id)
                if id.symbol_id.get().is_some_and(|id| bindings.contains(&id)) =>
            {
                let shorthand = nodes.ancestor_kinds(node.id()).take(2).any(|parent| {
                    matches!(parent, AstKind::BindingProperty(property)
                        if property.shorthand && property.key.span() == id.span)
                });
                add(id.span, shorthand);
            }
            AstKind::IdentifierReference(id) if id.name == old_name => {
                let Some(reference) = id.reference_id.get().map(|id| scoping.get_reference(id))
                else {
                    continue;
                };
                if reference
                    .symbol_id()
                    .is_some_and(|id| !bindings.contains(&id))
                {
                    continue;
                }
                if scoping
                    .find_binding(reference.scope_id(), new_name.into())
                    .is_some()
                {
                    return Err(format!(
                        "Renaming {old_name} to {new_name} would capture a reference"
                    ));
                }
                let shorthand = match nodes.parent_kind(node.id()) {
                    AstKind::ObjectProperty(property) => property.shorthand,
                    AstKind::AssignmentTargetPropertyIdentifier(property) => {
                        property.binding.span == id.span
                    }
                    _ => false,
                };
                add(id.span, shorthand);
            }
            AstKind::ImportSpecifier(specifier) => {
                if specifier
                    .imported
                    .identifier_name()
                    .is_some_and(|name| name == old_name)
                {
                    add(specifier.imported.span(), false);
                }
            }
            AstKind::ExportFromDeclaration(export) => {
                for specifier in &export.specifiers {
                    if specifier
                        .local
                        .identifier_name()
                        .is_some_and(|name| name == old_name)
                    {
                        add(specifier.local.span(), false);
                    }
                }
            }
            _ => {}
        }
    }
    if !bindings.is_empty()
        && scoping
            .get_binding(scoping.root_scope_id(), new_name.into())
            .is_some()
    {
        return Err(format!(
            "Renaming {old_name} to {new_name} would create a duplicate binding"
        ));
    }
    Ok(edits)
}

/// Rewrite references to the renamed symbol without changing shadowed locals or property keys.
pub(crate) fn rename_symbol_body(
    body: &str,
    old_name: &str,
    new_name: &str,
    is_definition: bool,
) -> Result<(String, usize), String> {
    if old_name.is_empty() || old_name == new_name || !body.contains(old_name) {
        return Ok((body.to_owned(), 0));
    }
    if !is_identifier(new_name) {
        return Err(format!("{new_name} is not a valid TypeScript identifier"));
    }

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, body, SourceType::ts()).parse();
    let parsed = if parsed.diagnostics.is_empty() {
        parsed
    } else {
        Parser::new(&allocator, body, SourceType::tsx()).parse()
    };
    if !parsed.diagnostics.is_empty() {
        return Err("Cannot rename a TypeScript body with syntax errors".to_owned());
    }
    let result = SemanticBuilder::new_compiler()
        .with_build_nodes(true)
        .build(&parsed.program);
    let edits = rename_edits(&result.semantic, old_name, new_name, is_definition)?;
    let count = edits.len();
    let mut rewritten = body.to_owned();
    for ((start, end), replacement) in edits.into_iter().rev() {
        rewritten.replace_range(start..end, &replacement);
    }
    Ok((rewritten, count))
}

#[cfg(test)]
mod tests {
    use super::rename_symbol_body;

    #[test]
    fn renames_only_the_target_binding_and_preserves_shorthand_keys() -> Result<(), String> {
        let body = "function old() {\n  const inner = (old: number) => ({ old });\n  return [old(), { old }, obj.old, 'old'];\n}";
        let expected = "function next() {\n  const inner = (old: number) => ({ old });\n  return [next(), { old: next }, obj.old, 'old'];\n}";
        assert_eq!(
            rename_symbol_body(body, "old", "next", true)?,
            (expected.to_owned(), 3)
        );
        Ok(())
    }

    #[test]
    fn renames_external_references_but_preserves_caller_locals_and_import_aliases()
    -> Result<(), String> {
        let body = "import { old as alias } from './dep';\nconst call = (old: number) => old;\nexport const result = <div>{old()}{alias()}</div>;";
        let expected = "import { next as alias } from './dep';\nconst call = (old: number) => old;\nexport const result = <div>{next()}{alias()}</div>;";
        assert_eq!(
            rename_symbol_body(body, "old", "next", false)?,
            (expected.to_owned(), 2)
        );
        assert!(
            rename_symbol_body("const f = (next: number) => old();", "old", "next", false).is_err()
        );
        Ok(())
    }
}
