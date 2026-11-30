//! Unit tests of the HCL reference scanner, cross-file / cross-module resolution and
//! reverse impact.

use super::*;
use crate::HclAdapter;
use crate::project::build_file;
use sace_engine::LanguageAdapter;

fn written(src: &str) -> Vec<String> {
    traversals(src)
        .into_iter()
        .filter_map(|t| t.address())
        .map(|a| a.display())
        .collect()
}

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

fn sym<'a>(snap: &'a Snapshot, path: &str, display: &str) -> &'a SymbolVersion {
    let found = snap.live_symbols().map(|(_, sv)| sv).find(|sv| {
        sv.display_name == display
            && snap
                .containers
                .get(&sv.container_id)
                .is_some_and(|c| c.path_meta == path)
    });
    let Some(sv) = found else {
        panic!("{path}: no symbol `{display}`");
    };
    sv
}

/// `(target display or unresolved key, kind)` of every edge of `sv`.
fn edges(snap: &Snapshot, sv: &SymbolVersion) -> Vec<(String, EdgeKind)> {
    sv.refs
        .iter()
        .map(|e| {
            let to = snap.symbols.get(&e.to).map_or_else(
                || e.to.clone(),
                |t| {
                    let path = snap
                        .containers
                        .get(&t.container_id)
                        .map(|c| c.path_meta.as_str())
                        .unwrap_or_default();
                    format!("{}::{}", module_dir(path), t.display_name)
                },
            );
            (to, e.kind.clone())
        })
        .collect()
}

#[test]
fn maps_every_reference_kind() {
    let src = r#"
resource "aws_instance" "web" {
  ami           = data.aws_ami.ubuntu.id
  instance_type = var.instance_type
  tags          = local.common_tags
  subnet_id     = aws_subnet.main[0].id
  vpc           = module.network.vpc_id
  depends_on    = [module.dns]
  key           = ephemeral.random_password.db.result
}
"#;
    assert_eq!(
        written(src),
        [
            "data.aws_ami.ubuntu",
            "var.instance_type",
            "local.common_tags",
            "aws_subnet.main",
            "module.network",
            "module.dns",
            "ephemeral.random_password.db",
        ]
    );
    let t = traversals(src);
    assert_eq!(t[1].line, 4);
    assert_eq!(t[4].module_output(), Some(("network", "vpc_id")));
    assert_eq!(t[5].module_output(), None);
}

#[test]
fn skips_comments_and_literal_strings() {
    let src = r#"
# var.commented
// local.commented
/* aws_instance.commented
   module.x.y */
name = "var.not_a_ref aws_instance.literal"
esc  = "$${var.escaped} %%{ for x in var.nope }"
real = var.real
"#;
    assert_eq!(written(src), ["var.real"]);
}

#[test]
fn finds_interpolations_and_directives() {
    let src = r#"
name = "${var.prefix}-${local.env}"
nested = "${lookup(var.map, "${local.key}")}"
strip = "${~ data.x.y.id ~}"
list = "%{ for s in var.subnets }${s.id},%{ endfor }${aws_vpc.main.id}"
"#;
    assert_eq!(
        written(src),
        [
            "var.prefix",
            "local.env",
            "var.map",
            "local.key",
            "data.x.y",
            "var.subnets",
            "aws_vpc.main",
        ]
    );
}

#[test]
fn scans_heredocs() {
    let src = "policy = <<-EOT\n  {\"arn\": \"${aws_iam_role.r.arn}\", \"x\": \"var.literal\"}\n  EOT\nafter = var.after\n";
    let t = traversals(src);
    assert_eq!(written(src), ["aws_iam_role.r", "var.after"]);
    assert_eq!(t[1].line, 4);
    // `<<` without a valid header is not a heredoc.
    assert_eq!(written("x = a << var.b\n"), ["var.b"]);
}

#[test]
fn ignores_builtin_roots_iterators_and_provider_meta_arguments() {
    let src = r#"
resource "aws_instance" "x" {
  count    = length(var.names)
  name     = "${var.names[count.index]}-${terraform.workspace}-${path.module}"
  for_each = { for k, v in var.map : k => v.id if v.enabled }
  ids      = [for s in aws_subnet.all : s.id]
  key      = each.value
  provider = aws.west
  dynamic "ingress" {
    for_each = var.rules
    iterator = rule
    content {
      from = ingress.value.from
      to   = rule.value.to
    }
  }
  provisioner "local-exec" { command = "echo ${self.id}" }
}
module "m" {
  source = "./m"
  providers = {
    aws = aws.east
  }
  input = ingress.value
}
"#;
    assert_eq!(
        written(src),
        [
            "var.names",
            "var.names",
            "var.map",
            "aws_subnet.all",
            "var.rules",
            // `ingress` is only an iterator inside its dynamic block.
            "ingress.value",
        ]
    );
    // An object key named `provider` is not the meta-argument.
    assert_eq!(written("tags = { provider = var.p }\n"), ["var.p"]);
}

#[test]
fn hostile_input_terminates() {
    let deep = format!("x = {}{}\n", "\"${".repeat(10_000), "}\"".repeat(10_000));
    let _ = traversals(&deep);
    for src in [
        "\"${",
        "<<EOT\n${var.a",
        "/* open",
        "x = \"unterminated\nvar.y.z",
        "{{{{[[((",
        "}}}]]))",
        "module \"m\" {\n  source = ",
        "locals {\n  a =",
    ] {
        let _ = traversals(src);
        let _ = locals_defined(src);
        let _ = module_source(src);
    }
    assert_eq!(written("x = \"open\ny = var.after\n"), ["var.after"]);
}

#[test]
fn locals_sources_and_module_paths() {
    assert_eq!(
        locals_defined("locals {\n  a = 1\n  b = { c = 2 }\n  d = [\n    3,\n  ]\n}\n"),
        ["a", "b", "d"]
    );
    assert!(locals_defined("variable \"a\" {}\n").is_empty());
    assert_eq!(
        module_source("module \"n\" {\n  source = \"./modules/net\"\n  x = 1\n}\n").as_deref(),
        Some("./modules/net")
    );
    assert_eq!(
        module_source("module \"n\" {\n  source = \"${var.s}\"\n}\n"),
        None
    );
    assert_eq!(join_module_path("a/b", "../c").as_deref(), Some("a/c"));
    assert_eq!(join_module_path("", "./m/").as_deref(), Some("m"));
    assert_eq!(join_module_path("", "../escape"), None);
    assert_eq!(join_module_path("a", "hashicorp/consul/aws"), None);
    assert_eq!(join_module_path("a", "git::https://x/y.git"), None);
}

const VARIABLES: &str = "variable \"cidr\" {\n  validation {\n    condition = length(var.cidr) > 0\n    error_message = \"empty\"\n  }\n}\n\nvariable \"name\" {}\n";

const LOCALS: &str =
    "locals {\n  prefix = \"${var.name}-x\"\n  full   = \"${local.prefix}-y\"\n}\n";

const MAIN: &str = r#"module "net" {
  source = "./modules/net"
  cidr   = var.cidr
}

resource "aws_instance" "web" {
  subnet_id = module.net.subnet_id
  name      = local.full
  ami       = data.aws_ami.missing.id
  zone      = module.net.no_such_output
}
"#;

const OUTPUTS: &str = "output \"ip\" {\n  value = aws_instance.web.private_ip\n}\n";
const NET_VARS: &str = "variable \"cidr\" {}\n";
const NET_MAIN: &str = "resource \"aws_subnet\" \"s\" {\n  cidr_block = var.cidr\n}\n";
const NET_OUT: &str = "output \"subnet_id\" {\n  value = aws_subnet.s.id\n}\n";

fn workspace() -> Snapshot {
    snapshot_of(&[
        ("infra/variables.tf", VARIABLES),
        ("infra/locals.tf", LOCALS),
        ("infra/main.tf", MAIN),
        ("infra/outputs.tf", OUTPUTS),
        ("infra/prod.tfvars", "name = \"var.not_an_expression\"\n"),
        ("infra/modules/net/variables.tf", NET_VARS),
        ("infra/modules/net/main.tf", NET_MAIN),
        ("infra/modules/net/outputs.tf", NET_OUT),
        ("other/main.tf", "variable \"name\" {}\n"),
    ])
}

#[test]
fn resolves_across_files_and_into_local_child_modules() {
    let snap = workspace();
    let web = sym(&snap, "infra/main.tf", "aws_instance.web");
    let got: BTreeSet<(String, EdgeKind)> = edges(&snap, web).into_iter().collect();
    let want: BTreeSet<(String, EdgeKind)> = [
        ("infra::locals", EdgeKind::References),
        ("infra::module.net", EdgeKind::References),
        ("infra/modules/net::output.subnet_id", EdgeKind::References),
        (
            "hcl-unresolved:module.net.no_such_output",
            EdgeKind::Unresolved,
        ),
        ("hcl-unresolved:data.aws_ami.missing", EdgeKind::Unresolved),
    ]
    .into_iter()
    .map(|(t, k)| (t.to_string(), k))
    .collect();
    assert_eq!(got, want);

    // A `module` block binds the child's variables; its own `var.cidr` is the parent's.
    let net = sym(&snap, "infra/main.tf", "module.net");
    let got: BTreeSet<(String, EdgeKind)> = edges(&snap, net).into_iter().collect();
    let want: BTreeSet<(String, EdgeKind)> = [
        ("infra::var.cidr", EdgeKind::References),
        ("infra/modules/net::var.cidr", EdgeKind::Instantiates),
    ]
    .into_iter()
    .map(|(t, k)| (t.to_string(), k))
    .collect();
    assert_eq!(got, want);

    // Locals bind across files, a local may use a sibling local, self references are dropped.
    let locals = sym(&snap, "infra/locals.tf", "locals");
    assert_eq!(
        edges(&snap, locals),
        [("infra::var.name".to_string(), EdgeKind::References)]
    );
    let cidr = sym(&snap, "infra/variables.tf", "var.cidr");
    assert!(cidr.refs.is_empty(), "{:?}", cidr.refs);

    // Module scopes never leak; `.tfvars` values are never expressions.
    let subnet = sym(&snap, "infra/modules/net/main.tf", "aws_subnet.s");
    assert_eq!(
        edges(&snap, subnet),
        [(
            "infra/modules/net::var.cidr".to_string(),
            EdgeKind::References
        )]
    );
    let tfvars = sym(&snap, "infra/prod.tfvars", "name");
    assert!(tfvars.refs.is_empty());
}

#[test]
fn undeclared_locals_and_unknown_locals_are_unresolved() {
    let snap = snapshot_of(&[(
        "m/main.tf",
        "locals {\n  a = local.b\n}\n\noutput \"o\" {\n  value = local.nope\n}\n",
    )]);
    let locals = sym(&snap, "m/main.tf", "locals");
    assert_eq!(
        edges(&snap, locals),
        [("hcl-unresolved:local.b".to_string(), EdgeKind::Unresolved)]
    );
    let out = sym(&snap, "m/main.tf", "output.o");
    assert_eq!(
        edges(&snap, out),
        [(
            "hcl-unresolved:local.nope".to_string(),
            EdgeKind::Unresolved
        )]
    );
}

fn displays(snap: &Snapshot, ids: &BTreeSet<SymbolId>) -> BTreeSet<String> {
    ids.iter()
        .filter_map(|id| snap.symbols.get(id))
        .map(|sv| {
            let path = snap
                .containers
                .get(&sv.container_id)
                .map(|c| c.path_meta.as_str())
                .unwrap_or_default();
            format!("{}::{}", module_dir(path), sv.display_name)
        })
        .collect()
}

#[test]
fn impacted_is_exact_across_files_and_modules() {
    let snap = workspace();
    let id = |path: &str, display: &str| sym(&snap, path, display).symbol_id.clone();
    let set = |xs: &[&str]| xs.iter().map(ToString::to_string).collect::<BTreeSet<_>>();
    // Child variable -> the child resource using it and the parent module block binding it.
    assert_eq!(
        displays(
            &snap,
            &impacted(&snap, &id("infra/modules/net/variables.tf", "var.cidr"))
        ),
        set(&["infra/modules/net::aws_subnet.s", "infra::module.net"])
    );
    // Child output -> the parent resource reading `module.net.subnet_id`.
    assert_eq!(
        displays(
            &snap,
            &impacted(
                &snap,
                &id("infra/modules/net/outputs.tf", "output.subnet_id")
            )
        ),
        set(&["infra::aws_instance.web"])
    );
    // Cross-file: variables.tf -> locals.tf; locals.tf -> main.tf; main.tf -> outputs.tf.
    assert_eq!(
        displays(
            &snap,
            &impacted(&snap, &id("infra/variables.tf", "var.name"))
        ),
        set(&["infra::locals"])
    );
    assert_eq!(
        displays(&snap, &impacted(&snap, &id("infra/locals.tf", "locals"))),
        set(&["infra::aws_instance.web"])
    );
    assert_eq!(
        displays(
            &snap,
            &impacted(&snap, &id("infra/main.tf", "aws_instance.web"))
        ),
        set(&["infra::output.ip"])
    );
    // The same name in another module is never impacted.
    assert!(impacted(&snap, &id("other/main.tf", "var.name")).is_empty());
    assert!(impacted(&snap, &id("infra/outputs.tf", "output.ip")).is_empty());
    assert_eq!(
        HclAdapter::new().impacted(&snap, &id("infra/variables.tf", "var.name")),
        impacted(&snap, &id("infra/variables.tf", "var.name"))
    );
}

#[test]
fn a_new_declaration_impacts_its_pending_referrers() {
    let mut snap = workspace();
    let web = sym(&snap, "infra/main.tf", "aws_instance.web")
        .symbol_id
        .clone();
    let (ctr, syms) = build_file(
        "infra/data.tf",
        "data \"aws_ami\" \"missing\" {\n  most_recent = true\n}\n",
        "fdata",
    );
    let ami = syms[0].symbol_id.clone();
    for sv in syms {
        snap.symbols.insert(sv.symbol_id.clone(), sv);
    }
    snap.containers.insert(ctr.container_id.clone(), ctr);
    // Before relinking, `web` still holds the baseline edge the new block satisfies.
    assert!(awaits(&snap, &snap.symbols[&web], &snap.symbols[&ami]));
    assert!(impacted(&snap, &ami).contains(&web));
    // The same address in another module satisfies nothing.
    let other = sym(&snap, "other/main.tf", "var.name");
    assert!(!awaits(&snap, &snap.symbols[&web], other));
    // After relinking, the edge is resolved and the referrer is still impacted.
    HclAdapter::relink(&mut snap, None);
    assert!(
        snap.symbols[&web]
            .refs
            .iter()
            .any(|e| e.to == ami && e.kind == EdgeKind::References)
    );
    assert!(!awaits(&snap, &snap.symbols[&web], &snap.symbols[&ami]));
    assert!(impacted(&snap, &ami).contains(&web));
}

#[test]
fn locals_and_child_outputs_satisfy_baseline_edges() {
    let snap = snapshot_of(&[
        (
            "m/main.tf",
            "output \"o\" {\n  value = [local.a, module.c.x]\n}\n\nmodule \"c\" {\n  source = \"./c\"\n}\n",
        ),
        ("m/c/main.tf", "variable \"v\" {}\n"),
    ]);
    let out = sym(&snap, "m/main.tf", "output.o");
    assert_eq!(
        edges(&snap, out),
        [
            ("hcl-unresolved:local.a".to_string(), EdgeKind::Unresolved),
            (
                "hcl-unresolved:module.c.x".to_string(),
                EdgeKind::Unresolved
            ),
            ("m::module.c".to_string(), EdgeKind::References),
        ]
    );
    let mut snap = snap;
    for (rel, text, slug) in [
        ("m/locals.tf", "locals {\n  a = 1\n}\n", "fl"),
        (
            "m/c/outputs.tf",
            "output \"x\" {\n  value = var.v\n}\n",
            "fo",
        ),
    ] {
        let (ctr, syms) = build_file(rel, text, slug);
        for sv in syms {
            snap.symbols.insert(sv.symbol_id.clone(), sv);
        }
        snap.containers.insert(ctr.container_id.clone(), ctr);
    }
    let out = sym(&snap, "m/main.tf", "output.o");
    assert!(awaits(&snap, out, sym(&snap, "m/locals.tf", "locals")));
    assert!(awaits(&snap, out, sym(&snap, "m/c/outputs.tf", "output.x")));
    assert!(!awaits(&snap, out, sym(&snap, "m/c/main.tf", "var.v")));
}

#[test]
fn analysis_keeps_only_the_recorded_baseline() {
    let snap = snapshot_of(&[(
        "m/main.tf",
        "output \"o\" {\n  value = [var.old, var.fresh]\n}\n",
    )]);
    let mut out = sym(&snap, "m/main.tf", "output.o").clone();
    assert_eq!(record(&snap, &out).len(), 2);
    // An edit keeps the import-time baseline of `var.old` but never invents one for a newly
    // broken reference, so `check` rejects `var.fresh`.
    out.refs.retain(|e| e.to == unresolved_key("var.old"));
    let edges: Vec<String> = resolve(&snap, &out).into_iter().map(|e| e.to).collect();
    assert_eq!(edges, ["hcl-unresolved:var.old"]);
    // A fixed reference drops its baseline edge.
    out.body = "output \"o\" {\n  value = 1\n}\n".to_string();
    assert!(resolve(&snap, &out).is_empty());
}

#[test]
fn seed_patterns_name_unbound_targets() {
    let snap = snapshot_of(&[(
        "m/main.tf",
        "output \"o\" {\n  value = module.net.vpc_id\n}\n",
    )]);
    let out = sym(&snap, "m/main.tf", "output.o");
    assert_eq!(seed_patterns(out), ["net", "vpc_id"]);
}
