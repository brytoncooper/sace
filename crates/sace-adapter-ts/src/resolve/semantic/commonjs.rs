use std::collections::BTreeMap;

use oxc_ast::ast::{
    Argument, AssignmentTarget, BindingPattern, Expression, ObjectPropertyKind, Statement,
    TSModuleReference,
};
use oxc_semantic::{Semantic, SymbolId as BindingId};
use sace_model::SymbolMapEntry;

use super::{Module, Request, Target, reference_target, symbol_at};

fn is_global(semantic: &Semantic<'_>, expression: &Expression<'_>, name: &str) -> bool {
    let Expression::Identifier(id) = expression else {
        return false;
    };
    id.name == name
        && id.reference_id.get().is_some_and(|reference| {
            semantic
                .scoping()
                .get_reference(reference)
                .symbol_id()
                .is_none()
        })
}

fn require_specifier(semantic: &Semantic<'_>, expression: &Expression<'_>) -> Option<String> {
    let Expression::CallExpression(call) = expression else {
        return None;
    };
    let [Argument::StringLiteral(path)] = call.arguments.as_slice() else {
        return None;
    };
    is_global(semantic, &call.callee, "require").then(|| path.value.to_string())
}

pub(super) fn collect_require(
    statement: &Statement<'_>,
    semantic: &Semantic<'_>,
    bindings: &mut BTreeMap<BindingId, Target>,
) {
    let mut bind = |id: Option<BindingId>, specifier: String, names| {
        if let Some(id) = id {
            bindings.insert(id, Target::Import(Request { specifier, names }));
        }
    };
    match statement {
        Statement::VariableDeclaration(declaration) => {
            for declaration in &declaration.declarations {
                let Some(init) = &declaration.init else {
                    continue;
                };
                let Some(specifier) = require_specifier(semantic, init) else {
                    continue;
                };
                match &declaration.id {
                    BindingPattern::BindingIdentifier(id) => {
                        bind(id.symbol_id.get(), specifier, Vec::new());
                    }
                    BindingPattern::ObjectPattern(pattern) => {
                        for property in &pattern.properties {
                            if let (Some(name), Some(id)) = (
                                property.key.static_name(),
                                property.value.get_binding_identifier(),
                            ) {
                                bind(
                                    id.symbol_id.get(),
                                    specifier.clone(),
                                    vec![name.into_owned()],
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Statement::TSImportEqualsDeclaration(import) => {
            if let TSModuleReference::ExternalModuleReference(module) = &import.module_reference {
                bind(
                    import.id.symbol_id.get(),
                    module.expression.value.to_string(),
                    Vec::new(),
                );
            }
        }
        _ => {}
    }
}

fn module_exports(semantic: &Semantic<'_>, expression: &Expression<'_>) -> bool {
    matches!(expression, Expression::StaticMemberExpression(member)
        if member.property.name == "exports" && is_global(semantic, &member.object, "module"))
}

pub(super) fn collect_cjs_exports(
    statement: &Statement<'_>,
    semantic: &Semantic<'_>,
    maps: &[SymbolMapEntry],
    bindings: &BTreeMap<BindingId, Target>,
    module: &mut Module,
) {
    let Statement::ExpressionStatement(statement) = statement else {
        return;
    };
    let Expression::AssignmentExpression(assignment) = &statement.expression else {
        return;
    };
    if !assignment.operator.is_assign() {
        return;
    }
    let AssignmentTarget::StaticMemberExpression(left) = &assignment.left else {
        return;
    };
    let owner = symbol_at(maps, assignment.span.start)
        .cloned()
        .map(Target::Symbol);
    let target_of = |value: &Expression<'_>| {
        match value {
            Expression::Identifier(id) => reference_target(semantic, id, bindings).cloned(),
            _ => None,
        }
        .or_else(|| owner.clone())
    };

    if is_global(semantic, &left.object, "exports") || module_exports(semantic, &left.object) {
        if let Some(target) = target_of(&assignment.right) {
            module
                .exports
                .insert(left.property.name.to_string(), target);
        }
    } else if left.property.name == "exports" && is_global(semantic, &left.object, "module") {
        if let Some(target) = target_of(&assignment.right) {
            module.exports.insert("default".to_owned(), target);
        }
        if let Expression::ObjectExpression(object) = &assignment.right {
            for item in &object.properties {
                if let ObjectPropertyKind::ObjectProperty(property) = item
                    && let Some(name) = property.key.static_name()
                    && let Some(target) = target_of(&property.value)
                {
                    module.exports.insert(name.into_owned(), target);
                }
            }
        }
    }
}
