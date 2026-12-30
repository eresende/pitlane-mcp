pub mod client;
pub mod document;
pub mod progress;
pub mod store;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};

use crate::index::SymbolIndex;
use crate::indexer::language::{Symbol, SymbolId};

use client::{
    effective_batch_size, effective_max_concurrency, effective_request_delay_ms, EmbedClient,
};
use store::{EmbedStore, EmbedStoreMetadata};

/// Result returned by `generate_embeddings` and `update_embeddings_for_files`.
pub struct EmbedResult {
    pub stored: usize,
    pub skipped: usize,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

pub fn symbol_text(sym: &Symbol) -> String {
    document::build_symbol_document(sym, None)
}

/// Configuration for the embedding endpoint, read from environment variables
/// exactly once at startup.
///
/// Both `PITLANE_EMBED_URL` and `PITLANE_EMBED_MODEL` must be set to non-empty
/// strings for embeddings to be enabled. When either is absent or empty,
/// `from_env()` returns `None` and no embedding-related code paths are executed.
pub struct EmbedConfig {
    pub url: String,
    pub model: String,
    pub headers: HeaderMap,
}

/// Configuration failures contain only a category, never supplied header data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedConfigError {
    InvalidHeadersJson,
    HeaderValueNotString,
    InvalidHeaderName,
    InvalidHeaderValue,
    ConflictingAuthorization,
    InvalidApiKey,
}

impl EmbedConfigError {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidHeadersJson => {
                "PITLANE_EMBED_HEADERS must be a JSON object of string values"
            }
            Self::HeaderValueNotString => "PITLANE_EMBED_HEADERS values must be strings",
            Self::InvalidHeaderName => "PITLANE_EMBED_HEADERS contains an invalid header name",
            Self::InvalidHeaderValue => "PITLANE_EMBED_HEADERS contains an invalid header value",
            Self::ConflictingAuthorization => {
                "PITLANE_EMBED_API_KEY cannot be combined with Authorization in PITLANE_EMBED_HEADERS"
            }
            Self::InvalidApiKey => "PITLANE_EMBED_API_KEY is not a valid header value",
        }
    }
}

impl std::fmt::Display for EmbedConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for EmbedConfigError {}

/// Shared by logs and diagnostics. Unknown errors are redacted too.
pub fn config_error_message(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<EmbedConfigError>()
        .map(|error| error.message())
        .unwrap_or(
            "Invalid embedding configuration; check PITLANE_EMBED_HEADERS and PITLANE_EMBED_API_KEY",
        )
}

fn parse_embed_headers(
    raw_headers: Option<&str>,
    api_key: Option<&str>,
) -> Result<HeaderMap, EmbedConfigError> {
    let mut headers = HeaderMap::new();
    if let Some(raw_headers) = raw_headers.filter(|value| !value.trim().is_empty()) {
        let values: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(raw_headers).map_err(|_| EmbedConfigError::InvalidHeadersJson)?;
        for (name, value) in values {
            let value = value
                .as_str()
                .ok_or(EmbedConfigError::HeaderValueNotString)?;
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| EmbedConfigError::InvalidHeaderName)?;
            let value =
                HeaderValue::from_str(value).map_err(|_| EmbedConfigError::InvalidHeaderValue)?;
            headers.insert(name, value);
        }
    }
    if let Some(api_key) = api_key.filter(|value| !value.is_empty()) {
        if headers.contains_key(AUTHORIZATION) {
            return Err(EmbedConfigError::ConflictingAuthorization);
        }
        let value = HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| EmbedConfigError::InvalidApiKey)?;
        headers.insert(AUTHORIZATION, value);
    }
    Ok(headers)
}

impl EmbedConfig {
    /// Parse embedding configuration and return an error for invalid headers.
    pub fn try_from_env() -> anyhow::Result<Option<Self>> {
        let url = match std::env::var("PITLANE_EMBED_URL") {
            Ok(url) if !url.is_empty() => url,
            _ => return Ok(None),
        };
        let model = match std::env::var("PITLANE_EMBED_MODEL") {
            Ok(model) if !model.is_empty() => model,
            _ => return Ok(None),
        };

        let raw_headers = std::env::var("PITLANE_EMBED_HEADERS").ok();
        let api_key = std::env::var("PITLANE_EMBED_API_KEY").ok();
        let headers = parse_embed_headers(raw_headers.as_deref(), api_key.as_deref())?;

        Ok(Some(Self {
            url,
            model,
            headers,
        }))
    }

    /// Returns `Some(config)` when configured, `None` when embeddings are
    /// disabled. Invalid header configuration is logged and also disables
    /// embeddings for callers that cannot propagate startup errors.
    pub fn from_env() -> Option<Self> {
        match Self::try_from_env() {
            Ok(config) => config,
            Err(err) => {
                let message = config_error_message(&err);
                tracing::error!("invalid embedding configuration: {message}");
                None
            }
        }
    }
}

/// Stable identity for the configured embedding endpoint.
///
/// Header values that look like credentials are represented only by their
/// names, so rotating a token does not rebuild vectors. Non-secret routing
/// headers, such as a tenant identifier, remain part of cache identity.
pub fn endpoint_fingerprint(url: &str, headers: &HeaderMap) -> String {
    let mut identity = format!("url={url}\n");
    let mut header_identity: Vec<String> = headers
        .iter()
        .map(|(name, value)| {
            let name = name.as_str().to_ascii_lowercase();
            let value = if is_credential_header(&name) {
                "<credential>".to_string()
            } else {
                value
                    .to_str()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|_| "<binary>".to_string())
            };
            format!("{name}={value}")
        })
        .collect();
    header_identity.sort();
    identity.push_str(&header_identity.join("\n"));
    blake3::hash(identity.as_bytes()).to_hex().to_string()
}

fn is_credential_header(name: &str) -> bool {
    name == "authorization"
        || name.contains("api-key")
        || name.contains("token")
        || name.contains("secret")
}

/// Generate embeddings for all symbols in `index` and save to `store_path`.
///
/// When `force` is true, clears any existing store before embedding.
/// Symbols already present in the store are skipped (unless `force`).
/// `progress_cb` is called once with `(0, total)`, periodically as batches complete,
/// and once with `(total, total)`. Pass `None` to disable progress reporting.
/// Returns an `EmbedResult` summarising what happened.
pub async fn generate_embeddings(
    index: &SymbolIndex,
    config: &EmbedConfig,
    store_path: &Path,
    force: bool,
    progress_cb: Option<&(dyn Fn(usize, usize) + Send + Sync)>,
    project_path: Option<&PathBuf>,
) -> EmbedResult {
    let start = std::time::Instant::now();

    // 1. Load existing store (or empty if absent/corrupt)
    let mut store = EmbedStore::load(store_path).unwrap_or_default();

    let fingerprint = document::document_fingerprint(&config.model);
    let compatible = EmbedStoreMetadata::load(store_path)
        .ok()
        .flatten()
        .is_some_and(|meta| {
            meta.is_compatible(
                &config.model,
                &fingerprint,
                &endpoint_fingerprint(&config.url, &config.headers),
            )
        });

    // Model, prefix, or document changes must never reuse stale vectors.
    if force || !compatible {
        if !force && !store.vectors.is_empty() {
            tracing::debug!("embed: cache metadata changed; rebuilding all vectors");
        }
        store = EmbedStore::new();
    }

    // 3. Drop vectors and document hashes for symbols that no longer exist.
    let live_ids: HashSet<SymbolId> = index.symbols.keys().cloned().collect();
    store.retain_ids(&live_ids);

    // 4. Build each symbol's document and hash it. A symbol must be re-embedded
    //    when it is new, when its vector is missing, or when its document hash
    //    changed (docs/body edited without renaming the symbol).
    let symbol_docs: Vec<(&Symbol, String, u64)> = index
        .symbols
        .values()
        .map(|sym| {
            let doc = document::build_symbol_document(sym, project_path.map(PathBuf::as_path));
            let hash = document::document_hash(&doc);
            (sym, doc, hash)
        })
        .collect();
    let symbols_to_embed: Vec<(&Symbol, String, u64)> = symbol_docs
        .into_iter()
        .filter(|(sym, _doc, hash)| {
            force || !store.vectors.contains_key(&sym.id) || store.hashes.get(&sym.id) != Some(hash)
        })
        .collect();

    let total = symbols_to_embed.len();
    let mut stored = 0usize;
    let mut skipped = 0usize;

    if let Some(cb) = progress_cb {
        cb(0, total);
    }

    if total > 0 {
        tracing::debug!(total, "embed: starting embedding generation");

        // Record start timestamp in the progress registry.
        if let Some(proj) = project_path {
            progress::start(proj, total);
        }

        let client = Arc::new(EmbedClient::new(Arc::new(EmbedConfig {
            url: config.url.clone(),
            model: config.model.clone(),
            headers: config.headers.clone(),
        })));

        // 5. Chunk into batch slices (size configurable via PITLANE_EMBED_BATCH_SIZE)
        let batch_size = effective_batch_size();
        let chunks: Vec<Vec<(String, String, u64)>> = symbols_to_embed
            .chunks(batch_size)
            .map(|chunk| {
                chunk
                    .iter()
                    .map(|(sym, doc, hash)| (sym.id.clone(), doc.clone(), *hash))
                    .collect()
            })
            .collect();

        // 5. Dispatch concurrently via buffer_unordered, collecting results with
        //    completion counts so progress remains monotonic regardless of response order.
        let request_delay_ms = effective_request_delay_ms();
        let chunk_futures = chunks.into_iter().enumerate().map(|(i, chunk)| {
            let client = Arc::clone(&client);
            async move {
                // Proactive throttle: wait before sending to stay within external rate limits.
                if request_delay_ms > 0 && i > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(request_delay_ms)).await;
                }
                let texts: Vec<String> = chunk.iter().map(|(_, t, _)| t.clone()).collect();
                let ids: Vec<String> = chunk.iter().map(|(id, _, _)| id.clone()).collect();
                let hashes: Vec<u64> = chunk.iter().map(|(_, _, h)| *h).collect();
                let results = client.embed_batch(&texts).await;
                ids.into_iter().zip(results).zip(hashes).collect::<Vec<_>>()
            }
        });

        let mut completed_symbols = 0usize;
        let mut completed_chunks = 0usize;
        let mut stream =
            futures::stream::iter(chunk_futures).buffer_unordered(effective_max_concurrency());

        while let Some(batch) = stream.next().await {
            let batch_size = batch.len();
            for ((id, maybe_vec), hash) in batch {
                match maybe_vec {
                    Some(vec) => {
                        // Check dimension consistency
                        if let Some(existing_dim) = store.dimension() {
                            if vec.len() != existing_dim {
                                tracing::warn!(
                                    "embed: dimension mismatch for symbol {}: got {} expected {}; skipping",
                                    id, vec.len(), existing_dim
                                );
                                skipped += 1;
                                continue;
                            }
                        }
                        store.update(id.clone(), vec);
                        store.hashes.insert(id, hash);
                        stored += 1;
                    }
                    None => {
                        skipped += 1;
                    }
                }
            }
            completed_symbols += batch_size;
            completed_chunks += 1;

            // Update in-memory progress registry so wait_for_embeddings sees live numbers.
            if let Some(proj) = project_path {
                progress::set(proj, stored, total);
            }

            // Log progress every 10 completed batches and always on final completion.
            // Completion order is intentionally unrelated to the original chunk index.
            let is_complete = completed_symbols == total;
            if completed_chunks.is_multiple_of(10) || is_complete {
                let pct = (completed_symbols as f64 * 100.0 / total.max(1) as f64 * 100.0).round()
                    / 100.0;
                tracing::debug!(
                    completed = completed_symbols,
                    total,
                    pct,
                    stored,
                    skipped,
                    "embed: progress"
                );
                if let Some(cb) = progress_cb {
                    cb(completed_symbols, total);
                }
            }
        }
    }

    // 7. Save store once after all batches
    let error = match store.save(store_path).and_then(|_| {
        EmbedStoreMetadata {
            format_version: document::DOCUMENT_FORMAT_VERSION,
            model: config.model.clone(),
            dimension: store.dimension().unwrap_or(0),
            document_fingerprint: fingerprint,
            endpoint_fingerprint: endpoint_fingerprint(&config.url, &config.headers),
        }
        .save(store_path)
    }) {
        Ok(()) => None,
        Err(e) => {
            let msg = format!("failed to write embeddings store: {e}");
            tracing::error!("{msg}");
            Some(msg)
        }
    };

    // Mark progress as complete, recording the finish timestamp.
    if let Some(proj) = project_path {
        progress::finish(proj);
    }

    let elapsed_ms = start.elapsed().as_millis() as u64;

    EmbedResult {
        stored,
        skipped,
        elapsed_ms,
        error,
    }
}

/// Called by the watcher after `reindex_batch`.
///
/// Re-embeds symbols belonging to `changed_files`, removes vectors for
/// symbols that no longer exist (`removed_ids`), and saves the updated store.
/// All errors are non-fatal — failures are logged via `tracing::warn!`.
pub async fn update_embeddings_for_files(
    index: &SymbolIndex,
    changed_files: &HashSet<PathBuf>,
    removed_ids: &[SymbolId],
    config: &EmbedConfig,
    store_path: &Path,
) {
    // 1. Load existing store (empty if absent or corrupt)
    let mut store = EmbedStore::load(store_path).unwrap_or_default();

    let fingerprint = document::document_fingerprint(&config.model);
    let compatible = EmbedStoreMetadata::load(store_path)
        .ok()
        .flatten()
        .is_some_and(|meta| {
            meta.is_compatible(
                &config.model,
                &fingerprint,
                &endpoint_fingerprint(&config.url, &config.headers),
            )
        });
    if !compatible {
        store = EmbedStore::new();
    }

    // 2. Remove vectors for deleted symbols
    let removed_set: HashSet<SymbolId> = removed_ids.iter().cloned().collect();
    store.remove_ids(&removed_set);

    // 3. Collect symbols whose file is in changed_files and whose document
    //    actually changed (new, missing vector, or changed document hash).
    let symbols_to_embed: Vec<(&Symbol, String, u64)> = index
        .symbols
        .values()
        .filter(|sym| !compatible || changed_files.contains(sym.file.as_ref()))
        .filter_map(|sym| {
            let doc = document::build_symbol_document(sym, None);
            let hash = document::document_hash(&doc);
            if !compatible
                || !store.vectors.contains_key(&sym.id)
                || store.hashes.get(&sym.id) != Some(&hash)
            {
                Some((sym, doc, hash))
            } else {
                None
            }
        })
        .collect();

    if !symbols_to_embed.is_empty() {
        let client = Arc::new(EmbedClient::new(Arc::new(EmbedConfig {
            url: config.url.clone(),
            model: config.model.clone(),
            headers: config.headers.clone(),
        })));

        // 4. Chunk into batch slices and dispatch via buffer_unordered
        let chunks: Vec<Vec<(String, String, u64)>> = symbols_to_embed
            .chunks(effective_batch_size())
            .map(|chunk| {
                chunk
                    .iter()
                    .map(|(sym, doc, hash)| (sym.id.clone(), doc.clone(), *hash))
                    .collect()
            })
            .collect();

        let chunk_futures = chunks.into_iter().enumerate().map(|(i, chunk)| {
            let client = Arc::clone(&client);
            async move {
                // Proactive throttle: wait before sending to stay within external rate limits.
                let request_delay_ms = effective_request_delay_ms();
                if request_delay_ms > 0 && i > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(request_delay_ms)).await;
                }
                let texts: Vec<String> = chunk.iter().map(|(_, t, _)| t.clone()).collect();
                let ids: Vec<String> = chunk.iter().map(|(id, _, _)| id.clone()).collect();
                let hashes: Vec<u64> = chunk.iter().map(|(_, _, h)| *h).collect();
                let results = client.embed_batch(&texts).await;
                ids.into_iter().zip(results).zip(hashes).collect::<Vec<_>>()
            }
        });

        type EmbedBatch = ((String, Option<Vec<f32>>), u64);
        let results: Vec<Vec<EmbedBatch>> = futures::stream::iter(chunk_futures)
            .buffer_unordered(effective_max_concurrency())
            .collect()
            .await;

        // 5. Update store: Some → update (vector + hash), None → log warn and skip
        for batch in results {
            for ((id, maybe_vec), hash) in batch {
                match maybe_vec {
                    Some(vec) => {
                        store.hashes.insert(id.clone(), hash);
                        store.update(id, vec);
                    }
                    None => {
                        tracing::warn!("update_embeddings_for_files: failed to embed symbol {id}");
                    }
                }
            }
        }
    }

    // 6. Save updated store; log warn on failure (non-fatal)
    if let Err(e) = store.save(store_path).and_then(|_| {
        EmbedStoreMetadata {
            format_version: document::DOCUMENT_FORMAT_VERSION,
            model: config.model.clone(),
            dimension: store.dimension().unwrap_or(0),
            document_fingerprint: fingerprint,
            endpoint_fingerprint: endpoint_fingerprint(&config.url, &config.headers),
        }
        .save(store_path)
    }) {
        tracing::warn!("update_embeddings_for_files: failed to save store: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::SymbolIndex;
    use crate::indexer::language::{Language, SymbolKind};
    use proptest::option;
    use proptest::prelude::*;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    #[test]
    fn config_errors_preserve_categories_without_supplied_data() {
        let cases = [
            (
                Some("{secret-marker"),
                None,
                EmbedConfigError::InvalidHeadersJson,
            ),
            (
                Some(r#"{"secret-marker":123}"#),
                None,
                EmbedConfigError::HeaderValueNotString,
            ),
            (
                Some(r#"{"secret-marker ":"value"}"#),
                None,
                EmbedConfigError::InvalidHeaderName,
            ),
            (
                Some(r#"{"x-key":"secret-marker\n"}"#),
                None,
                EmbedConfigError::InvalidHeaderValue,
            ),
            (
                Some(r#"{"Authorization":"Bearer secret-marker"}"#),
                Some("secret-marker"),
                EmbedConfigError::ConflictingAuthorization,
            ),
            (
                None,
                Some("secret-marker\n"),
                EmbedConfigError::InvalidApiKey,
            ),
        ];
        for (raw_headers, api_key, expected) in cases {
            let error = parse_embed_headers(raw_headers, api_key).unwrap_err();
            assert_eq!(error, expected);
            let error: anyhow::Error = error.into();
            assert_eq!(error.downcast_ref::<EmbedConfigError>(), Some(&expected));
            assert!(!error.to_string().contains("secret-marker"));
            assert_eq!(config_error_message(&error), expected.message());
        }
        let unknown = anyhow::anyhow!("unexpected secret-marker");
        assert!(!config_error_message(&unknown).contains("secret-marker"));
    }

    #[test]
    fn header_parsing_preserves_valid_and_empty_configuration() {
        let headers =
            parse_embed_headers(Some(r#"{"x-tenant":"engineering"}"#), Some("token")).unwrap();
        assert_eq!(headers["x-tenant"], "engineering");
        assert_eq!(headers[AUTHORIZATION], "Bearer token");
        assert!(parse_embed_headers(Some("  "), Some(""))
            .unwrap()
            .is_empty());
    }

    // ── Task 11.1: End-to-end integration test: index → embed → semantic search ──
    // Requirements: 2.1, 2.3, 5.1, 5.2
    #[tokio::test]
    async fn test_integration_index_embed_semantic_search() {
        use crate::embed::store::EmbedStore;
        use crate::index::format::index_dir;
        use crate::tools::index_project::{index_project, IndexProjectParams};
        use crate::tools::search_symbols::{search_symbols, SearchSymbolsParams};
        use httpmock::prelude::*;
        use tempfile::TempDir;

        // Create a temp project with a Rust source file
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            b"pub fn hello() {}\npub fn world() {}\npub struct Foo {}\n",
        )
        .unwrap();

        // Build a mock server that returns valid OpenAI-format embedding responses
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
            headers: HeaderMap::new(),
        }));

        // Call index_project with embeddings enabled
        let params = IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(true),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: embed_config.clone(),
            on_index_progress: None,
            on_phase3_progress: None,
        };

        let response = index_project(params).await.unwrap();

        // Embeddings run in the background — response says "running".
        assert_eq!(
            response["embeddings"],
            serde_json::json!("running"),
            "expected embeddings=running; response={response}"
        );

        // Let the background task finish.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        // Verify embeddings.bin was written to disk
        let canonical = dir.path().canonicalize().unwrap();
        let idx_dir = index_dir(&canonical).unwrap();
        let store_path = idx_dir.join("embeddings.bin");
        assert!(
            store_path.exists(),
            "embeddings.bin should exist at {store_path:?}"
        );

        // Verify the store is non-empty
        let store = EmbedStore::load(&store_path).unwrap();
        assert!(
            !store.vectors.is_empty(),
            "embeddings store should have vectors"
        );

        // Call search_symbols with mode="semantic"
        let search_params = SearchSymbolsParams {
            project: dir.path().to_string_lossy().to_string(),
            query: "hello".to_string(),
            kind: None,
            language: None,
            file: None,
            limit: Some(10),
            offset: None,
            mode: Some("semantic".to_string()),
            embed_config,
        };

        let search_response = search_symbols(search_params).await.unwrap();

        // Verify ranked results are returned (no error, count >= 0)
        assert!(
            search_response.get("results").is_some(),
            "search response should have 'results' field"
        );
        assert!(
            search_response.get("count").is_some(),
            "search response should have 'count' field"
        );
        let count = search_response["count"].as_u64().unwrap_or(0);
        // Results may be 0 if no symbols matched the store, but no error should occur
        let _ = count;
    }

    // ── Task 11.2: Incremental skip integration test ──────────────────────────
    // Requirements: 2.6
    #[tokio::test]
    async fn test_integration_incremental_skip() {
        use crate::tools::index_project::{index_project, IndexProjectParams};
        use httpmock::prelude::*;
        use tempfile::TempDir;

        // Create a temp project
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            b"pub fn alpha() {}\npub fn beta() {}\n",
        )
        .unwrap();

        // Build a mock server that counts requests
        let embedding: Vec<f32> = vec![1.0_f32, 0.0_f32, 0.0_f32];
        let data_items: Vec<serde_json::Value> = (0..crate::embed::client::BATCH_SIZE)
            .map(|_| serde_json::json!({ "embedding": embedding }))
            .collect();
        let response_body = serde_json::json!({ "data": data_items }).to_string();

        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST);
            then.status(200)
                .header("content-type", "application/json")
                .body(response_body);
        });

        let embed_config = Some(Arc::new(EmbedConfig {
            url: server.url("/"),
            model: "test".to_string(),
            headers: HeaderMap::new(),
        }));

        // First call: force=true — must embed all symbols
        let params1 = IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(true),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: embed_config.clone(),
            on_index_progress: None,
            on_phase3_progress: None,
        };
        let resp1 = index_project(params1).await.unwrap();
        assert_eq!(resp1["embeddings"], serde_json::json!("running"));

        // Let the background task finish so the store is written.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        let hits_after_first = mock.calls();
        assert!(
            hits_after_first > 0,
            "first call should issue HTTP requests"
        );

        // Second call: force=false (default) — all symbols already in store, zero HTTP requests
        let params2 = IndexProjectParams {
            path: dir.path().to_string_lossy().to_string(),
            exclude: None,
            force: Some(false),
            max_files: None,
            progress_token: None,
            peer: None,
            embed_config: embed_config.clone(),
            on_index_progress: None,
            on_phase3_progress: None,
        };
        let resp2 = index_project(params2).await.unwrap();

        // The second call may return "cached" (index up-to-date) or "indexed" with embeddings skipped.
        // Either way, zero new HTTP requests should have been issued.
        let hits_after_second = mock.calls();
        assert_eq!(
            hits_after_second, hits_after_first,
            "second call (no force) should issue zero HTTP requests; \
             hits before={hits_after_first}, hits after={hits_after_second}; \
             resp2={resp2}"
        );
    }

    // ── Task 11.3: Watcher integration test ──────────────────────────────────
    // Requirements: 7.1, 7.2
    //
    // Tests update_embeddings_for_files directly:
    //   - Creates an index with some symbols
    //   - Creates an embeddings store with those symbols
    //   - Calls update_embeddings_for_files with a changed file and some removed IDs
    //   - Asserts the store was updated correctly
    #[tokio::test]
    async fn test_integration_watcher_update_embeddings_for_files() {
        use crate::embed::store::EmbedStore;
        use crate::index::SymbolIndex;
        use crate::indexer::language::{Language, Symbol, SymbolKind};
        use httpmock::prelude::*;
        use std::collections::HashSet;
        use std::path::PathBuf;
        use std::sync::Arc;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("embeddings.bin");

        // Build a SymbolIndex with two symbols in different files
        let file_a = Arc::new(PathBuf::from("/project/a.rs"));
        let file_b = Arc::new(PathBuf::from("/project/b.rs"));

        let sym_a = Symbol {
            role: crate::indexer::language::SymbolRole::Unknown,
            id: "sym_a".to_string(),
            name: "func_a".to_string(),
            qualified: "mod::func_a".to_string(),
            kind: SymbolKind::Function,
            language: Language::Rust,
            file: Arc::clone(&file_a),
            byte_start: 0,
            byte_end: 10,
            line_start: 1,
            line_end: 1,
            signature: None,
            doc: None,
        };
        let sym_b = Symbol {
            role: crate::indexer::language::SymbolRole::Unknown,
            id: "sym_b".to_string(),
            name: "func_b".to_string(),
            qualified: "mod::func_b".to_string(),
            kind: SymbolKind::Function,
            language: Language::Rust,
            file: Arc::clone(&file_b),
            byte_start: 0,
            byte_end: 10,
            line_start: 1,
            line_end: 1,
            signature: None,
            doc: None,
        };

        // Build index: sym_a and sym_b are current; sym_removed is gone (not in index)
        let mut index = SymbolIndex::new();
        index.symbols.insert(sym_a.id.clone(), sym_a.clone());
        index.symbols.insert(sym_b.id.clone(), sym_b.clone());

        // Pre-populate the store with all three symbols (including the removed one)
        let old_vec = vec![0.5_f32, 0.5_f32, 0.0_f32];
        let mut store = EmbedStore::new();
        store.update("sym_a".to_string(), old_vec.clone());
        store.update("sym_b".to_string(), old_vec.clone());
        store.update("sym_removed".to_string(), old_vec.clone());
        store.save(&store_path).unwrap();

        // Mock server returns a new embedding vector for sym_a (file_a changed)
        let new_vec: Vec<f32> = vec![0.0_f32, 1.0_f32, 0.0_f32];
        let data_items: Vec<serde_json::Value> = (0..crate::embed::client::BATCH_SIZE)
            .map(|_| serde_json::json!({ "embedding": new_vec }))
            .collect();
        let response_body = serde_json::json!({ "data": data_items }).to_string();

        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST);
            then.status(200)
                .header("content-type", "application/json")
                .body(response_body);
        });

        let config = EmbedConfig {
            url: server.url("/"),
            model: "test".to_string(),
            headers: HeaderMap::new(),
        };

        // changed_files = {file_a}, removed_ids = ["sym_removed"]
        let mut changed_files: HashSet<PathBuf> = HashSet::new();
        changed_files.insert((*file_a).clone());

        let removed_ids: Vec<String> = vec!["sym_removed".to_string()];

        // Call update_embeddings_for_files
        update_embeddings_for_files(&index, &changed_files, &removed_ids, &config, &store_path)
            .await;

        // Load the updated store and verify
        let updated_store = EmbedStore::load(&store_path).unwrap();

        // sym_removed should be gone (Requirements 7.2)
        assert!(
            !updated_store.vectors.contains_key("sym_removed"),
            "sym_removed should have been removed from the store"
        );

        // sym_a should have been re-embedded with the new vector (Requirements 7.1)
        let sym_a_vec = updated_store
            .vectors
            .get("sym_a")
            .expect("sym_a should still be in the store");
        // The new vector [0, 1, 0] is already unit-normalised, so after normalise() it stays [0, 1, 0]
        assert!(
            (sym_a_vec[1] - 1.0_f32).abs() < 1e-5,
            "sym_a should have been re-embedded with the new vector; got {sym_a_vec:?}"
        );

        // A legacy store without metadata is incompatible with the current
        // document format, so the watcher safely rebuilds every live vector.
        let sym_b_vec = updated_store
            .vectors
            .get("sym_b")
            .expect("sym_b should still be in the store");
        assert!(
            (sym_b_vec[0] - 0.0_f32).abs() < 1e-5 && (sym_b_vec[1] - 1.0_f32).abs() < 1e-5,
            "sym_b should be rebuilt after metadata invalidation; got {sym_b_vec:?}"
        );
    }

    // Feature: ollama-lmstudio-embeddings, Property 1: Symbol_Text contains all present fields
    // Validates: Requirements 2.2
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(200))]
        #[test]
        fn symbol_text_contains_all_present_fields(
            name in "\\PC+",
            qualified in "\\PC+",
            signature in option::of("\\PC+"),
            doc in option::of("\\PC+"),
        ) {
            let sym = crate::indexer::language::Symbol {
                role: crate::indexer::language::SymbolRole::Unknown,
                id: "test-id".to_string(),
                name: name.clone(),
                qualified: qualified.clone(),
                kind: SymbolKind::Function,
                language: Language::Rust,
                file: Arc::new(PathBuf::from("test.rs")),
                byte_start: 0,
                byte_end: 0,
                line_start: 1,
                line_end: 1,
                signature: signature.clone(),
                doc: doc.clone(),
            };

            let result = symbol_text(&sym);

            // name and qualified are always present
            prop_assert!(result.contains(name.as_str()));
            prop_assert!(result.contains(qualified.as_str()));

            // optional fields appear only when Some
            if let Some(ref s) = signature {
                prop_assert!(result.contains(s.as_str()));
            }
            if let Some(ref d) = doc {
                prop_assert!(result.contains(d.as_str()));
            }

            prop_assert!(result.contains("File: test.rs"));
            prop_assert!(result.contains("Type: function"));
        }
    }

    // Serialize all env-var tests to avoid races between parallel test threads.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Helper: run a closure with specific env vars set, restoring state after.
    /// Holds `ENV_LOCK` for the duration so tests don't race on shared env vars.
    fn with_env<F: FnOnce()>(vars: &[(&str, Option<&str>)], f: F) {
        let _guard = ENV_LOCK.lock().unwrap();

        // Save originals
        let saved: Vec<(&str, Option<String>)> = vars
            .iter()
            .map(|(k, _)| (*k, std::env::var(k).ok()))
            .collect();

        // Apply
        for (k, v) in vars {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }

        f();

        // Restore
        for (k, v) in &saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }

    #[test]
    fn returns_none_when_url_absent() {
        with_env(
            &[
                ("PITLANE_EMBED_URL", None),
                ("PITLANE_EMBED_MODEL", Some("nomic-embed-text")),
            ],
            || {
                assert!(EmbedConfig::from_env().is_none());
            },
        );
    }

    #[test]
    fn returns_none_when_model_absent() {
        with_env(
            &[
                (
                    "PITLANE_EMBED_URL",
                    Some("http://localhost:11434/api/embeddings"),
                ),
                ("PITLANE_EMBED_MODEL", None),
            ],
            || {
                assert!(EmbedConfig::from_env().is_none());
            },
        );
    }

    #[test]
    fn returns_none_when_url_empty() {
        with_env(
            &[
                ("PITLANE_EMBED_URL", Some("")),
                ("PITLANE_EMBED_MODEL", Some("nomic-embed-text")),
            ],
            || {
                assert!(EmbedConfig::from_env().is_none());
            },
        );
    }

    #[test]
    fn returns_none_when_model_empty() {
        with_env(
            &[
                (
                    "PITLANE_EMBED_URL",
                    Some("http://localhost:11434/api/embeddings"),
                ),
                ("PITLANE_EMBED_MODEL", Some("")),
            ],
            || {
                assert!(EmbedConfig::from_env().is_none());
            },
        );
    }

    #[test]
    fn returns_some_when_both_set() {
        with_env(
            &[
                (
                    "PITLANE_EMBED_URL",
                    Some("http://localhost:11434/api/embeddings"),
                ),
                ("PITLANE_EMBED_MODEL", Some("nomic-embed-text")),
            ],
            || {
                let cfg = EmbedConfig::from_env().expect("should be Some");
                assert_eq!(cfg.url, "http://localhost:11434/api/embeddings");
                assert_eq!(cfg.model, "nomic-embed-text");
            },
        );
    }

    #[test]
    fn reads_exactly_the_correct_env_vars() {
        // Ensure it reads PITLANE_EMBED_URL / PITLANE_EMBED_MODEL specifically
        with_env(
            &[
                (
                    "PITLANE_EMBED_URL",
                    Some("http://localhost:1234/v1/embeddings"),
                ),
                ("PITLANE_EMBED_MODEL", Some("all-minilm")),
            ],
            || {
                let cfg = EmbedConfig::from_env().expect("should be Some");
                // Values come from the correct vars
                assert_eq!(cfg.url, "http://localhost:1234/v1/embeddings");
                assert_eq!(cfg.model, "all-minilm");
            },
        );
    }

    #[test]
    fn parses_bearer_and_arbitrary_headers() {
        with_env(
            &[
                (
                    "PITLANE_EMBED_URL",
                    Some("https://embed.example/v1/embeddings"),
                ),
                ("PITLANE_EMBED_MODEL", Some("company-code-embedding")),
                ("PITLANE_EMBED_API_KEY", Some("secret-token")),
                (
                    "PITLANE_EMBED_HEADERS",
                    Some(r#"{"x-tenant-id":"engineering","x-region":"us"}"#),
                ),
            ],
            || {
                let config = EmbedConfig::try_from_env()
                    .unwrap()
                    .expect("embedding config should be enabled");
                assert_eq!(config.headers[AUTHORIZATION], "Bearer secret-token");
                assert_eq!(config.headers["x-tenant-id"], "engineering");
                assert_eq!(config.headers["x-region"], "us");
            },
        );
    }

    #[test]
    fn rejects_malformed_headers() {
        with_env(
            &[
                (
                    "PITLANE_EMBED_URL",
                    Some("https://embed.example/v1/embeddings"),
                ),
                ("PITLANE_EMBED_MODEL", Some("company-code-embedding")),
                ("PITLANE_EMBED_API_KEY", None),
                ("PITLANE_EMBED_HEADERS", Some("not-json")),
            ],
            || {
                let error = match EmbedConfig::try_from_env() {
                    Ok(_) => panic!("malformed headers should be rejected"),
                    Err(error) => error,
                };
                assert!(error.to_string().contains("PITLANE_EMBED_HEADERS"));
            },
        );
    }

    #[test]
    fn rejects_duplicate_authorization_configuration() {
        with_env(
            &[
                (
                    "PITLANE_EMBED_URL",
                    Some("https://embed.example/v1/embeddings"),
                ),
                ("PITLANE_EMBED_MODEL", Some("company-code-embedding")),
                ("PITLANE_EMBED_API_KEY", Some("secret-token")),
                (
                    "PITLANE_EMBED_HEADERS",
                    Some(r#"{"Authorization":"Bearer another-token"}"#),
                ),
            ],
            || {
                let error = match EmbedConfig::try_from_env() {
                    Ok(_) => panic!("duplicate authorization should be rejected"),
                    Err(error) => error,
                };
                assert!(error.to_string().contains("cannot be combined"));
            },
        );
    }

    #[test]
    fn endpoint_identity_excludes_credentials_but_includes_routing_headers() {
        let mut first = HeaderMap::new();
        first.insert(AUTHORIZATION, HeaderValue::from_static("Bearer first"));
        first.insert("x-tenant-id", HeaderValue::from_static("engineering"));

        let mut rotated = HeaderMap::new();
        rotated.insert(AUTHORIZATION, HeaderValue::from_static("Bearer rotated"));
        rotated.insert("x-tenant-id", HeaderValue::from_static("engineering"));

        let mut different_tenant = HeaderMap::new();
        different_tenant.insert(AUTHORIZATION, HeaderValue::from_static("Bearer first"));
        different_tenant.insert("x-tenant-id", HeaderValue::from_static("research"));

        assert_eq!(
            endpoint_fingerprint("https://embed.example/v1/embeddings", &first),
            endpoint_fingerprint("https://embed.example/v1/embeddings", &rotated)
        );
        assert_ne!(
            endpoint_fingerprint("https://embed.example/v1/embeddings", &first),
            endpoint_fingerprint("https://embed.example/v1/embeddings", &different_tenant)
        );
    }

    // Feature: ollama-lmstudio-embeddings, Property 3: Batch count equals ceil(N / BATCH_SIZE)
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(50))]
        #[test]
        /// Validates: Requirements 2a.3
        fn prop_batch_count(n in 1usize..=200usize) {
            use httpmock::prelude::*;
            use tempfile::tempdir;

            let batch_size = client::effective_batch_size();

            // Build a fixed OpenAI-format response body with enough embeddings
            // for the current effective batch size.
            let embedding: Vec<f32> = vec![1.0_f32, 0.0_f32, 0.0_f32];
            let data_items: Vec<serde_json::Value> = (0..batch_size)
                .map(|_| serde_json::json!({ "embedding": embedding }))
                .collect();
            let response_body = serde_json::json!({ "data": data_items }).to_string();

            // Start mock server and register a catch-all POST mock.
            let server = MockServer::start();
            let mock = server.mock(|when, then| {
                when.method(POST);
                then.status(200)
                    .header("content-type", "application/json")
                    .body(response_body.clone());
            });

            // Build a SymbolIndex with exactly N symbols.
            let mut index = SymbolIndex::new();
            for i in 0..n {
                let sym = crate::indexer::language::Symbol {
                    role: crate::indexer::language::SymbolRole::Unknown,
                    id: format!("sym-{i}"),
                    name: format!("sym{i}"),
                    qualified: format!("mod::sym{i}"),
                    kind: SymbolKind::Function,
                    language: Language::Rust,
                    file: Arc::new(PathBuf::from("test.rs")),
                    byte_start: 0,
                    byte_end: 0,
                    line_start: 1,
                    line_end: 1,
                    signature: None,
                    doc: None,
                };
                index.symbols.insert(sym.id.clone(), sym);
            }

            let config = EmbedConfig {
                url: server.url("/"),
                model: "test-model".to_string(),
                headers: HeaderMap::new(),
            };

            let dir = tempdir().expect("tempdir");
            let store_path = dir.path().join("embeddings.bin");
            let progress = std::sync::Mutex::new(Vec::new());
            let record_progress = |current, total| {
                progress.lock().unwrap().push((current, total));
            };

            // Run generate_embeddings synchronously via a Tokio runtime.
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            rt.block_on(async {
                generate_embeddings(
                    &index,
                    &config,
                    &store_path,
                    true,
                    Some(&record_progress),
                    None,
                )
                .await;
            });

            let progress = progress.into_inner().unwrap();
            prop_assert_eq!(progress.first(), Some(&(0, n)));
            prop_assert_eq!(progress.last(), Some(&(n, n)));

            // Assert exactly ceil(N / effective batch size) HTTP requests were issued.
            let expected_batches = n.div_ceil(batch_size);
            let actual_hits = mock.calls();
            prop_assert_eq!(
                actual_hits,
                expected_batches,
                "N={}: expected {} batch requests, got {}",
                n,
                expected_batches,
                actual_hits
            );
        }
    }

    // ── Issue #75: regenerate vectors when a symbol's document changes ──

    fn make_symbol(file: std::sync::Arc<PathBuf>, id: &str, name: &str) -> Symbol {
        let len = std::fs::metadata(file.as_ref()).unwrap().len() as usize;
        Symbol {
            role: crate::indexer::language::SymbolRole::Unknown,
            id: id.to_string(),
            name: name.to_string(),
            qualified: name.to_string(),
            kind: SymbolKind::Function,
            language: Language::Rust,
            file,
            byte_start: 0,
            byte_end: len,
            line_start: 1,
            line_end: 1,
            signature: Some(format!("fn {name}()")),
            doc: None,
        }
    }

    async fn embed_index(index: &SymbolIndex, server_url: &str, store_path: &Path) -> EmbedResult {
        let config = EmbedConfig {
            url: server_url.to_string(),
            model: "test".to_string(),
            headers: HeaderMap::new(),
        };
        generate_embeddings(index, &config, store_path, false, None, None).await
    }

    fn mock_embedding_server(server: &httpmock::MockServer) -> httpmock::Mock<'_> {
        use httpmock::prelude::*;
        let embedding: Vec<f32> = vec![1.0_f32, 0.0_f32, 0.0_f32];
        let data_items: Vec<serde_json::Value> = (0..crate::embed::client::BATCH_SIZE)
            .map(|_| serde_json::json!({ "embedding": embedding }))
            .collect();
        server.mock(|when, then| {
            when.method(POST);
            then.status(200)
                .header("content-type", "application/json")
                .body(serde_json::json!({ "data": data_items }).to_string());
        })
    }

    #[tokio::test]
    async fn test_document_change_with_stable_id_is_re_embedded() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("lib.rs");
        std::fs::write(&file_path, b"fn alpha() { old_body(); }").unwrap();

        let server = httpmock::MockServer::start();
        let mock = mock_embedding_server(&server);
        let server_url = server.url("/");
        let store_path = dir.path().join("embeddings.bin");

        // First pass: embed the initial document.
        let mut index = SymbolIndex::new();
        index.insert(make_symbol(
            Arc::new(file_path.clone()),
            "lib.rs::alpha#function",
            "alpha",
        ));
        let first = embed_index(&index, &server_url, &store_path).await;
        assert_eq!(first.error, None);
        assert_eq!(first.stored, 1);

        let store_after_first = EmbedStore::load(&store_path).unwrap();
        let hash_after_first = *store_after_first
            .hashes
            .get("lib.rs::alpha#function")
            .unwrap();
        let hits_after_first = mock.calls();

        // Second pass with NO changes: nothing to do, zero HTTP requests.
        let second = embed_index(&index, &server_url, &store_path).await;
        assert_eq!(second.stored, 0, "unchanged document must not re-embed");
        assert_eq!(mock.calls(), hits_after_first);

        // Third pass: edit the body WITHOUT renaming the symbol. The ID is
        // stable, so the old code skipped it and served a stale vector.
        std::fs::write(&file_path, b"fn alpha() { new_body(); }").unwrap();
        let mut index2 = SymbolIndex::new();
        index2.insert(make_symbol(
            Arc::new(file_path.clone()),
            "lib.rs::alpha#function",
            "alpha",
        ));

        let third = embed_index(&index2, &server_url, &store_path).await;
        assert_eq!(third.error, None);
        assert_eq!(
            third.stored, 1,
            "changed document must be re-embedded even with a stable symbol ID"
        );
        assert!(mock.calls() > hits_after_first);

        let store_after_third = EmbedStore::load(&store_path).unwrap();
        let hash_after_third = *store_after_third
            .hashes
            .get("lib.rs::alpha#function")
            .unwrap();
        assert_ne!(
            hash_after_first, hash_after_third,
            "document hash must reflect the content change"
        );
        assert!(store_after_third
            .vectors
            .contains_key("lib.rs::alpha#function"));
    }

    #[tokio::test]
    async fn test_deleted_symbols_are_pruned_from_store() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("lib.rs");
        std::fs::write(&file_path, b"fn alpha() {}\nfn beta() {}").unwrap();

        let server = httpmock::MockServer::start();
        let _mock = mock_embedding_server(&server);
        let server_url = server.url("/");
        let store_path = dir.path().join("embeddings.bin");

        let mut index = SymbolIndex::new();
        index.insert(make_symbol(
            Arc::new(file_path.clone()),
            "lib.rs::alpha#function",
            "alpha",
        ));
        index.insert(make_symbol(
            Arc::new(file_path.clone()),
            "lib.rs::beta#function",
            "beta",
        ));
        let first = embed_index(&index, &server_url, &store_path).await;
        assert_eq!(first.stored, 2);

        // beta disappears from the project.
        let mut smaller = SymbolIndex::new();
        smaller.insert(make_symbol(
            Arc::new(file_path.clone()),
            "lib.rs::alpha#function",
            "alpha",
        ));
        let second = embed_index(&smaller, &server_url, &store_path).await;
        assert_eq!(second.error, None);

        let store = EmbedStore::load(&store_path).unwrap();
        assert!(store.vectors.contains_key("lib.rs::alpha#function"));
        assert!(!store.vectors.contains_key("lib.rs::beta#function"));
        assert!(!store.hashes.contains_key("lib.rs::beta#function"));
    }
}
