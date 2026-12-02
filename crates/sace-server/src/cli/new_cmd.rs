//! `sace new <name>` (#160): create a zero-Git project from an offline template on the daemon
//! (`POST /v1/repos/new`) and print where it lives. Also hosts the connection options shared with
//! `sace deps` (`--url`, `--token`, `--ca`).

use super::Result;
use super::daemon;
use super::options::Options;
use crate::project_new::{NewProjectRequest, ProjectTemplate, validate_request};
use crate::proxy::{HttpMcpClient, ProxyConfig};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Environment variable holding a Bearer token when `--token` is not given.
const TOKEN_ENV: &str = "SACE_TOKEN";

/// Where a command sends its request: the local daemon (default) or `--url`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Remote<'a> {
    pub url: Option<&'a str>,
    pub token: Option<&'a str>,
    pub ca: Option<&'a str>,
}

/// Value options every remote-capable command accepts.
pub(super) const REMOTE_VALUES: [&str; 3] = ["url", "token", "ca"];

impl<'a> Remote<'a> {
    /// `--url` / `--token` / `--ca` of `options`; a `--url` must be `http(s)://`.
    pub(super) fn from_options(options: &Options<'a>) -> Result<Self> {
        let url = options.value("url");
        if let Some(url) = url
            && !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return Err("--url must start with http:// or https://".into());
        }
        Ok(Self {
            url,
            token: options.value("token"),
            ca: options.value("ca"),
        })
    }

    /// An HTTP client for this remote. The token is `--token`, else `$SACE_TOKEN`, else the
    /// local daemon's `local-admin.token`.
    pub(super) fn client(&self, home: &Path) -> Result<HttpMcpClient> {
        let token = match self.token {
            Some(token) => token.to_string(),
            None => match std::env::var(TOKEN_ENV) {
                Ok(token) if !token.trim().is_empty() => token,
                _ => std::fs::read_to_string(home.join("local-admin.token")).map_err(|e| {
                    format!("no token: pass --token, set {TOKEN_ENV} or run `sace up` ({e})")
                })?,
            },
        };
        let token = token.trim().to_string();
        match self.url {
            None => daemon::local_client(token, None),
            Some(url) => Ok(HttpMcpClient::try_from(ProxyConfig {
                endpoint_url: format!("{}/v1/repos", url.trim_end_matches('/')),
                bearer_token: token,
                ca_pem: self.ca.map(PathBuf::from),
                max_retries: 0,
            })?),
        }
    }
}

/// POST `body` to `path`; a non-2xx reply becomes `<status>: <error.message>`.
pub(super) async fn post(client: &HttpMcpClient, path: &str, body: &Value) -> Result<Value> {
    let (status, reply) = client.request_json(path, Some(body)).await?;
    if status.is_success() {
        return Ok(reply);
    }
    let message = reply
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("request failed");
    Err(format!("{status}: {message}").into())
}

/// Parsed `sace new` arguments.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct NewArgs<'a> {
    pub request: NewProjectRequest,
    pub remote: Remote<'a>,
    pub json: bool,
}

/// Parse `sace new <name> [--template t] [--description d] [--init-git] [--url u] [--token t]
/// [--ca pem] [--json]`; the request is validated before anything is sent.
pub(super) fn parse(args: &[String]) -> Result<NewArgs<'_>> {
    let mut values = vec!["template", "description"];
    values.extend(REMOTE_VALUES);
    let options = Options::parse(args, &["init-git", "json"], &values, 1)?;
    let name = options
        .positional
        .first()
        .ok_or("new needs a project name: sace new <name> [--template <template>]")?;
    let template = options
        .value("template")
        .map(ProjectTemplate::parse)
        .transpose()?
        .unwrap_or_default();
    let request = NewProjectRequest {
        name: (*name).to_string(),
        template,
        description: options.value("description").map(str::to_string),
        init_git: options.flag("init-git"),
    };
    validate_request(&request)?;
    Ok(NewArgs {
        request,
        remote: Remote::from_options(&options)?,
        json: options.flag("json"),
    })
}

/// The `POST /v1/repos/new` body.
pub(super) fn payload(request: &NewProjectRequest) -> Result<Value> {
    Ok(serde_json::to_value(request)?)
}

/// Human summary of a `201` reply.
fn summary(reply: &Value) -> String {
    let repo = &reply["repo"];
    let text = |key: &str| repo[key].as_str().unwrap_or("?").to_string();
    let git = if repo["git"] == true {
        "git init done"
    } else {
        "no Git"
    };
    format!(
        "Created {} ({} template, {git}) at {}\n  main commit {}\n  next: sace connect --repo {}",
        text("repo_id"),
        text("template"),
        text("repo_root"),
        text("commit_id"),
        text("repo_id"),
    )
}

/// `sace new`.
pub(super) async fn run(home: &Path, args: &[String]) -> Result<()> {
    let parsed = parse(args)?;
    let client = parsed.remote.client(home)?;
    let reply = post(&client, "/v1/repos/new", &payload(&parsed.request)?).await?;
    if parsed.json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        println!("{}", summary(&reply));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn parses_every_option_and_builds_the_payload() {
        let raw = args(&[
            "demo",
            "--template",
            "rust",
            "--description",
            "My demo",
            "--init-git",
            "--url",
            "https://sace.example:8443/",
            "--token",
            "tok",
            "--ca",
            "/etc/ca.pem",
            "--json",
        ]);
        let parsed = parse(&raw).unwrap();
        assert_eq!(parsed.request.name, "demo");
        assert_eq!(parsed.request.template, ProjectTemplate::Rust);
        assert!(parsed.request.init_git && parsed.json);
        assert_eq!(
            parsed.remote,
            Remote {
                url: Some("https://sace.example:8443/"),
                token: Some("tok"),
                ca: Some("/etc/ca.pem"),
            }
        );
        assert_eq!(
            payload(&parsed.request).unwrap(),
            json!({ "name": "demo", "template": "rust", "description": "My demo",
                    "init_git": true })
        );
    }

    #[test]
    fn defaults_to_the_empty_template_without_git_on_the_local_daemon() {
        let raw = args(&["demo"]);
        let parsed = parse(&raw).unwrap();
        assert_eq!(parsed.request.template, ProjectTemplate::Empty);
        assert!(!parsed.request.init_git && !parsed.json);
        assert_eq!(parsed.remote, Remote::default());
        assert_eq!(
            payload(&parsed.request).unwrap(),
            json!({ "name": "demo", "template": "empty", "description": null,
                    "init_git": false })
        );
    }

    #[test]
    fn every_template_name_is_accepted() {
        for template in ProjectTemplate::ALL {
            let raw = args(&["demo", "--template", template.as_str()]);
            assert_eq!(parse(&raw).unwrap().request.template, template);
        }
    }

    #[test]
    fn rejects_bad_input_before_sending_anything() {
        for bad in [
            &[][..],
            &["../escape"][..],
            &[".hidden"][..],
            &["new"][..],
            &["a", "b"][..],
            &["demo", "--template", "cobol"][..],
            &["demo", "--template"][..],
            &["demo", "--shell", "sh"][..],
            &["demo", "--url", "ftp://host"][..],
            &["demo", "--json", "--json"][..],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn summary_names_the_project_and_its_commit() {
        let reply = json!({ "ok": true, "repo": {
            "repo_id": "demo", "template": "rust", "repo_root": "/data/projects/demo",
            "git": false, "commit_id": "c1", "symbols": 3, "containers": 3 } });
        let text = summary(&reply);
        assert!(text.contains("Created demo (rust template, no Git) at /data/projects/demo"));
        assert!(text.contains("main commit c1"));
        assert!(text.contains("sace connect --repo demo"));
    }
}
