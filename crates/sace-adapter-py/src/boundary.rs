use ruff_python_ast::visitor::{Visitor, walk_decorator, walk_expr, walk_stmt};
use ruff_python_ast::{Decorator, Expr, ExprCall, FStringPartRef, InterpolatedStringElement, Stmt};
use sace_engine::bridges::sql_tables_of_statement;
use std::collections::BTreeSet;

const HTTP_VERBS: &[&str] = &["get", "post", "put", "patch", "delete", "head", "options"];

#[derive(Debug, Default)]
struct Boundary {
    lines: BTreeSet<String>,
}

impl Boundary {
    fn routes(&mut self, call: &ExprCall, method: &str, relative: bool, allow_methods: bool) {
        let Some(path) = call.arguments.args.first().and_then(literal) else {
            return;
        };
        let methods = allow_methods
            .then(|| call.arguments.find_keyword("methods"))
            .flatten()
            .map(|keyword| match &keyword.value {
                Expr::List(list) => list.elts.as_slice(),
                Expr::Tuple(tuple) => tuple.elts.as_slice(),
                Expr::Set(set) => set.elts.as_slice(),
                _ => &[],
            })
            .unwrap_or_default()
            .iter()
            .filter_map(literal)
            .collect::<Vec<_>>();
        if methods.is_empty() {
            self.route(method, &path, relative);
        } else {
            for method in methods {
                self.route(&method, &path, relative);
            }
        }
    }

    fn route(&mut self, method: &str, path: &str, relative: bool) {
        let path = path.trim();
        let path = if relative {
            format!(
                "/{}",
                path.trim_start_matches('^')
                    .trim_end_matches('$')
                    .trim_start_matches('/')
            )
        } else {
            path.to_string()
        };
        if !path.starts_with('/') || path.len() > 512 || path.chars().any(char::is_whitespace) {
            return;
        }
        let path = path
            .split('/')
            .map(|part| {
                if part.contains(['(', ')', '[', ']', '\\', '?', '*', '+', '|'])
                    || (part.starts_with('<') && part.ends_with('>'))
                {
                    "{p}"
                } else {
                    part
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        let verb = method.to_ascii_lowercase();
        let verb = if HTTP_VERBS.contains(&verb.as_str()) {
            verb.to_ascii_uppercase()
        } else {
            "*".into()
        };
        self.lines.insert(format!("provides http:{verb}:{path}"));
    }

    fn env(&mut self, value: &Expr) {
        let Some(name) = literal(value) else { return };
        let Some(first) = name.as_bytes().first() else {
            return;
        };
        if name.len() <= 128
            && (first.is_ascii_alphabetic() || *first == b'_')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
        {
            self.lines.insert(format!("consumes env:{name}"));
        }
    }

    fn call(&mut self, call: &ExprCall) {
        let name = expression_name(&call.func);
        match name {
            Some("add_url_rule" | "add_api_route") => self.routes(call, "*", false, true),
            Some("path" | "re_path" | "url")
                if call.func.is_name_expr() && call.arguments.args.len() >= 2 =>
            {
                self.routes(call, "*", true, false);
            }
            _ => {}
        }
        let reads_env = name == Some("getenv")
            || (matches!(name, Some("get" | "setdefault" | "pop"))
                && call
                    .func
                    .as_attribute_expr()
                    .is_some_and(|attribute| expression_name(&attribute.value) == Some("environ")));
        if reads_env && let Some(argument) = call.arguments.args.first() {
            self.env(argument);
        }
    }
}

impl<'a> Visitor<'a> for Boundary {
    fn visit_decorator(&mut self, decorator: &'a Decorator) {
        if let Expr::Call(call) = &decorator.expression
            && let Some(attribute) = call.func.as_attribute_expr()
        {
            let name = attribute.attr.as_str();
            if HTTP_VERBS.contains(&name) {
                self.routes(call, name, false, false);
            } else if name == "websocket" {
                self.routes(call, "get", false, false);
            } else if matches!(name, "route" | "api_route") {
                self.routes(call, "get", false, true);
            }
        }
        walk_decorator(self, decorator);
    }

    fn visit_stmt(&mut self, statement: &'a Stmt) {
        if matches!(statement, Stmt::Expr(stmt) if stmt.value.is_string_literal_expr()) {
            return;
        }
        walk_stmt(self, statement);
    }

    fn visit_expr(&mut self, expression: &'a Expr) {
        match expression {
            Expr::Call(call) => self.call(call),
            Expr::Subscript(index) if expression_name(&index.value) == Some("environ") => {
                self.env(&index.slice);
            }
            Expr::StringLiteral(_) | Expr::FString(_) => {
                if let Some(text) = literal(expression) {
                    self.lines.extend(
                        sql_tables_of_statement(&text)
                            .into_iter()
                            .map(|key| format!("consumes {key}")),
                    );
                }
            }
            _ => {}
        }
        walk_expr(self, expression);
    }
}

fn expression_name(expression: &Expr) -> Option<&str> {
    match expression {
        Expr::Attribute(attribute) => Some(attribute.attr.as_str()),
        Expr::Name(name) => Some(name.id.as_str()),
        _ => None,
    }
}

fn literal(expression: &Expr) -> Option<String> {
    match expression {
        Expr::StringLiteral(string) => Some(string.value.to_str().to_string()),
        Expr::FString(string) => {
            let mut text = String::new();
            for part in &string.value {
                match part {
                    FStringPartRef::Literal(literal) => text.push_str(literal.as_str()),
                    FStringPartRef::FString(interpolated) => {
                        for element in &interpolated.elements {
                            match element {
                                InterpolatedStringElement::Literal(literal) => {
                                    text.push_str(&literal.value);
                                }
                                InterpolatedStringElement::Interpolation(_) => text.push_str("{p}"),
                            }
                        }
                    }
                }
            }
            Some(text)
        }
        _ => None,
    }
}

pub(crate) fn append(mut surface: String, statements: &[Stmt]) -> String {
    let mut boundary = Boundary::default();
    boundary.visit_body(statements);
    for line in boundary.lines {
        surface.push('\n');
        surface.push_str(&line);
    }
    surface
}
