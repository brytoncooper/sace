//! Built-in, harness-agnostic agent/worker prompt templates (#315).
//!
//! Exposed via `sace agent list [--json]` and
//! `sace agent template <worker|reviewer|consolidator> [--agent <id>] [--repo <id>] [--task <text>] [--scope <paths>] [--json]`.
//! Keeps orchestrators from hand-writing boilerplate or drifting from SACE's `sgp`-only,
//! `main`-first + `slice_pr` workflow.

use super::Result;
use super::options::Options;
use serde::Serialize;

/// Maximum character budget for every default built-in template so startup prompts stay tight.
pub const MAX_TEMPLATE_CHARS: usize = 3_000;

const DEFAULT_AGENT_PLACEHOLDER: &str = "<agent-id>";

const AGENT_USAGE: &str = "\
sace agent <subcommand> [options]\n\n\
  list [--json]\n\
                  List built-in agent roles with one-line descriptions\n\
  template <worker|reviewer|consolidator> [--agent <id>] [--repo <id>] [--task <text>]\n\
           [--scope <paths>] [--json]\n\
                  Print a harness-agnostic Markdown prompt template (or JSON payload)\n\n\
Roles:\n\
  worker          Strictly sgp-only coding worker on SACE main\n\
  reviewer        Read-only fresh-context red-team reviewer (Proof-of-Harm)\n\
  consolidator    Post-wave seam cleanup driven by sgp diff --seam-signals";

/// Canonical built-in agent roles shipped by SACE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRole {
    /// Strictly `sgp`-only coding worker operating directly on SACE `main`.
    Worker,
    /// Fresh-context, read-only red-team reviewer enforcing Proof-of-Harm.
    Reviewer,
    /// Post-wave seam consolidator driven by `sgp diff --seam-signals`.
    Consolidator,
}

impl AgentRole {
    /// All built-in roles in canonical display order.
    pub const ALL: [Self; 3] = [Self::Worker, Self::Reviewer, Self::Consolidator];

    /// Parse a role name (case-insensitive, trimmed).
    ///
    /// # Errors
    ///
    /// Returns an actionable error listing all valid roles when `name` is unknown.
    pub fn parse(name: &str) -> Result<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "worker" => Ok(Self::Worker),
            "reviewer" => Ok(Self::Reviewer),
            "consolidator" => Ok(Self::Consolidator),
            _ => Err(format!(
                "unknown agent role `{name}`; valid roles: {}",
                Self::valid_names()
            )
            .into()),
        }
    }

    /// Canonical CLI identifier for this role.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Reviewer => "reviewer",
            Self::Consolidator => "consolidator",
        }
    }

    /// Concise one-line description displayed by `sace agent list`.
    #[must_use]
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Worker => {
                "Strictly sgp-only coding worker on SACE main (small slices, affected checks)"
            }
            Self::Reviewer => {
                "Read-only fresh-context red-team reviewer (Proof-of-Harm, max 2 rounds)"
            }
            Self::Consolidator => "Post-wave seam cleanup driven by sgp diff --seam-signals",
        }
    }

    /// Comma-separated list of valid role identifiers for error messages.
    #[must_use]
    pub const fn valid_names() -> &'static str {
        "worker, reviewer, consolidator"
    }
}

/// Optional parameterization injected into a rendered prompt template.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateParams<'a> {
    /// Distinct agent/session identifier (`SACE_AGENT` / `SACE_SGP_SESSION`).
    pub agent: Option<&'a str>,
    /// Target SACE repository identifier (`--repo <id>`).
    pub repo: Option<&'a str>,
    /// Concise task or review summary.
    pub task: Option<&'a str>,
    /// Scoped file/module paths the agent should stay within.
    pub scope: Option<&'a str>,
}

/// Structured output emitted by `render` and `sace agent template ... --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenderedTemplate {
    /// Canonical role name (`worker`, `reviewer`, or `consolidator`).
    pub role: &'static str,
    /// Rendered Markdown prompt template.
    pub template: String,
    /// Exact Unicode character count of `template`.
    pub char_count: usize,
}

#[derive(Debug, Serialize)]
struct RoleEntry {
    role: &'static str,
    description: &'static str,
}

#[derive(Debug, Serialize)]
struct RoleListPayload {
    roles: Vec<RoleEntry>,
}

/// Parsed `sace agent ...` invocation.
#[derive(Debug, PartialEq, Eq)]
pub enum AgentCommand<'a> {
    /// Print subcommand usage.
    Help,
    /// List available built-in roles.
    List {
        /// Emit structured JSON instead of aligned plain text.
        json: bool,
    },
    /// Render a single built-in role template.
    Template {
        /// Selected canonical role.
        role: AgentRole,
        /// Optional template parameterization.
        params: TemplateParams<'a>,
        /// Emit `{role, template, char_count}` JSON instead of raw Markdown.
        json: bool,
    },
}

fn clean_opt(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn push_context_block(
    out: &mut String,
    agent: &str,
    params: &TemplateParams<'_>,
    task_label: &str,
) {
    out.push_str("## Identity & Context\n");
    out.push_str("- **Agent identity:** `SACE_AGENT=");
    out.push_str(agent);
    out.push_str(" SACE_SGP_SESSION=");
    out.push_str(agent);
    out.push_str("` (set on every `sgp` call)\n");
    if let Some(repo) = clean_opt(params.repo) {
        out.push_str("- **Repository:** `");
        out.push_str(repo);
        out.push_str("` (pass `--repo ");
        out.push_str(repo);
        out.push_str("` on every `sgp` call)\n");
    }
    if let Some(task) = clean_opt(params.task) {
        out.push_str("- **");
        out.push_str(task_label);
        out.push_str(":** ");
        out.push_str(task);
        out.push('\n');
    }
    if let Some(scope) = clean_opt(params.scope) {
        out.push_str("- **Scope:** ");
        out.push_str(scope);
        out.push('\n');
    }
    out.push('\n');
}

fn render_worker(params: &TemplateParams<'_>) -> String {
    let agent = clean_opt(params.agent).unwrap_or(DEFAULT_AGENT_PLACEHOLDER);
    let mut out = String::with_capacity(2_048);
    out.push_str("# SACE Worker Agent\n\n");
    push_context_block(&mut out, agent, params, "Task");
    out.push_str("## Non-Negotiable Rules\n");
    out.push_str(
        "1. **Strictly `sgp`-only on SACE `main`:** NEVER read, grep, search, list, edit, write, delete, or build tracked repository files on local disk — local disk is stale behind live SACE `main` and wastes tokens. Perform ALL repo discovery, reads, edits, tests, and commits through `sgp` (`search`, `grep`, `list`, `read`, `callers`, `edit`, `write-file`, `move`, `diff`, `preview`, `test`, `commit`, `tx`, `run`).\n",
    );
    out.push_str(
        "2. **Main-first + `slice_pr` (Zero Git worktrees):** Work directly on SACE `main` (symbol-level MVCC via `auto_rebase`). NEVER create Git worktrees (`git worktree` / worktree isolation) or routine feature branches. Only branch (`--ref`) for 4 rare cases: throwaway experiments, multi-step breaking migrations, shipped release maintenance (`release/v0.1`), or quarantined runs. Cut clean PRs off `main` via `sgp pr` / `slice_pr`.\n",
    );
    out.push_str("3. **Distinct agent identity:** Always set `SACE_AGENT=");
    out.push_str(agent);
    out.push_str(" SACE_SGP_SESSION=");
    out.push_str(agent);
    out.push_str(
        "` on every `sgp` call so sticky transactions stay isolated and `seam_signals` tracks multi-agent edits accurately.\n",
    );
    out.push_str(
        "4. **Small compiling vertical slices:** Commit coherent, compiling slices (~3–10 symbols) straight to `main` via `sgp commit`. If a sibling edited the same container, run `sgp tx rebase` (or re-read and re-stage) and commit cleanly.\n",
    );
    out.push_str(
        "5. **Affected checks only:** Run verification ONLY via `sgp test` targeting only touched crates/tests/models/proofs (`sgp test --impacted-only` or `sgp test -- <targeted cmd>`). Never run full workspace sweeps or local builds on disk. Never weaken, delete, or `#[ignore]` tests; never pass `--no-verify`.\n",
    );
    out.push_str(
        "6. **Honest reporting:** Report exact SACE commit IDs, modified/added symbols, every check run with exact pass/fail counts, and anything not run.\n",
    );
    out
}

fn render_reviewer(params: &TemplateParams<'_>) -> String {
    let agent = clean_opt(params.agent).unwrap_or(DEFAULT_AGENT_PLACEHOLDER);
    let mut out = String::with_capacity(1_800);
    out.push_str("# SACE Red-Team Reviewer (Fresh-Context)\n\n");
    push_context_block(&mut out, agent, params, "Review target");
    out.push_str("## Non-Negotiable Rules\n");
    out.push_str(
        "1. **Strictly read-only via `sgp`:** Inspect diffs and symbols ONLY via `sgp` (`sgp diff`, `sgp read`, `sgp callers`, `sgp grep`). NEVER edit files, stage transactions, commit, or read/modify tracked repository files on local disk.\n",
    );
    out.push_str(
        "2. **Proof-of-Harm Standard:** Block ONLY when you can prove one of:\n\
         \x20  - A **concrete counterexample** (reproducible bug, race, data loss, panic, security flaw, or broken contract),\n\
         \x20  - A **hard-rule violation** (e.g., `unsafe`, `unwrap`/`expect`/`panic` in production code, architecture boundary violation, missing required proof/regression test, or weakened/`#[ignore]`d tests), or\n\
         \x20  - An **unfixed sibling or wrapper bypass** (the same bug left in a parallel code path or caller).\n\
         \x20  Style preferences, naming opinions, and hypothetical nitpicks NEVER block.\n",
    );
    out.push_str(
        "3. **Max 2 rounds, scope-locked:** Maximum 2 review rounds. Round 2 verifies ONLY that Round 1 blockers were fixed at their root without regressions — never expand scope with new nits.\n",
    );
    out.push_str(
        "4. **Explicit verdict:** End every review with a standalone final line:\n\
         \x20  - `VERDICT: PASS` (zero Proof-of-Harm blockers), or\n\
         \x20  - `VERDICT: BLOCK` (list each blocker with exact symbol/path, concrete proof-of-harm, and required fix).\n\
         \x20  Report honestly what was inspected and anything not checked.\n",
    );
    out
}

fn render_consolidator(params: &TemplateParams<'_>) -> String {
    let agent = clean_opt(params.agent).unwrap_or(DEFAULT_AGENT_PLACEHOLDER);
    let mut out = String::with_capacity(1_800);
    out.push_str("# SACE Post-Wave Consolidator\n\n");
    push_context_block(&mut out, agent, params, "Wave / Task");
    out.push_str("## Non-Negotiable Rules\n");
    out.push_str(
        "1. **Driven by `--seam-signals`:** Start with `sgp diff <base>..main --seam-signals --json` (or `sgp diff <base>..main --seam-signals`). If `needs_consolidation` is `false`, stop immediately and report no cleanup needed.\n",
    );
    out.push_str(
        "2. **Touch ONLY flagged seams and callers:** Restrict all edits strictly to the flagged `symbol_ids` / `container_paths` and their direct `callers` (`sgp callers <target>`). Do NOT refactor unrelated modules or expand feature scope.\n",
    );
    out.push_str("3. **Strictly `sgp`-only on SACE `main`:** NEVER read, grep, edit, write, or build tracked repository files on local disk; zero Git worktrees or routine feature branches. Always pass `SACE_AGENT=");
    out.push_str(agent);
    out.push_str(" SACE_SGP_SESSION=");
    out.push_str(agent);
    out.push_str("` on every `sgp` call.\n");
    out.push_str(
        "4. **Resolve real seams cleanly:** Reconcile cross-agent mismatches (duplicate helpers, signature drift, broken callers, conflicting assumptions, missing wiring) in a small compiling slice on `main` via `sgp commit` (use `sgp tx rebase` if needed).\n",
    );
    out.push_str(
        "5. **Affected checks & honest reporting:** Run verification ONLY via `sgp test` (`--impacted-only` or targeted command) covering the touched seams. Never weaken, delete, or `#[ignore]` tests. Report commit IDs, reconciled `symbol_ids` / `container_paths`, and exact check pass/fail counts.\n",
    );
    out
}

/// Render a built-in prompt template for `role` with optional `params`.
#[must_use]
pub fn render(role: AgentRole, params: &TemplateParams<'_>) -> RenderedTemplate {
    let template = match role {
        AgentRole::Worker => render_worker(params),
        AgentRole::Reviewer => render_reviewer(params),
        AgentRole::Consolidator => render_consolidator(params),
    };
    let char_count = template.chars().count();
    RenderedTemplate {
        role: role.as_str(),
        template,
        char_count,
    }
}

/// Format the plain-text role table for `sace agent list`.
#[must_use]
pub fn list_text() -> String {
    let mut out = String::new();
    for role in AgentRole::ALL {
        let name = role.as_str();
        out.push_str(name);
        for _ in name.len()..14 {
            out.push(' ');
        }
        out.push_str(role.summary());
        out.push('\n');
    }
    out
}

/// Build the structured JSON payload for `sace agent list --json`.
fn list_payload() -> RoleListPayload {
    RoleListPayload {
        roles: AgentRole::ALL
            .into_iter()
            .map(|role| RoleEntry {
                role: role.as_str(),
                description: role.summary(),
            })
            .collect(),
    }
}

/// Parse `sace agent ...` CLI arguments into a typed [`AgentCommand`].
///
/// # Errors
///
/// Returns an error for unknown subcommands, unknown roles, missing role arguments,
/// or invalid/duplicate flags.
pub fn parse(args: &[String]) -> Result<AgentCommand<'_>> {
    let Some((subcommand, rest)) = args.split_first() else {
        return Ok(AgentCommand::Help);
    };
    match subcommand.as_str() {
        "-h" | "--help" | "help" => Ok(AgentCommand::Help),
        "list" => {
            if rest.first().is_some_and(|arg| arg == "-h" || arg == "--help") {
                return Ok(AgentCommand::Help);
            }
            let options = Options::parse(rest, &["json", "help"], &[], 0)?;
            if options.flag("help") {
                return Ok(AgentCommand::Help);
            }
            Ok(AgentCommand::List {
                json: options.flag("json"),
            })
        }
        "template" => {
            if rest.first().is_some_and(|arg| arg == "-h" || arg == "--help") {
                return Ok(AgentCommand::Help);
            }
            let options = Options::parse(
                rest,
                &["json", "help"],
                &["agent", "repo", "task", "scope"],
                1,
            )?;
            if options.flag("help") {
                return Ok(AgentCommand::Help);
            }
            let role_arg = options.positional.first().ok_or_else(|| {
                format!(
                    "missing agent role; valid roles: {}",
                    AgentRole::valid_names()
                )
            })?;
            let role = AgentRole::parse(role_arg)?;
            Ok(AgentCommand::Template {
                role,
                params: TemplateParams {
                    agent: options.value("agent"),
                    repo: options.value("repo"),
                    task: options.value("task"),
                    scope: options.value("scope"),
                },
                json: options.flag("json"),
            })
        }
        other => Err(format!(
            "unknown agent subcommand `{other}`; expected `list` or `template`. See `sace agent --help`."
        )
        .into()),
    }
}

/// Execute a parsed [`AgentCommand`] and return its stdout payload.
///
/// # Errors
///
/// Returns an error only if JSON serialization fails.
pub fn execute(command: &AgentCommand<'_>) -> Result<String> {
    match command {
        AgentCommand::Help => Ok(format!("{AGENT_USAGE}\n")),
        AgentCommand::List { json: false } => Ok(list_text()),
        AgentCommand::List { json: true } => Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&list_payload())?
        )),
        AgentCommand::Template {
            role,
            params,
            json: false,
        } => Ok(render(*role, params).template),
        AgentCommand::Template {
            role,
            params,
            json: true,
        } => {
            let rendered = render(*role, params);
            Ok(format!("{}\n", serde_json::to_string_pretty(&rendered)?))
        }
    }
}

/// Entry point invoked by `sace agent ...`.
pub(super) fn run(args: &[String]) -> Result<()> {
    let command = parse(args)?;
    let output = execute(&command)?;
    if output.ends_with('\n') {
        print!("{output}");
    } else {
        println!("{output}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AgentCommand, AgentRole, MAX_TEMPLATE_CHARS, TemplateParams, execute, parse, render,
    };
    use serde_json::Value;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn all_three_roles_render_cleanly_in_markdown_and_json_within_budget() {
        for role in AgentRole::ALL {
            let rendered = render(role, &TemplateParams::default());
            assert_eq!(rendered.role, role.as_str());
            assert_eq!(rendered.char_count, rendered.template.chars().count());
            assert!(
                !rendered.template.trim().is_empty(),
                "{} template must not be empty",
                role.as_str()
            );
            assert!(
                rendered.char_count <= MAX_TEMPLATE_CHARS,
                "{} template exceeded char budget: {} > {MAX_TEMPLATE_CHARS}",
                role.as_str(),
                rendered.char_count
            );

            // Verify CLI Markdown mode
            let md_raw = args(&["template", role.as_str()]);
            let md_cmd = parse(&md_raw).expect("parse markdown");
            let md_out = execute(&md_cmd).expect("execute markdown");
            assert_eq!(md_out, rendered.template);

            // Verify CLI JSON mode ({role, template, char_count})
            let json_raw = args(&["template", role.as_str(), "--json"]);
            let json_cmd = parse(&json_raw).expect("parse json");
            let json_out = execute(&json_cmd).expect("execute json");
            let payload: Value = serde_json::from_str(&json_out).expect("valid json");
            assert_eq!(payload["role"], role.as_str());
            assert_eq!(payload["template"], rendered.template);
            assert_eq!(
                payload["char_count"].as_u64(),
                Some(rendered.char_count as u64)
            );
        }
    }

    #[test]
    fn worker_template_contract_enforces_sgp_only_and_main_first() {
        let rendered = render(AgentRole::Worker, &TemplateParams::default());
        let text = &rendered.template;
        let lower = text.to_ascii_lowercase();

        // Must forbid BOTH local disk reads AND local disk edits/builds
        assert!(
            lower.contains("never read") && lower.contains("local disk"),
            "worker template must forbid local disk reads"
        );
        assert!(
            lower.contains("edit, write") && lower.contains("local disk"),
            "worker template must forbid local disk edits/writes"
        );
        // Must ban Git worktrees
        assert!(
            lower.contains("never create git worktrees") && text.contains("git worktree"),
            "worker template must explicitly ban Git worktrees"
        );
        // Must enforce main-first + slice_pr
        assert!(
            lower.contains("main-first") && text.contains("slice_pr") && text.contains("sgp pr"),
            "worker template must enforce main-first + slice_pr"
        );
        // Must enforce distinct identity, small slices, affected-checks-only, honest reporting
        assert!(text.contains("SACE_AGENT="));
        assert!(text.contains("SACE_SGP_SESSION="));
        assert!(text.contains("sgp tx rebase"));
        assert!(text.contains("sgp test --impacted-only"));
        assert!(lower.contains("affected checks only"));
        assert!(lower.contains("honest reporting"));
        assert!(rendered.char_count <= MAX_TEMPLATE_CHARS);
    }

    #[test]
    fn reviewer_template_contract_enforces_proof_of_harm_and_verdicts() {
        let rendered = render(AgentRole::Reviewer, &TemplateParams::default());
        let text = &rendered.template;
        let lower = text.to_ascii_lowercase();

        assert!(lower.contains("read-only"));
        assert!(text.contains("Proof-of-Harm"));
        assert!(lower.contains("concrete counterexample"));
        assert!(lower.contains("hard-rule violation"));
        assert!(lower.contains("sibling or wrapper bypass"));
        assert!(lower.contains("max 2 rounds"));
        assert!(text.contains("VERDICT: PASS"));
        assert!(text.contains("VERDICT: BLOCK"));
        assert!(rendered.char_count <= MAX_TEMPLATE_CHARS);
    }

    #[test]
    fn consolidator_template_contract_references_seam_signals_and_blast_radius() {
        let rendered = render(AgentRole::Consolidator, &TemplateParams::default());
        let text = &rendered.template;

        assert!(text.contains("--seam-signals"));
        assert!(text.contains("needs_consolidation"));
        assert!(text.contains("symbol_ids"));
        assert!(text.contains("container_paths"));
        assert!(text.contains("callers"));
        assert!(rendered.char_count <= MAX_TEMPLATE_CHARS);
    }

    #[test]
    fn parameterization_flags_inject_agent_repo_task_and_scope() {
        let raw = args(&[
            "template",
            "worker",
            "--agent",
            "wave3b-315",
            "--repo",
            "sace",
            "--task",
            "Ship built-in agent templates (#315)",
            "--scope",
            "crates/sace-server/src/cli/",
            "--json",
        ]);
        let cmd = parse(&raw).expect("parse parameterized command");
        assert_eq!(
            cmd,
            AgentCommand::Template {
                role: AgentRole::Worker,
                params: TemplateParams {
                    agent: Some("wave3b-315"),
                    repo: Some("sace"),
                    task: Some("Ship built-in agent templates (#315)"),
                    scope: Some("crates/sace-server/src/cli/"),
                },
                json: true,
            }
        );

        let out = execute(&cmd).expect("execute parameterized json");
        let payload: Value = serde_json::from_str(&out).expect("valid json");
        let body = payload["template"].as_str().expect("template string");
        assert!(body.contains("SACE_AGENT=wave3b-315 SACE_SGP_SESSION=wave3b-315"));
        assert!(body.contains("--repo sace"));
        assert!(body.contains("Ship built-in agent templates (#315)"));
        assert!(body.contains("crates/sace-server/src/cli/"));
        assert!(!body.contains("<agent-id>"));
        assert_eq!(
            payload["char_count"].as_u64(),
            Some(body.chars().count() as u64)
        );
    }

    #[test]
    fn unknown_role_returns_actionable_error_listing_valid_roles() {
        let raw = args(&["template", "wizard"]);
        let err = parse(&raw).expect_err("unknown role must fail");
        let msg = err.to_string();
        assert!(msg.contains("wizard"), "error should echo bad role: {msg}");
        assert!(msg.contains("worker"), "error should list worker: {msg}");
        assert!(
            msg.contains("reviewer"),
            "error should list reviewer: {msg}"
        );
        assert!(
            msg.contains("consolidator"),
            "error should list consolidator: {msg}"
        );
    }

    #[test]
    fn missing_role_and_unknown_subcommand_return_actionable_errors() {
        let missing_raw = args(&["template"]);
        let missing = parse(&missing_raw).expect_err("missing role must fail");
        let missing_msg = missing.to_string();
        assert!(missing_msg.contains("worker"));
        assert!(missing_msg.contains("reviewer"));
        assert!(missing_msg.contains("consolidator"));

        let unknown_raw = args(&["bogus"]);
        let unknown_sub = parse(&unknown_raw).expect_err("unknown subcommand must fail");
        let sub_msg = unknown_sub.to_string();
        assert!(sub_msg.contains("list"));
        assert!(sub_msg.contains("template"));
    }

    #[test]
    fn list_outputs_all_roles_in_plain_text_and_json() {
        let text_raw = args(&["list"]);
        let text_cmd = parse(&text_raw).expect("parse list");
        let text_out = execute(&text_cmd).expect("execute list");
        for role in AgentRole::ALL {
            assert!(text_out.contains(role.as_str()));
            assert!(text_out.contains(role.summary()));
        }

        let json_raw = args(&["list", "--json"]);
        let json_cmd = parse(&json_raw).expect("parse list --json");
        let json_out = execute(&json_cmd).expect("execute list --json");
        let payload: Value = serde_json::from_str(&json_out).expect("valid list json");
        let roles = payload["roles"].as_array().expect("roles array");
        assert_eq!(roles.len(), AgentRole::ALL.len());
        for (entry, role) in roles.iter().zip(AgentRole::ALL) {
            assert_eq!(entry["role"], role.as_str());
            assert_eq!(entry["description"], role.summary());
        }
    }

    #[test]
    fn help_variants_succeed() {
        for raw_words in [
            &[][..],
            &["--help"][..],
            &["-h"][..],
            &["help"][..],
            &["list", "--help"][..],
            &["template", "--help"][..],
            &["template", "-h"][..],
        ] {
            let raw = args(raw_words);
            let cmd = parse(&raw).expect("help should parse");
            assert_eq!(cmd, AgentCommand::Help, "{raw_words:?}");
            let out = execute(&cmd).expect("help should render");
            assert!(out.contains("sace agent"));
            assert!(out.contains("worker"));
            assert!(out.contains("reviewer"));
            assert!(out.contains("consolidator"));
        }
    }
}
