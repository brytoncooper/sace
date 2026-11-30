//! `CommitEngine` integration tests for the SQL adapter: byte-exact import / export of
//! Postgres, `SQLite` and `MySQL` files, concurrent edits to two statements of one file, syntax and
//! broken-reference rejection, duplicate definitions and placed `create_symbol` inserts.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_adapter_sql::{LANGUAGE, SqlAdapter};
use sace_engine::commit::SymbolPlacement;
use sace_engine::{CommitEngine, CommitError, LanguageAdapter, MemoryStore, RouterAdapter, TxId};
use sace_model::{Diagnostic, Snapshot, SymbolVersion};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const SCHEMA: &str = "-- Core schema.\nCREATE TABLE orgs (\n  id   integer PRIMARY KEY,\n  name text NOT NULL\n);\n\nCREATE TABLE users (\n  id     bigserial PRIMARY KEY,\n  org_id integer NOT NULL REFERENCES orgs (id),\n  email  text UNIQUE\n);\n\nCREATE TABLE audit_log (\n  id  bigserial PRIMARY KEY,\n  msg text\n);\n\n/* Users with an org. */\nCREATE VIEW active_users AS\n  SELECT u.id, u.email FROM users u JOIN orgs o ON o.id = u.org_id;\n\nCREATE INDEX users_email_idx ON users (email);\n\nCREATE FUNCTION log_it() RETURNS trigger LANGUAGE plpgsql AS $$\nBEGIN\n  INSERT INTO audit_log (msg) VALUES ('changed; really');\n  RETURN NEW;\nEND;\n$$;\n\nCREATE TRIGGER users_log AFTER UPDATE ON users FOR EACH ROW EXECUTE FUNCTION log_it();\n-- end of schema\n";
const LITE: &str = "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);\nCREATE TRIGGER notes_ai AFTER INSERT ON notes\nBEGIN\n  UPDATE notes SET body = trim(new.body) WHERE id = new.id;\nEND;\n";
const MY: &str = "CREATE TABLE `items` (\n  `id` INT NOT NULL AUTO_INCREMENT,\n  `label` VARCHAR(20) DEFAULT 'it\\'s',\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB;\n\nDELIMITER $$\nCREATE PROCEDURE touch_items()\nBEGIN\n  UPDATE `items` SET label = 'x;y';\nEND$$\nDELIMITER ;\n";
const MIG1: &str = "CREATE TABLE events (id int);\n";
const MIG2: &str = "DROP TABLE events;\nCREATE TABLE events (id int, at timestamptz);\n";

fn fixture_dir(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("sace-sql-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    for d in ["db", "sqlite", "mysql", "migrations", "node_modules/pkg"] {
        fs::create_dir_all(base.join(d)).unwrap();
    }
    fs::write(base.join("db/schema.sql"), SCHEMA).unwrap();
    fs::write(base.join("sqlite/app.sql"), LITE).unwrap();
    fs::write(base.join("mysql/app.sql"), MY).unwrap();
    fs::write(base.join("migrations/001_init.sql"), MIG1).unwrap();
    fs::write(base.join("migrations/002_events.sql"), MIG2).unwrap();
    fs::write(base.join("node_modules/pkg/skip.sql"), "SELECT 1;\n").unwrap();
    base
}

/// The engine router has no built-in `.sql` mapping: register the extension with the adapter.
fn router() -> RouterAdapter {
    RouterAdapter::new()
        .with(LANGUAGE, Box::new(SqlAdapter))
        .with_extension("sql", LANGUAGE)
}

struct Repo {
    dir: PathBuf,
    store: MemoryStore,
    engine: CommitEngine,
    adapter: Box<dyn LanguageAdapter>,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Repo {
    fn new(name: &str) -> Self {
        let dir = fixture_dir(name);
        let adapter: Box<dyn LanguageAdapter> = Box::new(router());
        let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
        let (store, _) = MemoryStore::init_with_root(snap, "main");
        Self {
            dir,
            store,
            engine: CommitEngine::new(4),
            adapter,
        }
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }

    fn sym(&self, path: &str, display: &str) -> SymbolVersion {
        let head = self.head();
        head.live_symbols()
            .map(|(_, sv)| sv)
            .find(|sv| {
                sv.display_name == display
                    && head
                        .containers
                        .get(&sv.container_id)
                        .is_some_and(|c| c.path_meta == path)
            })
            .cloned()
            .unwrap_or_else(|| panic!("no symbol `{display}` in `{path}`"))
    }

    fn begin(&mut self, agent: &str) -> TxId {
        self.engine
            .begin_tx(&mut self.store, agent, "main")
            .unwrap()
    }

    fn stage(&mut self, tx: TxId, path: &str, display: &str, from: &str, to: &str) {
        let mut sv = self.sym(path, display);
        assert!(
            sv.body.contains(from),
            "`{from}` not in {display}: {}",
            sv.body
        );
        sv.body = sv.body.replacen(from, to, 1);
        sv.rehash();
        self.engine
            .stage_write(&self.store, self.adapter.as_ref(), tx, sv, BTreeSet::new())
            .unwrap();
    }

    fn create(&mut self, tx: TxId, path: &str, id: &str, body: &str, placement: &SymbolPlacement) {
        let parsed = self
            .adapter
            .parse_symbol_in_language(LANGUAGE, body)
            .unwrap();
        assert!(parsed.ok, "{:?}", parsed.syntax_error);
        let head = self.head();
        let ctr = head
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap();
        let mut sv = head.symbols[&ctr.members[0]].clone();
        sv.symbol_id = id.into();
        sv.kind = parsed.kind.unwrap();
        sv.display_name = parsed.display_name.unwrap();
        sv.namespace = parsed.namespace.unwrap_or_default();
        sv.body = body.into();
        sv.refs.clear();
        sv.order_rank = u64::MAX / 2;
        sv.rehash();
        self.engine
            .stage_create_symbol_placed(&self.store, self.adapter.as_ref(), tx, sv, None, placement)
            .unwrap();
    }

    fn commit(&mut self, tx: TxId) -> Result<(), Vec<Diagnostic>> {
        match self
            .engine
            .commit(&mut self.store, self.adapter.as_ref(), tx)
        {
            Ok(_) => Ok(()),
            Err(CommitError::ValidationFailed(d)) => {
                let _ = self.engine.abort(&mut self.store, tx);
                Err(d)
            }
            Err(e) => panic!("unexpected commit error: {e}"),
        }
    }

    fn edit(
        &mut self,
        path: &str,
        display: &str,
        from: &str,
        to: &str,
    ) -> Result<(), Vec<Diagnostic>> {
        let tx = self.begin("agent");
        self.stage(tx, path, display, from, to);
        self.commit(tx)
    }

    fn projected(&self, path: &str) -> String {
        let head = self.head();
        let cid = head
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap()
            .container_id
            .clone();
        self.adapter.project_container(&head, &cid).unwrap().files[path].clone()
    }
}

fn mentions(diags: &[Diagnostic], needle: &str) -> bool {
    diags.iter().any(|d| d.message.contains(needle))
}

#[test]
fn imports_every_dialect_and_exports_byte_for_byte() {
    let repo = Repo::new("roundtrip");
    let head = repo.head();
    let paths: BTreeSet<&str> = head
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            "db/schema.sql",
            "migrations/001_init.sql",
            "migrations/002_events.sql",
            "mysql/app.sql",
            "sqlite/app.sql"
        ]),
        "node_modules is skipped"
    );
    for (path, text) in [
        ("db/schema.sql", SCHEMA),
        ("sqlite/app.sql", LITE),
        ("mysql/app.sql", MY),
        ("migrations/001_init.sql", MIG1),
        ("migrations/002_events.sql", MIG2),
    ] {
        assert_eq!(
            repo.projected(path),
            text,
            "byte-exact round trip of {path}"
        );
    }
    // `export_git`-style full projection to disk is identical too.
    let out = repo.dir.join("export");
    for ctr in head.containers.values() {
        let p = repo
            .adapter
            .project_container(&head, &ctr.container_id)
            .unwrap();
        for (rel, text) in p.files {
            let dst = out.join(&rel);
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::write(&dst, text).unwrap();
            assert_eq!(
                fs::read(&dst).unwrap(),
                fs::read(repo.dir.join(&rel)).unwrap()
            );
        }
    }
    let users = repo.sym("db/schema.sql", "users");
    let orgs = repo.sym("db/schema.sql", "orgs");
    assert!(users.refs.iter().any(|e| e.to == orgs.symbol_id));
    assert_eq!(repo.sym("sqlite/app.sql", "notes_ai").kind, "trigger");
    assert_eq!(repo.sym("mysql/app.sql", "touch_items").kind, "procedure");
    assert_eq!(
        head.containers
            .values()
            .find(|c| c.path_meta == "migrations/002_events.sql")
            .unwrap()
            .kind,
        "migration"
    );
    let all: BTreeSet<String> = head.symbols.keys().cloned().collect();
    repo.adapter.validate_scoped(&head, &all).unwrap();
}

#[test]
fn two_agents_edit_separate_tables_of_one_file_without_conflict() {
    let mut repo = Repo::new("concurrent");
    let t1 = repo.begin("agent-1");
    let t2 = repo.begin("agent-2");
    repo.stage(
        t1,
        "db/schema.sql",
        "audit_log",
        "  msg text\n",
        "  msg text,\n  at  timestamptz\n",
    );
    repo.stage(
        t2,
        "db/schema.sql",
        "active_users",
        "SELECT u.id, u.email",
        "SELECT u.id, u.email, o.name",
    );
    repo.commit(t1).unwrap();
    repo.commit(t2).unwrap();
    let text = repo.projected("db/schema.sql");
    let expected = SCHEMA
        .replacen("  msg text\n", "  msg text,\n  at  timestamptz\n", 1)
        .replacen("SELECT u.id, u.email", "SELECT u.id, u.email, o.name", 1);
    assert_eq!(text, expected);
    assert_eq!(
        repo.sym("db/schema.sql", "active_users").contract.surface,
        "view active_users(id, email, name)\nprovides sql:table:active_users"
    );
    assert!(
        repo.sym("db/schema.sql", "audit_log")
            .contract
            .surface
            .contains("at timestamptz")
    );
}

#[test]
fn syntax_errors_are_rejected_with_symbol_and_line() {
    let mut repo = Repo::new("syntax");
    let users = repo.sym("db/schema.sql", "users").symbol_id;
    let err = repo
        .edit(
            "db/schema.sql",
            "users",
            "email  text UNIQUE",
            "email  text DEFAULT 'oops",
        )
        .unwrap_err();
    assert!(
        err.iter().any(|d| d.symbol_id == users
            && d.line == 5
            && d.message.contains("unterminated string")),
        "{err:#?}"
    );
    let err = repo
        .edit("db/schema.sql", "users_email_idx", " ON users", "")
        .unwrap_err();
    assert!(mentions(&err, "missing `ON <table>`"), "{err:#?}");
    let err = repo
        .edit(
            "db/schema.sql",
            "orgs",
            "  name text NOT NULL\n);",
            "  name text NOT NULL\n;",
        )
        .unwrap_err();
    assert!(mentions(&err, "never closed"), "{err:#?}");
    let err = repo
        .edit("sqlite/app.sql", "notes", "body TEXT);", "body TEXT)")
        .unwrap_err();
    assert!(mentions(&err, "missing its terminating"), "{err:#?}");
    // Nothing landed.
    assert_eq!(repo.projected("db/schema.sql"), SCHEMA);
}

#[test]
fn broken_foreign_keys_and_index_targets_are_rejected_until_fixed() {
    let mut repo = Repo::new("fk");
    let err = repo
        .edit(
            "db/schema.sql",
            "users",
            "REFERENCES orgs (id)",
            "REFERENCES teams (id)",
        )
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.message.contains("unknown table `teams`") && d.line == 4),
        "{err:#?}"
    );
    let err = repo
        .edit("db/schema.sql", "users_email_idx", "ON users", "ON userz")
        .unwrap_err();
    assert!(
        mentions(&err, "CREATE INDEX ... ON unknown table `userz`"),
        "{err:#?}"
    );
    // Creating the referenced table in the same tx makes the FK valid.
    let tx = repo.begin("agent");
    repo.stage(
        tx,
        "db/schema.sql",
        "users",
        "REFERENCES orgs (id)",
        "REFERENCES teams (id)",
    );
    let orgs = repo.sym("db/schema.sql", "orgs").symbol_id;
    repo.create(
        tx,
        "db/schema.sql",
        "sym_sql_db_schema_sql__table_teams",
        "\nCREATE TABLE teams (id integer PRIMARY KEY);\n",
        &SymbolPlacement::After(orgs),
    );
    repo.commit(tx).unwrap();
    let text = repo.projected("db/schema.sql");
    assert!(
        text.contains("  name text NOT NULL\n);\n\nCREATE TABLE teams (id integer PRIMARY KEY);\n\nCREATE TABLE users ("),
        "{text}"
    );
    assert!(text.contains("REFERENCES teams (id)"));
    // Deleting a referenced table is caught at the referencing statement.
    let teams = repo.sym("db/schema.sql", "teams");
    let users = repo.sym("db/schema.sql", "users").symbol_id;
    let tx = repo.begin("agent");
    repo.engine
        .stage_write(
            &repo.store,
            repo.adapter.as_ref(),
            tx,
            teams.deleted(),
            BTreeSet::new(),
        )
        .unwrap();
    let err = repo.commit(tx).unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == users && d.message.contains("unknown table `teams`")),
        "{err:#?}"
    );
}

#[test]
fn duplicate_tables_rejected_in_schema_files_but_allowed_in_migrations() {
    let mut repo = Repo::new("dups");
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "sqlite/app.sql",
        "sym_sql_sqlite_app_sql__table_users",
        "CREATE TABLE users (id int);\n",
        &SymbolPlacement::End,
    );
    let err = repo.commit(tx).unwrap_err();
    assert!(
        mentions(
            &err,
            "duplicate definition: `users` (table) is already defined by `users` in `db/schema.sql`"
        ),
        "{err:#?}"
    );
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "migrations/002_events.sql",
        "sym_sql_migrations_002_events_sql__table_users",
        "CREATE TABLE users (id int);\n",
        &SymbolPlacement::End,
    );
    repo.commit(tx).expect("migrations may re-define objects");
    assert!(
        repo.projected("migrations/002_events.sql")
            .ends_with("at timestamptz);\nCREATE TABLE users (id int);\n")
    );
}

#[test]
fn create_symbol_before_and_after_preserve_statement_order() {
    let mut repo = Repo::new("placement");
    let first = repo
        .sym("migrations/002_events.sql", "drop_table events")
        .symbol_id;
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "migrations/002_events.sql",
        "sym_sql_m2__stmt_begin",
        "BEGIN;\n",
        &SymbolPlacement::Before(first.clone()),
    );
    repo.create(
        tx,
        "migrations/002_events.sql",
        "sym_sql_m2__stmt_lock",
        "LOCK TABLE events;\n",
        &SymbolPlacement::After(first),
    );
    repo.commit(tx).unwrap();
    assert_eq!(
        repo.projected("migrations/002_events.sql"),
        "BEGIN;\nDROP TABLE events;\nLOCK TABLE events;\nCREATE TABLE events (id int, at timestamptz);\n"
    );
    // A body that would merge into its neighbour on re-import is refused.
    let tx = repo.begin("agent");
    let mut sv = repo.sym("migrations/002_events.sql", "lock_table events");
    sv.body = "LOCK TABLE events\n".into();
    sv.rehash();
    repo.engine
        .stage_write(&repo.store, repo.adapter.as_ref(), tx, sv, BTreeSet::new())
        .unwrap();
    let err = repo.commit(tx).unwrap_err();
    assert!(mentions(&err, "missing its terminating `;`"), "{err:#?}");
}

#[test]
fn router_routes_sql_paths_and_partial_import_links_refs() {
    let router = router();
    for p in ["db/schema.sql", "migrations/001.up.sql"] {
        assert_eq!(
            router.language_for_path(p).as_deref(),
            Some(LANGUAGE),
            "{p}"
        );
    }
    assert_eq!(router.language_for_path("src/lib.rs"), None);
    assert_eq!(
        SqlAdapter.language_for_path("x/Y.SQL").as_deref(),
        Some(LANGUAGE)
    );
    assert_eq!(SqlAdapter.language_for_path(".sql"), None);
    let dir = fixture_dir("partial");
    let full = SqlAdapter.import_repo(dir.to_str().unwrap()).unwrap();
    let mut partial = SqlAdapter
        .import_files(dir.to_str().unwrap(), &["db/schema.sql".into()])
        .unwrap();
    SqlAdapter.link_partial_import(&full, &mut partial).unwrap();
    for (sid, sv) in &partial.symbols {
        assert_eq!(full.symbols[sid], *sv, "{sid} identical to the full import");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn concurrent_edits_of_a_table_and_a_function_mentioning_it_both_land() {
    let mut repo = Repo::new("mentions");
    let t1 = repo.begin("agent-1");
    let t2 = repo.begin("agent-2");
    repo.stage(t2, "db/schema.sql", "log_it", "changed; really", "changed");
    repo.stage(
        t1,
        "db/schema.sql",
        "audit_log",
        "  msg text\n",
        "  msg text NOT NULL\n",
    );
    repo.commit(t2).unwrap();
    repo.commit(t1).unwrap();
    let text = repo.projected("db/schema.sql");
    assert!(
        text.contains("VALUES ('changed')") && text.contains("msg text NOT NULL"),
        "{text}"
    );
}

#[test]
fn renaming_a_table_through_its_body_is_rejected_but_a_real_rename_lands() {
    let mut repo = Repo::new("rename");
    let orgs = repo.sym("db/schema.sql", "orgs");
    let err = repo
        .edit(
            "db/schema.sql",
            "orgs",
            "CREATE TABLE orgs",
            "CREATE TABLE organizations",
        )
        .unwrap_err();
    assert!(
        err.iter().any(|d| d.symbol_id == orgs.symbol_id
            && d.line == 2
            && d.message
                .contains("defines `organizations` but the symbol is named `orgs`")),
        "{err:#?}"
    );
    // Renaming the symbol without fixing its referrers breaks their foreign key ...
    let users = repo.sym("db/schema.sql", "users").symbol_id;
    let tx = repo.begin("agent");
    let mut renamed = orgs.renamed("organizations");
    renamed.body = renamed
        .body
        .replacen("TABLE orgs", "TABLE organizations", 1);
    renamed.rehash();
    repo.engine
        .stage_write(
            &repo.store,
            repo.adapter.as_ref(),
            tx,
            renamed.clone(),
            BTreeSet::new(),
        )
        .unwrap();
    let err = repo.commit(tx).unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == users && d.message.contains("unknown table `orgs`")),
        "{err:#?}"
    );
    // ... and lands together with the referrer fixes (what `rename_symbol` stages).
    let tx = repo.begin("agent");
    repo.engine
        .stage_write(
            &repo.store,
            repo.adapter.as_ref(),
            tx,
            renamed,
            BTreeSet::new(),
        )
        .unwrap();
    repo.stage(
        tx,
        "db/schema.sql",
        "users",
        "REFERENCES orgs",
        "REFERENCES organizations",
    );
    repo.stage(
        tx,
        "db/schema.sql",
        "active_users",
        "JOIN orgs",
        "JOIN organizations",
    );
    repo.commit(tx).unwrap();
    let org = repo.sym("db/schema.sql", "organizations");
    assert!(
        repo.sym("db/schema.sql", "users")
            .refs
            .iter()
            .any(|e| e.to == org.symbol_id)
    );
}

#[test]
fn foreign_keys_to_missing_columns_are_rejected_at_symbol_and_line() {
    let mut repo = Repo::new("fk-columns");
    let users = repo.sym("db/schema.sql", "users").symbol_id;
    let err = repo
        .edit(
            "db/schema.sql",
            "users",
            "REFERENCES orgs (id)",
            "REFERENCES orgs (missing_col)",
        )
        .unwrap_err();
    assert!(
        err.iter().any(|d| d.symbol_id == users
            && d.line == 4
            && d.message.contains(
                "REFERENCES `orgs` (`missing_col`): table `orgs` has no column `missing_col`"
            )),
        "{err:#?}"
    );
    // A new table-level FOREIGN KEY to a missing column is rejected at its own line ...
    let orgs = repo.sym("db/schema.sql", "orgs").symbol_id;
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "db/schema.sql",
        "sym_sql_db_schema_sql__table_memberships",
        "\nCREATE TABLE memberships (\n  org_id integer,\n  FOREIGN KEY (org_id) REFERENCES orgs (does_not_exist)\n);\n",
        &SymbolPlacement::After(orgs.clone()),
    );
    let err = repo.commit(tx).unwrap_err();
    assert!(
        err.iter().any(
            |d| d.symbol_id == "sym_sql_db_schema_sql__table_memberships"
                && d.line == 4
                && d.message.contains("has no column `does_not_exist`")
        ),
        "{err:#?}"
    );
    // ... while a valid composite key (to a column added in the same tx) lands.
    let tx = repo.begin("agent");
    repo.stage(
        tx,
        "db/schema.sql",
        "users",
        "  email  text UNIQUE\n",
        "  email  text UNIQUE,\n  tenant_id integer\n",
    );
    repo.create(
        tx,
        "db/schema.sql",
        "sym_sql_db_schema_sql__table_memberships",
        "\nCREATE TABLE memberships (\n  tenant_id integer,\n  user_id bigint,\n  FOREIGN KEY (tenant_id, user_id) REFERENCES users (tenant_id, id)\n);\n",
        &SymbolPlacement::After(orgs),
    );
    repo.commit(tx).unwrap();
    assert!(
        repo.projected("db/schema.sql")
            .contains("REFERENCES users (tenant_id, id)")
    );
}

#[test]
fn index_columns_must_exist_but_expression_indexes_pass() {
    let mut repo = Repo::new("index-columns");
    let idx = repo.sym("db/schema.sql", "users_email_idx").symbol_id;
    let err = repo
        .edit(
            "db/schema.sql",
            "users_email_idx",
            "ON users (email)",
            "ON users (missing_col)",
        )
        .unwrap_err();
    assert!(
        err.iter().any(|d| d.symbol_id == idx
            && d.line == 2
            && d.message
                .contains("CREATE INDEX ... ON `users` (`missing_col`): table `users` has no column `missing_col`")),
        "{err:#?}"
    );
    let audit = repo.sym("db/schema.sql", "audit_log").symbol_id;
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "db/schema.sql",
        "sym_sql_db_schema_sql__index_users_lower_email_idx",
        "\nCREATE INDEX users_lower_email_idx ON users ((lower(email)));\n",
        &SymbolPlacement::After(audit.clone()),
    );
    repo.create(
        tx,
        "db/schema.sql",
        "sym_sql_db_schema_sql__index_users_org_email_idx",
        "\nCREATE INDEX users_org_email_idx ON users (org_id, email DESC);\n",
        &SymbolPlacement::After(audit),
    );
    repo.commit(tx).unwrap();
    let text = repo.projected("db/schema.sql");
    assert!(
        text.contains("ON users ((lower(email)))")
            && text.contains("ON users (org_id, email DESC)"),
        "{text}"
    );
}

#[test]
fn columns_added_by_alter_table_are_valid_foreign_key_targets() {
    let mut repo = Repo::new("alter-columns");
    let orgs = repo.sym("db/schema.sql", "orgs").symbol_id;
    let identities =
        "\nCREATE TABLE identities (\n  external_id text REFERENCES users (external_id)\n);\n";
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "db/schema.sql",
        "sym_sql_db_schema_sql__table_identities",
        identities,
        &SymbolPlacement::After(orgs.clone()),
    );
    let err = repo.commit(tx).unwrap_err();
    assert!(
        mentions(&err, "table `users` has no column `external_id`"),
        "{err:#?}"
    );
    // The column added by a migration in another file makes the same FK valid.
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "migrations/002_events.sql",
        "sym_sql_migrations_002_events_sql__stmt_alter_table_users",
        "ALTER TABLE users ADD COLUMN external_id TEXT;\n",
        &SymbolPlacement::End,
    );
    repo.create(
        tx,
        "db/schema.sql",
        "sym_sql_db_schema_sql__table_identities",
        identities,
        &SymbolPlacement::After(orgs),
    );
    repo.commit(tx).unwrap();
    // Later statements see the committed column too.
    let audit = repo.sym("db/schema.sql", "audit_log").symbol_id;
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "db/schema.sql",
        "sym_sql_db_schema_sql__index_users_external_id_idx",
        "\nCREATE INDEX users_external_id_idx ON users (external_id);\n",
        &SymbolPlacement::After(audit),
    );
    repo.commit(tx).unwrap();
}
