//! Unit tests: lexer, splitter, classifier, contracts, refs, validation and hostile input.

use crate::lexer::{Dialect, TokKind, detect_dialect, lex};
use crate::model::{MemberCtx, boundary_lines, contract_of, describe, is_migration_path};
use crate::split::partition;
use crate::{LANGUAGE, SqlAdapter, TRIVIA_KIND, check};
use sace_engine::{CompatClass, LanguageAdapter};
use sace_model::{Contract, Snapshot, SymbolVersion};
use std::collections::BTreeSet;

const PG: &str = "-- Users of the app.\nCREATE TABLE IF NOT EXISTS public.users (\n    id    BIGSERIAL PRIMARY KEY,\n    email VARCHAR(255) NOT NULL UNIQUE,\n    org_id INT4 REFERENCES orgs (id),\n    created_at timestamp with time zone DEFAULT now()\n);\n\nCREATE TABLE orgs (id int PRIMARY KEY, name text);\n\n/* Active users\n   only. */\nCREATE OR REPLACE VIEW active_users AS\n  SELECT u.id, u.email AS mail, count(*) n FROM public.users u JOIN orgs o ON o.id = u.org_id;\n\nCREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS users_email_idx ON users (email);\nCREATE INDEX ON orgs (name);\n\nCREATE OR REPLACE FUNCTION touch(p_id integer, label text DEFAULT 'x') RETURNS trigger\nLANGUAGE plpgsql AS $fn$\nBEGIN\n  UPDATE users SET email = email WHERE id = p_id; -- not a terminator;\n  INSERT INTO audit_log VALUES ('a;b');\n  RETURN NEW;\nEND;\n$fn$;\n\nCREATE TRIGGER users_touch BEFORE UPDATE ON users FOR EACH ROW EXECUTE FUNCTION touch();\nCREATE TYPE mood AS ENUM ('sad', 'ok');\nCREATE DOMAIN posint AS integer CHECK (VALUE > 0);\nCREATE POLICY own_rows ON users USING (id = current_user_id());\nALTER TABLE users ADD CONSTRAINT fk_org FOREIGN KEY (org_id) REFERENCES orgs(id);\nINSERT INTO orgs (id, name) VALUES (1, 'it''s; fine');\nINSERT INTO orgs (id, name) VALUES (2, $$x;y$$);\nGRANT SELECT ON users TO app;\nDO $$ BEGIN PERFORM 1; END $$;\n-- trailing note\n";

fn chunks(text: &str) -> Vec<String> {
    let d = detect_dialect(text);
    partition(text, d, ";")
        .chunks
        .iter()
        .map(|c| text[c.start..c.end].to_string())
        .collect()
}

#[test]
fn postgres_file_splits_into_statements_byte_exactly() {
    let parts = chunks(PG);
    assert_eq!(parts.concat(), PG);
    assert!(parts[0].starts_with("-- Users of the app.\nCREATE TABLE"));
    assert!(parts[0].ends_with(");\n"));
    assert!(parts[1].starts_with("\nCREATE TABLE orgs"));
    let func = parts.iter().find(|p| p.contains("FUNCTION touch")).unwrap();
    assert!(func.contains("RETURN NEW;\nEND;\n$fn$;\n"), "{func}");
    assert!(
        parts
            .iter()
            .any(|p| p.contains("VALUES (1, 'it''s; fine');"))
    );
    assert_eq!(parts.last().unwrap(), "-- trailing note\n");
    assert_eq!(parts.len(), 16, "{parts:#?}");
}

#[test]
fn line_spans_are_one_based_and_match_source() {
    let d = detect_dialect(PG);
    let part = partition(PG, d, ";");
    let spans: Vec<(u32, u32)> = part.chunks.iter().map(|c| c.lines(PG)).collect();
    assert_eq!(spans[0], (2, 7));
    assert_eq!(spans[1], (9, 9));
    assert_eq!(spans[2], (13, 14));
    let lines: Vec<&str> = PG.lines().collect();
    for (c, (a, _)) in part.chunks.iter().zip(&spans) {
        if let Some((s, _)) = c.code {
            let first = PG[s..].lines().next().unwrap();
            assert!(lines[*a as usize - 1].contains(first), "{first}");
        }
    }
}

const SQLITE: &str = "CREATE TABLE log (id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);\nCREATE TRIGGER log_ins AFTER INSERT ON log\nBEGIN\n  UPDATE log SET msg = CASE WHEN new.msg IS NULL THEN 'none' ELSE new.msg END WHERE id = new.id;\n  INSERT INTO log(msg) VALUES ('nested;');\nEND;\nCREATE VIRTUAL TABLE docs USING fts5(title, body);\nPRAGMA foreign_keys = ON;\n";
const MYSQL: &str = "CREATE TABLE `order items` (\n  `id` INT(11) UNSIGNED NOT NULL AUTO_INCREMENT,\n  `note` varchar(10) CHARACTER SET utf8 DEFAULT 'it\\'s',\n  PRIMARY KEY (`id`),\n  KEY `idx_note` (`note`)\n) ENGINE=InnoDB;\nDELIMITER $$\nCREATE DEFINER=`root`@`%` PROCEDURE bump(IN p INT)\nBEGIN\n  UPDATE `order items` SET note = 'x;' WHERE id = p;\nEND$$\nDELIMITER ;\nCALL bump(1);\n";

#[test]
fn sqlite_trigger_begin_end_and_mysql_delimiter_split() {
    let s = chunks(SQLITE);
    assert_eq!(s.concat(), SQLITE);
    assert_eq!(s.len(), 4, "{s:#?}");
    assert!(s[1].starts_with("CREATE TRIGGER") && s[1].ends_with("END;\n"));
    let m = chunks(MYSQL);
    assert_eq!(m.concat(), MYSQL);
    assert_eq!(m.len(), 5, "{m:#?}");
    assert_eq!(m[1], "DELIMITER $$\n");
    assert!(m[2].ends_with("END$$\n"));
    assert_eq!(m[3], "DELIMITER ;\n");
    assert!(detect_dialect(MYSQL).mysql && !detect_dialect(PG).mysql);
}

#[test]
fn lexer_is_lossless_and_flags_unclosed() {
    for text in [
        PG,
        SQLITE,
        MYSQL,
        "",
        "'open",
        "/* x",
        "$q$ never",
        "\"id",
        "é; ü",
    ] {
        let d = detect_dialect(text);
        let toks = lex(text, d);
        let joined: String = toks.iter().map(|t| &text[t.start..t.end]).collect();
        assert_eq!(joined, text);
    }
    let t = lex(
        "SELECT 'a''b', $1, $tag$x$y$tag$, E'\\'' -- c",
        Dialect::default(),
    );
    let kinds: Vec<TokKind> = t
        .iter()
        .filter(|t| t.kind != TokKind::Space)
        .map(|t| t.kind)
        .collect();
    assert_eq!(
        kinds,
        vec![
            TokKind::Word,
            TokKind::Str,
            TokKind::Punct,
            TokKind::Param,
            TokKind::Punct,
            TokKind::DollarStr,
            TokKind::Punct,
            TokKind::Str,
            TokKind::LineComment
        ]
    );
    for bad in ["'open", "/* x", "$q$ never", "\"id", "`id"] {
        assert!(
            lex(bad, Dialect::default()).iter().any(|t| t.unclosed),
            "{bad}"
        );
    }
}

fn snapshot_of(files: &[(&str, &str)]) -> Snapshot {
    let mut snap = Snapshot::default();
    for (i, (rel, text)) in files.iter().enumerate() {
        let (ctr, syms) = SqlAdapter::build_file(rel, text, &format!("f{i}"));
        for sv in syms {
            snap.symbols.insert(sv.symbol_id.clone(), sv);
        }
        snap.containers.insert(ctr.container_id.clone(), ctr);
    }
    SqlAdapter::relink(&mut snap, None);
    snap
}

fn find<'a>(snap: &'a Snapshot, display: &str) -> &'a SymbolVersion {
    snap.symbols
        .values()
        .find(|s| s.display_name == display)
        .unwrap_or_else(|| panic!("no `{display}`"))
}

#[test]
fn classifies_kinds_names_namespaces_and_docs() {
    let snap = snapshot_of(&[("db/schema.sql", PG)]);
    let users = find(&snap, "users");
    assert_eq!(
        (users.kind.as_str(), users.namespace.as_str()),
        ("table", "public")
    );
    assert_eq!(users.doc, "Users of the app.");
    assert_eq!(users.symbol_id, "sym_sql_f0__table_public_users");
    let view = find(&snap, "active_users");
    assert_eq!(view.kind, "view");
    assert_eq!(view.doc, "Active users only.");
    assert_eq!(find(&snap, "users_email_idx").kind, "index");
    assert_eq!(find(&snap, "orgs_name_idx").kind, "index");
    assert_eq!(find(&snap, "touch").kind, "function");
    assert_eq!(find(&snap, "users_touch").kind, "trigger");
    assert_eq!(find(&snap, "mood").kind, "enum");
    assert_eq!(find(&snap, "posint").kind, "domain");
    assert_eq!(find(&snap, "own_rows").kind, "policy");
    assert_eq!(find(&snap, "alter_table users").kind, "statement");
    assert_eq!(find(&snap, "insert orgs").kind, "statement");
    assert_eq!(find(&snap, "insert orgs#2").kind, "statement");
    assert_eq!(find(&snap, "grant users").kind, "statement");
    assert_eq!(find(&snap, "do").kind, "statement");
    let trivia = find(&snap, TRIVIA_KIND);
    assert_eq!(
        (trivia.kind.as_str(), trivia.doc.as_str()),
        (TRIVIA_KIND, "trailing note")
    );
    let my = snapshot_of(&[("m.sql", MYSQL)]);
    assert_eq!(find(&my, "order items").kind, "table");
    assert_eq!(find(&my, "bump").kind, "procedure");
    assert_eq!(find(&my, "delimiter $$").kind, "statement");
    assert_eq!(find(&my, "call bump").kind, "statement");
    let lite = snapshot_of(&[("l.sql", SQLITE)]);
    assert_eq!(find(&lite, "log_ins").kind, "trigger");
    assert_eq!(find(&lite, "docs").kind, "table");
    assert_eq!(find(&lite, "pragma foreign_keys").kind, "statement");
}

#[test]
fn references_resolve_across_statements_and_files() {
    let snap = snapshot_of(&[
        ("db/schema.sql", PG),
        ("db/audit.sql", "CREATE TABLE audit_log (id int);\n"),
    ]);
    let to = |display: &str| -> BTreeSet<String> {
        find(&snap, display)
            .refs
            .iter()
            .map(|e| e.to.clone())
            .collect()
    };
    let users = find(&snap, "users").symbol_id.clone();
    let orgs = find(&snap, "orgs").symbol_id.clone();
    let audit = find(&snap, "audit_log").symbol_id.clone();
    let touch = find(&snap, "touch").symbol_id.clone();
    assert_eq!(to("users"), BTreeSet::from([orgs.clone()]), "FK");
    assert_eq!(
        to("active_users"),
        BTreeSet::from([users.clone(), orgs.clone()])
    );
    assert_eq!(to("users_email_idx"), BTreeSet::from([users.clone()]));
    assert_eq!(
        to("touch"),
        BTreeSet::from([users.clone(), audit]),
        "dollar body"
    );
    assert_eq!(to("users_touch"), BTreeSet::from([users.clone(), touch]));
    assert_eq!(to("own_rows"), BTreeSet::from([users.clone()]));
    assert_eq!(
        to("alter_table users"),
        BTreeSet::from([users, orgs.clone()])
    );
    assert_eq!(to("insert orgs"), BTreeSet::from([orgs]));
}

#[test]
fn unknown_fk_targets_are_baselined_at_import() {
    let snap = snapshot_of(&[(
        "s.sql",
        "CREATE TABLE a (id int, b_id int REFERENCES missing(id), p int REFERENCES auth.users(id), s int REFERENCES a(id));\n",
    )]);
    let a = find(&snap, "a");
    let keys: Vec<&str> = a.refs.iter().map(|e| e.to.as_str()).collect();
    assert_eq!(
        keys,
        vec!["sql-unknown-table:missing"],
        "external schema and self refs are skipped"
    );
    let to_check = BTreeSet::from([a.symbol_id.clone()]);
    assert!(
        check::validate(&snap, &to_check).is_empty(),
        "legacy baseline accepted"
    );
}

fn ctx() -> MemberCtx {
    MemberCtx {
        dialect: Dialect::default(),
        delimiter: ";".into(),
        last: false,
    }
}

#[test]
fn contracts_capture_columns_views_and_signatures() {
    let snap = snapshot_of(&[("db/schema.sql", PG), ("m.sql", MYSQL)]);
    assert_eq!(
        find(&snap, "users").contract.surface,
        "table public.users\n  id bigserial primary key\n  email varchar(255) not null unique\n  org_id integer references orgs(id)\n  created_at timestamptz\nprovides sql:table:users\nprovides sql:col:users.created_at\nprovides sql:col:users.email\nprovides sql:col:users.id\nprovides sql:col:users.org_id"
    );
    assert_eq!(
        find(&snap, "active_users").contract.surface,
        "view active_users(id, mail, n)\nprovides sql:table:active_users"
    );
    assert_eq!(
        find(&snap, "touch").contract.surface,
        "function touch(integer, text) returns trigger"
    );
    assert_eq!(
        find(&snap, "bump").contract.surface,
        "procedure bump(integer)"
    );
    assert_eq!(
        find(&snap, "order items").contract.surface,
        "table order items\n  id integer(11) unsigned not null\n  note varchar(10)\n  primary key(id)\n  key idx_note(note)"
    );
    // Dropping / changing a column changes the contract; adding one is compatible.
    let a = SqlAdapter;
    let ctx = ctx();
    let old = describe("CREATE TABLE t (a int NOT NULL, b text);\n", &ctx)
        .stmt
        .contract;
    let dropped = describe("CREATE TABLE t (a int NOT NULL);\n", &ctx)
        .stmt
        .contract;
    let nullable = describe("CREATE TABLE t (a int, b text);\n", &ctx)
        .stmt
        .contract;
    let added = describe(
        "CREATE TABLE t (a INTEGER not null, b TEXT, c date);\n",
        &ctx,
    )
    .stmt
    .contract;
    let c = |s: &str| Contract::new(LANGUAGE, s);
    assert_eq!(
        a.classify_compat(&c(&old), &c(&old)),
        CompatClass::Identical
    );
    assert_eq!(
        a.classify_compat(&c(&old), &c(&dropped)),
        CompatClass::Breaking
    );
    assert_eq!(
        a.classify_compat(&c(&old), &c(&nullable)),
        CompatClass::Breaking
    );
    assert_eq!(
        a.classify_compat(&c(&old), &c(&added)),
        CompatClass::Compatible
    );
    // Function body edits keep the signature contract.
    let f1 = describe(
        "CREATE FUNCTION f(a int) RETURNS int AS $$ SELECT 1 $$ LANGUAGE sql;\n",
        &ctx,
    );
    let f2 = describe(
        "CREATE FUNCTION f(x INTEGER) RETURNS INT4 AS $$ SELECT 2 $$ LANGUAGE sql;\n",
        &ctx,
    );
    assert_eq!(f1.stmt.contract, f2.stmt.contract);
}

#[test]
fn tables_views_and_alters_provide_boundary_keys() {
    let ctx = ctx();
    let lines = |sql: &str| boundary_lines(&describe(sql, &ctx).stmt);
    assert_eq!(
        lines("CREATE TABLE IF NOT EXISTS Shop.\"Orders\" (id int PRIMARY KEY, Total numeric);\n"),
        [
            "provides sql:table:orders",
            "provides sql:col:orders.id",
            "provides sql:col:orders.total",
        ]
    );
    assert_eq!(
        lines("ALTER TABLE orders ADD COLUMN paid_at timestamptz;\n"),
        [
            "provides sql:table:orders",
            "provides sql:col:orders.paid_at"
        ]
    );
    assert_eq!(
        lines("CREATE MATERIALIZED VIEW order_totals AS SELECT 1;\n"),
        ["provides sql:table:order_totals"]
    );
    for none in [
        "SELECT * FROM orders;\n",
        "INSERT INTO orders VALUES (1);\n",
        "DROP TABLE orders;\n",
        "CREATE INDEX ON orders (id);\n",
        "CREATE FUNCTION f() RETURNS int AS $$ SELECT 1 $$ LANGUAGE sql;\n",
        "-- just a comment\n",
    ] {
        assert!(lines(none).is_empty(), "{none}");
    }
    // The lines ride on the stored contract and parse back as `sace_engine::bridges` facts.
    let d = describe("CREATE TABLE orders (id int);\n", &ctx);
    let facts = sace_engine::bridges::surface_facts(&contract_of(&d).surface);
    let keys: Vec<&str> = facts.iter().map(|f| f.key.as_str()).collect();
    assert_eq!(keys, ["sql:col:orders.id", "sql:table:orders"]);
    // Adding a column keeps the old contract's lines: still `Compatible`.
    let a = SqlAdapter;
    let old = contract_of(&describe("CREATE TABLE t (a int);\n", &ctx));
    let new = contract_of(&describe("CREATE TABLE t (a int, b int);\n", &ctx));
    assert_eq!(a.classify_compat(&old, &new), CompatClass::Compatible);
}

#[test]
fn syntax_errors_are_reported_at_the_exact_line() {
    let cases: &[(&str, u32, &str)] = &[
        (
            "CREATE TABLE t (\n  a text DEFAULT 'oops\n);\n",
            2,
            "unterminated string",
        ),
        (
            "CREATE TABLE t (\n  a int,\n  b int\n;\n",
            1,
            "never closed",
        ),
        ("SELECT 1);\n", 1, "unexpected `)`"),
        (
            "CREATE FUNCTION f() RETURNS int AS $body$\nSELECT 1;\n",
            1,
            "dollar-quoted",
        ),
        ("/* never\nclosed;\n", 1, "block comment"),
        ("SELECT \"x;\n", 1, "quoted identifier"),
        ("CREATE INDEX idx_a\n  (a);\n", 2, "missing `ON <table>`"),
        ("CREATE TABLE;\n", 1, "missing table name"),
        ("CREATE TABLE t;\n", 1, "missing column list"),
        ("CREATE TABLE t (a int,);\n", 1, "stray comma"),
        ("CREATE VIEW v\n(a);\n", 2, "missing `AS <query>`"),
        (
            "CREATE FUNCTION f RETURNS int;\n",
            1,
            "missing parameter list",
        ),
        (
            "CREATE TRIGGER t BEFORE INSERT FOR EACH ROW EXECUTE FUNCTION f();\n",
            1,
            "missing `ON <table>`",
        ),
        ("CREATE POLICY p USING (true);\n", 1, "missing `ON <table>`"),
        ("CREATE (x);\n", 1, "missing object type"),
        ("SELECT 1;\nSELECT 2;\n", 2, "more than one SQL statement"),
        ("SELECT 1\n", 1, "missing its terminating"),
        ("SELECT 1;\n\n-- next\n", 2, "belong to the NEXT"),
        ("-- only a comment\n", 1, "no SQL statement"),
    ];
    for (body, line, needle) in cases {
        let mut sv = SymbolVersion {
            symbol_id: "s".into(),
            alive: true,
            language: LANGUAGE.into(),
            kind: describe(body, &ctx()).stmt.kind.into(),
            display_name: "s".into(),
            namespace: String::new(),
            container_id: "c".into(),
            parent_id: None,
            visibility: "public".into(),
            body: (*body).to_string(),
            doc: String::new(),
            contract: Contract::new(LANGUAGE, ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        if *needle == "no SQL statement" {
            sv.kind = "statement".into();
        }
        let diags = check::syntax_diags(&sv, &ctx());
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains(needle) && d.line == *line),
            "{body:?}: {diags:#?}"
        );
    }
}

#[test]
fn clean_files_validate_and_parse_symbol_matches_import() {
    let snap = snapshot_of(&[("db/schema.sql", PG), ("l.sql", SQLITE), ("m.sql", MYSQL)]);
    let all: BTreeSet<String> = snap.symbols.keys().cloned().collect();
    assert_eq!(check::validate(&snap, &all), Vec::new());
    let a = SqlAdapter;
    for sv in snap.symbols.values() {
        let parsed = a.parse_symbol(&sv.body).unwrap();
        assert!(parsed.ok, "{}: {:?}", sv.display_name, parsed.syntax_error);
        assert_eq!(
            parsed.kind.as_deref(),
            Some(sv.kind.as_str()),
            "{}",
            sv.body
        );
        assert_eq!(
            parsed.display_name.as_deref(),
            Some(crate::model::base_display(&sv.display_name)),
            "{}",
            sv.body
        );
    }
    let bad = a
        .parse_symbol("CREATE TABLE t (a text DEFAULT 'x);\n")
        .unwrap();
    assert!(!bad.ok && bad.syntax_error.unwrap().message.contains("unterminated"));
    assert!(!a.parse_symbol("  \n").unwrap().ok);
}

#[test]
fn duplicate_definitions_skip_migrations_and_soft_creates() {
    let dup = "CREATE TABLE users (id int);\n";
    let snap = snapshot_of(&[("db/a.sql", dup), ("db/b.sql", dup)]);
    let b = snap
        .symbols
        .values()
        .find(|s| snap.containers[&s.container_id].path_meta == "db/b.sql")
        .unwrap();
    let diags = check::validate(&snap, &BTreeSet::from([b.symbol_id.clone()]));
    assert!(
        diags
            .iter()
            .any(|d| d.message.contains("duplicate definition") && d.message.contains("db/a.sql")),
        "{diags:#?}"
    );
    let mig = snapshot_of(&[
        ("migrations/001_init.sql", dup),
        ("migrations/002_again.sql", dup),
    ]);
    let all: BTreeSet<String> = mig.symbols.keys().cloned().collect();
    assert!(check::validate(&mig, &all).is_empty());
    let soft = snapshot_of(&[
        ("db/a.sql", dup),
        ("db/b.sql", "CREATE TABLE IF NOT EXISTS users (id int);\n"),
    ]);
    let all: BTreeSet<String> = soft.symbols.keys().cloned().collect();
    assert!(check::validate(&soft, &all).is_empty());
    for p in [
        "migrations/x.sql",
        "db/migrate/1.sql",
        "sql/V2__add.sql",
        "001_init.sql",
        "a.up.sql",
        "supabase/migrations/2024_x.sql",
    ] {
        assert!(is_migration_path(p), "{p}");
    }
    for p in ["schema.sql", "db/views.sql", "valid.sql"] {
        assert!(!is_migration_path(p), "{p}");
    }
}

#[test]
fn hostile_inputs_never_panic_and_round_trip() {
    let hostile = [
        "",
        ";;;;",
        "\u{feff}SELECT 1;",
        "$",
        "$$",
        "$a",
        "$1$",
        "'",
        "E'\\",
        "--",
        "/*/",
        "CREATE",
        "CREATE TABLE",
        "CREATE INDEX ON",
        "CREATE TRIGGER t BEGIN BEGIN BEGIN",
        "CREATE FUNCTION f() BEGIN END END END;",
        "DELIMITER",
        "DELIMITER //\nSELECT 1//\nDELIMITER",
        "(((((((((((",
        ")))))",
        "SELECT 'é;ü' AS \"ñ\"; -- 日本語\n",
        "CREATE TABLE \"\" ();",
        "CREATE TABLE t (,,,);",
        "INSERT INTO",
        "ALTER TABLE IF EXISTS",
        "\r\n\r\nSELECT 1;\r\n",
        "SELECT 1; SELECT 2; SELECT 3",
        "CREATE VIEW v AS WITH x AS (SELECT 1) SELECT * FROM x;",
        "CREATE TABLE t (a int REFERENCES);",
        "GRANT ON",
        "x$y$z",
        "`",
        "#",
        "\0\0\0",
    ];
    let a = SqlAdapter;
    for text in hostile {
        let snap = snapshot_of(&[("h.sql", text)]);
        let cid = snap.containers.keys().next().unwrap().clone();
        let projected = a.project_container(&snap, &cid).unwrap();
        assert_eq!(projected.files["h.sql"], text, "round trip of {text:?}");
        let all: BTreeSet<String> = snap.symbols.keys().cloned().collect();
        let _ = a.validate_scoped(&snap, &all);
        let _ = a.parse_symbol(text);
        for sv in snap.symbols.values() {
            let _ = a.analysis_seed_patterns(sv);
        }
    }
    // A large generated file stays linear-ish and lossless.
    let mut big = String::new();
    for i in 0..2000 {
        let parent = i / 2;
        big.push_str("CREATE TABLE t");
        big.push_str(&i.to_string());
        big.push_str(" (id int PRIMARY KEY, p int REFERENCES t");
        big.push_str(&parent.to_string());
        big.push_str(" (id));\n");
    }
    let snap = snapshot_of(&[("big.sql", &big)]);
    assert_eq!(snap.symbols.len(), 2000);
    let cid = snap.containers.keys().next().unwrap().clone();
    assert_eq!(
        a.project_container(&snap, &cid).unwrap().files["big.sql"],
        big
    );
}

#[test]
fn cte_names_and_function_calls_are_not_table_refs() {
    let snap = snapshot_of(&[(
        "q.sql",
        "CREATE TABLE x (id int);\nCREATE TABLE y (id int);\nCREATE VIEW v AS WITH x AS (SELECT 1) SELECT extract(year FROM now()), * FROM x, generate_series(1, 2) g JOIN y ON true;\n",
    )]);
    let v = find(&snap, "v");
    let y = find(&snap, "y").symbol_id.clone();
    let to: BTreeSet<String> = v.refs.iter().map(|e| e.to.clone()).collect();
    assert_eq!(to, BTreeSet::from([y]));
}

#[test]
fn deterministic_fuzz_never_panics_and_round_trips() {
    const ATOMS: &[&str] = &[
        "CREATE ",
        "TABLE ",
        "VIEW ",
        "INDEX ",
        "TRIGGER ",
        "FUNCTION ",
        "PROCEDURE ",
        "POLICY ",
        "ON ",
        "AS ",
        "BEGIN ",
        "END",
        "CASE ",
        "IF ",
        "REFERENCES ",
        "FROM ",
        "JOIN ",
        "INTO ",
        "UPDATE ",
        "DELIMITER ",
        "$$",
        "$a$",
        "$1",
        "'",
        "''",
        "\"",
        "`",
        "--",
        "/*",
        "*/",
        "#",
        "(",
        ")",
        ",",
        ";",
        ".",
        "\n",
        " ",
        "\\",
        "E'",
        "x",
        "users",
        "é",
        "日",
        "=",
        "0.5e-1",
        "EXECUTE FUNCTION ",
        "WITH ",
        "SELECT ",
        "\r\n",
    ];
    let a = SqlAdapter;
    let mut seed: u64 = 0x5eed_cafe;
    for _ in 0..1500 {
        let mut text = String::new();
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let len = (seed >> 33) % 40;
        for _ in 0..len {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let k = usize::try_from((seed >> 33) % ATOMS.len() as u64).unwrap();
            text.push_str(ATOMS[k]);
        }
        let snap = snapshot_of(&[("f.sql", &text)]);
        let cid = snap.containers.keys().next().unwrap().clone();
        assert_eq!(
            a.project_container(&snap, &cid).unwrap().files["f.sql"],
            text
        );
        let all: BTreeSet<String> = snap.symbols.keys().cloned().collect();
        let _ = a.validate_scoped(&snap, &all);
        let _ = a.parse_symbol(&text);
        for sv in snap.symbols.values() {
            let _ = a.analyze_symbol_with_doc(&snap, sv);
            let _ = a.analysis_seed_patterns(sv);
        }
    }
}

/// Diagnostics of `display` (a statement of `files`) checked as if it were new or edited: its
/// import-time baseline edges are dropped first.
fn fresh_diags(files: &[(&str, &str)], display: &str) -> Vec<sace_model::Diagnostic> {
    let mut snap = snapshot_of(files);
    let sid = find(&snap, display).symbol_id.clone();
    if let Some(sv) = snap.symbols.get_mut(&sid) {
        sv.refs.retain(|e| !e.to.starts_with("sql-unknown-"));
    }
    check::validate(&snap, &BTreeSet::from([sid]))
}

const USERS: &str =
    "CREATE TABLE users (\n  id bigint PRIMARY KEY,\n  tenant_id int,\n  email text\n);\n";

#[test]
fn foreign_keys_to_missing_columns_are_rejected_at_the_exact_line() {
    let table_level = "CREATE TABLE posts (\n  id int,\n  author_id int,\n  FOREIGN KEY (author_id) REFERENCES users (does_not_exist)\n);\n";
    let diags = fresh_diags(&[("db/s.sql", USERS), ("db/p.sql", table_level)], "posts");
    assert!(
        diags.iter().any(|d| d.symbol_id.ends_with("__table_posts")
            && d.line == 4
            && d.message.contains("REFERENCES `users` (`does_not_exist`)")
            && d.message
                .contains("table `users` has no column `does_not_exist`")),
        "{diags:#?}"
    );
    let inline =
        "CREATE TABLE comments (\n  id int,\n  user_id int REFERENCES Users(Missing_Col)\n);\n";
    let diags = fresh_diags(&[("db/s.sql", USERS), ("db/c.sql", inline)], "comments");
    assert!(
        diags
            .iter()
            .any(|d| d.line == 3 && d.message.contains("has no column `missing_col`")),
        "{diags:#?}"
    );
    let alter = "ALTER TABLE posts\n  ADD CONSTRAINT fk_author FOREIGN KEY (author_id) REFERENCES users (nope);\n";
    let posts = "CREATE TABLE posts (id int, author_id int);\n";
    let diags = fresh_diags(
        &[
            ("db/s.sql", USERS),
            ("db/p.sql", posts),
            ("db/a.sql", alter),
        ],
        "alter_table posts",
    );
    assert!(
        diags
            .iter()
            .any(|d| d.line == 2 && d.message.contains("has no column `nope`")),
        "{diags:#?}"
    );
    // Unknown and external tables keep the table-level behaviour (no column false positives).
    let unknown =
        "CREATE TABLE x (a int REFERENCES teams (whatever), b int REFERENCES auth.users (nope));\n";
    let diags = fresh_diags(&[("db/s.sql", USERS), ("db/x.sql", unknown)], "x");
    assert!(mentions_unknown_table_only(&diags, "teams"), "{diags:#?}");
}

fn mentions_unknown_table_only(diags: &[sace_model::Diagnostic], table: &str) -> bool {
    diags.len() == 1
        && diags[0]
            .message
            .contains(&format!("unknown table `{table}`"))
}

#[test]
fn index_columns_must_exist_but_expression_items_are_skipped() {
    let files = [
        ("db/s.sql", USERS),
        (
            "db/i.sql",
            "CREATE INDEX users_missing_idx ON users (email,\n  missing_col);\nCREATE INDEX users_email_idx ON users (email DESC NULLS LAST);\nCREATE INDEX users_lower_idx ON users ((lower(email)));\nCREATE INDEX users_fn_idx ON users (lower(email), tenant_id);\nCREATE UNIQUE INDEX users_sum_idx ON users USING btree ((id + tenant_id), \"Email\" text_pattern_ops, email COLLATE \"C\");\nCREATE INDEX ON users (ID);\n",
        ),
    ];
    let diags = fresh_diags(&files, "users_missing_idx");
    assert!(
        diags.iter().any(|d| d.line == 2
            && d.message
                .contains("CREATE INDEX ... ON `users` (`missing_col`): table `users` has no column `missing_col`")),
        "{diags:#?}"
    );
    assert_eq!(diags.len(), 1, "{diags:#?}");
    for ok in [
        "users_email_idx",
        "users_lower_idx",
        "users_fn_idx",
        "users_sum_idx",
        "users_id_idx",
    ] {
        assert_eq!(fresh_diags(&files, ok), Vec::new(), "{ok}");
    }
}

#[test]
fn composite_keys_alter_added_columns_and_qualified_tables_resolve() {
    let base = "CREATE TABLE users (tenant_id int, id int, PRIMARY KEY (tenant_id, id));\nCREATE TABLE app.accounts (\"Id\" int);\nCREATE TABLE copy AS SELECT * FROM users;\nCREATE TABLE kids (x int) INHERITS (users);\n";
    let mig = "ALTER TABLE users ADD COLUMN external_id TEXT;\nALTER TABLE IF EXISTS ONLY users ADD legacy_id int, RENAME COLUMN legacy_id TO old_id;\n";
    let refs = "CREATE TABLE orders (\n  tenant_id int,\n  user_id int,\n  ext text REFERENCES users (external_id),\n  FOREIGN KEY (tenant_id, user_id) REFERENCES users (tenant_id, id)\n);\nCREATE TABLE more (a int REFERENCES users (old_id), b int REFERENCES users, c int REFERENCES app.accounts (id), d int REFERENCES copy (anything), e int REFERENCES kids (inherited));\nCREATE TABLE bad (a int REFERENCES app.accounts (nope));\n";
    let files = [
        ("db/base.sql", base),
        ("migrations/002_add.sql", mig),
        ("db/refs.sql", refs),
    ];
    for ok in ["orders", "more"] {
        assert_eq!(fresh_diags(&files, ok), Vec::new(), "{ok}");
    }
    let diags = fresh_diags(&files, "bad");
    assert!(
        diags.len() == 1
            && diags[0]
                .message
                .contains("table `app.accounts` has no column `nope`"),
        "{diags:#?}"
    );
    // Without the migration, `external_id` is unknown.
    let diags = fresh_diags(&[("db/base.sql", base), ("db/refs.sql", refs)], "orders");
    assert!(
        diags
            .iter()
            .any(|d| d.line == 4 && d.message.contains("has no column `external_id`")),
        "{diags:#?}"
    );
}

#[test]
fn pre_existing_missing_columns_are_baselined_at_import() {
    let snap = snapshot_of(&[
        ("db/s.sql", USERS),
        (
            "db/p.sql",
            "CREATE TABLE posts (author_id int REFERENCES users (does_not_exist));\n",
        ),
    ]);
    let posts = find(&snap, "posts");
    let keys: Vec<&str> = posts.refs.iter().map(|e| e.to.as_str()).collect();
    assert!(
        keys.contains(&"sql-unknown-column:users.does_not_exist"),
        "{keys:?}"
    );
    let to_check = BTreeSet::from([posts.symbol_id.clone()]);
    assert!(
        check::validate(&snap, &to_check).is_empty(),
        "untouched legacy reference accepted"
    );
}
