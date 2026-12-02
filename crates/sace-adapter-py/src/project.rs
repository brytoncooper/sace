use crate::extract::{line_of, parse};
use ruff_python_ast::token::TokenKind;
use ruff_text_size::Ranged;
use sace_model::{Container, ProjectedContainer, Snapshot, SymbolMapEntry, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const METHOD_MARKER: &str = "pass  # sace:python-method=";

pub(crate) fn members<'a>(snapshot: &'a Snapshot, container: &Container) -> Vec<&'a SymbolVersion> {
    let mut seen = BTreeSet::new();
    let mut members: Vec<_> = container
        .members
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .filter_map(|id| snapshot.symbols.get(id))
        .filter(|symbol| symbol.alive && symbol.container_id == container.container_id)
        .collect();
    members.sort_by(|left, right| {
        (left.order_rank, &left.symbol_id).cmp(&(right.order_rank, &right.symbol_id))
    });
    members
}

#[derive(Debug, Default)]
struct Projection {
    text: String,
    map: Vec<SymbolMapEntry>,
}

impl Projection {
    fn push(&mut self, text: &str, symbol_id: Option<&str>, line_offset: u32) {
        if text.is_empty() {
            return;
        }
        let start_byte = self.text.len();
        self.text.push_str(text);
        self.map.push(SymbolMapEntry {
            start_byte,
            end_byte: self.text.len(),
            symbol_id: symbol_id.map(ToOwned::to_owned),
            line_offset,
        });
    }

    fn line_boundary(&mut self, next: &str) {
        if !self.text.is_empty()
            && !self.text.ends_with('\n')
            && !next.is_empty()
            && !next.starts_with(['\n', '\r'])
        {
            self.push("\n", None, 0);
        }
    }

    fn symbol(
        &mut self,
        symbol: &SymbolVersion,
        children: &[&SymbolVersion],
    ) -> Result<(), String> {
        let body = &symbol.body;
        let mut emitted = BTreeSet::new();
        let mut cursor = 0;
        let comment_prefix = METHOD_MARKER
            .strip_prefix("pass  ")
            .ok_or("invalid Python anchor marker")?;
        let parsed = parse(body).ok_or("Python symbol exceeds Ruff's byte limit")?;
        let children: BTreeMap<_, _> = children
            .iter()
            .map(|child| (child.symbol_id.as_str(), *child))
            .collect();
        for comment in parsed
            .tokens()
            .iter()
            .filter(|token| token.kind() == TokenKind::Comment)
        {
            let comment_start = usize::from(comment.start());
            let Some(start) = comment_start.checked_sub(METHOD_MARKER.len() - comment_prefix.len())
            else {
                continue;
            };
            if !body
                .get(start..)
                .is_some_and(|remaining| remaining.starts_with(METHOD_MARKER))
            {
                continue;
            }
            let tail = body.get(start + METHOD_MARKER.len()..).unwrap_or_default();
            let length = tail
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                .count();
            let id = tail.get(..length).unwrap_or_default();
            let prefix = body.get(cursor..start).unwrap_or_default();
            let indentation = prefix.rfind(['\n', '\r']).map_or(0, |index| index + 1);
            let indent = prefix.get(indentation..).unwrap_or_default();
            if !id.starts_with("sym_py_")
                || indent.is_empty()
                || !indent
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\x0c'))
            {
                continue;
            }
            let line_offset = line_of(body, cursor);
            cursor = start + METHOD_MARKER.len() + length;
            if let Some(child) = children.get(id) {
                if !emitted.insert(id) {
                    return Err(format!(
                        "duplicate Python method anchor {id} in {}",
                        symbol.display_name
                    ));
                }
                self.push(
                    prefix.get(..indentation).unwrap_or_default(),
                    Some(&symbol.symbol_id),
                    line_offset,
                );
                self.push(&child.body, Some(id), 1);
                // The native slice can begin with an inline comment after the method.
                let next = body
                    .get(cursor..)
                    .unwrap_or_default()
                    .trim_start_matches([' ', '\t', '\x0c']);
                if !next.starts_with('#') {
                    self.line_boundary(next);
                }
            } else {
                self.push(prefix, Some(&symbol.symbol_id), line_offset);
                self.push("pass", Some(&symbol.symbol_id), line_of(body, start));
            }
        }
        self.push(
            body.get(cursor..).unwrap_or_default(),
            Some(&symbol.symbol_id),
            line_of(body, cursor),
        );
        if let Some(child) = children
            .values()
            .find(|child| !emitted.contains(child.symbol_id.as_str()))
        {
            return Err(format!(
                "missing Python method anchor {} in {}",
                child.symbol_id, symbol.display_name
            ));
        }
        Ok(())
    }
}

pub(crate) fn symbol_source(snapshot: &Snapshot, symbol: &SymbolVersion) -> Result<String, String> {
    if symbol.kind != "class" {
        return Ok(symbol.body.clone());
    }
    let Some(container) = snapshot.containers.get(&symbol.container_id) else {
        return Ok(symbol.body.clone());
    };
    let children: Vec<_> = members(snapshot, container)
        .into_iter()
        .filter(|candidate| candidate.parent_id.as_deref() == Some(&symbol.symbol_id))
        .collect();
    let mut projected = Projection::default();
    projected.symbol(symbol, &children)?;
    Ok(projected.text)
}

pub(crate) fn project_container(
    snapshot: &Snapshot,
    container_id: &str,
) -> Result<ProjectedContainer, String> {
    let container = snapshot
        .containers
        .get(container_id)
        .ok_or_else(|| format!("Python container not found: {container_id}"))?;
    let mut projected = Projection::default();
    for header in &container.external_imports {
        projected.line_boundary(header);
        projected.push(header, None, 0);
    }
    let ordered = members(snapshot, container);
    let mut children = BTreeMap::<&str, Vec<_>>::new();
    for symbol in &ordered {
        if let Some(parent) = &symbol.parent_id {
            children.entry(parent).or_default().push(*symbol);
        }
    }
    for symbol in ordered
        .into_iter()
        .filter(|symbol| symbol.parent_id.is_none())
    {
        // A BOM and semicolon-delimited native statements can share a source line.
        let text = &projected.text;
        let inline = text == "\u{feff}"
            || (text.trim_end_matches([' ', '\t', '\x0c']).ends_with(';')
                && symbol
                    .source_line
                    .is_some_and(|line| line == line_of(text, text.len())));
        if !inline && !text.ends_with('\r') {
            projected.line_boundary(&symbol.body);
        }
        if symbol.kind == "class" {
            let children = children
                .remove(symbol.symbol_id.as_str())
                .unwrap_or_default();
            projected.symbol(symbol, &children)?;
        } else {
            projected.push(&symbol.body, Some(&symbol.symbol_id), 1);
        }
    }
    if let Some(parent) = children.keys().next() {
        return Err(format!("Python methods have no live class {parent}"));
    }
    let path = container.path_meta.clone();
    Ok(ProjectedContainer {
        files: BTreeMap::from([(path.clone(), projected.text)]),
        maps: BTreeMap::from([(path, projected.map)]),
    })
}
