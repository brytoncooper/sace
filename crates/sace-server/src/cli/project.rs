use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;

const BEGIN: &str = "<!-- sace:begin -->";
const END: &str = "<!-- sace:end -->";

pub(super) fn configure(root: &Path, args: &[&str], client: Option<&str>) -> super::Result<()> {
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
    let template = r"## Use SACE for agent work

- Start agents in the existing project workspace. Select shared or local workspace mode in the agent harness.
- Use the project's SACE MCP endpoint for repository reads, searches, edits, tests, and commits. Never create a Git worktree or ask the harness for worktree isolation.
- Create a shared SACE branch from `origin-main` with `create_branch`, or use the branch assigned by your lead. Pass its name to `begin_tx` and read the transaction with its `tx_id`.
- Assign parallel agents different symbols or modules on that branch. Use `stage_batch`, check `diff_tx`, and run `run_tests` against the staged transaction.
- Use `rebase_tx` if the branch moves, resolve any reported symbol conflicts, and commit a small, coherent slice. Export to Git when opening a pull request.";
    let block = format!("{BEGIN}\n{}\n{END}", template.trim_end());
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
    use super::replace_block;

    #[test]
    fn managed_block_updates_in_place() -> super::super::Result<()> {
        let text = replace_block("# Project\n", "BEGIN", "END", "BEGIN\nfirst\nEND")?;
        let updated = replace_block(&text, "BEGIN", "END", "BEGIN\nsecond\nEND")?;
        assert_eq!(updated, "# Project\n\nBEGIN\nsecond\nEND\n");
        assert!(replace_block("END\nBEGIN", "BEGIN", "END", "").is_err());
        Ok(())
    }
}
