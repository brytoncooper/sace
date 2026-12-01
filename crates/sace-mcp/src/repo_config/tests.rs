//! `sace.toml` / `local.toml` parsing and validation: the documented example parses, every
//! guardrail refuses with the offending key, local values resolve, and dangling paths are named.

use super::{LocalConfig, RepoConfig};
use std::collections::BTreeSet;

/// The `AuST` Workplace shape documented in `docs/REPO_CONFIG.md`.
const WORKPLACE: &str = r#"
# Only what auto-detection cannot know.
[repo]
exclude = ["frontend/vendor/**"]

[[adapters]]
lang = "typescript"
root = "frontend"
project = "frontend/tsconfig.base.json"

[[adapters]]
lang = "text"
include = ["**/*.ps1", "**/*.psm1"]

[tests.frontend]
command = ["bun", "test", "--isolate"]
cwd = "frontend"
match = ["frontend/**/*.test.ts", "frontend/**/*.test.tsx"]

[tests.backend]
command = ["python", "-m", "pytest", "--reuse-db"]
cwd = "backend/django"
match = ["backend/django/**/test_*.py", "backend/django/**/tests.py"]
env = { DJANGO_ENV = "local_test" }
requires_local = ["DJANGO_LOCAL_TEST_PG_PORT"]

[sandbox]
reuse = ["frontend/node_modules", "backend/django/venv_django"]

[bridges.git]
remote = "origin"
branch = "master"
tracking_ref = "origin-main"
"#;

fn issues(text: &str) -> Vec<String> {
    match RepoConfig::parse(text) {
        Ok(c) => panic!("expected issues, parsed {c:?}"),
        Err(issues) => issues.iter().map(ToString::to_string).collect(),
    }
}

fn assert_issue(text: &str, key: &str, needle: &str) {
    let all = issues(text);
    assert!(
        all.iter()
            .any(|i| i.starts_with(&format!("{key}: ")) && i.contains(needle)),
        "no `{key}` issue containing `{needle}` in {all:#?}"
    );
}

fn paths(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(ToString::to_string).collect()
}

#[test]
fn documented_workplace_example_parses_into_every_section() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    assert_eq!(c.repo.exclude, ["frontend/vendor/**"]);
    let ts = c.adapter("typescript").unwrap();
    assert_eq!(ts.root.as_deref(), Some("frontend"));
    assert_eq!(ts.project.as_deref(), Some("frontend/tsconfig.base.json"));
    assert_eq!(
        c.adapter("text").unwrap().include,
        ["**/*.ps1", "**/*.psm1"]
    );
    let backend = &c.tests["backend"];
    assert_eq!(backend.command, ["python", "-m", "pytest", "--reuse-db"]);
    assert_eq!(backend.cwd.as_deref(), Some("backend/django"));
    assert_eq!(backend.env["DJANGO_ENV"], "local_test");
    assert_eq!(backend.requires_local, ["DJANGO_LOCAL_TEST_PG_PORT"]);
    assert_eq!(c.sandbox.reuse.len(), 2);
    assert_eq!(c.git.branch.as_deref(), Some("master"));
}

#[test]
fn an_empty_file_is_a_valid_config_that_changes_nothing() {
    let c = RepoConfig::parse("# nothing to override\n").unwrap();
    assert_eq!(c, RepoConfig::default());
    assert!(!c.scopes_paths());
    assert!(c.admits("typescript", "frontend/a.ts"));
}

#[test]
fn unknown_keys_are_refused_with_their_full_key_and_the_valid_ones() {
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\ncmd = \"b\"\n",
        "tests.x.cmd",
        "unknown key",
    );
    assert_issue(
        "[[adapters]]\nlang = \"ts\"\nroots = \"a\"\n",
        "adapters[0].roots",
        "root",
    );
    assert_issue("workers = \"4\"\n", "workers", "unknown key");
    assert_issue(
        "[bridges.svn]\nremote = \"x\"\n",
        "bridges.svn",
        "expected one of: git",
    );
}

#[test]
fn eol_policy_is_refused_until_issue_61_lands() {
    assert_issue("[repo]\neol = \"lf\"\n", "repo.eol", "#61");
}

#[test]
fn secrets_are_refused_in_env_names_values_and_command_arguments() {
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { GITHUB_TOKEN = \"x\" }\n",
        "tests.x.env.GITHUB_TOKEN",
        "secret",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { OPENAI_API_KEY = \"x\" }\n",
        "tests.x.env.OPENAI_API_KEY",
        "secret",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { DATABASE_URL = \"postgres://u:hunter2@db/x\" }\n",
        "tests.x.env.DATABASE_URL",
        "password",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"curl\", \"-H\", \"ghp_0123456789abcdefghij\"]\n",
        "tests.x.command[2]",
        "access token",
    );
}

#[test]
fn ports_worker_limits_and_absolute_paths_are_refused_as_machine_tuning() {
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { PG_PORT = \"5433\" }\n",
        "tests.x.env.PG_PORT",
        "requires_local",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { CARGO_BUILD_JOBS = \"8\" }\n",
        "tests.x.env.CARGO_BUILD_JOBS",
        "machine tuning",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"C:/Python311/python.exe\"]\n",
        "tests.x.command[0]",
        "absolute",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { CFG = \"/etc/app.cfg\" }\n",
        "tests.x.env.CFG",
        "absolute",
    );
    assert_issue(
        "[[adapters]]\nlang = \"ts\"\nroot = \"C:\\\\repo\\\\frontend\"\n",
        "adapters[0].root",
        "",
    );
    assert_issue(
        "[sandbox]\nreuse = [\"../outside\"]\n",
        "sandbox.reuse[0]",
        "..",
    );
}

#[test]
fn a_local_value_may_be_named_but_never_committed() {
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { DB_NAME = \"x\" }\nrequires_local = [\"DB_NAME\"]\n",
        "tests.x.requires_local[0]",
        "must not be committed",
    );
}

#[test]
fn non_repo_fact_values_and_bad_toml_report_their_line() {
    let numbers = issues("[tests.x]\ncommand = [\"a\"]\ntimeout = 30\n");
    assert!(numbers[0].contains("line 3"), "{numbers:?}");
    let broken = issues("[tests.x\ncommand = [\"a\"]\n");
    assert!(
        broken[0].contains("line 1") && broken[0].contains("invalid TOML"),
        "{broken:?}"
    );
}

#[test]
fn a_suite_without_a_command_and_duplicate_adapters_are_refused() {
    assert_issue("[tests.x]\ncwd = \"a\"\n", "tests.x.command", "required");
    assert_issue(
        "[[adapters]]\nlang = \"text\"\n[[adapters]]\nlang = \"text\"\n",
        "adapters[1].lang",
        "adapters[0]",
    );
}

#[test]
fn tracking_ref_main_and_option_like_git_names_are_refused() {
    assert_issue(
        "[bridges.git]\ntracking_ref = \"main\"\n",
        "bridges.git.tracking_ref",
        "main",
    );
    assert_issue(
        "[bridges.git]\nremote = \"--upload-pack=x\"\n",
        "bridges.git.remote",
        "`-`",
    );
}

#[test]
fn dangling_paths_name_the_key_and_directories_count_when_they_hold_a_file() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    let all = paths(&[
        "frontend/tsconfig.base.json",
        "frontend/apps/web/src/main.ts",
        "backend/django/manage.py",
    ]);
    assert!(c.dangling_paths(&all).is_empty());
    let renamed = paths(&[
        "web/tsconfig.base.json",
        "web/apps/web/src/main.ts",
        "backend/django/manage.py",
    ]);
    let keys: Vec<String> = c
        .dangling_paths(&renamed)
        .into_iter()
        .map(|i| i.key)
        .collect();
    assert_eq!(
        keys,
        [
            "adapters[0].root",
            "adapters[0].project",
            "tests.frontend.cwd"
        ]
    );
    // A sibling sharing the prefix is not the directory.
    let sibling = paths(&["frontend-old/a.ts", "backend/django/manage.py"]);
    assert!(
        c.dangling_paths(&sibling)
            .iter()
            .any(|i| i.key == "adapters[0].root")
    );
}

#[test]
fn admits_applies_repo_and_adapter_scopes_and_text_include_only_widens() {
    let c = RepoConfig::parse(
        "[repo]\nexclude = [\"vendor/**\"]\n\
         [[adapters]]\nlang = \"typescript\"\ninclude = [\"frontend/**\"]\nexclude = [\"**/*.gen.ts\"]\n\
         [[adapters]]\nlang = \"text\"\ninclude = [\"**/*.ps1\"]\n",
    )
    .unwrap();
    assert!(c.scopes_paths());
    assert!(c.admits("typescript", "frontend/a.ts"));
    assert!(!c.admits("typescript", "scripts/a.ts"));
    assert!(!c.admits("typescript", "frontend/x.gen.ts"));
    assert!(!c.admits("config", "vendor/pkg.json"));
    assert!(c.admits("config", "package.json"));
    assert!(c.admits("text", "notes.txt"));
}

#[test]
fn suites_for_path_follows_match_globs_and_local_overrides() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    assert_eq!(
        c.suites_for_path("frontend/libs/ui/a.test.ts", None),
        ["frontend"]
    );
    assert_eq!(
        c.suites_for_path("backend/django/app/tests/test_x.py", None),
        ["backend"]
    );
    assert!(c.suites_for_path("README.md", None).is_empty());
    let local =
        LocalConfig::parse("[tests.frontend]\nmatch = [\"frontend/**/*.spec.ts\"]\n").unwrap();
    assert!(
        c.suites_for_path("frontend/a.test.ts", Some(&local))
            .is_empty()
    );
    assert_eq!(
        c.suites_for_path("frontend/a.spec.ts", Some(&local)),
        ["frontend"]
    );
}

#[test]
fn resolve_suite_takes_local_values_then_the_host_and_names_what_is_missing() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    let none = |_: &str| None;
    let err = c.resolve_suite("backend", None, &none).unwrap_err();
    assert!(err.contains("DJANGO_LOCAL_TEST_PG_PORT"), "{err}");
    assert_eq!(c.missing_local_values(None, &none).len(), 1);

    let local = LocalConfig::parse(
        "[env]\nDJANGO_LOCAL_TEST_PG_PORT = \"5434\"\nDB_PASSWORD = \"local-only\"\n\
         [tests.backend]\ncommand = [\"venv_django/Scripts/python.exe\", \"-m\", \"pytest\"]\n",
    )
    .unwrap();
    let r = c.resolve_suite("backend", Some(&local), &none).unwrap();
    assert_eq!(r.command[0], "venv_django/Scripts/python.exe");
    assert_eq!(r.cwd.as_deref(), Some("backend/django"));
    assert!(r.env.contains(&("DJANGO_ENV".into(), "local_test".into())));
    assert!(
        r.env
            .contains(&("DJANGO_LOCAL_TEST_PG_PORT".into(), "5434".into()))
    );
    assert!(c.missing_local_values(Some(&local), &none).is_empty());

    let host = |v: &str| (v == "DJANGO_LOCAL_TEST_PG_PORT").then(|| "6000".to_string());
    let r = c.resolve_suite("backend", None, &host).unwrap();
    assert!(
        r.env
            .contains(&("DJANGO_LOCAL_TEST_PG_PORT".into(), "6000".into()))
    );

    let unknown = c.resolve_suite("e2e", None, &none).unwrap_err();
    assert!(unknown.contains("backend, frontend"), "{unknown}");
}

#[test]
fn local_toml_takes_machine_values_but_never_graph_settings() {
    let local = LocalConfig::parse(
        "[env]\nGITHUB_TOKEN = \"ghp_localonlylocalonly1234\"\n[bridges.git]\nremote = \"upstream\"\n",
    )
    .unwrap();
    assert_eq!(local.git.remote.as_deref(), Some("upstream"));
    let err =
        LocalConfig::parse("[[adapters]]\nlang = \"typescript\"\nroot = \"x\"\n").unwrap_err();
    assert_eq!(err[0].key, "adapters");
    let err = LocalConfig::parse("[sandbox]\nreuse = [\"x\"]\n").unwrap_err();
    assert_eq!(err[0].key, "sandbox");
}

#[test]
fn git_bridge_local_fields_override_committed_ones_individually() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    let local = LocalConfig::parse("[bridges.git]\nremote = \"fork\"\n").unwrap();
    let git = c.git.overlaid(&local.git);
    assert_eq!(git.remote.as_deref(), Some("fork"));
    assert_eq!(git.branch.as_deref(), Some("master"));
}

#[test]
fn toml_value_parser_reads_escapes_literals_dotted_keys_and_multiline_arrays() {
    let c = RepoConfig::parse(
        "[tests.\"e2e\"]\ncommand = [\n  'bun', # program\n  \"te\\u0073t\",\n]\nenv.NODE_ENV = \"test\"\n",
    )
    .unwrap();
    assert_eq!(c.tests["e2e"].command, ["bun", "test"]);
    assert_eq!(c.tests["e2e"].env["NODE_ENV"], "test");
}
