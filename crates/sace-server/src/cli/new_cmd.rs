//! `sace new <name>` (#160): create a zero-Git project from an offline template on the daemon
//! (`POST /v1/repos/new`) and print where it lives.

use super::Result;
use super::client::{LocalDaemonClient, REMOTE_VALUES, Remote};
use super::options::Options;
use crate::project_new::{NewProjectRequest, ProjectTemplate, validate_request};
use serde_json::Value;
use std::path::Path;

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
    let client = LocalDaemonClient::connect(home, &parsed.remote)?;
    let reply = client
        .post("/v1/repos/new", &payload(&parsed.request)?)
        .await?;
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
