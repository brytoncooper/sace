//! Declarative orchestration over canonical MCP tools.

use crate::{McpServer, ToolResponse, stage_batch::merge_warnings};
use sace_engine::WarningDelivery;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TxOptions {
    #[serde(rename = "ref")]
    ref_name: String,
    tx_id: Option<u64>,
    intent: Option<String>,
    auto_rebase: bool,
    auto_abort_on_error: bool,
    keep_tx_on_error: bool,
}

impl Default for TxOptions {
    fn default() -> Self {
        Self {
            ref_name: "main".into(),
            tx_id: None,
            intent: None,
            auto_rebase: true,
            auto_abort_on_error: true,
            keep_tx_on_error: false,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(default)]
    tx: TxOptions,
    steps: Vec<Value>,
}

#[derive(Deserialize)]
struct Step {
    id: Option<String>,
    op: Op,
    #[serde(flatten)]
    args: Map<String, Value>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Op {
    Head,
    Branch,
    List,
    Search,
    Grep,
    Callers,
    Read,
    Neighborhood,
    Diff,
    Edit,
    Create,
    Delete,
    Rename,
    Imports,
    Test,
    Commit,
    Abort,
}

impl Op {
    pub(crate) const NAMES: [&str; 17] = [
        "list",
        "head",
        "branch",
        "search",
        "grep",
        "callers",
        "read",
        "neighborhood",
        "diff",
        "edit",
        "create",
        "delete",
        "rename",
        "imports",
        "test",
        "commit",
        "abort",
    ];

    fn needs_tx(self) -> bool {
        matches!(
            self,
            Self::Edit
                | Self::Create
                | Self::Delete
                | Self::Rename
                | Self::Imports
                | Self::Commit
                | Self::Abort
        )
    }

    fn tool(self, container: bool, args: &Map<String, Value>, in_tx: bool) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Branch if args.get("action").and_then(Value::as_str) == Some("create") => {
                "create_branch"
            }
            Self::Branch => "list_branches",
            Self::List => "list_containers",
            Self::Search => "search_symbols",
            Self::Grep => "grep_graph",
            Self::Callers => "callers",
            Self::Read if container => "read_container",
            Self::Read => "read_symbols",
            Self::Neighborhood => "read_neighborhood",
            Self::Diff
                if in_tx
                    && !["from", "to", "commit_id"]
                        .iter()
                        .any(|key| args.contains_key(*key)) =>
            {
                "diff_tx"
            }
            Self::Diff => "diff_refs",
            Self::Edit if args.contains_key("old") || args.contains_key("new") => {
                "replace_in_symbol"
            }
            Self::Edit => "write_symbol",
            Self::Create if container => "create_container",
            Self::Create => "create_symbol",
            Self::Delete if container => "delete_container",
            Self::Delete => "delete_symbol",
            Self::Rename => "rename_symbol",
            Self::Imports => "update_container_imports",
            Self::Test => "run_tests",
            Self::Commit => "commit",
            Self::Abort => "abort",
        }
    }
}

struct Failure {
    code: &'static str,
    reason: String,
    fix_hint: &'static str,
    detail: Option<Box<Value>>,
}

impl Failure {
    fn new(code: &'static str, reason: impl Into<String>, fix_hint: &'static str) -> Self {
        Self {
            code,
            reason: reason.into(),
            fix_hint,
            detail: None,
        }
    }

    fn input(reason: impl Into<String>) -> Self {
        Self::new(
            "invalid_arguments",
            reason,
            "Follow the sgp operation's argument shape and set ref or tx_id under tx.",
        )
    }

    fn from_tool(tool: &str, detail: Value) -> Self {
        let reason = detail["error"]
            .as_str()
            .or_else(|| detail.pointer("/error/message").and_then(Value::as_str))
            .unwrap_or("the operation returned an unsuccessful result");
        let (code, hint) = match detail["code"].as_str() {
            _ if detail.get("hot_symbol").is_some() => (
                "conflict",
                "Repeated write conflicts on a hot symbol: inspect detail.hot_symbol.head_diff_preview, land a smaller slice, or split the hot symbol before retrying.",
            ),
            _ if has_conflicts(&detail) => (
                "conflict",
                "Inspect the conflicting symbols or containers in detail before retrying.",
            ),
            _ if clean_base_drift(&detail) => (
                "needs_rebase",
                "Refresh the transaction base and retry commit.",
            ),
            Some("forbidden") => (
                "forbidden",
                "Use credentials with the required role and a transaction owned by your session.",
            ),
            Some("lease_expired") => (
                "lease_expired",
                "Open a new transaction and retry the operation.",
            ),
            Some("write_conflict" | "stale_read_conflict") => (
                "conflict",
                "Read the fresh symbols in detail, resolve the conflicting changes and retry.",
            ),
            _ if tool == "run_tests" && detail["passed"] == false => (
                "test_failed",
                "Inspect the test output, fix the staged code, then rerun the pipeline.",
            ),
            _ if tool == "begin_tx" || reason.contains("ref not found") => (
                "invalid_ref",
                "Check tx.ref and use an existing branch for a new transaction.",
            ),
            _ => (
                "step_failed",
                "Inspect detail for the canonical tool's error and correct the step.",
            ),
        };
        Self {
            code,
            reason: reason.to_owned(),
            fix_hint: hint,
            detail: Some(Box::new(detail)),
        }
    }
}

#[derive(Default)]
struct Handles {
    ids: Vec<String>,
    indices: BTreeMap<String, usize>,
}

impl Handles {
    fn insert(&mut self, id: &str) -> String {
        let index = self.indices.entry(id.to_owned()).or_insert_with(|| {
            self.ids.push(id.to_owned());
            self.ids.len()
        });
        format!("@s{index}")
    }

    fn get(&self, handle: &str) -> Option<&str> {
        let index = handle
            .strip_prefix("@s")?
            .parse::<usize>()
            .ok()?
            .checked_sub(1)?;
        self.ids.get(index).map(String::as_str)
    }

    fn annotate(
        &mut self,
        result: &mut Value,
        ids: &mut BTreeSet<String>,
        paths: &mut BTreeSet<String>,
    ) {
        match result {
            Value::Object(fields) => {
                if let Some(id) = fields.get("symbol_id").and_then(Value::as_str) {
                    ids.insert(id.to_owned());
                    let handle = self.insert(id);
                    fields.insert("handle".into(), json!(handle));
                }
                if let Some(path) = fields.get("path").and_then(Value::as_str) {
                    paths.insert(path.to_owned());
                }
                fields
                    .values_mut()
                    .for_each(|value| self.annotate(value, ids, paths));
            }
            Value::Array(items) => {
                for value in items {
                    self.annotate(value, ids, paths);
                }
            }
            _ => {}
        }
    }
}

fn resolve_refs(
    value: &mut Value,
    prior: &BTreeMap<String, usize>,
    results: &[Value],
) -> Result<(), Failure> {
    match value {
        Value::String(text) if text.starts_with('$') => {
            let Some((id, field)) = text[1..].split_once('.') else {
                return Ok(());
            };
            if !valid_id(id) || !valid_id(field) {
                return Ok(());
            }
            *value = prior
                .get(id)
                .and_then(|index| results[*index]["result"].get(field))
                .cloned()
                .ok_or_else(|| {
                    Failure::new(
                        "bad_step_reference",
                        format!("unknown result field: {text}"),
                        "Use $step_id.field to reference a field from an earlier named step.",
                    )
                })?;
        }
        Value::Object(fields) => {
            for item in fields.values_mut() {
                resolve_refs(item, prior, results)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                resolve_refs(item, prior, results)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

struct Pipeline<D> {
    dispatch: D,
    tx: TxOptions,
    warnings: WarningDelivery,
    active_siblings: Option<Value>,
    handles: Handles,
    prior: BTreeMap<String, usize>,
    schemas: Value,
    results: Vec<Value>,
}

impl<D: FnMut(&str, Value) -> ToolResponse> Pipeline<D> {
    fn invoke(&mut self, tool: &str, params: Value) -> ToolResponse {
        let mut reply = (self.dispatch)(tool, params);
        merge_warnings(&mut self.warnings, std::mem::take(&mut reply.warnings));
        reply
    }

    fn resolve_symbol(&mut self, selector: &str) -> Result<String, Failure> {
        if selector.starts_with("@s") {
            return self.handles.get(selector).map(str::to_owned).ok_or_else(|| {
                Failure::new(
                    "unknown_handle",
                    format!("unknown symbol handle: {selector}"),
                    "Use a handle returned by an earlier step in this call, or use a symbol ID.",
                )
            });
        }
        let Some((path, name)) = selector.split_once("::") else {
            return Ok(selector.to_owned());
        };
        let mut args = json!({ "path": path });
        if let Some(id) = self.tx.tx_id {
            args["tx_id"] = json!(id);
        } else {
            args["ref"] = json!(self.tx.ref_name);
        }
        let reply = self.invoke("read_container", args);
        if !reply.ok {
            return Err(Failure::from_tool("read_container", reply.result));
        }
        let mut candidates: Vec<_> = reply.result["outline"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["name"] == name)
            .cloned()
            .collect();
        if let [candidate] = candidates.as_slice()
            && reply.result["truncated"] != true
            && let Some(id) = candidate["symbol_id"].as_str()
        {
            return Ok(id.to_owned());
        }
        let truncated = reply.result["truncated"] == true;
        let mut failure = match (candidates.is_empty(), truncated) {
            (_, true) => Failure::new(
                "incomplete_target",
                format!("the outline was truncated while resolving {selector}"),
                "Search by exact name and path, then use a raw symbol ID.",
            ),
            (true, false) => Failure::new(
                "target_not_found",
                format!("no symbol matches {selector}"),
                "Search for the exact name and confirm its container path.",
            ),
            (false, false) => Failure::new(
                "ambiguous_target",
                format!("multiple symbols match {selector}"),
                "Use a candidate's raw symbol_id when you retry.",
            ),
        };
        for candidate in &mut candidates {
            self.handles
                .annotate(candidate, &mut BTreeSet::new(), &mut BTreeSet::new());
        }
        failure.detail = Some(Box::new(json!({ "candidates": candidates })));
        Err(failure)
    }

    fn prepare(
        &mut self,
        op: Op,
        mut args: Map<String, Value>,
    ) -> Result<(&'static str, Value), Failure> {
        let container = match args.remove("scope") {
            None => {
                matches!(op, Op::Imports)
                    || matches!(op, Op::Read | Op::Delete)
                        && ["path", "paths", "container_id", "container_ids"]
                            .iter()
                            .any(|k| args.contains_key(*k))
                    || op == Op::Create && args.contains_key("path") && !args.contains_key("body")
            }
            Some(Value::String(scope)) if matches!(op, Op::Read | Op::Create | Op::Delete) => {
                match scope.as_str() {
                    "container" => true,
                    "symbol" => false,
                    _ => return Err(Failure::input("scope must be symbol or container")),
                }
            }
            Some(_) => {
                return Err(Failure::input(
                    "scope is valid only for read, create and delete",
                ));
            }
        };
        let tx_id = self.tx.tx_id;
        let tool = op.tool(container, &args, tx_id.is_some());
        if op == Op::Branch {
            match args.remove("action").as_ref().and_then(Value::as_str) {
                Some("list") => {}
                Some("create") if args.contains_key("from_ref") => {}
                Some("create") => return Err(Failure::input("branch create requires from_ref")),
                _ => return Err(Failure::input("branch action must be list or create")),
            }
        }
        if args.contains_key("tx_id") || args.contains_key("ref") {
            return Err(Failure::input("set tx_id and ref under tx, not on a step"));
        }
        normalize_targets(self, op, tool, &mut args)?;
        let schema = canonical_schema(&self.schemas, tool)?;
        let tx_scoped = op.needs_tx()
            || tool == "diff_tx"
            || tx_id.is_some() && schema["properties"].get("tx_id").is_some();
        if tx_scoped {
            let id =
                tx_id.ok_or_else(|| Failure::input("this step requires an open transaction"))?;
            args.insert("tx_id".into(), json!(id));
        } else if schema["properties"].get("ref").is_some() {
            args.insert("ref".into(), json!(self.tx.ref_name));
        } else if tool == "diff_refs" && !args.contains_key("commit_id") {
            args.entry("to".to_owned())
                .or_insert_with(|| json!(self.tx.ref_name));
        }
        validate_args(tool, schema, &args)?;
        Ok((tool, Value::Object(args)))
    }

    fn execute(&mut self, step: Step) -> Result<Value, Failure> {
        let op = step.op;
        let (tool, mut params) = self.prepare(op, step.args)?;
        let omit_bodies = tool == "read_symbols" && params["bodies"] == false;
        let paths_only = op == Op::List && params["paths_only"] == true;
        if tool == "read_symbols"
            && let Some(args) = params.as_object_mut()
        {
            args.remove("bodies");
        }
        let mut result = if op == Op::Commit {
            self.commit(&params)?
        } else {
            let reply = self.invoke(tool, params);
            check_reply(tool, reply)?
        };
        if matches!(op, Op::Commit | Op::Abort) {
            self.tx.tx_id = None;
        }
        if omit_bodies && let Some(entries) = result["symbols"].as_array_mut() {
            for entry in entries {
                if let Some(symbol) = entry["symbol"].as_object_mut() {
                    symbol.remove("body");
                }
            }
        }
        if matches!(
            op,
            Op::List
                | Op::Search
                | Op::Grep
                | Op::Callers
                | Op::Read
                | Op::Neighborhood
                | Op::Create
        ) {
            let mut ids = BTreeSet::new();
            let mut paths = BTreeSet::new();
            let items = if op == Op::Callers {
                &mut result["callers"]
            } else {
                &mut result
            };
            self.handles.annotate(items, &mut ids, &mut paths);
            if paths_only && let Some(entries) = result["containers"].as_array() {
                paths.extend(entries.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            if let Some(fields) = result.as_object_mut() {
                fields.insert("symbol_ids".into(), json!(ids));
                fields.insert("paths".into(), json!(paths));
            }
        }
        Ok(result)
    }

    fn commit(&mut self, params: &Value) -> Result<Value, Failure> {
        let mut reply = self.invoke("commit", params.clone());
        let mut retries = 0;
        if self.tx.auto_rebase {
            for _ in 0..3 {
                if reply.ok || !clean_base_drift(&reply.result) {
                    break;
                }
                let rebased = self.invoke("rebase_tx", json!({ "tx_id": self.tx.tx_id }));
                if !rebased.ok || has_conflicts(&rebased.result) {
                    return Err(Failure::from_tool("rebase_tx", rebased.result));
                }
                retries += 1;
                reply = self.invoke("commit", params.clone());
            }
        }
        if retries > 0
            && let Some(result) = reply.result.as_object_mut()
        {
            result.insert("auto_rebase_retries".into(), json!(retries));
        }
        check_reply("commit", reply)
    }

    fn finish(mut self, error: Option<(usize, &str, Failure)>) -> ToolResponse {
        let ok = error.is_none();
        let mut result = json!({ "steps": std::mem::take(&mut self.results) });
        if let Some((index, op, failure)) = error {
            result["error"] = json!({
                "code": failure.code, "step_index": index, "op": op,
                "reason": failure.reason, "fix_hint": failure.fix_hint,
                "valid_ops": Op::NAMES, "detail": failure.detail,
            });
            if self.tx.auto_abort_on_error
                && !self.tx.keep_tx_on_error
                && let Some(id) = self.tx.tx_id
            {
                let reply = self.invoke("abort", json!({ "tx_id": id }));
                if reply.ok {
                    self.tx.tx_id = None;
                } else {
                    result["cleanup_error"] = reply.result;
                }
            }
        }
        if let Some(siblings) = self.active_siblings {
            result["active_siblings"] = siblings;
        }
        result["tx_alive"] = json!(self.tx.tx_id.is_some());
        if let Some(id) = self.tx.tx_id {
            result["tx_id"] = json!(id);
        }
        ToolResponse {
            ok,
            warnings: self.warnings,
            result,
        }
    }
}

fn normalize_targets<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<D>,
    op: Op,
    tool: &str,
    args: &mut Map<String, Value>,
) -> Result<(), Failure> {
    let single = args.remove("target");
    let multi = args.remove("targets");
    if single.is_some() && multi.is_some() {
        return Err(Failure::input("use one of target or targets"));
    }
    if let Some(target) = single {
        let target = target
            .as_str()
            .ok_or_else(|| Failure::input("target must be a string"))?;
        let (field, value) = match tool {
            "read_container"
            | "create_container"
            | "create_symbol"
            | "delete_container"
            | "update_container_imports" => {
                if args.contains_key("path") || args.contains_key("container_id") {
                    return Err(Failure::input("use target, path or container_id"));
                }
                let field = if target.starts_with("ctr_") && tool != "create_container" {
                    "container_id"
                } else {
                    "path"
                };
                (field, json!(target))
            }
            "read_symbols" | "read_neighborhood" => ("symbol_ids", json!([target])),
            "callers" | "write_symbol" | "replace_in_symbol" | "delete_symbol"
            | "rename_symbol" | "diff_tx" => ("symbol_id", json!(target)),
            _ => return Err(Failure::input("target is unsupported for this operation")),
        };
        if args.insert(field.into(), value).is_some() {
            return Err(Failure::input(format!("use target or {field}")));
        }
    }
    if let Some(targets) = multi {
        let field = match tool {
            "read_container" => "paths",
            "read_symbols" | "read_neighborhood" => "symbol_ids",
            _ => {
                return Err(Failure::input(
                    "targets is supported only for read and neighborhood",
                ));
            }
        };
        if args.insert(field.into(), targets).is_some() {
            return Err(Failure::input(format!("use targets or {field}")));
        }
    }
    if matches!(op, Op::Create | Op::Delete | Op::Imports | Op::Read)
        && ["path", "paths", "container_id", "container_ids"]
            .into_iter()
            .filter(|key| args.contains_key(*key))
            .count()
            > 1
    {
        return Err(Failure::input("specify one container selector"));
    }
    for key in ["symbol_id", "before_symbol_id", "after_symbol_id"] {
        // create_symbol accepts a caller-assigned ID as data, not a lookup selector.
        if key == "symbol_id" && tool == "create_symbol" {
            continue;
        }
        if let Some(value) = args.get_mut(key) {
            let target = value
                .as_str()
                .ok_or_else(|| Failure::input(format!("{key} must be a string")))?;
            *value = json!(pipeline.resolve_symbol(target)?);
        }
    }
    if let Some(value) = args.get_mut("symbol_ids") {
        let items = value
            .as_array_mut()
            .ok_or_else(|| Failure::input("targets must be an array of strings"))?;
        for target in items {
            let id = target
                .as_str()
                .ok_or_else(|| Failure::input("targets must contain strings"))?;
            *target = json!(pipeline.resolve_symbol(id)?);
        }
    }
    Ok(())
}

fn canonical_schema<'a>(schemas: &'a Value, tool: &str) -> Result<&'a Value, Failure> {
    schemas
        .as_array()
        .into_iter()
        .flatten()
        .find(|schema| schema["name"] == tool)
        .and_then(|tool| tool.get("inputSchema"))
        .ok_or_else(|| Failure::input(format!("tool schema unavailable: {tool}")))
}

fn value_matches(value: &Value, schema: &Value) -> bool {
    let typed = match schema["type"].as_str() {
        Some("boolean") => value.is_boolean(),
        Some("string") => value.is_string(),
        Some("integer") => value.as_u64().is_some(),
        Some("array") => value.as_array().is_some_and(|items| {
            items.len()
                >= schema["minItems"]
                    .as_u64()
                    .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX))
                && items
                    .iter()
                    .all(|item| value_matches(item, &schema["items"]))
        }),
        _ => true,
    };
    typed
        && schema["enum"]
            .as_array()
            .is_none_or(|choices| choices.contains(value))
}

fn validate_args(tool: &str, schema: &Value, args: &Map<String, Value>) -> Result<(), Failure> {
    for (key, value) in args {
        if tool == "read_symbols" && key == "bodies" {
            if !value.is_boolean() {
                return Err(Failure::input("bodies must be boolean"));
            }
        } else if !schema["properties"]
            .get(key)
            .is_some_and(|rule| value_matches(value, rule))
        {
            return Err(Failure::input(format!(
                "{tool}: unknown or incorrectly typed field {key}"
            )));
        }
    }
    let required = |rule: &Value| {
        rule["required"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|key| key.as_str().is_some_and(|key| args.contains_key(key)))
    };
    if !required(schema)
        || schema["oneOf"]
            .as_array()
            .is_some_and(|choices| choices.iter().filter(|choice| required(choice)).count() != 1)
    {
        return Err(Failure::input(format!(
            "{tool}: missing or mutually exclusive required fields"
        )));
    }
    if tool == "run_tests"
        && !["command", "commands", "suite"]
            .iter()
            .any(|key| args.contains_key(*key))
    {
        return Err(Failure::input("test requires command, commands or suite"));
    }
    Ok(())
}

/// Whether a commit/rebase failure payload carries symbol or container conflicts.
#[must_use]
pub fn has_conflicts(result: &Value) -> bool {
    ["conflicting_symbols", "conflicting_containers"]
        .iter()
        .any(|key| {
            result
                .get(key)
                .is_some_and(|value| value.as_array().is_none_or(|items| !items.is_empty()))
        })
}

/// Whether a commit refusal is pure orthogonal base drift that can safely auto-rebase.
#[must_use]
pub fn clean_base_drift(result: &Value) -> bool {
    (result["needs_rebase"] == true || result["code"] == "needs_rebase")
        && result["tx_alive"] != false
        && !has_conflicts(result)
}

fn check_reply(tool: &str, reply: ToolResponse) -> Result<Value, Failure> {
    if !reply.ok || tool == "run_tests" && reply.result["passed"] != true {
        return Err(Failure::from_tool(tool, reply.result));
    }
    for key in ["symbols", "containers", "targets"] {
        if let Some(error) = reply.result[key]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item.get("error").is_some())
        {
            return Err(Failure::from_tool(tool, error.clone()));
        }
    }
    Ok(reply.result)
}

/// Execute the pipeline with a host's canonical dispatcher for every operation, including
/// internal reads, transaction lifecycle, and cleanup. The callback must authorize each call
/// and enforce transaction ownership exactly as it does for a direct tool invocation.
#[must_use]
pub fn run(params: &Value, dispatch: impl FnMut(&str, Value) -> ToolResponse) -> ToolResponse {
    let mut pipeline = Pipeline {
        dispatch,
        tx: TxOptions::default(),
        warnings: WarningDelivery::default(),
        active_siblings: None,
        handles: Handles::default(),
        prior: BTreeMap::new(),
        schemas: McpServer::tool_schemas(),
        results: Vec::new(),
    };
    let request = match serde_json::from_value::<Request>(params.clone()) {
        Ok(request) if !request.steps.is_empty() => request,
        Ok(_) => {
            return pipeline.finish(Some((
                0,
                "pipeline",
                Failure::input("steps must be non-empty"),
            )));
        }
        Err(error) => {
            return pipeline.finish(Some((0, "pipeline", Failure::input(error.to_string()))));
        }
    };
    pipeline.tx = request.tx;
    let mut open_tx = pipeline.tx.tx_id.is_none()
        && request
            .steps
            .iter()
            .any(|step| serde_json::from_value::<Op>(step["op"].clone()).is_ok_and(Op::needs_tx));
    let step_count = request.steps.len();
    for (index, mut raw) in request.steps.into_iter().enumerate() {
        let op = raw["op"].as_str().unwrap_or("").to_owned();
        let outcome = (|| {
            if serde_json::from_value::<Op>(raw["op"].clone()).is_err() {
                return Err(Failure::new(
                    "invalid_op",
                    format!("unknown SGP operation: {op:?}"),
                    "Choose an op from valid_ops.",
                ));
            }
            if let Some(fields) = raw.as_object_mut() {
                for (key, value) in fields {
                    if key != "op" && key != "id" {
                        resolve_refs(value, &pipeline.prior, &pipeline.results)?;
                    }
                }
            }
            let step: Step =
                serde_json::from_value(raw).map_err(|error| Failure::input(error.to_string()))?;
            if matches!(step.op, Op::Commit | Op::Abort) && index + 1 != step_count {
                return Err(Failure::input("commit and abort must be the last step"));
            }
            if let Some(id) = &step.id
                && (!valid_id(id) || pipeline.prior.contains_key(id))
            {
                return Err(Failure::input(
                    "step IDs must be unique and contain only letters, digits, underscores or hyphens",
                ));
            }
            if open_tx {
                let mut begin = json!({ "ref": pipeline.tx.ref_name });
                if let Some(intent) = &pipeline.tx.intent {
                    begin["intent"] = json!(intent);
                }
                let reply = pipeline.invoke("begin_tx", begin);
                if !reply.ok {
                    return Err(Failure::from_tool("begin_tx", reply.result));
                }
                pipeline.tx.tx_id = reply.result["tx_id"].as_u64();
                if pipeline.tx.tx_id.is_none() {
                    return Err(Failure::from_tool("begin_tx", reply.result));
                }
                pipeline.active_siblings = reply.result.get("active_siblings").cloned();
                open_tx = false;
            }
            let id = step.id.clone();
            let result = pipeline.execute(step)?;
            if let Some(id) = &id {
                pipeline.prior.insert(id.clone(), index);
            }
            Ok(json!({ "id": id, "op": op, "result": result }))
        })();
        match outcome {
            Ok(result) => pipeline.results.push(result),
            Err(failure) => return pipeline.finish(Some((index, &op, failure))),
        }
    }
    pipeline.finish(None)
}

pub(crate) fn host_dispatch_required() -> ToolResponse {
    ToolResponse {
        ok: false,
        warnings: WarningDelivery::default(),
        result: json!({
            "error": {
                "code": "host_dispatch_required",
                "step_index": 0,
                "op": "pipeline",
                "reason": "this host does not provide authorized dispatch for SGP",
                "fix_hint": "Use this host's individual canonical MCP tools.",
                "valid_ops": Op::NAMES,
            },
            "tx_alive": false,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::run;
    use crate::{McpServer, ToolProfile, ToolRequest, ToolResponse};
    use sace_adapter_text::TextAdapter;
    use sace_engine::{MemoryStore, WarningDelivery};
    use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};

    fn fixture(ambiguous: bool) -> (McpServer, MemoryStore) {
        let fixture_symbol = |id: &str, ctr: &str, name: &str, namespace: &str, refs| {
            let mut symbol = SymbolVersion {
                symbol_id: id.into(),
                alive: true,
                language: "text".into(),
                kind: "document".into(),
                display_name: name.into(),
                namespace: namespace.into(),
                container_id: ctr.into(),
                parent_id: None,
                visibility: "public".into(),
                body: format!("initial {name}\n"),
                doc: String::new(),
                contract: Contract::new("text", "text: document"),
                refs,
                order_rank: 0,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            symbol.rehash();
            symbol
        };
        let mut target = Container::new("ctr_target", "text", "file", "target.txt", false);
        target.members.push("sym_target".into());
        let mut other = Container::new("ctr_caller", "text", "file", "caller.txt", false);
        other.members.push("sym_caller".into());
        other.rehash();
        let mut symbols = BTreeMap::from([
            (
                "sym_target".into(),
                fixture_symbol("sym_target", "ctr_target", "down", "value", BTreeSet::new()),
            ),
            (
                "sym_caller".into(),
                fixture_symbol(
                    "sym_caller",
                    "ctr_caller",
                    "up",
                    "value",
                    BTreeSet::from([DependencyEdge {
                        to: "sym_target".into(),
                        kind: EdgeKind::Calls,
                    }]),
                ),
            ),
        ]);
        if ambiguous {
            target.members.push("sym_type".into());
            symbols.insert(
                "sym_type".into(),
                fixture_symbol("sym_type", "ctr_target", "down", "type", BTreeSet::new()),
            );
        }
        target.rehash();
        let snapshot = Snapshot::from_maps(
            symbols,
            BTreeMap::from([("ctr_target".into(), target), ("ctr_caller".into(), other)]),
        );
        let (store, _) = MemoryStore::init_with_root(snapshot, "main");
        (
            McpServer::new(2, 10).with_tool_profile(ToolProfile::Sgp),
            store,
        )
    }

    fn call(
        server: &mut McpServer,
        store: &mut MemoryStore,
        tool: &str,
        params: Value,
    ) -> ToolResponse {
        server.handle(
            store,
            &TextAdapter::new(),
            &ToolRequest {
                session_id: "sgp-test".into(),
                tool: tool.into(),
                params,
            },
        )
    }

    fn successful(reply: ToolResponse) -> Value {
        assert!(reply.ok, "{}", reply.result);
        reply.result
    }

    #[test]
    fn advertises_one_tool_in_under_two_kilobytes() {
        let (mut server, mut store) = fixture(false);
        let response = server
            .handle_jsonrpc(
                &mut store,
                &TextAdapter::new(),
                "sgp-test",
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            )
            .expect("tools/list reply");
        let list = &response["result"];
        assert_eq!(list["tools"].as_array().expect("tools").len(), 1);
        assert_eq!(list["tools"][0]["name"], "sgp");
        assert!(list.to_string().len() < 2_000);
    }

    #[test]
    fn head_and_branch_operations_reuse_canonical_results() {
        let (mut server, mut store) = fixture(false);
        let result = successful(call(
            &mut server,
            &mut store,
            "sgp",
            json!({
                "steps": [
                    {"op": "head"},
                    {"op": "branch", "action": "create", "name": "feature", "from_ref": "main"},
                    {"op": "branch", "action": "list"},
                ],
            }),
        ));
        let head = &result["steps"][0]["result"]["commit_id"];
        assert!(head.is_string());
        assert_eq!(&result["steps"][1]["result"]["commit_id"], head);
        assert_eq!(
            result["steps"][2]["result"]["branches"][0]["name"],
            "feature"
        );
        assert_eq!(result["tx_alive"], false);
    }

    #[test]
    fn callers_feed_a_following_read_and_emit_handles() {
        let (mut server, mut store) = fixture(false);
        let result = successful(call(
            &mut server,
            &mut store,
            "sgp",
            json!({
                "steps": [
                    {"id": "hits", "op": "callers", "target": "target.txt::down"},
                    {"op": "read", "targets": "$hits.symbol_ids"},
                    {"op": "read", "target": "@s1", "bodies": false}
                ],
            }),
        ));
        let first = &result["steps"][0]["result"];
        assert_eq!(first["symbol_ids"], json!(["sym_caller"]));
        assert_eq!(first["callers"][0]["handle"], "@s1");
        let second = &result["steps"][1]["result"]["symbols"][0]["symbol"];
        assert_eq!(second["symbol_id"], "sym_caller");
        assert_eq!(second["body"], "initial up\n");
        assert!(
            result["steps"][2]["result"]["symbols"][0]["symbol"]
                .get("body")
                .is_none()
        );
    }

    #[test]
    fn bad_operation_and_ambiguous_targets_have_recovery_details() {
        let (mut server, mut store) = fixture(true);
        let reply = call(
            &mut server,
            &mut store,
            "sgp",
            json!({"steps": [{"op": "invent"}]}),
        );
        assert!(!reply.ok);
        assert_eq!(reply.result["error"]["code"], "invalid_op");
        assert_eq!(reply.result["error"]["step_index"], 0);
        assert!(reply.result["error"]["fix_hint"].is_string());
        assert_eq!(reply.result["error"]["valid_ops"][0], "list");

        let reply = call(
            &mut server,
            &mut store,
            "sgp",
            json!({
                "steps": [{"op": "read", "target": "target.txt::down"}],
            }),
        );
        assert!(!reply.ok);
        assert_eq!(reply.result["error"]["code"], "ambiguous_target");
        let candidates = &reply.result["error"]["detail"]["candidates"];
        assert_eq!(candidates.as_array().expect("candidates").len(), 2);
        assert_eq!(candidates[0]["handle"], "@s1");
        assert!(candidates[1]["symbol_id"].is_string());
    }

    #[test]
    fn edit_and_multiple_tests_land_together() {
        let (mut server, mut store) = fixture(false);
        let result = successful(call(
            &mut server,
            &mut store,
            "sgp",
            json!({
                "steps": [
                    {"op": "edit", "target": "target.txt::down", "old": "initial", "new": "updated"},
                    {"op": "test", "commands": [
                        ["cargo", "--version"],
                        ["cargo", "--version"]
                    ]},
                    {"op": "commit", "message": "Update target"}
                ]
            }),
        ));
        assert_eq!(
            result["steps"][1]["result"]["commands"]
                .as_array()
                .expect("commands")
                .len(),
            2
        );
        assert!(result["steps"][2]["result"]["commit_id"].is_string());
        assert_eq!(result["tx_alive"], false);
        let read = successful(call(
            &mut server,
            &mut store,
            "read_symbol",
            json!({"symbol_id": "sym_target"}),
        ));
        assert_eq!(read["symbol"]["body"], "updated down\n");
    }

    #[test]
    fn failures_abort_or_keep_the_transaction_as_requested() {
        for keep in [false, true] {
            let (mut server, mut store) = fixture(false);
            let reply = call(
                &mut server,
                &mut store,
                "sgp",
                json!({
                    "tx": {"keep_tx_on_error": keep},
                    "steps": [
                        {"op": "edit", "target": "sym_target", "body": "staged\n"},
                        {"op": "test", "command": "cargo", "args": ["--invalid-sgp-test-option"]},
                        {"op": "commit"}
                    ]
                }),
            );
            assert!(!reply.ok);
            assert_eq!(
                reply.result["error"]["code"], "test_failed",
                "{}",
                reply.result
            );
            assert_eq!(reply.result["tx_alive"], keep);
            assert_eq!(server.commit_engine.active_tx_count(), usize::from(keep));
            if keep {
                let id = reply.result["tx_id"]
                    .as_u64()
                    .expect("retained transaction");
                let read = successful(call(
                    &mut server,
                    &mut store,
                    "read_symbol",
                    json!({
                        "symbol_id": "sym_target", "tx_id": id,
                    }),
                ));
                assert_eq!(read["symbol"]["body"], "staged\n");
            }
        }
    }

    #[test]
    fn rebase_retries_after_a_real_orthogonal_commit() {
        let (mut server, mut store) = fixture(false);
        let mut rebases = 0;
        let mut advanced = false;
        let reply = run(
            &json!({
                "steps": [
                    {"op": "edit", "target": "sym_target", "body": "ours\n"},
                    {"op": "test", "command": "cargo", "args": ["--version"]},
                    {"op": "commit"}
                ],
            }),
            |tool, args| {
                // The standalone commit engine retries clean drift internally. Inject the HTTP
                // dispatcher's retry receipt after landing an actual independent edit through MCP.
                if tool == "commit" && !advanced {
                    advanced = true;
                    let parallel = successful(call(&mut server, &mut store, "begin_tx", json!({})));
                    let tx = &parallel["tx_id"];
                    successful(call(
                        &mut server,
                        &mut store,
                        "write_symbol",
                        json!({
                            "tx_id": tx, "symbol_id": "sym_caller", "body": "theirs\n",
                        }),
                    ));
                    successful(call(
                        &mut server,
                        &mut store,
                        "commit",
                        json!({"tx_id": tx}),
                    ));
                    return ToolResponse {
                        ok: false,
                        warnings: WarningDelivery::default(),
                        result: json!({
                            "tx_alive": true, "needs_rebase": true,
                            "conflicting_symbols": [], "conflicting_containers": [],
                        }),
                    };
                }
                if tool == "rebase_tx" {
                    rebases += 1;
                }
                call(&mut server, &mut store, tool, args)
            },
        );
        successful(reply);
        assert_eq!(rebases, 1);
        let read = successful(call(
            &mut server,
            &mut store,
            "read_symbols",
            json!({
                "symbol_ids": ["sym_target", "sym_caller"],
            }),
        ));
        assert_eq!(read["symbols"][0]["symbol"]["body"], "ours\n");
        assert_eq!(read["symbols"][1]["symbol"]["body"], "theirs\n");
    }

    #[test]
    fn hosted_raw_dispatch_cannot_run_nested_operations() {
        let (_, mut store) = fixture(false);
        let mut server = McpServer::with_limits(2, 10, 16, 64);
        let reply = call(
            &mut server,
            &mut store,
            "sgp",
            json!({
                "steps": [{"op": "edit", "target": "sym_target", "body": "blocked\n"}],
            }),
        );
        assert!(!reply.ok);
        assert_eq!(reply.result["error"]["code"], "host_dispatch_required");
        assert_eq!(server.commit_engine.active_tx_count(), 0);
    }
}
