use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;

const BEGIN: &str = "<!-- sace:begin -->";
const END: &str = "<!-- sace:end -->";

pub(super) fn configure(root: &Path, args: &[&str], client: Option<&str>) -> super::Result<()> {
    configure_with_options(root, args, client, Some(sace_mcp::ToolProfile::Core))
}

pub(super) fn configure_with_options(
    root: &Path,
    args: &[&str],
    client: Option<&str>,
    agent_doc_profile: Option<sace_mcp::ToolProfile>,
) -> super::Result<()> {
    let executable = std::env::current_exe()?;
    let home = super::home()?;
    let entry = json!({
        "command": executable, "args": args, "env": { "SACE_HOME": home }
    });
    let configs: &[&str] = match client {
        Some("claude") => &[".mcp.json"],
        Some("cursor") => &[".cursor/mcp.json"],
        Some("codex") => &[".codex/config.toml"],
        Some("antigravity") => &[".agents/mcp_config.json"],
        None | Some("t3") => &[
            ".mcp.json",
            ".cursor/mcp.json",
            ".codex/config.toml",
            ".agents/mcp_config.json",
        ],
        Some(_) => return Err("client must be claude, cursor, codex, antigravity, or t3".into()),
    };
    for &file in configs {
        if let Some(folder) = Path::new(file)
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            reject_symlink(&root.join(folder))?;
        }
    }
    if root.join(".git").exists() {
        exclude_configs(root, configs)?;
    }
    for &file in configs {
        let path = root.join(file);
        if file == ".codex/config.toml" {
            write_codex(&path, &executable, args, &home)?;
        } else {
            write_mcp_json(&path, &entry)?;
        }
    }
    if let Some(profile) = agent_doc_profile {
        write_agent_docs(root, profile)?;
    }
    Ok(())
}

fn write_agent_docs(root: &Path, profile: sace_mcp::ToolProfile) -> super::Result<()> {
    let (workflow, export) = if profile == sace_mcp::ToolProfile::Sgp {
        (
            r"- Use `sgp` (Symbol Graph Protocol) with `tx.ref` set to the shared SACE branch and `auto_rebase: true`. Batch exploration, then run `edit`, `test`, and `commit` steps in one pipeline.",
            "\n- In SGP, use a `diff` step with `from`, `to`, and `seam_signals: true` for the post-wave check. Use a client connected with `--profile core` for `export_pr` if your client only exposes `sgp`.",
        )
    } else {
        (
            r"- Use the branch assigned by your lead or create one from `origin-main` with `create_branch`. Use `apply_edits` with `impacted_only: true` to stage and test changes before committing. If a branch update causes a conflict, use `rebase_tx` and resolve the reported symbol overlaps.",
            "",
        )
    };
    let block = format!(
        r"{BEGIN}
## Use SACE for agent work

- Start agents in the existing project workspace. Use the project's SACE MCP endpoint for repository reads, searches, edits, tests, and commits. Never create a Git worktree or ask the harness for worktree isolation.
- Assign parallel agents by role or goal on one shared SACE branch. Do not partition by file or folder or pre-audit the work for collisions.
- Reuse existing symbols at HEAD and start with shared interfaces. Commit small compiling slices often so symbol-level MVCC and caller validation surface overlaps early.
{workflow}
- After a parallel wave, run `diff_refs(from, to, seam_signals: true)` before `export_pr`. If `needs_consolidation` is true, have one agent review and update the flagged symbols and their callers. Export to Git when opening a pull request.{export}
{END}"
    );
    for file in ["AGENTS.md", "CLAUDE.md"] {
        let path = root.join(file);
        let text = read_text(&path)?;
        super::write_private(&path, replace_block(&text, BEGIN, END, &block)?.as_bytes())?;
    }
    Ok(())
}

fn read_text(path: &Path) -> super::Result<String> {
    reject_symlink(path)?;
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error.into()),
    }
}

fn write_mcp_json(path: &Path, entry: &Value) -> super::Result<()> {
    let existing = read_text(path)?;
    let mut config: Value = if existing.is_empty() {
        json!({})
    } else {
        serde_json::from_str(&existing)?
    };
    let servers = config
        .as_object_mut()
        .ok_or("MCP configuration must be a JSON object")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("mcpServers must be a JSON object")?;
    servers.insert("sace".into(), entry.clone());
    super::write_private(path, &serde_json::to_vec_pretty(&config)?)
}

fn write_codex(path: &Path, executable: &Path, args: &[&str], home: &Path) -> super::Result<()> {
    const BEGIN: &str = "# sace:begin";
    const END: &str = "# sace:end";
    let text = read_text(path)?;
    if !text.contains(BEGIN) && text.lines().any(|line| line.trim() == "[mcp_servers.sace]") {
        return Err("existing Codex MCP server named sace has no managed block".into());
    }
    let block = format!(
        "{BEGIN}\n[mcp_servers.sace]\ncommand = {}\nargs = {}\n[mcp_servers.sace.env]\nSACE_HOME = {}\n{END}",
        serde_json::to_string(executable)?,
        serde_json::to_string(args)?,
        serde_json::to_string(home)?,
    );
    super::write_private(path, replace_block(&text, BEGIN, END, &block)?.as_bytes())
}

fn replace_block(text: &str, begin: &str, end: &str, block: &str) -> super::Result<String> {
    match (
        text.match_indices(begin).collect::<Vec<_>>().as_slice(),
        text.match_indices(end).collect::<Vec<_>>().as_slice(),
    ) {
        ([], []) if text.is_empty() => Ok(format!("{block}\n")),
        ([], []) => Ok(format!("{}\n\n{block}\n", text.trim_end())),
        ([(start, _)], [(finish, _)]) if start < finish => Ok(format!(
            "{}{block}{}",
            &text[..*start],
            &text[finish + end.len()..]
        )),
        _ => Err("SACE managed block has missing, repeated, or out-of-order markers".into()),
    }
}

fn exclude_configs(root: &Path, paths: &[&str]) -> super::Result<()> {
    let tracked = Command::new("git")
        .current_dir(root)
        .args(["ls-files", "--"])
        .args(paths)
        .output()?;
    if !tracked.status.success() || !tracked.stdout.is_empty() {
        return Err("project MCP configuration paths must be untracked".into());
    }
    let output = Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--git-path", "info/exclude"])
        .output()?;
    if !output.status.success() {
        return Err("cannot locate the project's Git exclude file".into());
    }
    let path = root.join(String::from_utf8(output.stdout)?.trim_end());
    let text = read_text(&path)?;
    let block = "# sace:begin\n/.mcp.json\n/.cursor/mcp.json\n/.codex/config.toml\n/.agents/mcp_config.json\n# sace:end";
    super::write_private(
        &path,
        replace_block(&text, "# sace:begin", "# sace:end", block)?.as_bytes(),
    )
}

fn reject_symlink(path: &Path) -> super::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => {
            Err(format!("SACE config path is a symlink: {}", path.display()).into())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::{configure, replace_block};
    use crate::cli::{Result, up};
    use sace_mcp::ToolProfile;
    use serde_json::{Value, json};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Result<Self> {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("sace-cli-project-{}-{nonce}", std::process::id()));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn managed_docs_use_role_based_coordination() -> Result<()> {
        let root = Scratch::new()?;
        configure(&root.0, &["mcp", "--repo", "demo"], Some("claude"))?;
        for file in ["AGENTS.md", "CLAUDE.md"] {
            let text = fs::read_to_string(root.0.join(file))?;
            assert!(text.contains("by role or goal"));
            assert!(text.contains("Do not partition by file or folder"));
            assert!(text.contains("small compiling slices"));
            assert!(text.contains("diff_refs(from, to, seam_signals: true)"));
            assert!(text.contains("Never create a Git worktree"));
        }
        Ok(())
    }

    #[test]
    fn connect_sets_profile_in_every_client_and_updates_agent_docs() -> Result<()> {
        let root = Scratch::new()?;
        let token_path = up::project_token(&root.0, "demo")?;
        crate::cli::write_private(&token_path, b"unused test token")?;
        let agent_doc = root.0.join("AGENTS.md");
        fs::write(
            &agent_doc,
            "# Project\n\n<!-- sace:begin -->\nold instructions\n<!-- sace:end -->\n\n## Local rules\n",
        )?;

        for (profile, present, absent) in [
            (
                ToolProfile::Sgp,
                "`sgp` (Symbol Graph Protocol)",
                "`apply_edits`",
            ),
            (
                ToolProfile::Core,
                "`apply_edits`",
                "`sgp` (Symbol Graph Protocol)",
            ),
        ] {
            up::connect(&root.0, &root.0, "demo", None, profile, true)?;
            let args = ["mcp", "--repo", "demo", "--profile", profile.as_str()];
            for path in [".mcp.json", ".cursor/mcp.json", ".agents/mcp_config.json"] {
                let config: Value = serde_json::from_slice(&fs::read(root.0.join(path))?)?;
                assert_eq!(config["mcpServers"]["sace"]["args"], json!(args));
            }
            let codex = fs::read_to_string(root.0.join(".codex/config.toml"))?;
            assert!(codex.contains(&format!("args = {}", serde_json::to_string(&args)?)));

            for path in ["AGENTS.md", "CLAUDE.md"] {
                let text = fs::read_to_string(root.0.join(path))?;
                assert!(text.contains(present));
                assert!(!text.contains(absent));
                assert_eq!(text.matches(super::BEGIN).count(), 1);
                assert_eq!(text.matches(super::END).count(), 1);
            }
            let text = fs::read_to_string(&agent_doc)?;
            assert!(text.starts_with("# Project\n\n"));
            assert!(text.ends_with("\n\n## Local rules\n"));
            assert!(!text.contains("old instructions"));
        }
        Ok(())
    }

    #[test]
    fn no_agent_md_skips_creating_or_updating_both_docs() -> Result<()> {
        let root = Scratch::new()?;
        let token_path = up::project_token(&root.0, "demo")?;
        crate::cli::write_private(&token_path, b"unused test token")?;
        let docs = ["AGENTS.md", "CLAUDE.md"].map(|name| root.0.join(name));

        up::connect(
            &root.0,
            &root.0,
            "demo",
            Some("claude"),
            ToolProfile::Sgp,
            false,
        )?;
        assert!(root.0.join(".mcp.json").is_file());
        for path in &docs {
            assert!(!path.exists());
            fs::write(path, super::BEGIN)?;
        }

        up::connect(
            &root.0,
            &root.0,
            "demo",
            Some("claude"),
            ToolProfile::Core,
            false,
        )?;
        for path in docs {
            assert_eq!(fs::read_to_string(path)?, super::BEGIN);
        }
        let config: Value = serde_json::from_slice(&fs::read(root.0.join(".mcp.json"))?)?;
        assert_eq!(
            config["mcpServers"]["sace"]["args"],
            json!(["mcp", "--repo", "demo", "--profile", "core"])
        );
        Ok(())
    }

    #[test]
    fn managed_block_updates_in_place() -> Result<()> {
        let text = replace_block("# Project\n", "BEGIN", "END", "BEGIN\nfirst\nEND")?;
        let updated = replace_block(&text, "BEGIN", "END", "BEGIN\nsecond\nEND")?;
        assert_eq!(updated, "# Project\n\nBEGIN\nsecond\nEND\n");
        assert!(replace_block("END\nBEGIN", "BEGIN", "END", "").is_err());
        Ok(())
    }
}
