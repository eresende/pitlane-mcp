use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use globset::{Glob, GlobSet, GlobSetBuilder};
use rmcp::model::{ProgressNotificationParam, ProgressToken};
use rmcp::service::Peer;
use rmcp::RoleServer;
use serde_json::{json, Value};
use walkdir::WalkDir;

use tracing::debug;

use crate::embed::EmbedConfig;
use crate::error::ToolError;
use crate::index::format::{
    build_index_meta, index_dir, load_meta, save_index, save_meta, IndexMeta,
};
use crate::index::SymbolIndex;
use crate::indexer::{
    default_exclude_patterns, extra_excluded_dir_names, is_declaration_file,
    is_excluded_dir_name_with_custom, is_supported_extension, load_gitignore_patterns, registry,
    warn_walkdir_error, Indexer, Phase3Progress,
};
use crate::path_policy::{canonical_regular_file, is_regular_file, resolve_project_path};

/// Default cap on the number of eligible source files per walk.
/// Prevents accidental full-filesystem indexing (e.g. `index_project("/")`).
pub const DEFAULT_MAX_FILES: usize = 100_000;

#[derive(Default)]
pub(crate) struct SourceSnapshot {
    pub(crate) file_mtimes: HashMap<String, u64>,
    pub(crate) dir_mtimes: HashMap<String, u64>,
}

pub struct IndexProjectParams {
    pub path: String,
    pub exclude: Option<Vec<String>>,
    pub force: Option<bool>,
    /// Maximum source files to index. Defaults to `DEFAULT_MAX_FILES`.
    /// `Some(0)` is treated the same as omitting the field, matching the MCP schema.
    /// Pass `usize::MAX` to disable.
    pub max_files: Option<usize>,
    /// If present, progress notifications are sent to this peer.
    pub progress_token: Option<ProgressToken>,
    pub peer: Option<Peer<RoleServer>>,
    /// Optional embedding configuration. When `Some`, embeddings are generated
    /// after indexing. Passed programmatically — not part of the MCP tool schema.
    pub embed_config: Option<Arc<EmbedConfig>>,
    /// Optional progress callback for the CLI. Called during file walking/parsing
    /// with `(current, total)` — the first call always has `current=0, total=file_count`.
    /// Only used when no MCP peer is present (i.e. the `pitlane index` CLI command).
    pub on_index_progress: Option<Box<dyn Fn(usize, usize) + Send + Sync>>,
    /// Optional progress callback for Phase 3 (symbol insertion + graph rebuild).
    /// Only used when no MCP peer is present.
    pub on_phase3_progress: Option<Box<dyn Fn(Phase3Progress) + Send + Sync>>,
}

pub async fn index_project(mut params: IndexProjectParams) -> anyhow::Result<Value> {
    let start = Instant::now();
    let canonical = resolve_project_path(&params.path)?;

    debug!(path = %canonical.display(), "index_project: start");

    let force = params.force.unwrap_or(false);
    let mut exclude = params.exclude.take().unwrap_or_default();
    if exclude.is_empty() {
        exclude = default_exclude_patterns();
    }

    // Extend with patterns from the project's .gitignore (if present).
    exclude.extend(load_gitignore_patterns(&canonical));

    let idx_dir = index_dir(&canonical)?;
    let index_path = idx_dir.join("index.bin");
    let meta_path = idx_dir.join("meta.json");

    // The cached path is only valid when the persisted effective exclusions
    // still match what this invocation would compute; otherwise a changed
    // exclude set would silently keep serving symbols that are now excluded.
    let cached_excludes_match = !force
        && index_path.exists()
        && meta_path.exists()
        && load_meta(&meta_path)
            .map(|m| m.effective_excludes)
            .map(|persisted| {
                let mut a = persisted.clone();
                a.sort();
                let mut b = exclude.clone();
                b.sort();
                a == b
            })
            .unwrap_or(false);

    // Check if we can use the up-to-date on-disk index.
    if cached_excludes_match && meta_path.exists() {
        if let Ok(meta) = load_meta(&meta_path) {
            if is_index_up_to_date(&canonical, &meta, &exclude) {
                if let Ok(mut index) = crate::index::format::load_index(&index_path) {
                    meta.restore_compilation(&mut index);
                    let symbol_count = index.symbol_count();
                    let file_count = meta.source_file_count;
                    // Silently build the BM25 index if it is missing — this is the
                    // upgrade path for users who indexed before BM25 was added.
                    let tantivy_dir = idx_dir.join("tantivy");
                    if let Err(e) = crate::index::bm25::ensure(&index.symbols, &tantivy_dir) {
                        tracing::warn!(error = %e, "BM25 ensure failed; search will fall back to exact");
                    }
                    // Populate the in-memory cache so subsequent queries skip disk I/O.
                    let cached_index = crate::cache::insert(canonical.clone(), index);

                    // If embeddings are configured but the store is missing or empty,
                    // kick off background embedding so the cached index gets vectors
                    // without requiring a force re-index.
                    let store_path = idx_dir.join("embeddings.bin");
                    let (embed_status, embed_started_at) = if let Some(cfg) =
                        params.embed_config.clone()
                    {
                        let needs_embed = !store_path.exists() || {
                            crate::embed::store::EmbedStore::load(&store_path)
                                .map(|s| s.vectors.is_empty())
                                .unwrap_or(true)
                        };
                        if needs_embed {
                            let started_at = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            let index_for_embed = Arc::clone(&cached_index);
                            let canonical_for_embed = canonical.clone();
                            tokio::spawn(async move {
                                let result = crate::embed::generate_embeddings(
                                    &index_for_embed,
                                    &cfg,
                                    &store_path,
                                    false,
                                    None,
                                    Some(&canonical_for_embed),
                                )
                                .await;
                                if let Some(err) = result.error {
                                    tracing::error!(error = %err, "embed: background embedding failed (cached path)");
                                } else {
                                    tracing::info!(
                                        stored = result.stored,
                                        elapsed_ms = result.elapsed_ms,
                                        "embed: background embedding complete (cached path)"
                                    );
                                }
                            });
                            ("running", Some(started_at))
                        } else {
                            // Read timestamps from the progress registry if available.
                            let prog = crate::embed::progress::get(&canonical);
                            ("ok", prog.map(|p| p.started_at))
                        }
                    } else {
                        ("disabled", None)
                    };

                    let mut response = json!({
                        "status": "cached",
                        "symbol_count": symbol_count,
                        "file_count": file_count,
                        "index_path": index_path.display().to_string(),
                        "embeddings": embed_status,
                        "elapsed_ms": start.elapsed().as_millis() as u64,
                    });
                    if !meta.compilation_diagnostics.is_empty() {
                        response["compilation_diagnostics"] = json!(meta.compilation_diagnostics);
                    }
                    if let Some(ts) = embed_started_at {
                        response["embeddings_started_at"] = json!(ts);
                    }
                    if let Some(prog) = crate::embed::progress::get(&canonical) {
                        if let Some(finished) = prog.finished_at {
                            response["embeddings_finished_at"] = json!(finished);
                        }
                    }
                    return Ok(response);
                }
            }
        }
    }

    // Create index directory up-front so errors surface before we potentially
    // return "started" to the client.
    std::fs::create_dir_all(&idx_dir)?;

    // Always run synchronously so the caller can immediately use the index
    // after this call returns, regardless of whether a progress token or peer
    // is present.
    do_index_project(params, canonical, exclude, idx_dir, force).await
}

async fn do_index_project(
    mut params: IndexProjectParams,
    canonical: std::path::PathBuf,
    exclude: Vec<String>,
    idx_dir: std::path::PathBuf,
    force: bool,
) -> anyhow::Result<Value> {
    let start = Instant::now();

    let index_path = idx_dir.join("index.bin");
    let meta_path = idx_dir.join("meta.json");
    let max_files = match params.max_files {
        Some(0) | None => DEFAULT_MAX_FILES,
        Some(limit) => limit,
    };
    let progress_token = params.progress_token.clone();
    let peer = params.peer.clone();
    let on_index_progress = params.on_index_progress.take();
    let on_phase3_progress = params.on_phase3_progress.take();

    let parsers = registry::build_default_registry();
    let indexer = Indexer::new(parsers);

    debug!(path = %canonical.display(), "index_project: walking files");

    // Progress notifications bridge: the rayon callback sends (current, total)
    // into a channel; a concurrent async task drains it and sends notifications.
    // This avoids block_in_place (invalid inside tokio::spawn) while keeping
    // notifications live as parsing progresses.
    // Progress notifications are sent when the client supplied a progress token.
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<(usize, usize, String)>(256);

    // Spawn the drainer task before the blocking work starts.
    let drain_handle: Option<tokio::task::JoinHandle<()>> =
        if let (Some(peer), Some(token)) = (peer.clone(), progress_token.clone()) {
            Some(tokio::spawn(async move {
                while let Some((current, total, msg)) = progress_rx.recv().await {
                    tracing::debug!(
                        current,
                        total,
                        "index_project: sending progress notification"
                    );
                    let notif = ProgressNotificationParam::new(token.clone(), current as f64)
                        .with_total(total as f64)
                        .with_message(msg);
                    let _ = peer.notify_progress(notif).await;
                }
                tracing::debug!("index_project: progress drainer finished");
            }))
        } else {
            None
        };

    // Build the progress callback — sends into the channel, never blocks.
    let make_cb = {
        let has_peer = drain_handle.is_some();
        let tx_for_cb = progress_tx.clone(); // clone for the callback; original dropped below
        move || -> Option<Box<dyn Fn(usize, usize) + Send + Sync>> {
            if has_peer {
                let tx = tx_for_cb.clone();
                Some(Box::new(move |current, total| {
                    if current == 0 {
                        tracing::debug!(total, "index_project: discovered files, starting parse");
                    }
                    let msg = if current == 0 {
                        format!("Indexing {total} files…")
                    } else if current == total {
                        format!("Parsed {total} files")
                    } else {
                        format!("Parsing files… {current}/{total}")
                    };
                    // Non-blocking send — drop the tick if the channel is full
                    // rather than stalling the rayon thread.
                    let result = tx.try_send((current, total, msg));
                    tracing::debug!(
                        current,
                        total,
                        sent = result.is_ok(),
                        "index_project: progress tick"
                    );
                }))
            } else {
                // on_index_progress is captured by the outer `move ||` closure
                // and moved into this inner single-use closure.
                Some(Box::new(move |current, total| {
                    if current == 0 {
                        tracing::debug!(total, "index_project: discovered files, starting parse");
                    }
                    if let Some(ref cb) = on_index_progress {
                        cb(current, total);
                    }
                }))
            }
        }
    };

    // Build the Phase 3 progress callback (symbol insertion + graph rebuild).
    let make_phase3_cb = {
        let has_peer = drain_handle.is_some();
        let tx_for_cb = progress_tx.clone();
        move || -> Option<Box<dyn Fn(Phase3Progress) + Send + Sync>> {
            if has_peer {
                let tx = tx_for_cb.clone();
                Some(Box::new(move |progress| {
                    let (current, total, msg) = match progress {
                        Phase3Progress::InsertingSymbols { current, total } => (
                            current,
                            total,
                            format!("Inserting symbols… {current}/{total}"),
                        ),
                        Phase3Progress::RebuildingGraph { total_symbols } => (
                            total_symbols,
                            total_symbols,
                            "Rebuilding graph…".to_string(),
                        ),
                    };
                    let result = tx.try_send((current, total, msg));
                    tracing::debug!(
                        current,
                        total,
                        sent = result.is_ok(),
                        "index_project: phase 3 progress tick"
                    );
                }))
            } else {
                Some(Box::new(move |progress| {
                    if let Some(ref cb) = on_phase3_progress {
                        cb(progress);
                    }
                }))
            }
        }
    };

    let canonical_clone = canonical.clone();
    let exclude_for_indexing = exclude.clone();
    let (mut index, file_count) = tokio::task::spawn_blocking(move || {
        let cb = make_cb();
        let phase3_cb = make_phase3_cb();
        indexer.index_project_with_progress(
            &canonical_clone,
            &exclude_for_indexing,
            max_files,
            cb.as_deref(),
            phase3_cb.as_deref(),
        )
    })
    .await
    .context("Indexing task panicked")??;

    // Explicitly drop the original sender so the drainer sees EOF and exits.
    // The clone inside make_cb was moved into spawn_blocking and is already dropped.
    drop(progress_tx);

    // Wait for the drainer to flush all pending notifications before continuing.
    if let Some(handle) = drain_handle {
        let _ = handle.await;
    }

    debug!(
        file_count,
        symbol_count = index.symbol_count(),
        "index_project: parsing complete"
    );

    let symbol_count = index.symbol_count();

    // Save index to disk, then populate the in-memory cache.
    save_index(&index, &index_path)?;

    let canonical_for_meta = canonical.clone();
    let snapshot = current_source_snapshot(&canonical_for_meta, &exclude)?;
    let mut meta = build_index_meta(&canonical_for_meta, &index);
    meta.file_mtimes = snapshot.file_mtimes;
    meta.dir_mtimes = snapshot.dir_mtimes;
    meta.source_file_count = file_count;
    // Persist the effective exclusions so watcher updates and full resyncs
    // apply the same policy (issue #74).
    meta.effective_excludes = exclude.clone();
    // Fresh indexing is a content change (issue #82): carry over the previous
    // revision AND change log, then record_change assigns the next one. The
    // baseline is recorded as a change whose `added` list is every indexed
    // symbol (capped per RevisionChange).
    if let Ok(prev) = load_meta(&meta_path) {
        meta.revision = prev.revision;
        meta.change_log = prev.change_log;
    }
    let all_ids: Vec<String> = index.symbols.keys().cloned().collect();
    meta.record_change(all_ids, Vec::new(), Vec::new());
    index.revision = meta.revision;
    save_meta(&meta, &meta_path)?;

    // Build the BM25 index. Invalidate any stale cached reader first so the
    // next search opens the freshly written index.
    let tantivy_dir = idx_dir.join("tantivy");
    crate::index::bm25::invalidate(&canonical_for_meta);
    if let Err(e) = crate::index::bm25::build(&index.symbols, &tantivy_dir) {
        tracing::warn!(error = %e, "BM25 index build failed; search will fall back to exact");
    }

    let cached_index = crate::cache::insert(canonical_for_meta.clone(), index);
    // The indexed content may have changed: stale cached investigate answers
    // must not be served for the fresh index.
    crate::session::invalidate_investigate_cache(&canonical_for_meta);

    // Embedding phase (opt-in) — runs in a detached background task so the
    // MCP response returns as soon as the symbol index is ready. Semantic
    // search becomes available once the background task finishes.
    // Progress is reported when the client supplied a progress token.
    let (embed_status, embed_started_at) = if let Some(cfg) = params.embed_config.clone() {
        let store_path = idx_dir.join("embeddings.bin");
        let embed_peer = params.peer.clone();
        let embed_token = params.progress_token.clone();
        let index_for_embed = Arc::clone(&cached_index);

        // Record start timestamp before spawning so it's available in the response.
        let started_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        tokio::spawn(async move {
            let progress_cb: Option<Box<dyn Fn(usize, usize) + Send + Sync>> =
                if let (Some(peer), Some(token)) = (embed_peer, embed_token) {
                    let (embed_tx, mut embed_rx) =
                        tokio::sync::mpsc::channel::<(usize, usize)>(256);
                    tokio::spawn(async move {
                        while let Some((completed, total)) = embed_rx.recv().await {
                            let pct = if total > 0 {
                                (completed as f64 / total as f64 * 100.0).round() as u64
                            } else {
                                0
                            };
                            let msg = format!("Embedding symbols… {completed}/{total} ({pct}%)");
                            let notif =
                                ProgressNotificationParam::new(token.clone(), completed as f64)
                                    .with_total(total as f64)
                                    .with_message(msg);
                            let _ = peer.notify_progress(notif).await;
                        }
                    });
                    Some(Box::new(move |completed, total| {
                        let _ = embed_tx.try_send((completed, total));
                    })
                        as Box<dyn Fn(usize, usize) + Send + Sync>)
                } else {
                    None
                };

            let result = crate::embed::generate_embeddings(
                &index_for_embed,
                &cfg,
                &store_path,
                force,
                progress_cb.as_deref(),
                Some(&canonical),
            )
            .await;

            if let Some(err) = result.error {
                tracing::error!(error = %err, "embed: background embedding failed");
            } else {
                tracing::info!(
                    stored = result.stored,
                    skipped = result.skipped,
                    elapsed_ms = result.elapsed_ms,
                    "embed: background embedding complete"
                );
            }
        });

        ("running", Some(started_at))
    } else {
        ("disabled", None)
    };

    let elapsed = start.elapsed().as_millis() as u64;

    let mut response = json!({
        "status": "indexed",
        "symbol_count": symbol_count,
        "file_count": file_count,
        "index_path": index_path.display().to_string(),
        "elapsed_ms": elapsed,
        "embeddings": embed_status,
    });
    if !meta.compilation_diagnostics.is_empty() {
        response["compilation_diagnostics"] = json!(meta.compilation_diagnostics);
    }
    if let Some(ts) = embed_started_at {
        response["embeddings_started_at"] = json!(ts);
    }
    Ok(response)
}

fn build_exclude_set(patterns: &[String]) -> anyhow::Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(Glob::new(pattern)?);
    }
    Ok(builder.build()?)
}

fn modified_secs(path: &Path) -> anyhow::Result<u64> {
    let meta = std::fs::symlink_metadata(path)?;
    let file_type = meta.file_type();
    if !(file_type.is_file() || file_type.is_dir()) {
        anyhow::bail!(
            "Refusing to stat non-regular source path: {}",
            path.display()
        );
    }
    let modified = meta.modified()?;
    Ok(modified
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64)
}

pub(crate) fn current_source_snapshot(
    project_path: &Path,
    exclude_patterns: &[String],
) -> anyhow::Result<SourceSnapshot> {
    let exclude_set = build_exclude_set(exclude_patterns)?;
    let extra_excluded_dirs = extra_excluded_dir_names();
    let mut snapshot = SourceSnapshot::default();

    for entry in WalkDir::new(project_path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let path = e.path();
            let rel = match path.strip_prefix(project_path) {
                Ok(r) => r,
                Err(_) => return true,
            };
            if rel == Path::new("") {
                return true;
            }

            let rel_str = rel.to_string_lossy();
            if exclude_set.is_match(rel_str.as_ref()) {
                return false;
            }

            if e.file_type().is_dir() {
                if exclude_set.is_match(format!("{}/", rel_str).as_str()) {
                    return false;
                }
                if rel.components().any(|c| {
                    c.as_os_str().to_str().is_some_and(|name| {
                        is_excluded_dir_name_with_custom(name, &extra_excluded_dirs)
                    })
                }) {
                    return false;
                }
            }
            true
        })
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                warn_walkdir_error(project_path, &err, "current_file_mtimes");
                continue;
            }
        };
        let path = entry.path();
        if entry.file_type().is_dir() {
            let secs = match modified_secs(path) {
                Ok(secs) => secs,
                Err(_) => return Ok(SourceSnapshot::default()),
            };
            snapshot.dir_mtimes.insert(path.display().to_string(), secs);
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !is_supported_extension(ext) || is_declaration_file(path) {
            continue;
        }

        let rel = path.strip_prefix(project_path).unwrap_or(path);
        let rel_str = rel.to_string_lossy();
        if exclude_set.is_match(rel_str.as_ref()) || exclude_set.is_match(path) {
            continue;
        }

        let secs = match modified_secs(path) {
            Ok(secs) => secs,
            Err(_) => return Ok(SourceSnapshot::default()),
        };

        snapshot
            .file_mtimes
            .insert(path.display().to_string(), secs);
    }

    Ok(snapshot)
}

#[cfg(test)]
fn current_file_mtimes(
    project_path: &Path,
    exclude_patterns: &[String],
) -> anyhow::Result<HashMap<String, u64>> {
    Ok(current_source_snapshot(project_path, exclude_patterns)?.file_mtimes)
}

pub(crate) fn is_index_up_to_date(
    project_path: &Path,
    meta: &IndexMeta,
    exclude_patterns: &[String],
) -> bool {
    if meta.project_path != project_path.display().to_string() {
        return false;
    }
    if meta.version != crate::index::format::INDEX_SCHEMA_VERSION {
        return false;
    }
    // Indexes built before the header classifier (or under a different one)
    // can hold C symbols for files that now parse as C++. The mtime check
    // cannot see that, so invalidate on the rule version instead.
    if meta.header_classification != crate::indexer::HEADER_CLASSIFICATION_VERSION {
        return false;
    }

    if meta.cpp_identity != crate::indexer::cpp::IDENTITY_VERSION
        && meta.file_mtimes.keys().any(|file| {
            Path::new(file)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| crate::indexer::CPP_EVIDENCE_EXTENSIONS.contains(&ext))
        })
    {
        return false;
    }

    let database = crate::indexer::compile_commands::Database::load(project_path);
    if database.fingerprint_hex() != meta.compilation_fingerprint
        || database.diagnostics != meta.compilation_diagnostics
    {
        return false;
    }

    for (path_str, stored_mtime) in &meta.file_mtimes {
        let path = Path::new(path_str);
        if !is_regular_file(path) {
            return false;
        }
        let secs = match modified_secs(path) {
            Ok(secs) => secs,
            Err(_) => return false,
        };
        if secs != *stored_mtime {
            return false;
        }
    }

    let mut dirs_unchanged = !meta.dir_mtimes.is_empty();
    for (path_str, stored_mtime) in &meta.dir_mtimes {
        let path = Path::new(path_str);
        let secs = match modified_secs(path) {
            Ok(secs) => secs,
            Err(_) => {
                dirs_unchanged = false;
                break;
            }
        };
        if secs != *stored_mtime {
            dirs_unchanged = false;
            break;
        }
    }

    if dirs_unchanged {
        return true;
    }

    match current_source_snapshot(project_path, exclude_patterns) {
        Ok(current) => current.file_mtimes == meta.file_mtimes,
        Err(_) => false,
    }
}

/// Load an index for a project path, returning a shared `Arc`.
///
/// Checks the in-memory cache first. On a miss, deserializes from disk,
/// populates the cache, and returns the new Arc. Subsequent calls for the
/// same project return the cached Arc immediately without any disk I/O.
pub fn load_project_index(project: &str) -> anyhow::Result<Arc<SymbolIndex>> {
    let canonical = resolve_project_path(project)?;

    // Refuse to serve a partial index while background indexing is running.
    if crate::indexing::is_indexing(&canonical) {
        return Err(ToolError::IndexingInProgress {
            project: project.to_string(),
        }
        .into());
    }

    // Cache hit — no disk I/O needed.
    if let Some(cached) = crate::cache::get(&canonical) {
        return Ok(cached);
    }

    // Cache miss — load from disk and populate the cache.
    let idx_dir = index_dir(&canonical)?;
    let index_path = idx_dir.join("index.bin");

    if !index_path.exists() {
        return Err(ToolError::ProjectNotIndexed {
            project: project.to_string(),
        }
        .into());
    }

    let meta = crate::index::format::load_meta(&idx_dir.join("meta.json")).ok();
    if meta
        .as_ref()
        .is_some_and(|meta| meta.version != crate::index::format::INDEX_SCHEMA_VERSION)
    {
        return Err(ToolError::ProjectNotIndexed {
            project: project.to_string(),
        }
        .into());
    }
    let mut index = crate::index::format::load_index(&index_path)?;
    // Surface the persisted revision (issue #82); default 0 for pre-revision indexes.
    if let Some(meta) = meta {
        index.revision = meta.revision;
        meta.restore_compilation(&mut index);
    }
    let before = index.symbol_count();
    index.symbols.retain(|_, sym| {
        let Ok(Some(canonical_file)) = canonical_regular_file(sym.file.as_ref()) else {
            return false;
        };
        if !canonical_file.starts_with(&canonical) {
            return false;
        }
        sym.file = Arc::new(canonical_file);
        true
    });
    if index.symbol_count() != before {
        tracing::warn!(
            before,
            after = index.symbol_count(),
            "dropped unsafe or stale symbols while loading index"
        );
        index.rebuild_secondary_indexes();
        index.graph = crate::graph::NavigationGraph::default();
    }
    Ok(crate::cache::insert(canonical, index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::EmbedConfig;
    use crate::index::format::{index_dir, save_index};
    use crate::indexer::language::{make_symbol_id, Language, Symbol, SymbolKind};
    use crate::indexer::{registry, Indexer};
    use crate::path_policy::set_test_allowed_roots;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn old_cpp_identity_invalidates_only_projects_with_cpp_evidence() {
        for (extension, stale) in [
            ("cpp", true),
            ("hpp", true),
            ("cu", true),
            ("c", false),
            ("rs", false),
        ] {
            let dir = TempDir::new().unwrap();
            std::fs::write(dir.path().join("api.h"), "void f();").unwrap();
            std::fs::write(dir.path().join(format!("main.{extension}")), "").unwrap();
            let mut meta = IndexMeta::new(dir.path());
            meta.file_mtimes = current_file_mtimes(dir.path(), &[]).unwrap();
            assert!(is_index_up_to_date(dir.path(), &meta, &[]));

            let mut old = serde_json::to_value(&meta).unwrap();
            old.as_object_mut().unwrap().remove("cpp_identity");
            let old = serde_json::from_value(old).unwrap();
            assert_eq!(is_index_up_to_date(dir.path(), &old, &[]), !stale);
        }
    }

    /// Helper: index a temp project to disk and return its path string.
    fn setup_project_on_disk(dir: &TempDir) -> String {
        let indexer = Indexer::new(registry::build_default_registry());
        let (index, _) = indexer.index_project(dir.path(), &[]).unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let idx_dir = index_dir(&canonical).unwrap();
        std::fs::create_dir_all(&idx_dir).unwrap();
        save_index(&index, &idx_dir.join("index.bin")).unwrap();
        dir.path().to_string_lossy().to_string()
    }

    #[cfg(unix)]
    struct RestrictedDir {
        path: std::path::PathBuf,
        original_mode: u32,
    }

    #[cfg(unix)]
    impl RestrictedDir {
        fn new(root: &TempDir, name: &str) -> Self {
            let path = root.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("hidden.rs"), b"fn hidden() {}\n").unwrap();
            let metadata = std::fs::metadata(&path).unwrap();
            let original_mode = metadata.permissions().mode();
            let mut permissions = metadata.permissions();
            permissions.set_mode(0o0);
            std::fs::set_permissions(&path, permissions).unwrap();
            Self {
                path,
                original_mode,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for RestrictedDir {
        fn drop(&mut self) {
            if let Ok(metadata) = std::fs::metadata(&self.path) {
                let mut permissions = metadata.permissions();
                permissions.set_mode(self.original_mode);
                let _ = std::fs::set_permissions(&self.path, permissions);
            }
        }
    }

    #[test]
    fn test_load_project_index_cache_miss_then_hit() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn foo() {}").unwrap();
        let project = setup_project_on_disk(&dir);
        let canonical = dir.path().canonicalize().unwrap();

        // Ensure no stale entry from a previous run.
        crate::cache::invalidate(&canonical);

        // First call: cache miss — loads from disk.
        let arc1 = load_project_index(&project).unwrap();
        assert!(arc1.symbol_count() > 0, "index should have symbols");

        // Delete the on-disk index. A second call must still succeed via cache.
        let idx_dir = index_dir(&canonical).unwrap();
        std::fs::remove_file(idx_dir.join("index.bin")).unwrap();

        // Second call: cache hit — no disk I/O.
        let arc2 = load_project_index(&project).unwrap();
        assert_eq!(arc1.symbol_count(), arc2.symbol_count());

        // Both calls return the same Arc allocation.
        assert!(
            Arc::ptr_eq(&arc1, &arc2),
            "cache hit must return the same Arc"
        );

        // Clean up.
        crate::cache::invalidate(&canonical);
    }

    #[test]
    fn test_load_project_index_not_indexed_returns_structured_error() {
        let dir = TempDir::new().unwrap();
        // No index written — load must fail with PROJECT_NOT_INDEXED.
        let project = dir.path().to_string_lossy().to_string();
        let canonical = dir.path().canonicalize().unwrap();
        crate::cache::invalidate(&canonical);

        let err = load_project_index(&project).unwrap_err();
        let tool_err = err
            .downcast_ref::<crate::error::ToolError>()
            .expect("error should be a ToolError");

        assert_eq!(tool_err.code(), "PROJECT_NOT_INDEXED");
        assert!(tool_err.to_string().contains(project.as_str()));
        assert_eq!(tool_err.hint(), "Call ensure_project_ready first.");
    }

    #[cfg(unix)]
    #[test]
    fn test_current_file_mtimes_skips_walkdir_permission_denied_entries() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn visible() {}\n").unwrap();
        let _restricted = RestrictedDir::new(&dir, "blocked");

        let mtimes = current_file_mtimes(dir.path(), &[]).unwrap();

        assert!(mtimes.keys().any(|path| path.ends_with("lib.rs")));
        assert_eq!(mtimes.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_load_project_index_drops_symlink_backed_symbols() {
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let outside_file = outside.path().join("secret.rs");
        std::fs::write(&outside_file, b"fn outside_secret() {}\n").unwrap();
        let link = project.path().join("linked_secret.rs");
        symlink(&outside_file, &link).unwrap();

        let canonical = project.path().canonicalize().unwrap();
        let mut index = SymbolIndex::new();
        let rel = Path::new("linked_secret.rs");
        let id = make_symbol_id(rel, "outside_secret", &SymbolKind::Function);
        index.insert(Symbol {
            role: crate::indexer::language::SymbolRole::Unknown,
            id: id.clone(),
            name: "outside_secret".to_string(),
            qualified: "outside_secret".to_string(),
            kind: SymbolKind::Function,
            language: Language::Rust,
            file: Arc::new(link),
            byte_start: 0,
            byte_end: 22,
            line_start: 1,
            line_end: 1,
            signature: Some("fn outside_secret()".to_string()),
            doc: None,
        });

        let idx_dir = index_dir(&canonical).unwrap();
        std::fs::create_dir_all(&idx_dir).unwrap();
        save_index(&index, &idx_dir.join("index.bin")).unwrap();
        crate::cache::invalidate(&canonical);

        let loaded = load_project_index(project.path().to_string_lossy().as_ref()).unwrap();

        assert!(!loaded.symbols.contains_key(&id));
        assert_eq!(loaded.symbol_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_load_project_index_keeps_symbols_under_symlinked_parent() {
        use std::os::unix::fs::symlink;

        let real_parent = TempDir::new().unwrap();
        let real_project = real_parent.path().join("project");
        std::fs::create_dir(&real_project).unwrap();
        std::fs::write(real_project.join("lib.rs"), b"fn inside() {}\n").unwrap();

        let alias_parent = TempDir::new().unwrap();
        let alias_root = alias_parent.path().join("alias_parent");
        symlink(real_parent.path(), &alias_root).unwrap();
        let alias_project = alias_root.join("project");

        let indexer = Indexer::new(registry::build_default_registry());
        let (index, _) = indexer.index_project(&alias_project, &[]).unwrap();
        let canonical = alias_project.canonicalize().unwrap();
        let idx_dir = index_dir(&canonical).unwrap();
        std::fs::create_dir_all(&idx_dir).unwrap();
        save_index(&index, &idx_dir.join("index.bin")).unwrap();
        crate::cache::invalidate(&canonical);

        let loaded = load_project_index(alias_project.to_string_lossy().as_ref()).unwrap();

        assert_eq!(loaded.symbol_count(), 1);
        assert!(loaded
            .symbols
            .values()
            .all(|sym| sym.file.starts_with(&canonical)));
    }

    #[test]
    fn test_load_project_index_rejects_project_outside_allowed_roots() {
        let allowed = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        set_test_allowed_roots(Some(allowed.path().as_os_str().to_os_string()));

        let err = load_project_index(outside.path().to_string_lossy().as_ref()).unwrap_err();
        let tool_err = err
            .downcast_ref::<crate::error::ToolError>()
            .expect("error should be a ToolError");
        assert!(matches!(
            tool_err,
            crate::error::ToolError::AccessDenied { .. }
        ));

        set_test_allowed_roots(None);
    }

    #[tokio::test]
    async fn test_index_project_default_max_files_enforced() {
        // Verify that max_files: None uses DEFAULT_MAX_FILES (not usize::MAX).
        // We create DEFAULT_MAX_FILES + 1 stub files and expect FILE_LIMIT_EXCEEDED.
        let dir = TempDir::new().unwrap();
        for i in 0..=DEFAULT_MAX_FILES {
            std::fs::write(dir.path().join(format!("f{i}.rs")), b"fn f() {}").unwrap();
        }

        let params = IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: None,
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        };
        let err = index_project(params).await.unwrap_err();
        let tool_err = err
            .downcast_ref::<crate::error::ToolError>()
            .expect("error should be a ToolError");
        assert!(
            matches!(
                tool_err,
                crate::error::ToolError::FileLimitExceeded {
                    limit: DEFAULT_MAX_FILES,
                    ..
                }
            ),
            "expected FileLimitExceeded with limit={DEFAULT_MAX_FILES}, got: {tool_err:?}"
        );
    }

    #[tokio::test]
    async fn test_index_project_zero_max_files_uses_default_limit() {
        let dir = TempDir::new().unwrap();
        for i in 0..=DEFAULT_MAX_FILES {
            std::fs::write(dir.path().join(format!("f{i}.rs")), b"fn f() {}").unwrap();
        }

        let params = IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: None,
            max_files: Some(0),
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        };
        let err = index_project(params).await.unwrap_err();
        let tool_err = err
            .downcast_ref::<crate::error::ToolError>()
            .expect("error should be a ToolError");
        assert!(
            matches!(
                tool_err,
                crate::error::ToolError::FileLimitExceeded {
                    limit: DEFAULT_MAX_FILES,
                    ..
                }
            ),
            "expected FileLimitExceeded with limit={DEFAULT_MAX_FILES}, got: {tool_err:?}"
        );
    }

    #[test]
    fn test_index_project_rejects_project_outside_allowed_roots() {
        let allowed = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        set_test_allowed_roots(Some(allowed.path().as_os_str().to_os_string()));

        let err = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(index_project(IndexProjectParams {
                path: outside.path().to_string_lossy().to_string(),
                exclude: None,
                force: None,
                max_files: None,
                progress_token: None,
                peer: None,
                embed_config: None,
                on_index_progress: None,
                on_phase3_progress: None,
            }))
            .unwrap_err();

        let tool_err = err
            .downcast_ref::<crate::error::ToolError>()
            .expect("error should be a ToolError");
        assert!(matches!(
            tool_err,
            crate::error::ToolError::AccessDenied { .. }
        ));

        set_test_allowed_roots(None);
    }

    #[tokio::test]
    async fn test_index_project_reindexes_when_new_source_file_is_added() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn foo() {}").unwrap();

        let initial = index_project(IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(true),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        })
        .await
        .unwrap();
        assert_eq!(initial["status"], json!("indexed"));
        assert_eq!(initial["file_count"], json!(1));

        std::fs::write(dir.path().join("extra.rs"), b"pub fn bar() {}").unwrap();

        let refreshed = index_project(IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(false),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        })
        .await
        .unwrap();

        assert_eq!(
            refreshed["status"],
            json!("indexed"),
            "adding a new supported file must invalidate the cached index"
        );
        assert_eq!(refreshed["file_count"], json!(2));
    }

    fn clone_params(p: &IndexProjectParams) -> IndexProjectParams {
        IndexProjectParams {
            path: p.path.clone(),
            exclude: p.exclude.clone(),
            force: p.force,
            max_files: p.max_files,
            progress_token: p.progress_token.clone(),
            peer: p.peer.clone(),
            embed_config: p.embed_config.clone(),
            on_index_progress: None,
            on_phase3_progress: None,
        }
    }

    #[tokio::test]
    async fn compilation_database_changes_invalidate_cached_classification() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let header = root.join("shared.h");
        let database = root.join("compile_commands.json");
        std::fs::write(&header, "struct Shared { int x; };").unwrap();
        std::fs::write(root.join("lib.rs"), "fn unrelated() {}").unwrap();
        let params = IndexProjectParams {
            path: root.to_string_lossy().to_string(),
            exclude: None,
            force: Some(false),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        };
        let run = || index_project(clone_params(&params));
        let check = |language| {
            let index = load_project_index(&params.path).unwrap();
            assert_eq!(index.symbols[&index.by_file[&header][0]].language, language);
            assert!(index
                .symbols
                .values()
                .any(|s| s.name == "unrelated" && s.language == Language::Rust));
        };
        assert_eq!(run().await.unwrap()["status"], "indexed");
        check(Language::C);
        std::fs::write(
            &database,
            json!([
                {"directory": ".", "file": "shared.h", "command": "cc @flags"},
                {"directory": ".", "file": "shared.h", "command": "cc -xc++"},
                {"directory": ".", "file": "shared.h", "command": "cc -xc"},
                {"directory": ".", "file": "lib.rs", "command": "cc -xc"}
            ])
            .to_string(),
        )
        .unwrap();
        for status in ["indexed", "cached"] {
            let result = run().await.unwrap();
            assert_eq!(result["status"], status);
            assert!(result["compilation_diagnostics"][0]
                .as_str()
                .unwrap()
                .contains("entry 1"));
            check(Language::Cpp);
        }
        let index = load_project_index(&params.path).unwrap();
        assert_eq!(index.effective_extension(&header, "h"), "cpp");
        std::fs::write(&database, "{").unwrap();
        let result = run().await.unwrap();
        assert_eq!(result["status"], "indexed");
        assert!(result["compilation_diagnostics"][0]
            .as_str()
            .unwrap()
            .contains("JSON array"));
        check(Language::C);
        std::fs::remove_file(database).unwrap();
        assert_eq!(run().await.unwrap()["status"], "indexed");
        check(Language::C);
    }

    #[tokio::test]
    async fn test_index_project_cached_path_invalidated_by_changed_excludes() {
        // Issue #74: a changed exclude set must not be served from the cache,
        // otherwise symbols that are now excluded would remain visible.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("vendor")).unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn foo() {}").unwrap();
        std::fs::write(dir.path().join("vendor/dep.rs"), b"pub fn dep_fn() {}").unwrap();

        let base = IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(true),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        };
        let initial = index_project(clone_params(&base)).await.unwrap();
        assert_eq!(initial["file_count"], json!(2));

        // Same content, but a different effective exclusion set.
        let narrowed = IndexProjectParams {
            exclude: Some(vec!["vendor/**".to_string()]),
            force: Some(false),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
            path: base.path.clone(),
        };
        let resp = index_project(narrowed).await.unwrap();
        assert_eq!(
            resp["status"],
            json!("indexed"),
            "changed excludes must invalidate the cached path, resp={resp}"
        );
        assert_eq!(resp["file_count"], json!(1));

        // And restoring the unchanged excludes re-indexes (the narrowed run
        // stopped tracking vendor/dep.rs's mtime, so it correctly counts as
        // new again).
        let restored = index_project(clone_params(&base)).await.unwrap();
        assert_eq!(restored["status"], json!("indexed"));
        assert_eq!(restored["file_count"], json!(2));
    }

    #[tokio::test]
    async fn test_index_project_uses_cached_index_when_supported_file_has_no_symbols() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn foo() {}").unwrap();
        std::fs::write(dir.path().join("comments_only.rs"), b"// no symbols here\n").unwrap();

        let initial = index_project(IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(true),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        })
        .await
        .unwrap();
        assert_eq!(initial["status"], json!("indexed"));
        assert_eq!(
            initial["file_count"],
            json!(2),
            "indexed responses should report the eligible source-file count"
        );

        let cached = index_project(IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(false),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        })
        .await
        .unwrap();

        assert_eq!(
            cached["status"],
            json!("cached"),
            "supported source files without symbols should not force a rebuild"
        );
        assert_eq!(
            cached["file_count"], initial["file_count"],
            "cached responses should preserve the indexed source-file count"
        );
    }

    #[tokio::test]
    async fn test_index_project_ignores_new_file_inside_default_excluded_dir() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn foo() {}").unwrap();

        let initial = index_project(IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(true),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        })
        .await
        .unwrap();
        assert_eq!(initial["status"], json!("indexed"));

        let target_dir = dir.path().join("target");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(target_dir.join("generated.rs"), b"pub fn generated() {}").unwrap();

        let cached = index_project(IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(false),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        })
        .await
        .unwrap();

        assert_eq!(
            cached["status"],
            json!("cached"),
            "adding files only under default excluded directories should not invalidate the index"
        );
        assert_eq!(cached["file_count"], json!(1));
    }

    // ── Task 6.3: embedding response field tests ──────────────────────────────

    /// Requirements 9.3: response includes `"embeddings": "disabled"` when embed_config is None.
    #[tokio::test]
    async fn test_index_project_embeddings_disabled() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn foo() {}").unwrap();

        let params = IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(true),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: None,
            on_index_progress: None,
            on_phase3_progress: None,
        };

        let response = index_project(params).await.unwrap();
        assert_eq!(
            response["embeddings"],
            serde_json::json!("disabled"),
            "expected embeddings=disabled when embed_config is None"
        );
        // count/skipped/ms fields must be absent when disabled
        assert!(
            response.get("embeddings_count").is_none(),
            "embeddings_count should be absent when disabled"
        );
        assert!(
            response.get("embeddings_skipped").is_none(),
            "embeddings_skipped should be absent when disabled"
        );
    }

    /// Requirements 9.1: response includes `"embeddings": "running"` when embed_config is
    /// provided. The background task completes and writes the store to disk.
    #[tokio::test]
    async fn test_index_project_embeddings_ok() {
        use httpmock::prelude::*;

        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            b"pub fn foo() {}\npub fn bar() {}",
        )
        .unwrap();

        // Mock server returns a valid OpenAI-format response with BATCH_SIZE items.
        let embedding: Vec<f32> = vec![1.0_f32, 0.0_f32, 0.0_f32];
        let data_items: Vec<serde_json::Value> = (0..crate::embed::client::BATCH_SIZE)
            .map(|_| serde_json::json!({ "embedding": embedding }))
            .collect();
        let response_body = serde_json::json!({ "data": data_items }).to_string();

        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST);
            then.status(200)
                .header("content-type", "application/json")
                .body(response_body);
        });

        let embed_config = Some(Arc::new(EmbedConfig {
            url: server.url("/"),
            model: "test".to_string(),
            headers: reqwest::header::HeaderMap::new(),
        }));

        let params = IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(true),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config,
            on_index_progress: None,
            on_phase3_progress: None,
        };

        let response = index_project(params).await.unwrap();
        assert_eq!(
            response["embeddings"],
            serde_json::json!("running"),
            "expected embeddings=running (background); response={response}"
        );

        // Let the background task finish, then verify the store on disk.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let canonical = dir.path().canonicalize().unwrap();
        let idx_dir = crate::index::format::index_dir(&canonical).unwrap();
        let store = crate::embed::store::EmbedStore::load(&idx_dir.join("embeddings.bin")).unwrap();
        assert!(
            !store.vectors.is_empty(),
            "background task should have written embeddings"
        );
    }

    /// Requirements 9.2: when the mock server returns HTTP 500, the background task
    /// still runs (response says "running") but the store ends up empty.
    #[tokio::test]
    async fn test_index_project_embeddings_partial() {
        use httpmock::prelude::*;

        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            b"pub fn foo() {}\npub fn bar() {}",
        )
        .unwrap();

        // Mock server always returns HTTP 500 → all symbols skipped.
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST);
            then.status(500).body("internal server error");
        });

        let embed_config = Some(Arc::new(EmbedConfig {
            url: server.url("/"),
            model: "test".to_string(),
            headers: reqwest::header::HeaderMap::new(),
        }));

        let params = IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(true),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config,
            on_index_progress: None,
            on_phase3_progress: None,
        };

        let response = index_project(params).await.unwrap();
        assert_eq!(
            response["embeddings"],
            serde_json::json!("running"),
            "expected embeddings=running (background); response={response}"
        );

        // Let the background task finish, then verify the store is empty (all skipped).
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let canonical = dir.path().canonicalize().unwrap();
        let idx_dir = crate::index::format::index_dir(&canonical).unwrap();
        let store_path = idx_dir.join("embeddings.bin");
        let store = crate::embed::store::EmbedStore::load(&store_path).unwrap();
        assert!(
            store.vectors.is_empty(),
            "all symbols should have been skipped (server 500)"
        );
    }
}
