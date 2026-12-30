use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::graph::NavigationGraph;
use crate::index::repo_profile::{build_repo_profile, RepoProfile};
use crate::index::SymbolIndex;
use crate::indexer::language::{Symbol, SymbolId};

/// Current persisted index metadata schema version.
pub const INDEX_SCHEMA_VERSION: u32 = 10;
// Older indexes begin with the symbol count, which can equal the schema version.
const INDEX_MAGIC: [u8; 4] = *b"PLIX";

/// Serializable form of index.
#[derive(Serialize, Deserialize)]
struct IndexOnDisk {
    symbols: HashMap<SymbolId, Symbol>,
    graph: NavigationGraph,
    c_family_files: HashSet<PathBuf>,
    project_root: PathBuf,
    compilation_configurations:
        BTreeMap<std::path::PathBuf, crate::indexer::compile_commands::Configuration>,
}

/// Metadata stored alongside the index
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct IndexMeta {
    pub project_path: String,
    pub version: u32,
    pub indexed_at: String,
    pub file_mtimes: HashMap<String, u64>,
    #[serde(default)]
    pub dir_mtimes: HashMap<String, u64>,
    #[serde(default)]
    pub source_file_count: usize,
    /// Effective exclusion patterns used at indexing time (custom patterns,
    /// defaults, and `.gitignore` entries). The watcher reuses these so
    /// incremental updates and full resyncs apply the same policy as the
    /// initial indexing.
    #[serde(default)]
    pub effective_excludes: Vec<String>,
    /// Monotonic index revision: bumped on every persisted content change
    /// (fresh index, watcher batch flush, full resync). Zero means the index
    /// predates revision tracking; the next write assigns revision 1.
    #[serde(default)]
    pub revision: u64,
    /// Version of the C/C++ header classification rules used when indexing
    /// (see `indexer::HEADER_CLASSIFICATION_VERSION`). A mismatch invalidates
    /// the index: `.h` can produce different symbols under different rules.
    #[serde(default)]
    pub header_classification: u32,
    #[serde(default)]
    pub compilation_fingerprint: Option<String>,
    #[serde(default)]
    pub compilation_diagnostics: Vec<String>,
    #[serde(default)]
    pub compilation_languages: BTreeMap<std::path::PathBuf, bool>,
    /// C++ extraction rules can change independently of the binary schema.
    #[serde(default)]
    pub cpp_identity: u32,
    /// Bounded per-revision change log backing `get_index_changes` (issue #82).
    /// Oldest entries are dropped as new revisions are recorded.
    #[serde(default)]
    pub change_log: Vec<RevisionChange>,
    pub repo_profile: RepoProfile,
}

/// Symbol-level diff recorded for one index revision.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct RevisionChange {
    pub revision: u64,
    /// Symbol IDs present in this revision but not the previous one.
    #[serde(default)]
    pub added: Vec<String>,
    /// Symbol IDs present in the previous revision but not this one.
    #[serde(default)]
    pub removed: Vec<String>,
    /// Symbol IDs present in both revisions whose defining file was reindexed
    /// (content may or may not have changed; the occurrence ID is stable).
    #[serde(default)]
    pub modified: Vec<String>,
    /// True if any list was capped and the entry is not exhaustive.
    #[serde(default)]
    pub truncated: bool,
}

/// Per-list cap for recorded change entries; keeps meta.json bounded for
/// large refactors while preserving the most recent revisions.
const CHANGE_LOG_MAX_REVISIONS: usize = 50;
const CHANGE_LIST_CAP: usize = 200;

impl RevisionChange {
    fn from_diff(added: Vec<String>, removed: Vec<String>, modified: Vec<String>) -> Self {
        let truncated = added.len() > CHANGE_LIST_CAP
            || removed.len() > CHANGE_LIST_CAP
            || modified.len() > CHANGE_LIST_CAP;
        let cap = |mut v: Vec<String>| {
            if v.len() > CHANGE_LIST_CAP {
                v.truncate(CHANGE_LIST_CAP);
            }
            v
        };
        Self {
            revision: 0,
            added: cap(added),
            removed: cap(removed),
            modified: cap(modified),
            truncated,
        }
    }
}

impl IndexMeta {
    /// Assigns `revision = current + 1`, records the symbol diff as the
    /// change-log entry for that revision, and trims the log to its bound.
    pub fn record_change(
        &mut self,
        added: Vec<String>,
        removed: Vec<String>,
        modified: Vec<String>,
    ) {
        self.revision = self.revision.wrapping_add(1);
        let mut change = RevisionChange::from_diff(added, removed, modified);
        change.revision = self.revision;
        self.change_log.push(change);
        if self.change_log.len() > CHANGE_LOG_MAX_REVISIONS {
            let excess = self.change_log.len() - CHANGE_LOG_MAX_REVISIONS;
            self.change_log.drain(0..excess);
        }
    }

    pub(crate) fn record_compilation(&mut self, index: &SymbolIndex) {
        self.compilation_fingerprint
            .clone_from(&index.compilation_fingerprint);
        self.compilation_diagnostics
            .clone_from(&index.compilation_diagnostics);
        self.compilation_languages
            .clone_from(&index.compilation_languages);
    }

    pub(crate) fn restore_compilation(&self, index: &mut SymbolIndex) {
        index
            .compilation_fingerprint
            .clone_from(&self.compilation_fingerprint);
        index
            .compilation_diagnostics
            .clone_from(&self.compilation_diagnostics);
        index
            .compilation_languages
            .clone_from(&self.compilation_languages);
    }

    pub fn new(project_path: &Path) -> Self {
        Self {
            project_path: project_path.display().to_string(),
            version: INDEX_SCHEMA_VERSION,
            indexed_at: chrono_now(),
            file_mtimes: HashMap::new(),
            dir_mtimes: HashMap::new(),
            source_file_count: 0,
            effective_excludes: Vec::new(),
            revision: 0,
            header_classification: crate::indexer::HEADER_CLASSIFICATION_VERSION,
            compilation_fingerprint: None,
            compilation_diagnostics: Vec::new(),
            compilation_languages: BTreeMap::new(),
            cpp_identity: crate::indexer::cpp::IDENTITY_VERSION,
            change_log: Vec::new(),
            repo_profile: RepoProfile::default(),
        }
    }
}

pub fn build_index_meta(project_path: &Path, index: &SymbolIndex) -> IndexMeta {
    let mut meta = IndexMeta::new(project_path);
    meta.repo_profile = build_repo_profile(project_path, index);
    meta.record_compilation(index);
    meta
}

pub fn load_project_meta(project_path: &Path) -> anyhow::Result<IndexMeta> {
    let idx_dir = index_dir(project_path)?;
    let meta_path = idx_dir.join("meta.json");
    load_meta(&meta_path)
}

fn chrono_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Simple ISO-like timestamp
    format!("{}", secs)
}

pub fn save_index(index: &SymbolIndex, index_path: &Path) -> anyhow::Result<()> {
    let on_disk = IndexOnDisk {
        symbols: index.symbols.clone(),
        graph: index.graph.clone(),
        compilation_configurations: index.compilation_configurations.clone(),
        c_family_files: index.c_family_files.clone(),
        project_root: index.project_root.clone(),
    };

    let encoded = bincode::serde::encode_to_vec(
        (INDEX_MAGIC, INDEX_SCHEMA_VERSION, &on_disk),
        bincode::config::standard(),
    )
    .context("Failed to encode index")?;

    // Atomic write: write to temp file then rename
    let tmp_path = index_path.with_extension("bin.tmp");
    std::fs::write(&tmp_path, &encoded)?;
    std::fs::rename(&tmp_path, index_path)?;

    Ok(())
}

pub fn load_index(index_path: &Path) -> anyhow::Result<SymbolIndex> {
    let bytes = std::fs::read(index_path).context("Failed to read index file")?;

    let ((magic, version), offset): (([u8; 4], u32), _) =
        bincode::serde::decode_from_slice(&bytes, bincode::config::standard())?;
    anyhow::ensure!(
        magic == INDEX_MAGIC && version == INDEX_SCHEMA_VERSION,
        "Incompatible index schema. Reindex the project."
    );
    let (on_disk, _): (IndexOnDisk, _) =
        bincode::serde::decode_from_slice(&bytes[offset..], bincode::config::standard())
            .context("Failed to decode index")?;

    let mut index = SymbolIndex {
        symbols: on_disk.symbols,
        graph: on_disk.graph,
        compilation_configurations: on_disk.compilation_configurations,
        c_family_files: on_disk.c_family_files,
        project_root: on_disk.project_root,
        ..Default::default()
    };
    index.rebuild_secondary_indexes();
    if !index.graph.built {
        index.rebuild_navigation_graph();
    }

    Ok(index)
}

pub fn save_meta(meta: &IndexMeta, meta_path: &Path) -> anyhow::Result<()> {
    let json = serde_json::to_string_pretty(meta)?;
    let tmp_path = meta_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, &json)?;
    std::fs::rename(&tmp_path, meta_path)?;
    Ok(())
}

pub fn load_meta(meta_path: &Path) -> anyhow::Result<IndexMeta> {
    let bytes = std::fs::read(meta_path)?;
    let meta: IndexMeta = serde_json::from_slice(&bytes)?;
    Ok(meta)
}

pub fn project_hash(canonical_path: &Path) -> String {
    let path_bytes = canonical_path.to_string_lossy();
    let hash = blake3::hash(path_bytes.as_bytes());
    hash.to_hex().to_string()
}

pub fn index_dir(project_path: &Path) -> anyhow::Result<std::path::PathBuf> {
    let canonical = project_path
        .canonicalize()
        .unwrap_or_else(|_| project_path.to_path_buf());
    let hash = project_hash(&canonical);
    Ok(index_cache_root()?.join(hash))
}

/// Root directory containing per-project index caches.
pub fn index_cache_root() -> anyhow::Result<std::path::PathBuf> {
    Ok(dirs_home()?.join(".pitlane").join("indexes"))
}

/// Per-project knowledge index directory: `<index_dir>/knowledge`.
pub fn knowledge_dir(project_path: &Path) -> anyhow::Result<std::path::PathBuf> {
    Ok(index_dir(project_path)?.join("knowledge"))
}

fn dirs_home() -> anyhow::Result<std::path::PathBuf> {
    std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .or_else(|_| std::env::var("USERPROFILE").map(std::path::PathBuf::from))
        .context("Cannot determine home directory")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeRelation, NavigationEdge};
    use crate::index::SymbolIndex;
    use crate::indexer::language::{make_symbol_id, Language, Symbol, SymbolKind};
    use std::sync::Arc;
    use tempfile::TempDir;

    fn make_test_symbol(name: &str) -> Symbol {
        let path = std::path::PathBuf::from("src/foo.rs");
        let id = make_symbol_id(&path, name, &SymbolKind::Function);
        Symbol {
            role: crate::indexer::language::SymbolRole::Unknown,
            id,
            name: name.to_string(),
            qualified: name.to_string(),
            kind: SymbolKind::Function,
            language: Language::Rust,
            file: Arc::new(path),
            byte_start: 0,
            byte_end: 10,
            line_start: 1,
            line_end: 2,
            signature: Some(format!("fn {name}()")),
            doc: None,
        }
    }

    #[test]
    fn test_save_load_index_roundtrip() {
        let dir = TempDir::new().unwrap();
        let index_path = dir.path().join("index.bin");

        let mut index = SymbolIndex::new();
        let mut sym1 = make_test_symbol("hello");
        sym1.language = Language::Cpp;
        sym1.role = crate::indexer::language::SymbolRole::Declaration;
        let sym2 = make_test_symbol("world");
        let id1 = sym1.id.clone();
        let id2 = sym2.id.clone();
        index.insert(sym1);
        index.insert(sym2);

        save_index(&index, &index_path).unwrap();
        let loaded = load_index(&index_path).unwrap();

        assert_eq!(loaded.symbol_count(), 2);
        assert_eq!(
            loaded.symbols[&id1].role,
            crate::indexer::language::SymbolRole::Declaration
        );
        assert!(loaded.symbols.contains_key(&id2));
    }

    #[test]
    fn rejects_previous_schema_before_decoding_symbols() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("index.bin");
        let bytes = bincode::serde::encode_to_vec(
            (INDEX_MAGIC, INDEX_SCHEMA_VERSION - 1),
            bincode::config::standard(),
        )
        .unwrap();
        std::fs::write(&path, bytes).unwrap();
        let error = load_index(&path).unwrap_err();
        assert!(error.to_string().contains("Reindex"));
    }

    #[test]
    fn test_save_load_index_roundtrip_preserves_graph() {
        let dir = TempDir::new().unwrap();
        let index_path = dir.path().join("index.bin");

        let mut index = SymbolIndex::new();
        let sym1 = make_test_symbol("hello");
        let sym2 = make_test_symbol("world");
        let id1 = sym1.id.clone();
        let id2 = sym2.id.clone();
        index.insert(sym1);
        index.insert(sym2);
        index.graph.built = true;
        index.graph.outgoing.insert(
            id1.clone(),
            vec![NavigationEdge {
                symbol_id: id2.clone(),
                relation: EdgeRelation::Calls,
                evidence: "world();".to_string(),
                confidence: 0.98,
                resolution: crate::graph::EdgeResolution::Resolved,
            }],
        );
        index.graph.incoming.insert(
            id2.clone(),
            vec![NavigationEdge {
                symbol_id: id1.clone(),
                relation: EdgeRelation::Calls,
                evidence: "world();".to_string(),
                confidence: 0.98,
                resolution: crate::graph::EdgeResolution::Resolved,
            }],
        );
        index.graph.unresolved_calls.insert(
            id1.clone(),
            vec![crate::graph::UnresolvedCall {
                name: "dynamic".to_string(),
                receiver: None,
                evidence: "dynamic();".to_string(),
                confidence: 0.65,
                reason: "no_visible_target".to_string(),
            }],
        );

        save_index(&index, &index_path).unwrap();
        let loaded = load_index(&index_path).unwrap();

        assert!(loaded.graph.built);
        assert_eq!(loaded.graph.outgoing[&id1][0].symbol_id, id2);
        assert_eq!(loaded.graph.incoming[&id2][0].symbol_id, id1);
        assert_eq!(loaded.graph.unresolved_calls[&id1][0].name, "dynamic");
    }

    #[test]
    fn test_load_index_rebuilds_secondary_indexes() {
        let dir = TempDir::new().unwrap();
        let index_path = dir.path().join("index.bin");

        let mut index = SymbolIndex::new();
        index.insert(make_test_symbol("foo"));

        save_index(&index, &index_path).unwrap();
        let loaded = load_index(&index_path).unwrap();

        assert_eq!(loaded.file_count(), 1);
        assert_eq!(loaded.by_kind[&SymbolKind::Function].len(), 1);
    }

    #[test]
    fn test_save_load_meta_roundtrip() {
        let dir = TempDir::new().unwrap();
        let meta_path = dir.path().join("meta.json");

        let mut meta = IndexMeta::new(dir.path());
        meta.repo_profile.archetype = crate::index::repo_profile::RepoArchetype::Cli;
        meta.file_mtimes
            .insert("src/foo.rs".to_string(), 1_700_000_000);
        meta.dir_mtimes.insert("src".to_string(), 1_700_000_100);
        meta.source_file_count = 7;

        save_meta(&meta, &meta_path).unwrap();
        let loaded = load_meta(&meta_path).unwrap();

        assert_eq!(loaded.version, INDEX_SCHEMA_VERSION);
        assert_eq!(loaded.file_mtimes["src/foo.rs"], 1_700_000_000);
        assert_eq!(loaded.dir_mtimes["src"], 1_700_000_100);
        assert_eq!(loaded.source_file_count, 7);
    }

    #[test]
    fn test_project_hash_is_deterministic() {
        let path = Path::new("/some/project/path");
        let h1 = project_hash(path);
        let h2 = project_hash(path);
        assert_eq!(h1, h2);
        assert!(!h1.is_empty());
    }

    #[test]
    fn test_project_hash_differs_by_path() {
        let h1 = project_hash(Path::new("/project/alpha"));
        let h2 = project_hash(Path::new("/project/beta"));
        assert_ne!(h1, h2);
    }

    #[test]
    fn test_load_index_missing_file_errors() {
        let dir = TempDir::new().unwrap();
        let result = load_index(&dir.path().join("nonexistent.bin"));
        assert!(result.is_err());
    }
}
