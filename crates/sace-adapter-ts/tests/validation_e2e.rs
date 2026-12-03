mod parity {
    //! Exercise the public native adapter contract against a real compiler when installed.
    use sace_adapter_config::ConfigAdapter;
    use sace_adapter_ts::TsAdapter;
    use sace_engine::{LanguageAdapter, RouterAdapter};
    use sace_model::{Snapshot, SymbolId};
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    #[derive(Debug)]
    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[allow(clippy::unwrap_used)]
    fn checked_symbol(snapshot: &Snapshot, name: &str) -> SymbolId {
        snapshot
            .live_symbols()
            .find(|(_, symbol)| symbol.display_name == name)
            .map(|(id, _)| id.clone())
            .unwrap()
    }

    fn available_checker() -> Option<&'static str> {
        ["tsgo", "tsc"].into_iter().find(|bin| {
            Command::new(bin)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
    }

    #[cfg(unix)]
    #[test]
    fn import_deduplicates_case_aliases() {
        let fixture = Fixture(
            std::env::temp_dir().join(format!("sace-ts-case-aliases-{}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        let upper = fixture.0.join("App.ts");
        let lower = fixture.0.join("app.ts");
        fs::write(&upper, "export const value = 1;\n").unwrap();
        if !lower.exists() {
            fs::hard_link(&upper, &lower).unwrap();
        }

        let adapter = TsAdapter::with_repo_root(fixture.0.clone());
        let paths = ["app.ts".into(), "App.ts".into()];
        let snapshot = adapter
            .import_files(fixture.0.to_str().unwrap(), &paths)
            .unwrap();
        let imported: Vec<_> = snapshot
            .containers
            .values()
            .map(|container| container.path_meta.as_str())
            .collect();
        assert_eq!(imported, ["App.ts"]);
    }

    #[test]
    fn import_preserves_distinct_case_paths() {
        let fixture = Fixture(
            std::env::temp_dir().join(format!("sace-ts-distinct-case-{}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        fs::write(fixture.0.join("App.ts"), "export const upper = 1;\n").unwrap();
        let lower = fixture.0.join("app.ts");
        if lower.exists() {
            return;
        }
        fs::write(lower, "export const lower = 2;\n").unwrap();

        let adapter = TsAdapter::with_repo_root(fixture.0.clone());
        let snapshot = adapter.import_repo(fixture.0.to_str().unwrap()).unwrap();
        let paths: BTreeSet<_> = snapshot
            .containers
            .values()
            .map(|container| container.path_meta.as_str())
            .collect();
        assert_eq!(paths, BTreeSet::from(["App.ts", "app.ts"]));
    }

    #[test]
    fn native_diagnostics_match_compiler_and_ignore_unchecked_siblings() {
        let Some(compiler) = available_checker() else {
            eprintln!("skipping real compiler parity: neither tsgo nor tsc is installed");
            return;
        };
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-parity-{}", std::process::id())));
        fs::create_dir(&fixture.0).unwrap();
        let source = concat!(
            "export function checked(): number {\n",
            "    return '🦀';\n",
            "}\n",
            "export function unchecked(): number {\n",
            "    return 'ignored';\n",
            "}\n",
        );
        fs::write(fixture.0.join("fixture.ts"), source).unwrap();
        let adapter = TsAdapter::with_repo_root(fixture.0.clone());
        let snapshot = adapter
            .import_files(&fixture.0.to_string_lossy(), &["fixture.ts".to_owned()])
            .unwrap();
        let checked = checked_symbol(&snapshot, "checked");
        let unchecked = checked_symbol(&snapshot, "unchecked");
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        let projected = &diagnostics[0];
        assert_eq!(projected.symbol_id, checked);
        assert!(
            !diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == unchecked)
        );
        let direct = Command::new(compiler)
            .current_dir(&fixture.0)
            .args(["--noEmit", "--pretty", "false", "fixture.ts"])
            .output()
            .unwrap();
        assert!(!direct.status.success());
        let stdout = String::from_utf8(direct.stdout).unwrap();
        let stderr = String::from_utf8(direct.stderr).unwrap();
        let raw = format!("{stdout}{stderr}");
        assert!(
            raw.contains(&format!("fixture.ts({},", projected.line)),
            "{raw}"
        );
        assert!(projected.message.contains("TS2322"), "{diagnostics:?}");
        assert!(raw.contains("TS2322"), "{raw}");
        assert_eq!(projected.line, 2);
    }

    /// #221: the project's own `node_modules/.bin/tsc` is the checker, before any `tsgo` / `tsc`
    /// on `PATH` (a project pinned to an older TypeScript is checked by that version).
    #[cfg(unix)]
    #[test]
    fn the_project_local_compiler_wins_over_any_global_one() {
        use std::os::unix::fs::PermissionsExt as _;
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-pinned-{}", std::process::id())));
        let bin = fixture.0.join("node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            fixture.0.join("fixture.ts"),
            "export function checked(): number {\n    return 1;\n}\n",
        )
        .unwrap();
        let tsc = bin.join("tsc");
        fs::write(
            &tsc,
            "#!/bin/sh\necho 'fixture.ts(2,5): error TS9999: pinned project compiler'\nexit 2\n",
        )
        .unwrap();
        fs::set_permissions(&tsc, fs::Permissions::from_mode(0o755)).unwrap();
        let adapter = TsAdapter::with_repo_root(fixture.0.clone());
        let snapshot = adapter
            .import_files(&fixture.0.to_string_lossy(), &["fixture.ts".to_owned()])
            .unwrap();
        let checked = checked_symbol(&snapshot, "checked");
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].symbol_id, checked);
        assert_eq!(diagnostics[0].line, 2);
        assert!(
            diagnostics[0]
                .message
                .contains("TS9999: pinned project compiler"),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn full_and_partial_imports_skip_bundles_large_files_and_aliases() {
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-discovery-{}", std::process::id())));
        fs::create_dir_all(fixture.0.join("build")).unwrap();
        let source = "export const value = 1;\n";
        fs::write(fixture.0.join("source.ts"), source).unwrap();
        fs::write(fixture.0.join("build/bundle.js"), source).unwrap();
        fs::File::create(fixture.0.join("large.ts"))
            .unwrap()
            .set_len(8 * 1024 * 1024 + 1)
            .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("source.ts", fixture.0.join("alias.ts")).unwrap();

        let adapter = TsAdapter::default();
        let root = fixture.0.to_str().unwrap();
        let paths = ["source.ts", "build/bundle.js", "large.ts", "alias.ts"].map(str::to_owned);
        for snapshot in [
            adapter.import_repo(root).unwrap(),
            adapter.import_files(root, &paths).unwrap(),
        ] {
            assert_eq!(snapshot.containers.len(), 1);
            assert_eq!(
                snapshot.containers.values().next().unwrap().path_meta,
                "source.ts"
            );
        }
    }

    #[test]
    fn malformed_projected_ts_is_rejected_before_checker_spawn() {
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-hostile-{}", std::process::id())));
        fs::create_dir(&fixture.0).unwrap();
        fs::write(
            fixture.0.join("hostile.ts"),
            "export function damaged(): number {\n    return 42;\n}\n",
        )
        .unwrap();
        let adapter = TsAdapter::default();
        let mut snapshot = adapter
            .import_files(&fixture.0.to_string_lossy(), &["hostile.ts".to_owned()])
            .unwrap();
        let id = checked_symbol(&snapshot, "damaged");
        snapshot.symbols.get_mut(&id).unwrap().body =
            "export function damaged(): number {\n    return \u{0};\n}\n".to_owned();
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([id.clone()]))
            .unwrap_err();
        assert_eq!(diagnostics[0].symbol_id, id);
        assert_eq!(diagnostics[0].line, 2);
        assert!(
            diagnostics[0].message.starts_with("TypeScript syntax:"),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn configured_project_controls_import_and_partial_link_aliases() {
        let fixture = Fixture(
            std::env::temp_dir().join(format!("sace-ts-configured-{}", std::process::id())),
        );
        fs::create_dir_all(&fixture.0).unwrap();
        for (file, text) in [
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"paths":{"@selected":["./default"]}}}"#,
            ),
            (
                "tsconfig.sace.json",
                r#"{"compilerOptions":{"paths":{"@selected":["./chosen"]}}}"#,
            ),
            ("default.ts", "export const selected = 1;\n"),
            ("chosen.ts", "export const selected = 2;\n"),
            (
                "main.ts",
                "import { selected } from '@selected';\nexport function call() { return selected; }\n",
            ),
        ] {
            fs::write(fixture.0.join(file), text).unwrap();
        }
        let adapter = TsAdapter::with_repo_root(fixture.0.clone())
            .with_layout_project(PathBuf::from("tsconfig.sace.json"));
        let root = fixture.0.to_str().unwrap();
        let full = adapter.import_repo(root).unwrap();
        let chosen = full
            .containers
            .values()
            .find(|container| container.path_meta == "chosen.ts")
            .unwrap();
        let target = &chosen.members[0];
        let call = checked_symbol(&full, "call");
        assert!(
            full.symbols[&call]
                .refs
                .iter()
                .any(|edge| &edge.to == target)
        );

        let mut partial = adapter.import_files(root, &["main.ts".into()]).unwrap();
        adapter
            .link_partial_import_at(&full, &mut partial, Some(&fixture.0))
            .unwrap();
        assert!(
            partial.symbols[&call]
                .refs
                .iter()
                .any(|edge| &edge.to == target)
        );
    }

    #[test]
    fn staged_tsconfig_variant_takes_precedence_over_the_checkout() {
        if available_checker().is_none() {
            eprintln!("skipping real compiler config overlay: neither tsgo nor tsc is installed");
            return;
        }
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-config-{}", std::process::id())));
        fs::create_dir(&fixture.0).unwrap();
        fs::write(
            fixture.0.join("fixture.ts"),
            "import { value } from '@project/dep';\nexport const checked: number = value;\n",
        )
        .unwrap();
        fs::write(fixture.0.join("dep.ts"), "export const value = 42;\n").unwrap();
        fs::write(
            fixture.0.join("tsconfig.json"),
            r#"{"extends":"./tsconfig.paths.json"}"#,
        )
        .unwrap();
        fs::write(
            fixture.0.join("tsconfig.paths.json"),
            r#"{"compilerOptions":{"module":"ESNext","moduleResolution":"Bundler","paths":{"@project/dep":["./dep.ts"]}}}"#,
        ).unwrap();
        let adapter = RouterAdapter::new()
            .with(
                "typescript",
                Box::new(TsAdapter::with_repo_root(fixture.0.clone())),
            )
            .with("config", Box::new(ConfigAdapter::new()));
        let snapshot = adapter
            .import_files(
                &fixture.0.to_string_lossy(),
                &[
                    "fixture.ts",
                    "dep.ts",
                    "tsconfig.json",
                    "tsconfig.paths.json",
                ]
                .map(str::to_owned),
            )
            .unwrap();
        fs::write(
            fixture.0.join("tsconfig.paths.json"),
            r#"{"compilerOptions":{"paths":{"@project/dep":["./missing.ts"]}}}"#,
        )
        .unwrap();
        let checked = checked_symbol(&snapshot, "checked");
        adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked]))
            .unwrap();
    }
}
