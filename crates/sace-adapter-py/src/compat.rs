use crate::extract;
use ruff_python_ast::token::{Token, TokenKind};
use ruff_python_ast::{Parameter, ParameterWithDefault, Stmt, StmtFunctionDef};
use ruff_text_size::{Ranged, TextRange};
use sace_engine::CompatClass;
use sace_model::Contract;

#[derive(Debug, Clone, Copy)]
struct Surface<'a> {
    source: &'a str,
    tokens: &'a [Token],
}

impl<'a> Surface<'a> {
    fn tokens(self, range: TextRange) -> impl Iterator<Item = &'a str> {
        self.tokens
            .iter()
            .filter(move |token| range.contains_range(token.range()))
            .filter(|token| {
                !matches!(
                    token.kind(),
                    TokenKind::Comment
                        | TokenKind::Newline
                        | TokenKind::NonLogicalNewline
                        | TokenKind::Indent
                        | TokenKind::Dedent
                        | TokenKind::EndOfFile
                )
            })
            .map(move |token| extract::slice(self.source, token.range()))
    }

    fn same<T: Ranged>(self, left: Option<&T>, other: Surface<'_>, right: Option<&T>) -> bool {
        match (left, right) {
            (Some(left), Some(right)) => self.tokens(left.range()).eq(other.tokens(right.range())),
            (None, None) => true,
            _ => false,
        }
    }

    fn same_list<T: Ranged>(self, left: &[T], other: Surface<'_>, right: &[T]) -> bool {
        left.len() == right.len()
            && left
                .iter()
                .zip(right)
                .all(|(left, right)| self.same(Some(left), other, Some(right)))
    }
}

pub(crate) fn compatible(old: &Contract, new: &Contract, language: &str) -> CompatClass {
    if old.contract_hash == new.contract_hash {
        return CompatClass::Identical;
    }
    if old.language != language || new.language != language {
        return CompatClass::Unknown;
    }
    let (old_source, new_source) = (
        without_boundary_lines(&old.surface),
        without_boundary_lines(&new.surface),
    );
    let (Some(old), Some(new)) = (extract::parse(&old_source), extract::parse(&new_source)) else {
        return CompatClass::Unknown;
    };
    if !old.has_no_syntax_errors() || !new.has_no_syntax_errors() {
        return CompatClass::Unknown;
    }
    let ([old_node], [new_node]) = (old.syntax().body.as_slice(), new.syntax().body.as_slice())
    else {
        return CompatClass::Unknown;
    };
    let old_surface = Surface {
        source: &old_source,
        tokens: old.tokens(),
    };
    let new_surface = Surface {
        source: &new_source,
        tokens: new.tokens(),
    };
    if declarations_compatible(old_surface, old_node, new_surface, new_node) {
        CompatClass::Compatible
    } else {
        CompatClass::Breaking
    }
}

fn without_boundary_lines(surface: &str) -> String {
    surface
        .lines()
        .filter(|line| !line.starts_with("provides ") && !line.starts_with("consumes "))
        .collect::<Vec<_>>()
        .join("\n")
}

fn declarations_compatible(old: Surface<'_>, left: &Stmt, new: Surface<'_>, right: &Stmt) -> bool {
    match (left, right) {
        (Stmt::FunctionDef(left), Stmt::FunctionDef(right)) => {
            functions_compatible(old, left, new, right)
        }
        (Stmt::ClassDef(left), Stmt::ClassDef(right)) => {
            left.name.as_str() == right.name.as_str()
                && old.same_list(&left.decorator_list, new, &right.decorator_list)
                && old.same(
                    left.type_params.as_deref(),
                    new,
                    right.type_params.as_deref(),
                )
                && old.same(left.arguments.as_deref(), new, right.arguments.as_deref())
                && left
                    .body
                    .iter()
                    .filter_map(|member| member_name(member).map(|name| (name, member)))
                    .all(|(name, member)| {
                        right
                            .body
                            .iter()
                            .rev()
                            .find(|candidate| member_name(candidate) == Some(name))
                            .is_some_and(|candidate| {
                                declarations_compatible(old, member, new, candidate)
                            })
                    })
        }
        (Stmt::AnnAssign(left), Stmt::AnnAssign(right)) => {
            old.same(Some(&*left.target), new, Some(&*right.target))
                && old.same(
                    Some(left.annotation.as_ref()),
                    new,
                    Some(right.annotation.as_ref()),
                )
                && (left.value.is_none() || right.value.is_some())
        }
        _ => old.same(Some(left), new, Some(right)),
    }
}

fn member_name(node: &Stmt) -> Option<&str> {
    match node {
        Stmt::FunctionDef(function) => Some(function.name.as_str()),
        Stmt::ClassDef(class) => Some(class.name.as_str()),
        Stmt::AnnAssign(assignment) => assignment
            .target
            .as_name_expr()
            .map(|name| name.id.as_str()),
        Stmt::Assign(assignment) if assignment.targets.len() == 1 => assignment
            .targets
            .first()?
            .as_name_expr()
            .map(|name| name.id.as_str()),
        _ => None,
    }
}

fn functions_compatible(
    old: Surface<'_>,
    left: &StmtFunctionDef,
    new: Surface<'_>,
    right: &StmtFunctionDef,
) -> bool {
    if left.is_async != right.is_async
        || left.name.as_str() != right.name.as_str()
        || !old.same_list(&left.decorator_list, new, &right.decorator_list)
        || !old.same(left.returns.as_deref(), new, right.returns.as_deref())
        || !old.same(
            left.type_params.as_deref(),
            new,
            right.type_params.as_deref(),
        )
    {
        return false;
    }
    let (left, right) = (&left.parameters, &right.parameters);
    let old_pos: Vec<_> = left.posonlyargs.iter().chain(&left.args).collect();
    let new_pos: Vec<_> = right.posonlyargs.iter().chain(&right.args).collect();
    let new_pos_only = right.posonlyargs.len();
    if old_pos.len() > new_pos.len()
        || new_pos_only > left.posonlyargs.len()
        || !old_pos
            .iter()
            .zip(&new_pos)
            .all(|(left, right)| parameter_compatible(old, left, new, right))
    {
        return false;
    }
    if new_pos
        .iter()
        .skip(old_pos.len())
        .any(|parameter| left.vararg.is_some() || parameter.default.is_none())
        || !variadic_compatible(old, left.vararg.as_deref(), new, right.vararg.as_deref())
        || !variadic_compatible(old, left.kwarg.as_deref(), new, right.kwarg.as_deref())
    {
        return false;
    }
    for parameter in &left.kwonlyargs {
        let name = parameter.parameter.name.as_str();
        let replacement = right
            .kwonlyargs
            .iter()
            .chain(&right.args)
            .find(|candidate| candidate.parameter.name.as_str() == name);
        if !replacement
            .is_some_and(|candidate| parameter_compatible(old, parameter, new, candidate))
        {
            return false;
        }
    }
    right.kwonlyargs.iter().all(|parameter| {
        parameter.default.is_some()
            || left
                .kwonlyargs
                .iter()
                .any(|old| old.parameter.name.as_str() == parameter.parameter.name.as_str())
    })
}

fn parameter_compatible(
    old: Surface<'_>,
    left: &ParameterWithDefault,
    new: Surface<'_>,
    right: &ParameterWithDefault,
) -> bool {
    left.parameter.name.as_str() == right.parameter.name.as_str()
        && old.same(
            left.parameter.annotation.as_deref(),
            new,
            right.parameter.annotation.as_deref(),
        )
        && (left.default.is_none() || right.default.is_some())
}

fn variadic_compatible(
    old: Surface<'_>,
    left: Option<&Parameter>,
    new: Surface<'_>,
    right: Option<&Parameter>,
) -> bool {
    left.is_none_or(|left| {
        right.is_some_and(|right| {
            old.same(left.annotation.as_deref(), new, right.annotation.as_deref())
        })
    })
}
