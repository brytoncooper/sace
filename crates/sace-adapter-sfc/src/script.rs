use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, BindingPattern, Declaration, ExportDefaultDeclarationKind, Expression,
    ObjectExpression, ObjectPropertyKind, Statement, TSSignature, TSType, VariableDeclaration,
    VariableDeclarationKind,
};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType, Span};

use crate::{BlockKind, SfcDialect};

#[derive(Debug)]
pub(crate) struct StatementPart {
    pub range: Range<usize>,
    pub significant: usize,
    pub kind: &'static str,
    pub namespace: &'static str,
    pub name: String,
    pub surface: String,
    pub exported: bool,
    pub doc: String,
}

impl StatementPart {
    fn new(kind: &'static str, namespace: &'static str, name: impl Into<String>) -> Self {
        Self {
            range: 0..0,
            significant: 0,
            kind,
            namespace,
            name: name.into(),
            surface: String::new(),
            exported: false,
            doc: String::new(),
        }
    }
}

pub(crate) fn span_range(span: Span) -> Range<usize> {
    span.start as usize..span.end as usize
}

pub(crate) fn source_type(dialect: SfcDialect, lang: Option<&str>) -> SourceType {
    match lang {
        Some("tsx") => SourceType::tsx(),
        Some("jsx") => SourceType::jsx(),
        Some("ts" | "typescript" | "mts" | "cts") => SourceType::ts(),
        None if dialect == SfcDialect::Astro => SourceType::ts(),
        _ => SourceType::mjs(),
    }
}

pub(crate) fn parse_program<'a>(
    allocator: &'a Allocator,
    source: &'a str,
    source_type: SourceType,
    allow_return: bool,
) -> Result<oxc_ast::ast::Program<'a>, String> {
    let parsed = Parser::new(allocator, source, source_type)
        .with_options(ParseOptions {
            allow_return_outside_function: allow_return,
            ..ParseOptions::default()
        })
        .parse();
    if let Some(error) = parsed.diagnostics.first() {
        return Err(error.to_string());
    }
    Ok(parsed.program)
}

pub(crate) fn script_parts(
    source: &str,
    lang: Option<&str>,
    dialect: SfcDialect,
    block: BlockKind,
) -> Result<Vec<StatementPart>, String> {
    let allocator = Allocator::default();
    let program = parse_program(
        &allocator,
        source,
        source_type(dialect, lang),
        block == BlockKind::Frontmatter,
    )?;
    let mut parts = Vec::new();
    let mut cursor = 0;
    for directive in &program.directives {
        let span = span_range(directive.span);
        let mut part = StatementPart::new("statement", "value", "directive");
        part.range = cursor..span.end;
        part.significant = span.start;
        cursor = span.end;
        parts.push(part);
    }
    for statement in &program.body {
        let span = span_range(statement.span());
        let mut part = statement_part(statement, source, dialect, block);
        part.range = cursor..span.end;
        part.significant = span.start;
        part.doc = program
            .comments
            .get(
                ..program
                    .comments
                    .partition_point(|comment| comment.span.end <= statement.span().start),
            )
            .and_then(|comments| comments.last())
            .filter(|comment| comment.attached_to == statement.span().start)
            .and_then(|comment| source.get(span_range(comment.span)))
            .and_then(|comment| comment.strip_prefix("/**")?.strip_suffix("*/"))
            .map_or_else(String::new, |doc| {
                doc.lines()
                    .map(|line| line.trim().trim_start_matches('*').trim())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_owned()
            });
        cursor = span.end;
        parts.push(part);
    }
    if cursor < source.len()
        && let Some(last) = parts.last_mut()
    {
        // Keep trailing script trivia inside the script, including comments before the close.
        last.range.end = source.len();
    }
    Ok(parts)
}

fn statement_part(
    statement: &Statement<'_>,
    source: &str,
    dialect: SfcDialect,
    block: BlockKind,
) -> StatementPart {
    let (declaration, exported) = match statement {
        Statement::ExportDeclaration(export) => (Some(&export.declaration), true),
        _ => (statement.as_declaration(), false),
    };
    let mut part = if let Some(declaration) = declaration {
        declaration_part(declaration, source, dialect, block, exported)
    } else {
        match statement {
            Statement::ImportDeclaration(import) => {
                let mut part = StatementPart::new(
                    "import",
                    "value",
                    format!("import:{}", import.source.value),
                );
                part.surface = compact(source, import.span);
                part
            }
            Statement::ExportDefaultDeclaration(export) => {
                let mut part = StatementPart::new("export_default", "value", "default");
                part.exported = true;
                match &export.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                        let signature_end = function
                            .body
                            .as_ref()
                            .map_or(function.span.end, |body| body.span.start);
                        part.surface = compact(source, Span::new(export.span.start, signature_end));
                    }
                    ExportDefaultDeclarationKind::ObjectExpression(options)
                        if dialect == SfcDialect::Vue =>
                    {
                        part.kind = "vue_options";
                        part.surface = vue_options(options, source);
                    }
                    _ => part.surface = compact(source, export.span),
                }
                part
            }
            Statement::ExportNamedDeclaration(_)
            | Statement::ExportAllDeclaration(_)
            | Statement::ExportFromDeclaration(_) => {
                let mut part = StatementPart::new("export", "value", "export");
                part.exported = true;
                part.surface = compact(source, statement.span());
                part
            }
            Statement::LabeledStatement(label)
                if dialect == SfcDialect::Svelte && label.label.name == "$" =>
            {
                StatementPart::new("reactive", "value", "$:")
            }
            Statement::ExpressionStatement(expression) if dialect == SfcDialect::Vue => {
                let mut part = StatementPart::new("statement", "value", "statement");
                if let Some((kind, surface)) = vue_macro(&expression.expression, source) {
                    part.kind = kind;
                    kind.trim_start_matches("vue_").clone_into(&mut part.name);
                    part.surface = surface;
                    part.exported = true;
                }
                part
            }
            _ => StatementPart::new("statement", "value", "statement"),
        }
    };
    part.exported |= exported;
    part
}

fn declaration_part(
    declaration: &Declaration<'_>,
    source: &str,
    dialect: SfcDialect,
    block: BlockKind,
    exported: bool,
) -> StatementPart {
    let (mut part, signature) = match declaration {
        Declaration::VariableDeclaration(variable) => {
            return variable_part(variable, source, dialect, block, exported);
        }
        Declaration::FunctionDeclaration(function) => {
            let part = StatementPart::new(
                "function",
                "value",
                function
                    .id
                    .as_ref()
                    .map_or("function", |id| id.name.as_str()),
            );
            let signature_end = function
                .body
                .as_ref()
                .map_or(function.span.end, |body| body.span.start);
            (part, Span::new(function.span.start, signature_end))
        }
        Declaration::ClassDeclaration(class) => (
            StatementPart::new(
                "class",
                "value",
                class.id.as_ref().map_or("class", |id| id.name.as_str()),
            ),
            Span::new(class.span.start, class.body.span.start),
        ),
        Declaration::TSInterfaceDeclaration(interface) => {
            let name = interface.id.name.as_str();
            let kind = if dialect == SfcDialect::Astro && name == "Props" {
                "props"
            } else {
                "interface"
            };
            let mut part = StatementPart::new(kind, "type", name);
            part.surface = type_members(&interface.body.body, source, "prop");
            if !interface.extends.is_empty() {
                let heritage = interface
                    .extends
                    .iter()
                    .map(|parent| compact(source, parent.span))
                    .collect::<Vec<_>>()
                    .join(", ");
                part.surface = [format!("extends {heritage}"), part.surface].join("\n");
            }
            return part;
        }
        Declaration::TSTypeAliasDeclaration(alias) => {
            let name = alias.id.name.as_str();
            let kind = if dialect == SfcDialect::Astro && name == "Props" {
                "props"
            } else {
                "type"
            };
            let mut part = StatementPart::new(kind, "type", name);
            part.surface = type_surface(&alias.type_annotation, source, "prop");
            return part;
        }
        Declaration::TSEnumDeclaration(enumeration) => (
            StatementPart::new("enum", "type", enumeration.id.name.as_str()),
            enumeration.span,
        ),
        Declaration::TSNamespaceDeclaration(namespace) => (
            StatementPart::new("namespace", "type", namespace.id.name.as_str()),
            namespace.span,
        ),
        _ => (
            StatementPart::new("statement", "value", "statement"),
            declaration.span(),
        ),
    };
    part.surface = compact(source, signature);
    part
}

fn variable_part(
    variable: &VariableDeclaration<'_>,
    source: &str,
    dialect: SfcDialect,
    block: BlockKind,
    exported: bool,
) -> StatementPart {
    let names = variable
        .declarations
        .iter()
        .flat_map(|binding| binding.id.get_binding_identifiers())
        .map(|id| id.name.as_str())
        .collect::<Vec<_>>();
    let kind = if dialect == SfcDialect::Vue {
        variable.kind.as_str()
    } else {
        "variable"
    };
    let mut part = StatementPart::new(
        kind,
        "value",
        if names.is_empty() {
            kind.to_owned()
        } else {
            names.join(", ")
        },
    );
    let mut face = BTreeSet::new();
    for binding in &variable.declarations {
        if let Some(init) = &binding.init {
            let init = init.get_inner_expression();
            match dialect {
                SfcDialect::Vue => {
                    if let Some((kind, surface)) = vue_macro(init, source) {
                        part.kind = kind;
                        part.exported = true;
                        face.extend(surface.lines().map(str::to_owned));
                    }
                }
                SfcDialect::Svelte
                    if block == BlockKind::Script
                        && matches!(init, Expression::CallExpression(call) if matches!(&call.callee, Expression::Identifier(id) if id.name == "$props")) =>
                {
                    part.exported = true;
                    if let Some(annotation) = &binding.type_annotation {
                        face.extend(
                            type_surface(&annotation.type_annotation, source, "prop")
                                .lines()
                                .map(str::to_owned),
                        );
                    } else if let BindingPattern::ObjectPattern(object) = &binding.id {
                        for property in &object.properties {
                            if let Some(name) = property.key.static_name() {
                                let optional =
                                    matches!(property.value, BindingPattern::AssignmentPattern(_));
                                face.insert(prop_line(&name, optional, "unknown"));
                            }
                        }
                    }
                }
                SfcDialect::Astro
                    if block == BlockKind::Frontmatter
                        && matches!(init, Expression::StaticMemberExpression(member) if member.property.name == "props" && matches!(&member.object, Expression::Identifier(id) if id.name == "Astro")) =>
                {
                    part.kind = "props_binding";
                    face.insert("prop-type Props".to_owned());
                }
                _ => {}
            }
        }
        if exported
            && dialect == SfcDialect::Svelte
            && block == BlockKind::Script
            && variable.kind == VariableDeclarationKind::Let
        {
            let annotation = binding.type_annotation.as_ref().map_or_else(
                || {
                    binding
                        .init
                        .as_ref()
                        .map_or("unknown".to_owned(), |init| runtime_type(init, source))
                },
                |annotation| compact(source, annotation.type_annotation.span()),
            );
            for id in binding.id.get_binding_identifiers() {
                face.insert(prop_line(
                    id.name.as_str(),
                    binding.init.is_some(),
                    &annotation,
                ));
            }
        }
    }
    if face.is_empty() && exported {
        for binding in &variable.declarations {
            let end = binding
                .init
                .as_ref()
                .map_or(binding.span.end, |init| init.span().start);
            let signature = compact(source, Span::new(binding.span.start, end));
            face.insert(format!(
                "export {} {}",
                variable.kind.as_str(),
                signature.trim_end_matches('=').trim_end()
            ));
        }
    }
    part.surface = face.into_iter().collect::<Vec<_>>().join("\n");
    part
}

fn vue_macro(expression: &Expression<'_>, source: &str) -> Option<(&'static str, String)> {
    let Expression::CallExpression(call) = expression.get_inner_expression() else {
        return None;
    };
    let Expression::Identifier(callee) = &call.callee else {
        return None;
    };
    let first_arg = || call.arguments.first().and_then(Argument::as_expression);
    let first_type = || call.type_arguments.as_ref()?.params.first();
    let (kind, prefix) = match callee.name.as_str() {
        "withDefaults" => {
            let (kind, face) = vue_macro(first_arg()?, source)?;
            let defaults = call.arguments.get(1).and_then(Argument::as_expression);
            return Some((kind, vue_defaults(&face, defaults)));
        }
        "defineProps" => ("vue_props", "prop"),
        "defineEmits" => ("vue_emits", "emit"),
        "defineSlots" => ("vue_slots", "slot"),
        "defineExpose" => ("vue_expose", "expose"),
        "defineOptions" => ("vue_options", "option"),
        "defineModel" => {
            let name = match call.arguments.first() {
                Some(Argument::StringLiteral(name)) => name.value.as_str(),
                _ => "modelValue",
            };
            let ty =
                first_type().map_or_else(|| "unknown".to_owned(), |ty| compact(source, ty.span()));
            return Some((
                "vue_model",
                format!("{}\nemit update:{name}: {ty}", prop_line(name, true, &ty)),
            ));
        }
        _ => return None,
    };
    let face = first_type().map_or_else(
        || {
            first_arg().map_or_else(String::new, |expression| {
                runtime_surface(expression, source, prefix)
            })
        },
        |ty| type_surface(ty, source, prefix),
    );
    Some((kind, face))
}

fn vue_defaults(face: &str, defaults: Option<&Expression<'_>>) -> String {
    let Some(Expression::ObjectExpression(defaults)) = defaults else {
        return face.to_owned();
    };
    let defaults = object_properties(defaults);
    face.lines()
        .map(|line| {
            if let Some((name, ty)) = line
                .strip_prefix("prop ")
                .and_then(|line| line.split_once(": "))
                && defaults.contains_key(name)
            {
                prop_line(name, true, ty)
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn vue_options(options: &ObjectExpression<'_>, source: &str) -> String {
    object_properties(options)
        .into_iter()
        .filter_map(|(name, value)| {
            let prefix = match name.as_str() {
                "props" => "prop",
                "emits" => "emit",
                _ => return None,
            };
            Some(runtime_surface(value, source, prefix))
        })
        .filter(|surface| !surface.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn object_properties<'a, 'b>(
    object: &'b ObjectExpression<'a>,
) -> BTreeMap<String, &'b Expression<'a>> {
    object
        .properties
        .iter()
        .filter_map(|property| {
            let ObjectPropertyKind::ObjectProperty(property) = property else {
                return None;
            };
            Some((property.key.static_name()?.into_owned(), &property.value))
        })
        .collect()
}

fn runtime_surface(expression: &Expression<'_>, source: &str, prefix: &str) -> String {
    let mut face = BTreeSet::new();
    match expression {
        Expression::ObjectExpression(object) => {
            for (name, value) in object_properties(object) {
                if prefix == "prop" {
                    let (required, ty) = if let Expression::ObjectExpression(options) = value {
                        let options = object_properties(options);
                        let required = matches!(options.get("required"), Some(Expression::BooleanLiteral(flag)) if flag.value);
                        let ty = options
                            .get("type")
                            .map_or_else(|| "unknown".to_owned(), |ty| runtime_type(ty, source));
                        (required, ty)
                    } else {
                        (false, runtime_type(value, source))
                    };
                    face.insert(prop_line(&name, !required, &ty));
                } else {
                    face.insert(format!("{prefix} {name}"));
                }
            }
        }
        Expression::ArrayExpression(array) => {
            for element in &array.elements {
                if let Some(Expression::StringLiteral(name)) = element.as_expression() {
                    let name = name.value.as_str();
                    face.insert(if prefix == "prop" {
                        prop_line(name, true, "unknown")
                    } else {
                        format!("{prefix} {name}")
                    });
                }
            }
        }
        _ => {
            face.insert(format!(
                "{prefix}-shape {}",
                compact(source, expression.span())
            ));
        }
    }
    face.into_iter().collect::<Vec<_>>().join("\n")
}

fn runtime_type(expression: &Expression<'_>, source: &str) -> String {
    match expression {
        Expression::Identifier(id) => match id.name.as_str() {
            "String" => "string".to_owned(),
            "Number" => "number".to_owned(),
            "Boolean" => "boolean".to_owned(),
            "Array" => "unknown[]".to_owned(),
            "Object" => "object".to_owned(),
            _ => compact(source, expression.span()),
        },
        Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => "string".to_owned(),
        Expression::NumericLiteral(_) => "number".to_owned(),
        Expression::BooleanLiteral(_) => "boolean".to_owned(),
        _ => compact(source, expression.span()),
    }
}

fn type_surface(ty: &TSType<'_>, source: &str, prefix: &str) -> String {
    if let TSType::TSTypeLiteral(literal) = ty {
        type_members(&literal.members, source, prefix)
    } else {
        format!("{prefix}-type {}", compact(source, ty.span()))
    }
}

fn type_members(signatures: &[TSSignature<'_>], source: &str, prefix: &str) -> String {
    signatures
        .iter()
        .map(|signature| {
            if let TSSignature::TSPropertySignature(property) = signature
                && let Some(name) = property.key.static_name()
            {
                let ty = property.type_annotation.as_ref().map_or_else(
                    || "unknown".to_owned(),
                    |annotation| compact(source, annotation.type_annotation.span()),
                );
                let optional = if property.optional { "?" } else { "" };
                format!("{prefix} {name}{optional}: {ty}")
            } else {
                format!(
                    "{prefix}-signature {}",
                    compact(source, signature.span()).trim_end_matches(';')
                )
            }
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join("\n")
}

fn prop_line(name: &str, optional: bool, ty: &str) -> String {
    let marker = if optional { "?" } else { "" };
    format!("prop {name}{marker}: {ty}")
}

fn compact(source: &str, span: Span) -> String {
    source
        .get(span_range(span))
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
