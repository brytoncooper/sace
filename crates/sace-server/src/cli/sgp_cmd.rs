use super::client::{self, LocalDaemonClient};
use super::{Result, options::Options};
use serde_json::{Value, json};
use std::io::Read as _;
use std::path::{Path, PathBuf};

fn parse_args(args: &[String]) -> Result<Options<'_>> {
    let options = Options::parse(
        args,
        &[],
        &["file", "json", "server", "repo", "token-file"],
        0,
    )?;
    if options.value("file").is_some() && options.value("json").is_some() {
        return Err("choose one of --file, --json, or stdin".into());
    }
    Ok(options)
}

async fn connect(home: &Path, options: &Options<'_>) -> Result<LocalDaemonClient> {
    let repo = options.value("repo");
    if let Some(repo) = repo {
        crate::registry::validate_repo_id(repo)?;
    }
    let token_file = options.value("token-file").map(Path::new);
    let Some(server) = options.value("server") else {
        let token = match token_file {
            Some(path) => client::read_token_file(path)?,
            None => client::read_admin_token(home)?,
        };
        let repo = match repo {
            Some(repo) => repo.to_string(),
            None => {
                LocalDaemonClient::local_with_token(&token, None)?
                    .repo(None)
                    .await?
            }
        };
        let client = LocalDaemonClient::local_with_token(&token, Some(&repo))?;
        return Ok(match token_file {
            Some(_) => client.with_token_file_hint(),
            None => client,
        });
    };
    let token = client::read_token_file(token_file.ok_or("--server requires --token-file")?)?;
    let ca = std::env::var_os("SACE_CA_PEM").map(PathBuf::from);
    let remote = |url: &str| -> Result<LocalDaemonClient> {
        Ok(LocalDaemonClient::remote(url, &token, ca.clone())?.with_token_file_hint())
    };
    let uri: http::Uri = server.parse()?;
    if let Some(id) = uri
        .path()
        .strip_prefix("/v1/repos/")
        .and_then(|path| path.strip_suffix("/mcp"))
    {
        crate::registry::validate_repo_id(id)?;
        if repo.is_some_and(|repo| repo != id) {
            return Err("--repo must match the repository in --server".into());
        }
        return remote(server);
    }
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return Err("--server must be a server origin or repository MCP URL".into());
    }
    let repo = match repo {
        Some(repo) => repo.to_string(),
        None => remote(server)?.repo(None).await?,
    };
    crate::registry::validate_repo_id(&repo)?;
    remote(&format!(
        "{}/v1/repos/{repo}/mcp",
        server.trim_end_matches('/')
    ))
}

async fn rpc(client: &mut LocalDaemonClient, id: u64, request: &Value) -> Result<Value> {
    let mut reply = client
        .send(request)
        .await?
        .into_iter()
        .find(|message| message["id"].as_u64() == Some(id))
        .ok_or("server did not return an MCP response")?;
    if let Some(error) = reply["error"]["message"].as_str() {
        return Err(error.to_string().into());
    }
    Ok(reply["result"].take())
}

/// The `{ok, result, warnings}` body of an `sgp` `tools/call` result, and whether both the tool
/// call and its pipeline passed.
pub(super) fn decode_reply(response: &Value) -> Result<(Value, bool)> {
    let text = response["content"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["type"] == "text"))
        .and_then(|item| item["text"].as_str())
        .ok_or("server did not return a JSON tool response")?;
    let body: Value = serde_json::from_str(text)?;
    let passed = body["ok"]
        .as_bool()
        .ok_or("tool response has no ok field")?
        && body["result"]["ok"] != false
        && response["isError"] != true;
    Ok((body, passed))
}

/// The MCP `initialize` request (JSON-RPC `id`) of a client named `client`.
pub(super) fn initialize_request(id: u64, client: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "initialize",
        "params": {
            "protocolVersion": crate::mcp_http::PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": client, "version": env!("CARGO_PKG_VERSION")},
        },
    })
}

pub(super) async fn run(home: &Path, args: &[String]) -> Result<()> {
    let options = parse_args(args)?;
    let payload = if let Some(file) = options.value("file") {
        std::fs::read_to_string(file)?
    } else if let Some(json) = options.value("json") {
        json.to_string()
    } else {
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        input
    };
    let payload: Value = serde_json::from_str(&payload)?;
    if !payload.is_object() {
        return Err("SGP input must be a JSON object".into());
    }
    let mut client = connect(home, &options).await?;
    rpc(&mut client, 1, &initialize_request(1, "sace sgp")).await?;
    client
        .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await?;
    let response = rpc(
        &mut client,
        2,
        &json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "sgp", "arguments": payload},
        }),
    )
    .await?;
    let (body, passed) = decode_reply(&response)?;
    println!("{}", serde_json::to_string(&body)?);
    if passed {
        Ok(())
    } else {
        Err("SGP pipeline failed".into())
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_reply, parse_args};
    use serde_json::json;

    #[test]
    fn sgp_args_accept_stdin_file_and_inline_json() {
        assert!(parse_args(&[]).is_ok());
        let args = [
            "--file",
            "pipeline.json",
            "--server",
            "http://localhost:8442",
            "--repo",
            "sample",
            "--token-file",
            "token",
        ]
        .map(String::from);
        let parsed = parse_args(&args).unwrap();
        assert_eq!(parsed.value("file"), Some("pipeline.json"));
        assert_eq!(parsed.value("server"), Some("http://localhost:8442"));
        assert_eq!(parsed.value("repo"), Some("sample"));
        assert_eq!(parsed.value("token-file"), Some("token"));
        let args = ["--json", r#"{"steps":[]}"#].map(String::from);
        assert_eq!(
            parse_args(&args).unwrap().value("json"),
            Some(r#"{"steps":[]}"#)
        );
    }

    #[test]
    fn sgp_args_reject_multiple_sources_and_malformed_options() {
        for args in [
            &["--file", "pipeline.json", "--json", "{}"][..],
            &["--json"],
            &["pipeline.json"],
            &["--repo", "a", "--repo", "b"],
            &["--unknown"],
        ] {
            let args: Vec<_> = args.iter().map(|arg| (*arg).to_string()).collect();
            assert!(parse_args(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn sgp_reply_detects_tool_and_pipeline_failures() {
        for (tool_ok, pipeline_ok) in [(true, true), (true, false), (false, false)] {
            let body = json!({"ok": tool_ok, "result": {"ok": pipeline_ok}});
            let reply = json!({
                "isError": !tool_ok,
                "content": [{"type": "text", "text": body.to_string()}],
            });
            assert_eq!(
                decode_reply(&reply).unwrap(),
                (body, tool_ok && pipeline_ok)
            );
        }
    }
}
