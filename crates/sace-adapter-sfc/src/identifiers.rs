use std::collections::BTreeMap;
use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingIdentifier, BindingProperty, CallExpression, Expression, IdentifierReference,
    NewExpression, ObjectProperty,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use sace_model::EdgeKind;

use crate::script::{parse_program, span_range};

#[derive(Debug)]
pub(crate) struct IdentifierUse {
    pub name: String,
    pub range: Range<usize>,
    pub kind: EdgeKind,
    pub binding: bool,
    pub shorthand: bool,
}

struct Identifiers<'s> {
    scoping: &'s Scoping,
    uses: BTreeMap<usize, IdentifierUse>,
    special: BTreeMap<u32, EdgeKind>,
    shorthand: Option<u32>,
}

impl Identifiers<'_> {
    fn record(&mut self, name: &str, span: Span, kind: EdgeKind, binding: bool) {
        let range = span_range(span);
        self.uses.insert(
            range.start,
            IdentifierUse {
                name: name.to_owned(),
                range,
                kind,
                binding,
                shorthand: self.shorthand == Some(span.start),
            },
        );
    }

    fn root_reference(&self, identifier: &IdentifierReference<'_>) -> Option<EdgeKind> {
        let reference = self.scoping.get_reference(identifier.reference_id.get()?);
        if let Some(symbol) = reference.symbol_id()
            && self.scoping.symbol_scope_id(symbol) != self.scoping.root_scope_id()
        {
            return None;
        }
        Some(if reference.is_type() {
            EdgeKind::TypeRef
        } else {
            EdgeKind::References
        })
    }

    fn mark_callee(&mut self, callee: &Expression<'_>, kind: EdgeKind) {
        if let Expression::Identifier(identifier) = callee.get_inner_expression() {
            self.special.insert(identifier.span.start, kind);
        }
    }
}

impl<'a> Visit<'a> for Identifiers<'_> {
    fn visit_identifier_reference(&mut self, identifier: &IdentifierReference<'a>) {
        if let Some(kind) = self.root_reference(identifier) {
            let kind = self.special.remove(&identifier.span.start).unwrap_or(kind);
            self.record(identifier.name.as_str(), identifier.span, kind, false);
        }
    }

    fn visit_binding_identifier(&mut self, identifier: &BindingIdentifier<'a>) {
        if identifier.symbol_id.get().is_some_and(|symbol| {
            self.scoping.symbol_scope_id(symbol) == self.scoping.root_scope_id()
        }) {
            self.record(
                identifier.name.as_str(),
                identifier.span,
                EdgeKind::References,
                true,
            );
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        self.mark_callee(&call.callee, EdgeKind::Calls);
        walk::walk_call_expression(self, call);
    }

    fn visit_new_expression(&mut self, call: &NewExpression<'a>) {
        self.mark_callee(&call.callee, EdgeKind::Instantiates);
        walk::walk_new_expression(self, call);
    }

    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        let previous = self.shorthand;
        if property.shorthand {
            self.shorthand = Some(property.key.span().start);
        }
        walk::walk_object_property(self, property);
        self.shorthand = previous;
    }

    fn visit_binding_property(&mut self, property: &BindingProperty<'a>) {
        let previous = self.shorthand;
        if property.shorthand {
            self.shorthand = Some(property.key.span().start);
        }
        walk::walk_binding_property(self, property);
        self.shorthand = previous;
    }
}

pub(crate) fn identifiers(program: &oxc_ast::ast::Program<'_>) -> Vec<IdentifierUse> {
    let semantic = SemanticBuilder::new().build(program);
    let mut collector = Identifiers {
        scoping: semantic.semantic.scoping(),
        uses: BTreeMap::new(),
        special: BTreeMap::new(),
        shorthand: None,
    };
    collector.visit_program(program);
    collector.uses.into_values().collect()
}

pub(crate) fn expression_identifiers(source: &str, jsx: bool) -> Vec<IdentifierUse> {
    let source_type = if jsx {
        SourceType::tsx()
    } else {
        SourceType::ts()
    };
    let prefix = "const __sace_expression = (";
    let wrapped = format!("{prefix}{source}\n);");
    let allocator = Allocator::default();
    if let Ok(program) = parse_program(&allocator, &wrapped, source_type, true) {
        return identifiers(&program)
            .into_iter()
            .filter_map(|mut identifier| {
                if identifier.binding
                    || identifier.range.start < prefix.len()
                    || identifier.range.end > prefix.len() + source.len()
                {
                    return None;
                }
                identifier.range =
                    identifier.range.start - prefix.len()..identifier.range.end - prefix.len();
                Some(identifier)
            })
            .collect();
    }
    parse_program(&allocator, source, source_type, true)
        .map_or_else(|_| Vec::new(), |program| identifiers(&program))
}
