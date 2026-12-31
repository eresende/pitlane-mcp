use super::*;
use tempfile::TempDir;

fn fixture() -> TempDir {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-q"]).unwrap();
    write(
        &dir,
        "lib.rs",
        "pub fn compute() -> i32 {\n    1\n}\npub fn caller() -> i32 {\n    compute()\n}\n",
    );
    write(
        &dir,
        "tests/check.rs",
        "fn test_compute() {\n    compute();\n}\n",
    );
    commit(&dir);
    dir
}

fn write(dir: &TempDir, path: &str, content: &str) {
    let path = dir.path().join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn commit(dir: &TempDir) {
    git(dir.path(), &["add", "--all"]).unwrap();
    git(
        dir.path(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ],
    )
    .unwrap();
}

fn run(dir: &TempDir, base: &str, worktree: bool) -> Value {
    analyze(AnalyzeChangesParams {
        project: dir.path().display().to_string(),
        base_ref: base.to_string(),
        include_working_tree: Some(worktree),
        depth: Some(2),
        limit: Some(12),
    })
    .unwrap()
}

#[test]
fn hunk_ranges_include_defaults_and_zero_length() {
    let hunks = parse_hunks(b"@@ -2 +2,3 @@\n-old\n+new\n@@ -9,0 +12 @@\n+x\n").unwrap();
    assert_eq!(hunks.len(), 2);
    assert_eq!(hunks[0].old.count, 1);
    assert_eq!(hunks[0].new.count, 3);
    assert_eq!(hunks[1].old.count, 0);
    assert_eq!(hunks[1].new.start, 12);
}

#[test]
fn clean_tree_and_invalid_revision() {
    let dir = fixture();
    let result = run(&dir, "HEAD", false);
    assert_eq!(result["changed_files"], json!([]));
    assert_eq!(result["changed_symbols"], json!([]));
    assert_eq!(result["base_impact"]["impact_symbols"], json!([]));
    for revision in ["", "missing-ref", "--help"] {
        assert!(resolve_commit(dir.path(), revision).is_err());
    }
    let nongit = TempDir::new().unwrap();
    assert!(analyze(AnalyzeChangesParams {
        project: nongit.path().display().to_string(),
        base_ref: "HEAD".into(),
        include_working_tree: None,
        depth: None,
        limit: None,
    })
    .is_err());
}

#[test]
fn committed_change_ignores_worktree_and_reuses_impact_evidence() {
    let dir = fixture();
    write(
        &dir,
        "lib.rs",
        "pub fn compute() -> i32 {\n    2\n}\npub fn caller() -> i32 {\n    compute()\n}\n",
    );
    commit(&dir);
    write(&dir, "lib.rs", "pub fn unrelated() {}\n");
    let result = run(&dir, "HEAD~1", false);
    let changed = result["changed_symbols"].as_array().unwrap();
    assert_eq!(changed.len(), 2);
    assert!(changed
        .iter()
        .all(|s| s["name"] == "compute" && s["change"] == "modified"));
    let impact = result["target_impact"]["impact_symbols"]
        .as_array()
        .unwrap();
    let caller = impact.iter().find(|s| s["name"] == "caller").unwrap();
    assert_eq!(caller["certainty"], "heuristic");
    assert!(!caller["support_edges"].as_array().unwrap().is_empty());
    assert!(result["target_impact"]["impact_files"]
        .as_array()
        .unwrap()
        .iter()
        .all(|file| file.get("support_edges").is_none()));
    assert!(result["target_impact"]["test_candidates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "test_compute"));
    assert!(!result.to_string().contains("unrelated"));
    assert!(result["changed_files"][0]["hunks"][0]["old"]["start"] == 2);

    // The evidence counters and summary must match the `analyze_impact` contract
    // that `analyze_changes` reuses through `impact_from_seeds`.
    let target_impact = &result["target_impact"];
    let total_evidence = target_impact["total_evidence_count"].as_u64().unwrap();
    let omitted_evidence = target_impact["omitted_evidence_count"].as_u64().unwrap();
    let serialized_evidence = target_impact["impact_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|symbol| symbol["evidence_count"].as_u64().unwrap().min(2))
        .sum::<u64>();
    assert!(total_evidence > 0);
    assert_eq!(total_evidence, serialized_evidence + omitted_evidence);
    assert_eq!(
        target_impact["evidence_truncated"],
        serde_json::json!(omitted_evidence > 0)
    );
    assert!(target_impact["edge_provenance_summary"]["dominant_signal"].is_string());
    assert!(target_impact["edge_provenance_summary"]["direct_calls"].is_u64());
}

#[test]
fn deleted_symbol_uses_base_graph_even_when_current_calls_are_unresolved() {
    let dir = fixture();
    write(
        &dir,
        "lib.rs",
        "pub fn caller() -> i32 {\n    compute()\n}\n",
    );
    let result = run(&dir, "HEAD", true);
    assert!(result["changed_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "compute" && s["change"] == "deleted"));
    assert!(result["base_impact"]["impact_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "caller"));
    assert!(result["base_impact"]["test_candidates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "test_compute"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
        "pub fn caller() -> i32 {\n    compute()\n}\n"
    );
}

#[test]
fn staged_unstaged_untracked_and_ignored_files() {
    let dir = fixture();
    write(&dir, ".gitignore", "ignored.rs\n");
    write(&dir, "ignored.rs", "fn ignored() {}\n");
    write(&dir, "new file.rs", "fn fresh() {}\n");
    write(&dir, "lib.rs", "fn staged() {}\n");
    git(dir.path(), &["add", "lib.rs"]).unwrap();
    write(&dir, "lib.rs", "fn unstaged() {}\n");
    let before = git(dir.path(), &["status", "--porcelain=v1", "-z"]).unwrap();
    let result = run(&dir, "HEAD", true);
    let changed = result["changed_symbols"].as_array().unwrap();
    assert!(changed.iter().any(|s| s["name"] == "unstaged"));
    assert!(changed.iter().any(|s| s["name"] == "fresh"));
    assert!(!changed
        .iter()
        .any(|s| s["name"] == "staged" || s["name"] == "ignored"));
    assert_eq!(
        before,
        git(dir.path(), &["status", "--porcelain=v1", "-z"]).unwrap()
    );
    assert_eq!(run(&dir, "HEAD", false)["changed_files"], json!([]));
}

#[test]
fn deleted_files_renames_and_unmapped_documentation() {
    let dir = fixture();
    std::fs::rename(dir.path().join("lib.rs"), dir.path().join("renamed.rs")).unwrap();
    write(&dir, "README.md", "# Hello\n");
    let result = run(&dir, "HEAD", true);
    let files = result["changed_files"].as_array().unwrap();
    assert!(files
        .iter()
        .any(|f| f["file"] == "lib.rs" && f["change"] == "deleted"));
    assert!(files
        .iter()
        .any(|f| f["file"] == "renamed.rs" && f["change"] == "added"));
    assert!(files.iter().any(|f| f["file"] == "README.md"
        && f["mapped_symbol_count"] == 0
        && f["unmapped_reason"].is_string()));
}

#[test]
fn subtree_analysis_does_not_include_siblings() {
    let dir = fixture();
    write(&dir, "package/lib.rs", "fn inner() {\n    let a = 1;\n}\n");
    commit(&dir);
    write(&dir, "package/lib.rs", "fn inner() {\n    let a = 2;\n}\n");
    write(&dir, "lib.rs", "fn outside() {}\n");
    let result = analyze(AnalyzeChangesParams {
        project: dir.path().join("package").display().to_string(),
        base_ref: "HEAD".into(),
        include_working_tree: Some(true),
        depth: None,
        limit: None,
    })
    .unwrap();
    assert_eq!(result["changed_files"].as_array().unwrap().len(), 1);
    assert!(result["changed_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["name"] == "inner"));
}

#[test]
fn zero_length_boundary_does_not_mark_neighboring_symbol() {
    let dir = fixture();
    write(&dir, "lib.rs", "pub fn compute() -> i32 {\n    1\n}\nfn inserted() {}\npub fn caller() -> i32 {\n    compute()\n}\n");
    let result = run(&dir, "HEAD", true);
    let changed = result["changed_symbols"].as_array().unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0]["name"], "inserted");
    assert_eq!(changed[0]["change"], "added");
}

#[test]
fn exclusions_and_parse_errors_are_reported_without_hiding_changes() {
    let dir = fixture();
    write(&dir, "generated.rs", "fn generated() {}\n");
    write(&dir, "node_modules/vendor.rs", "fn vendor() {}\n");
    commit(&dir);
    write(&dir, "generated.rs", "fn generated_new() {}\n");
    write(&dir, "node_modules/vendor.rs", "fn vendor_new() {}\n");
    write(&dir, "broken.rs", "fn broken() { let = ; }\n");
    let mut meta = crate::index::format::IndexMeta::new(dir.path());
    meta.effective_excludes = vec!["generated.rs".into()];
    let index_dir = crate::index::format::index_dir(dir.path()).unwrap();
    std::fs::create_dir_all(&index_dir).unwrap();
    crate::index::format::save_meta(&meta, &index_dir.join("meta.json")).unwrap();
    let result = run(&dir, "HEAD", true);
    let changed = result["changed_symbols"].as_array().unwrap();
    assert!(!changed
        .iter()
        .any(|s| s["name"] == "generated_new" || s["name"] == "vendor_new"));
    assert!(result["changed_files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["file"] == "broken.rs"));
    assert!(result["omissions"]["target"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["file"] == "broken.rs"));
    assert!(result["effective_excludes"]
        .as_array()
        .unwrap()
        .contains(&json!("generated.rs")));
}

#[test]
fn empty_revision_impact_matches_analyze_impact_evidence_shape() {
    let dir = fixture();
    write(&dir, "NOTES.md", "# Notes\n");
    commit(&dir);
    // A revision whose only change is unmapped yields no seeds, so both revision
    // impacts take the empty branch.
    let result = run(&dir, "HEAD~1", false);
    for key in ["base_impact", "target_impact"] {
        let impact = &result[key];
        assert!(
            impact["impact_symbols"].as_array().unwrap().is_empty(),
            "{key} should have no impacted symbols"
        );
        assert_eq!(impact["total_evidence_count"], json!(0), "{key}");
        assert_eq!(impact["omitted_evidence_count"], json!(0), "{key}");
        assert_eq!(impact["evidence_truncated"], json!(false), "{key}");
        assert_eq!(
            impact["edge_provenance_summary"]["direct_calls"],
            json!(0),
            "{key}"
        );
        assert_eq!(
            impact["edge_provenance_summary"]["direct_references"],
            json!(0),
            "{key}"
        );
        assert_eq!(
            impact["edge_provenance_summary"]["dominant_signal"],
            json!("calls"),
            "{key}"
        );
    }
}

#[test]
fn bounded_results_report_omissions_and_label_uncertain_references() {
    let dir = fixture();
    write(&dir, "lib.rs", "pub fn compute() -> i32 {\n    1\n}\nfn indirect() { let callback = compute; }\nfn caller_one() { compute(); }\nfn caller_two() { compute(); }\n");
    commit(&dir);
    write(&dir, "lib.rs", "pub fn compute() -> i32 {\n    2\n}\nfn indirect() { let callback = compute; }\nfn caller_one() { compute(); }\nfn caller_two() { compute(); }\n");
    let result = run(&dir, "HEAD", true);
    let indirect = result["target_impact"]["impact_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "indirect")
        .unwrap();
    assert!(indirect["support_edges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["certainty"] == "uncertain_reference"));
    let limited = analyze(AnalyzeChangesParams {
        project: dir.path().display().to_string(),
        base_ref: "HEAD".into(),
        include_working_tree: Some(true),
        depth: Some(1),
        limit: Some(1),
    })
    .unwrap();
    assert_eq!(
        limited["target_impact"]["impact_symbols"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        limited["target_impact"]["omitted_impact_symbols"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[test]
fn oversized_file_is_not_reported_as_a_deletion() {
    let dir = fixture();
    write(&dir, "lib.rs", &"x".repeat(MAX_FILE_BYTES + 1));
    let result = run(&dir, "HEAD", true);
    assert!(result["omissions"]["target"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["file"] == "lib.rs"));
    assert_eq!(result["changed_symbols"], json!([]));
}

#[cfg(unix)]
#[test]
fn symlinks_are_not_followed() {
    use std::os::unix::fs::symlink;
    let dir = fixture();
    let external = TempDir::new().unwrap();
    write(&external, "secret.rs", "fn secret() {}\n");
    symlink(
        external.path().join("secret.rs"),
        dir.path().join("link.rs"),
    )
    .unwrap();
    commit(&dir);
    let result = run(&dir, "HEAD~1", false);
    assert!(result["omissions"]["target"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["file"] == "link.rs"));
    assert!(!result.to_string().contains("secret"));
    let result = run(&dir, "HEAD", true);
    assert!(result["omissions"]["target"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["file"] == "link.rs"));
}

#[test]
fn untracked_cpp_in_checkout_does_not_reclassify_historical_headers() {
    // Review finding 4: evidence for a revision must come from that
    // revision's snapshot, not from the working tree.
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-q"]).unwrap();
    write(&dir, "legacy.c", "int legacy(void) { return 1; }\n");
    write(&dir, "shared.h", "struct P { int x; };\n");
    commit(&dir);
    write(&dir, "untracked.cpp", "struct Q { int y; };\n");

    let root = dir.path();
    let excludes = Indexer::build_exclude_set(&[]).unwrap();
    let mut committed = revision_snapshot(root, root, "HEAD").unwrap();
    let mut working = working_snapshot(root).unwrap();
    for (snapshot, language) in [
        (&mut committed, indexer::language::Language::C),
        (&mut working, indexer::language::Language::Cpp),
    ] {
        let index = snapshot_index(root, snapshot, &excludes).unwrap();
        let symbol = index
            .symbols
            .values()
            .find(|s| s.file.ends_with("shared.h") && s.name == "P")
            .unwrap();
        assert_eq!(symbol.language, language);
    }
}

#[test]
fn compilation_database_is_revision_local() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("compile_commands.json"), "[]").unwrap();
    std::fs::write(root.join("main.c"), "#include \"other.h\"").unwrap();
    let mut snapshot = Snapshot::default();
    snapshot
        .insert(
            "main.c".into(),
            b"#include <shared.h>\nvoid caller() { work(); }".to_vec(),
        )
        .unwrap();
    snapshot
        .insert("inc/shared.h".into(), b"inline void work() {}".to_vec())
        .unwrap();
    snapshot
        .insert(
            "compile_commands.json".into(),
            br#"[{"directory": ".", "file": "main.c", "command": "cc -xc++ -Iinc"}]"#.to_vec(),
        )
        .unwrap();
    let index = snapshot_index(root, &mut snapshot, &globset::GlobSet::empty()).unwrap();
    let caller = index.symbols.values().find(|s| s.name == "caller").unwrap();
    let edge = &index.graph.outgoing[&caller.id][0];
    assert_eq!(edge.relation, crate::graph::EdgeRelation::Calls);
    let work = &index.symbols[&edge.symbol_id];
    assert_eq!(work.language, indexer::language::Language::Cpp);
    assert!(work.file.ends_with("inc/shared.h"));
}

#[test]
fn revision_includes_use_snapshot_for_symbol_free_headers() {
    let dir = TempDir::new().unwrap();
    write(&dir, "forward.h", "#include \"different.h\"");
    let mut snapshot = Snapshot::default();
    for (path, text) in [
        (
            "main.c",
            "#include \"forward.h\"\nvoid caller(void) { work(); }",
        ),
        ("forward.h", "#include \"work.h\""),
        ("work.h", "static void work(void) {}"),
    ] {
        snapshot
            .insert(path.into(), text.as_bytes().to_vec())
            .unwrap();
    }
    let excludes = Indexer::build_exclude_set(&[]).unwrap();
    let index = snapshot_index(dir.path(), &mut snapshot, &excludes).unwrap();
    let caller = index.symbols.values().find(|s| s.name == "caller").unwrap();
    let edge = &index.graph.outgoing[&caller.id][0];
    assert_eq!(edge.relation, crate::graph::EdgeRelation::Calls);
    assert_eq!(index.symbols[&edge.symbol_id].name, "work");
}
