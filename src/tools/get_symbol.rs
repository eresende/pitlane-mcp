use serde_json::{json, Value};
use std::path::Path;

use crate::error::ToolError;
use crate::graph::{collect_direct_references, collect_unresolved_calls, read_symbol_source};
use crate::indexer::language::SymbolKind;
use crate::path_policy::resolve_project_path;
use crate::session;
use crate::tools::index_project::load_project_index;
use crate::tools::steering::{attach_steering, build_steering, take_fallback_candidates};

const MAX_REFERENCES: usize = 8;

pub struct GetSymbolParams {
    pub project: String,
    pub symbol_id: String,
    pub include_context: Option<bool>,
    pub signature_only: Option<bool>,
    pub include_references: Option<bool>,
}

pub async fn get_symbol(params: GetSymbolParams) -> anyhow::Result<Value> {
    let index = load_project_index(&params.project)?;
    let canonical_project = resolve_project_path(&params.project)?;
    let canonical_project = canonical_project.to_string_lossy().to_string();

    let sym = index
        .symbols
        .get(&params.symbol_id)
        .ok_or_else(|| ToolError::SymbolNotFound {
            symbol_id: params.symbol_id.clone(),
        })?;

    // signature_only defaults to true for container kinds (struct, class,
    // interface, trait) because agents almost always want the shape, not the
    // full method bodies.  Pass signature_only=false explicitly to override.
    let class_like = matches!(
        sym.kind,
        SymbolKind::Struct | SymbolKind::Class | SymbolKind::Interface | SymbolKind::Trait
    );
    let use_signature_only = params.signature_only.unwrap_or(class_like);
    let full_source_bytes = (sym.byte_end - sym.byte_start) as u64;

    if use_signature_only {
        let returned_bytes = sym.signature.as_deref().unwrap_or("").len() as u64
            + sym.doc.as_deref().unwrap_or("").len() as u64;
        let content = format!(
            "{}\n{}",
            sym.signature.as_deref().unwrap_or(""),
            sym.doc.as_deref().unwrap_or("")
        );

        // For container types, include a compact member list so the model
        // knows what methods/fields exist without escaping to a file read.
        let members: Vec<Value> = if class_like {
            let prefix = format!("{}::", sym.name);
            let mut found: Vec<Value> = index
                .symbols
                .values()
                .filter(|s| {
                    s.file == sym.file
                        && s.id != sym.id
                        && (s.qualified.starts_with(&prefix)
                            || (s.line_start >= sym.line_start && s.line_end <= sym.line_end))
                })
                .map(|s| {
                    json!({
                        "id": s.id,
                        "name": s.name,
                        "kind": s.kind.to_string(),
                        "role": s.role,
                        "signature": s.signature,
                    })
                })
                .collect();
            found.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            found.truncate(15);
            found
        } else {
            Vec::new()
        };

        let observation =
            session::observe_content(Path::new(&canonical_project), "symbol", &sym.id, &content);
        let mut response = json!({
            "id": sym.id,
            "name": sym.name,
            "qualified": sym.qualified,
            "kind": sym.kind.to_string(),
            "role": sym.role,
            "file": sym.file.to_string_lossy().replace('\\', "/"),
            "line_start": sym.line_start,
            "line_end": sym.line_end,
            "signature": sym.signature,
            "doc": sym.doc,
            "content_seen": observation.content_seen,
            "target_seen": observation.target_seen,
            "content_changed": observation.changed_since_last_read,
        });
        if let Some(link) = index.graph.declaration_links.get(&sym.id) {
            response["declaration_link"] = json!(link);
        }
        if !members.is_empty() {
            response["members"] = json!(members);
            response["members_count"] = json!(members.len());
        }
        attach_steering(
            &mut response,
            build_steering(
                if observation.content_seen {
                    0.72
                } else if observation.changed_since_last_read {
                    0.8
                } else {
                    0.84
                },
                if observation.content_seen {
                    "Repeat read. Expand to usages instead.".to_string()
                } else if observation.changed_since_last_read {
                    "Changed since last read.".to_string()
                } else {
                    "Signature returned.".to_string()
                },
                "find_usages",
                json!({ "symbol_id": sym.id }),
                Vec::new(),
            ),
        );
        crate::stats::record_get_symbol(
            &canonical_project,
            true,
            full_source_bytes,
            returned_bytes,
        );
        session::record_symbol(
            Path::new(&canonical_project),
            &sym.id,
            Some(sym.file.as_ref()),
        );
        response["index_revision"] = json!(index.revision);
        return Ok(response);
    }

    let include_context = params.include_context.unwrap_or(false);
    let source_text = read_symbol_source(sym, include_context)?;

    crate::stats::record_get_symbol(
        &canonical_project,
        false,
        full_source_bytes,
        full_source_bytes,
    );

    let include_references = params.include_references.unwrap_or(false);
    let (refs, references_truncated) = if include_references {
        let mut refs: Vec<Value> = collect_direct_references(&index, sym, Some(&source_text))
            .into_iter()
            .map(|reference| {
                json!({
                    "id": reference.id,
                    "name": reference.name,
                    "kind": reference.kind,
                    "resolution": reference.resolution.as_str(),
                    "evidence": reference.evidence,
                    "confidence": reference.confidence,
                })
            })
            .collect();
        let truncated = refs.len() > MAX_REFERENCES;
        refs.truncate(MAX_REFERENCES);
        (refs, truncated)
    } else {
        (Vec::new(), false)
    };
    let unresolved_calls = if include_references {
        collect_unresolved_calls(&index, sym)
    } else {
        Vec::new()
    };
    let observation = session::observe_content(
        Path::new(&canonical_project),
        "symbol",
        &sym.id,
        &source_text,
    );
    let mut response = json!({
        "id": sym.id,
        "name": sym.name,
        "qualified": sym.qualified,
        "kind": sym.kind.to_string(),
        "role": sym.role,
        "file": sym.file.to_string_lossy().replace('\\', "/"),
        "line_start": sym.line_start,
        "line_end": sym.line_end,
        "source": source_text,
        "signature": sym.signature,
    });
    if let Some(link) = index.graph.declaration_links.get(&sym.id) {
        response["declaration_link"] = json!(link);
    }
    if include_references && !refs.is_empty() {
        response["references"] = json!(refs);
        if references_truncated {
            response["references_truncated"] = json!(true);
        }
    }
    if include_references && !unresolved_calls.is_empty() {
        response["unresolved_calls"] = json!(unresolved_calls);
    }
    let content_seen = observation.content_seen;
    let content_changed = observation.changed_since_last_read;
    attach_steering(
        &mut response,
        build_steering(
            if content_seen { 0.76 } else { 0.86 },
            if content_seen {
                "Repeat read. Expand to usages instead.".to_string()
            } else if content_changed {
                "Changed since last read.".to_string()
            } else {
                "Symbol body read.".to_string()
            },
            "find_usages",
            json!({ "symbol_id": sym.id }),
            take_fallback_candidates(&refs),
        ),
    );
    session::record_symbol(
        Path::new(&canonical_project),
        &sym.id,
        Some(sym.file.as_ref()),
    );
    response["index_revision"] = json!(index.revision);

    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::extract_identifiers;
    use crate::index::format::{index_dir, save_index};
    use crate::indexer::{registry, Indexer};
    use tempfile::TempDir;

    /// Index a temp project to disk and return its path string.
    async fn setup_project(dir: &TempDir) -> String {
        let indexer = Indexer::new(registry::build_default_registry());
        let (index, _) = indexer.index_project(dir.path(), &[]).unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let idx_dir = index_dir(&canonical).unwrap();
        std::fs::create_dir_all(&idx_dir).unwrap();
        save_index(&index, &idx_dir.join("index.bin")).unwrap();
        dir.path().to_string_lossy().to_string()
    }

    fn first_symbol_id(project: &str) -> String {
        let index = load_project_index(project).unwrap();
        index.symbols.keys().next().unwrap().clone()
    }

    fn symbol_id_by_name(project: &str, name: &str) -> String {
        let index = load_project_index(project).unwrap();
        index
            .symbols
            .values()
            .find(|symbol| symbol.name == name)
            .map(|symbol| symbol.id.clone())
            .unwrap_or_else(|| panic!("symbol {name} not found"))
    }

    #[tokio::test]
    async fn declaration_links_survive_index_reload_and_symbol_reads() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("api.h"), "int run(int); int external(int);").unwrap();
        std::fs::write(
            dir.path().join("api.c"),
            "int run(int count) { return count; }",
        )
        .unwrap();
        let project = setup_project(&dir).await;
        let index = load_project_index(&project).unwrap();
        let run = index
            .symbols
            .values()
            .find(|s| s.name == "run" && s.file.ends_with("api.h"))
            .unwrap();
        let target = index
            .symbols
            .values()
            .find(|s| s.name == "run" && s.file.ends_with("api.c"))
            .unwrap();
        for signature_only in [false, true] {
            let result = get_symbol(GetSymbolParams {
                project: project.clone(),
                symbol_id: run.id.clone(),
                include_context: None,
                signature_only: Some(signature_only),
                include_references: Some(true),
            })
            .await
            .unwrap();
            assert_eq!(result["declaration_link"]["linked"], target.id);
            if !signature_only {
                assert_eq!(result["references"][0]["id"], target.id);
            }
        }
        let external = get_symbol(GetSymbolParams {
            project: project.clone(),
            symbol_id: symbol_id_by_name(&project, "external"),
            include_context: None,
            signature_only: None,
            include_references: None,
        })
        .await
        .unwrap();
        assert_eq!(external["declaration_link"], "external");
    }

    /// signature_only returns the signature field and no source body.
    #[tokio::test]
    async fn test_signature_only_omits_source() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn hello() {}").unwrap();
        let project = setup_project(&dir).await;
        let symbol_id = first_symbol_id(&project);

        let result = get_symbol(GetSymbolParams {
            project,
            symbol_id,
            include_context: None,
            signature_only: Some(true),
            include_references: None,
        })
        .await
        .unwrap();

        assert!(
            result.get("source").is_none(),
            "source should not be present"
        );
        assert_eq!(result["signature"].as_str().unwrap(), "pub fn hello() {}");
    }

    /// Without signature_only the full source body is returned.
    #[tokio::test]
    async fn test_default_returns_source() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn hello() {}").unwrap();
        let project = setup_project(&dir).await;
        let symbol_id = first_symbol_id(&project);

        let result = get_symbol(GetSymbolParams {
            project,
            symbol_id,
            include_context: None,
            signature_only: None,
            include_references: None,
        })
        .await
        .unwrap();

        assert!(result.get("source").is_some(), "source should be present");
        assert_eq!(result["source"].as_str().unwrap(), "pub fn hello() {}");
    }

    /// Repeating the same symbol read should mark the content as seen.
    #[tokio::test]
    async fn test_repeated_symbol_read_marks_content_seen() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn hello() {}").unwrap();
        let project = setup_project(&dir).await;
        let symbol_id = first_symbol_id(&project);

        let first = get_symbol(GetSymbolParams {
            project: project.clone(),
            symbol_id: symbol_id.clone(),
            include_context: None,
            signature_only: None,
            include_references: None,
        })
        .await
        .unwrap();
        let second = get_symbol(GetSymbolParams {
            project,
            symbol_id,
            include_context: None,
            signature_only: None,
            include_references: None,
        })
        .await
        .unwrap();

        assert!(first["steering"]["why_this_matched"]
            .as_str()
            .unwrap()
            .contains("Symbol body read"));
        assert!(second["steering"]["why_this_matched"]
            .as_str()
            .unwrap()
            .contains("Repeat read"));
    }

    #[tokio::test]
    async fn test_full_symbol_read_marks_changed_content_for_same_target() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, b"pub fn hello() { old(); }\npub fn old() {}").unwrap();
        let project = setup_project(&dir).await;
        let symbol_id = symbol_id_by_name(&project, "hello");

        let first = get_symbol(GetSymbolParams {
            project: project.clone(),
            symbol_id: symbol_id.clone(),
            include_context: None,
            signature_only: Some(false),
            include_references: None,
        })
        .await
        .unwrap();

        std::fs::write(&file, b"pub fn hello() { newer(); }\npub fn newer() {}").unwrap();
        let project = setup_project(&dir).await;
        let second = get_symbol(GetSymbolParams {
            project,
            symbol_id,
            include_context: None,
            signature_only: Some(false),
            include_references: None,
        })
        .await
        .unwrap();

        assert!(first["steering"]["why_this_matched"]
            .as_str()
            .unwrap()
            .contains("Symbol body read"));
        assert!(second["steering"]["why_this_matched"]
            .as_str()
            .unwrap()
            .contains("Changed"));
    }

    /// signature_only captures the doc comment stored in the index.
    #[tokio::test]
    async fn test_signature_only_includes_doc() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            b"/// Greets the world\npub fn hello() {}",
        )
        .unwrap();
        let project = setup_project(&dir).await;
        let symbol_id = first_symbol_id(&project);

        let result = get_symbol(GetSymbolParams {
            project,
            symbol_id,
            include_context: None,
            signature_only: Some(true),
            include_references: None,
        })
        .await
        .unwrap();

        let doc = result["doc"].as_str().unwrap_or("");
        assert!(
            doc.contains("Greets the world"),
            "doc should contain the doc comment, got: {doc:?}"
        );
    }

    /// signature_only succeeds even after the source file is deleted,
    /// confirming it performs no file I/O.
    #[tokio::test]
    async fn test_signature_only_no_file_io() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, b"pub fn transient() {}").unwrap();
        let project = setup_project(&dir).await;
        let symbol_id = first_symbol_id(&project);

        // Remove the source file — signature_only must still work.
        std::fs::remove_file(&file).unwrap();

        let result = get_symbol(GetSymbolParams {
            project,
            symbol_id,
            include_context: None,
            signature_only: Some(true),
            include_references: None,
        })
        .await;

        assert!(result.is_ok(), "signature_only should not read the file");
        assert_eq!(
            result.unwrap()["signature"].as_str().unwrap(),
            "pub fn transient() {}"
        );
    }

    #[tokio::test]
    async fn test_unknown_symbol_id_returns_structured_error() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn hello() {}").unwrap();
        let project = setup_project(&dir).await;

        let err = get_symbol(GetSymbolParams {
            project,
            symbol_id: "nonexistent::symbol#function".to_string(),
            include_context: None,
            signature_only: None,
            include_references: None,
        })
        .await
        .unwrap_err();

        let tool_err = err
            .downcast_ref::<crate::error::ToolError>()
            .expect("error should be a ToolError");

        assert_eq!(tool_err.code(), "SYMBOL_NOT_FOUND");
        assert!(tool_err
            .to_string()
            .contains("nonexistent::symbol#function"));
    }

    /// struct without explicit signature_only defaults to signature-only mode.
    #[tokio::test]
    async fn test_struct_defaults_to_signature_only() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            b"pub struct Foo { pub x: i32, pub y: i32 }",
        )
        .unwrap();
        let project = setup_project(&dir).await;
        let symbol_id = first_symbol_id(&project);

        let result = get_symbol(GetSymbolParams {
            project,
            symbol_id,
            include_context: None,
            signature_only: None,
            include_references: None,
        })
        .await
        .unwrap();

        assert!(
            result.get("source").is_none(),
            "struct should default to signature-only (no source)"
        );
        assert!(result["signature"].as_str().is_some());
    }

    /// passing signature_only=false on a struct overrides the default and returns source.
    #[tokio::test]
    async fn test_struct_signature_only_false_returns_source() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub struct Foo { pub x: i32 }").unwrap();
        let project = setup_project(&dir).await;
        let symbol_id = first_symbol_id(&project);

        let result = get_symbol(GetSymbolParams {
            project,
            symbol_id,
            include_context: None,
            signature_only: Some(false),
            include_references: None,
        })
        .await
        .unwrap();

        assert!(
            result.get("source").is_some(),
            "explicit signature_only=false should return full source"
        );
    }

    /// Full-source response includes a references list.
    #[tokio::test]
    async fn test_full_source_includes_references() {
        let dir = TempDir::new().unwrap();
        // helper() is called inside caller() — should appear in references.
        std::fs::write(
            dir.path().join("lib.rs"),
            b"pub fn helper() {}\npub fn caller() { helper(); }",
        )
        .unwrap();
        let project = setup_project(&dir).await;

        // Find the caller symbol id.
        let index = load_project_index(&project).unwrap();
        let caller_id = index
            .symbols
            .values()
            .find(|s| s.name == "caller")
            .map(|s| s.id.clone())
            .expect("caller symbol must exist");

        let result = get_symbol(GetSymbolParams {
            project,
            symbol_id: caller_id,
            include_context: None,
            signature_only: Some(false),
            include_references: Some(true),
        })
        .await
        .unwrap();

        let refs = result["references"]
            .as_array()
            .expect("references must be an array");
        let ref_names: Vec<&str> = refs.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert!(
            ref_names.contains(&"helper"),
            "helper should appear in references, got: {ref_names:?}"
        );
        assert_eq!(refs[0]["resolution"], "resolved");
    }

    #[tokio::test]
    async fn test_full_source_labels_unresolved_calls() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("caller.py"),
            b"def caller(client):\n    client.send()\n    missing()\n",
        )
        .unwrap();
        let project = setup_project(&dir).await;
        let index = load_project_index(&project).unwrap();
        let caller_id = index
            .symbols
            .values()
            .find(|symbol| symbol.name == "caller")
            .unwrap()
            .id
            .clone();

        let result = get_symbol(GetSymbolParams {
            project,
            symbol_id: caller_id,
            include_context: None,
            signature_only: Some(false),
            include_references: Some(true),
        })
        .await
        .unwrap();

        let unresolved = result["unresolved_calls"].as_array().unwrap();
        assert_eq!(unresolved.len(), 2);
        assert!(unresolved
            .iter()
            .any(|call| { call["name"] == "send" && call["reason"] == "dynamic_receiver" }));
        assert!(unresolved
            .iter()
            .any(|call| { call["name"] == "missing" && call["reason"] == "no_visible_target" }));
    }

    /// Signature-only response does NOT include a references field.
    #[tokio::test]
    async fn test_signature_only_has_no_references() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            b"pub fn helper() {}\npub fn caller() { helper(); }",
        )
        .unwrap();
        let project = setup_project(&dir).await;
        let symbol_id = first_symbol_id(&project);

        let result = get_symbol(GetSymbolParams {
            project,
            symbol_id,
            include_context: None,
            signature_only: Some(true),
            include_references: None,
        })
        .await
        .unwrap();

        assert!(
            result.get("references").is_none(),
            "signature_only response should not include references"
        );
    }

    /// extract_identifiers unit tests.
    #[test]
    fn test_extract_identifiers_basic() {
        let ids = extract_identifiers("let foo = bar(baz);");
        assert!(ids.contains("foo"));
        assert!(ids.contains("bar"));
        assert!(ids.contains("baz"));
    }

    #[test]
    fn test_extract_identifiers_skips_short_tokens() {
        let ids = extract_identifiers("if x > 0 { foo(); }");
        assert!(!ids.contains("if"));
        assert!(!ids.contains("x"));
        assert!(ids.contains("foo"));
    }

    #[test]
    fn test_extract_identifiers_skips_numbers() {
        let ids = extract_identifiers("let x = 123 + foo;");
        assert!(!ids.contains("123"));
        assert!(ids.contains("foo"));
    }
}
