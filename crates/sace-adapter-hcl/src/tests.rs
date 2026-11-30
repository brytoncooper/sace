//! Scaffold tests for the HCL adapter wiring (lossless round-trip, kinds, refs, checks).

use super::{HclAdapter, LANGUAGE};
use crate::model::{TRIVIA_KIND, describe};
use crate::parse::{first_error, partition};
use crate::project::build_file;
use sace_engine::LanguageAdapter;
use sace_model::{EdgeKind, Snapshot};
use std::collections::BTreeSet;

const MAIN_TF: &str = r#"# Region to deploy into.
variable "region" {
  type    = string
  default = "us-east-1" # inline comment { not a brace
}

locals {
  name = "web-${var.region}"
}

/* The AMI. */
data "aws_ami" "ubuntu" {
  most_recent = true
}

resource "aws_instance" "web" {
  ami           = data.aws_ami.ubuntu.id
  instance_type = "t3.micro"
  tags = {
    Name = local.name
  }
}

output "id" {
  value = aws_instance.web.id
}
// trailing note
"#;

fn snapshot_of(files: &[(&str, &str)]) -> Snapshot {
    let mut snap = Snapshot::default();
    for (i, (rel, text)) in files.iter().enumerate() {
        let (ctr, syms) = build_file(rel, text, &format!("f{i}"));
        for sv in syms {
            snap.symbols.insert(sv.symbol_id.clone(), sv);
        }
        snap.containers.insert(ctr.container_id.clone(), ctr);
    }
    HclAdapter::relink(&mut snap, None);
    snap
}

#[test]
fn partition_is_lossless_and_one_chunk_per_block() {
    let chunks = partition(MAIN_TF);
    let joined: String = chunks.iter().map(|c| &MAIN_TF[c.start..c.end]).collect();
    assert_eq!(joined, MAIN_TF);
    let kinds: Vec<String> = chunks
        .iter()
        .map(|c| describe(&MAIN_TF[c.start..c.end]).kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "variable",
            "locals",
            "data",
            "resource",
            "output",
            TRIVIA_KIND
        ]
    );
}

#[test]
fn display_names_are_terraform_addresses() {
    let displays: Vec<String> = partition(MAIN_TF)
        .iter()
        .map(|c| describe(&MAIN_TF[c.start..c.end]).display)
        .collect();
    assert_eq!(
        displays,
        [
            "var.region",
            "locals",
            "data.aws_ami.ubuntu",
            "aws_instance.web",
            "output.id",
            TRIVIA_KIND
        ]
    );
    let attr = describe("region = \"eu-west-1\"\n");
    assert_eq!(
        (attr.kind.as_str(), attr.display.as_str()),
        ("attribute", "region")
    );
}

#[test]
fn import_projection_round_trips() {
    let snap = snapshot_of(&[("infra/main.tf", MAIN_TF)]);
    let adapter = HclAdapter::new();
    for cid in snap.containers.keys() {
        let Ok(p) = adapter.project_container(&snap, cid) else {
            panic!("projection failed");
        };
        assert_eq!(
            p.files.get("infra/main.tf").map(String::as_str),
            Some(MAIN_TF)
        );
    }
}

#[test]
fn references_resolve_within_the_module() {
    let snap = snapshot_of(&[
        ("infra/main.tf", MAIN_TF),
        ("other/main.tf", "variable \"region\" {}\n"),
    ]);
    let web = snap
        .symbols
        .values()
        .find(|s| s.display_name == "aws_instance.web");
    let Some(web) = web else {
        panic!("resource missing");
    };
    let targets: BTreeSet<&str> = web
        .refs
        .iter()
        .filter(|e| e.kind == EdgeKind::References)
        .filter_map(|e| snap.symbols.get(&e.to))
        .map(|s| s.display_name.as_str())
        .collect();
    assert_eq!(targets, BTreeSet::from(["data.aws_ami.ubuntu", "locals"]));
    let impacted = HclAdapter::new().impacted(&snap, &web.symbol_id);
    assert_eq!(impacted.len(), 1);
}

#[test]
fn syntax_errors_and_duplicates_are_reported() {
    assert!(first_error("resource \"a\" \"b\" {\n").is_some());
    assert!(first_error("x = \"unterminated\n").is_some());
    assert!(first_error("x = [1, 2}\n").is_some());
    assert!(first_error(MAIN_TF).is_none());
    let snap = snapshot_of(&[
        ("m/a.tf", "variable \"x\" {}\n"),
        ("m/b.tf", "variable \"x\" {}\n"),
    ]);
    let all: BTreeSet<_> = snap.symbols.keys().cloned().collect();
    assert!(HclAdapter::new().validate_scoped(&snap, &all).is_err());
}

#[test]
fn language_and_parse_symbol() {
    let a = HclAdapter::new();
    assert_eq!(a.language_for_path("x/main.tf").as_deref(), Some(LANGUAGE));
    assert_eq!(
        a.language_for_path("prod.tfvars").as_deref(),
        Some(LANGUAGE)
    );
    assert_eq!(a.language_for_path("main.tf.json"), None);
    let Ok(p) = a.parse_symbol("module \"vpc\" {\n  source = \"./vpc\"\n}\n") else {
        panic!("parse_symbol failed");
    };
    assert!(p.ok);
    assert_eq!(p.display_name.as_deref(), Some("module.vpc"));
    let Ok(bad) = a.parse_symbol("a = 1\nb = 2\n") else {
        panic!("parse_symbol failed");
    };
    assert!(!bad.ok);
}

#[test]
fn rename_skips_comments_and_partial_identifiers() {
    let (out, n) = crate::rename::rename_in_body(
        "# web\nvalue = aws_instance.web.id\nwebby = 1\n",
        "web",
        "api",
        false,
    );
    assert_eq!(n, 1);
    assert_eq!(out, "# web\nvalue = aws_instance.api.id\nwebby = 1\n");
}
