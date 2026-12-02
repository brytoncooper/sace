use crate::extract::slice;
use ruff_python_ast::{Decorator, Expr, Number, Parameter, Stmt, StmtClassDef, StmtFunctionDef};
use ruff_text_size::Ranged;
use std::fmt::Write as _;

fn parameter(source: &str, parameter: &Parameter, default: Option<&Expr>) -> String {
    let mut text = parameter.name.as_str().to_string();
    if let Some(annotation) = &parameter.annotation {
        let _ = write!(text, ": {}", slice(source, annotation.range()));
    }
    if let Some(default) = default {
        let separator = if parameter.annotation.is_some() {
            " = "
        } else {
            "="
        };
        let _ = write!(text, "{separator}{}", slice(source, default.range()));
    }
    text
}

fn function_stub(source: &str, node: &StmtFunctionDef, indent: &str) -> String {
    let mut parts = Vec::new();
    let parameters = &node.parameters;
    for entry in &parameters.posonlyargs {
        parts.push(parameter(
            source,
            &entry.parameter,
            entry.default.as_deref(),
        ));
    }
    if !parameters.posonlyargs.is_empty() {
        parts.push("/".into());
    }
    for entry in &parameters.args {
        parts.push(parameter(
            source,
            &entry.parameter,
            entry.default.as_deref(),
        ));
    }
    if let Some(vararg) = &parameters.vararg {
        parts.push(format!("*{}", parameter(source, vararg, None)));
    } else if !parameters.kwonlyargs.is_empty() {
        parts.push("*".into());
    }
    for entry in &parameters.kwonlyargs {
        parts.push(parameter(
            source,
            &entry.parameter,
            entry.default.as_deref(),
        ));
    }
    if let Some(kwarg) = &parameters.kwarg {
        parts.push(format!("**{}", parameter(source, kwarg, None)));
    }
    let mut text = decorators(source, &node.decorator_list, indent);
    let keyword = if node.is_async { "async def" } else { "def" };
    let name = node.name.as_str();
    let generics = node
        .type_params
        .as_ref()
        .map_or("", |params| slice(source, params.range()));
    let _ = write!(
        text,
        "{indent}{keyword} {name}{generics}({})",
        parts.join(", ")
    );
    if let Some(returns) = &node.returns {
        let _ = write!(text, " -> {}", slice(source, returns.range()));
    }
    text.push_str(": ...");
    text
}

fn decorators(source: &str, nodes: &[Decorator], indent: &str) -> String {
    let mut text = String::new();
    for node in nodes {
        let _ = writeln!(text, "{indent}@{}", slice(source, node.expression.range()));
    }
    text
}

fn class_stub(source: &str, node: &StmtClassDef, indent: &str) -> String {
    let mut text = decorators(source, &node.decorator_list, indent);
    let generics = node
        .type_params
        .as_ref()
        .map_or("", |params| slice(source, params.range()));
    let arguments = node
        .arguments
        .as_ref()
        .map_or("", |args| slice(source, args.range()));
    let _ = write!(
        text,
        "{indent}class {}{generics}{arguments}:",
        node.name.as_str()
    );
    let inner = format!("{indent}    ");
    let mut members = Vec::new();
    for stmt in &node.body {
        match stmt {
            Stmt::FunctionDef(method) => members.push(function_stub(source, method, &inner)),
            Stmt::ClassDef(class) => members.push(class_stub(source, class, &inner)),
            Stmt::AnnAssign(assign) => {
                if let Some(name) = assign.target.as_name_expr() {
                    members.push(format!(
                        "{inner}{}",
                        surface(source, stmt, name.id.as_str())
                    ));
                }
            }
            Stmt::Assign(assign) => {
                for name in assign.targets.iter().filter_map(Expr::as_name_expr) {
                    members.push(format!("{inner}{} = ...", name.id));
                }
            }
            _ => {}
        }
    }
    if members.is_empty() {
        text.push_str(" ...");
    } else {
        text.push('\n');
        text.push_str(&members.join("\n"));
    }
    text
}

fn inferred_type(value: &Expr) -> Option<&'static str> {
    Some(match value {
        Expr::NoneLiteral(_) => "None",
        Expr::EllipsisLiteral(_) => "ellipsis",
        Expr::BooleanLiteral(_) => "bool",
        Expr::StringLiteral(_) | Expr::FString(_) => "str",
        Expr::BytesLiteral(_) => "bytes",
        Expr::List(_) | Expr::ListComp(_) => "list",
        Expr::Tuple(_) => "tuple",
        Expr::Dict(_) | Expr::DictComp(_) => "dict",
        Expr::Set(_) | Expr::SetComp(_) => "set",
        Expr::NumberLiteral(number) => match number.value {
            Number::Int(_) => "int",
            Number::Float(_) => "float",
            Number::Complex { .. } => "complex",
        },
        _ => return None,
    })
}

pub(crate) fn surface(source: &str, node: &Stmt, name: &str) -> String {
    match node {
        Stmt::FunctionDef(function) => function_stub(source, function, ""),
        Stmt::ClassDef(class) => class_stub(source, class, ""),
        Stmt::AnnAssign(assignment) if !name.is_empty() => {
            let default = if assignment.value.is_some() {
                " = ..."
            } else {
                ""
            };
            format!(
                "{name}: {}{default}",
                slice(source, assignment.annotation.range())
            )
        }
        Stmt::Assign(assignment) if !name.is_empty() => inferred_type(&assignment.value)
            .map_or_else(|| format!("{name} = ..."), |kind| format!("{name}: {kind}")),
        Stmt::TypeAlias(_) | Stmt::Import(_) | Stmt::ImportFrom(_) => {
            slice(source, node.range()).into()
        }
        _ => "...".into(),
    }
}
