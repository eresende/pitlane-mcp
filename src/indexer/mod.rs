pub mod bash;
pub mod c;
mod c_family;
pub mod compile_commands;
pub mod cpp;
pub mod csharp;
pub mod go;
pub mod java;
pub mod javascript;
pub mod kotlin;
pub mod language;
pub mod lua;
pub mod objc;
pub mod php;
pub mod python;
pub mod registry;
pub mod ruby;
pub mod rust;
pub mod solidity;
pub mod svelte;
pub mod swift;
pub mod typescript;
pub mod zig;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{Glob, GlobSet, GlobSetBuilder};
use rayon::prelude::*;
use tracing::{debug, warn};
use walkdir::WalkDir;

use crate::index::SymbolIndex;
use crate::path_policy::{read_regular_file, regular_file_metadata};
use compile_commands::{Configuration, Database};
use language::LanguageParser;

pub(crate) struct Classification {
    extensions: Vec<String>,
    languages: BTreeMap<PathBuf, bool>,
    configurations: BTreeMap<PathBuf, Configuration>,
    database: Database,
}

impl Classification {
    pub(crate) fn new(database: Database, files: &[PathBuf]) -> Self {
        Self::with_source(database, files, |path| {
            crate::graph::read_file_source(path).ok()
        })
    }

    pub(crate) fn with_source(
        database: Database,
        files: &[PathBuf],
        source: impl Fn(&Path) -> Option<String>,
    ) -> Self {
        let configurations = database.select(files);
        let mut languages = configurations
            .iter()
            .filter_map(|(path, config)| Some((path.clone(), config.is_cpp()?)))
            .collect();
        crate::graph::includes::infer_headers(files, &configurations, &mut languages, source);
        Self {
            extensions: file_extensions(files),
            languages,
            configurations,
            database,
        }
    }

    pub(crate) fn is_cpp(&self, path: &Path, ext: &str) -> Option<bool> {
        self.languages
            .get(path)
            .copied()
            .or_else(|| c_family_is_cpp(ext, &self.extensions))
    }

    pub(crate) fn record(&self, index: &mut SymbolIndex) {
        // An unrelated watcher batch has no C/C++ inputs to reclassify.
        if !self.extensions.is_empty() || self.database.entries.is_empty() {
            index.compilation_languages.clone_from(&self.languages);
            index
                .compilation_configurations
                .clone_from(&self.configurations);
        }
        index.compilation_fingerprint = self.database.fingerprint_hex();
        index
            .compilation_diagnostics
            .clone_from(&self.database.diagnostics);
    }
}

/// Files larger than this are skipped to avoid memory exhaustion and parser hangs.
pub(crate) const MAX_FILE_BYTES: u64 = 1024 * 1024; // 1 MiB
pub const EXCLUDE_DIRS_ENV_VAR: &str = "PITLANE_EXCLUDE_DIRS";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase3Progress {
    InsertingSymbols { current: usize, total: usize },
    RebuildingGraph { total_symbols: usize },
}

pub struct Indexer {
    parsers: Vec<Box<dyn LanguageParser>>,
    /// Map from file extension to parser index
    ext_map: HashMap<String, usize>,
}

impl Indexer {
    pub fn new(parsers: Vec<Box<dyn LanguageParser>>) -> Self {
        let mut ext_map = HashMap::new();
        let mut c_parser_idx = None;
        for (i, parser) in parsers.iter().enumerate() {
            if parser.language() == language::Language::C {
                c_parser_idx = Some(i);
            }
            for ext in parser.extensions() {
                ext_map.insert(ext.to_string(), i);
            }
        }
        // Ambiguous C/C++ headers are registered against the C parser as the
        // historical default. The language for a given project is decided from
        // project evidence at parse time (see `c_family_is_cpp`), so this entry
        // only guarantees the file is eligible at all.
        if let Some(idx) = c_parser_idx {
            for ext in C_FAMILY_HEADER_EXTENSIONS {
                ext_map.entry(ext.to_string()).or_insert(idx);
            }
        }
        Self { parsers, ext_map }
    }

    pub fn build_exclude_set(patterns: &[String]) -> anyhow::Result<GlobSet> {
        let mut builder = GlobSetBuilder::new();
        for pat in patterns {
            builder.add(Glob::new(pat)?);
        }
        Ok(builder.build()?)
    }

    /// Index a full project directory.
    ///
    /// If `on_progress` is provided it is called twice:
    ///   1. After Phase 1 (file collection) with `(0, total_files)` — signals start.
    ///   2. After Phase 2 (parsing) with `(total_files, total_files)` — signals completion.
    pub fn index_project(
        &self,
        root: &Path,
        exclude_patterns: &[String],
    ) -> anyhow::Result<(SymbolIndex, usize)> {
        self.index_project_with_progress(root, exclude_patterns, usize::MAX, None, None)
    }

    /// Like `index_project` but accepts an optional progress callback and a file-count cap.
    ///
    /// `max_files` limits how many eligible source files will be accepted before the walk
    /// aborts with `ToolError::FileLimitExceeded`. The walk stops as soon as `max_files + 1`
    /// eligible files are found, so it never reads the full filesystem for large paths.
    /// Pass `usize::MAX` to disable the cap.
    ///
    /// `on_progress` is called during file walking/parsing with `(current, total_files)`.
    /// `on_phase3_progress` reports symbol insertion and graph rebuild as distinct stages.
    pub fn index_project_with_progress(
        &self,
        root: &Path,
        exclude_patterns: &[String],
        max_files: usize,
        on_progress: Option<&(dyn Fn(usize, usize) + Send + Sync)>,
        on_phase3_progress: Option<&(dyn Fn(Phase3Progress) + Send + Sync)>,
    ) -> anyhow::Result<(SymbolIndex, usize)> {
        let exclude_set = Self::build_exclude_set(exclude_patterns)?;
        let eligible: Vec<_> = eligible_files(root, &exclude_set, |ext| {
            self.ext_map.contains_key(ext) || c_family_is_cpp(ext, [] as [&str; 0]).is_some()
        })
        .take(max_files.saturating_add(1))
        .collect();

        if eligible.len() > max_files {
            return Err(crate::error::ToolError::FileLimitExceeded {
                path: root.display().to_string(),
                limit: max_files,
            }
            .into());
        }

        let classification = Classification::new(Database::load(root), &eligible);
        let total_files = eligible.len();

        // Notify: Phase 1 complete — we now know the total file count.
        if let Some(cb) = on_progress {
            cb(0, total_files);
        }

        // Phase 2 — parse files in parallel.
        // Each parse_file call is CPU-bound and independent: it creates its own
        // tree-sitter Parser and reads a single file. Thread count is capped at
        // min(available_parallelism, 16) to avoid OOM on very large codebases
        // (e.g. LLVM). Stack size is bumped to 64 MiB per thread: tree-sitter
        // recurses deeply into heavily-templated C++ and overflows the default 8 MiB.
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().min(16))
            .unwrap_or(4);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .stack_size(64 * 1024 * 1024)
            .build()
            .unwrap_or_else(|_| rayon::ThreadPoolBuilder::new().build().unwrap());

        // Throttle progress ticks: fire every ~5% of files, minimum every 10 files,
        // but at least once. This keeps notification overhead negligible even for
        // large codebases while still giving visible progress for small ones.
        let tick_interval = ((total_files / 20).max(10)).max(1);
        let completed = std::sync::atomic::AtomicUsize::new(0);

        let parsed: Vec<Vec<language::Symbol>> = pool.install(|| {
            eligible
                .par_iter()
                .filter_map(|path| {
                    let result = self
                        .parse_file_with_classification(path, root, &classification)
                        .ok();
                    if let Some(cb) = on_progress {
                        let prev = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let current = prev + 1;
                        // Fire on every tick_interval boundary **and** always
                        // fire for the very last file so the bar always reaches
                        // total_files (even when total_files is not a multiple).
                        if current.is_multiple_of(tick_interval) || current == total_files {
                            cb(current, total_files);
                        }
                    }
                    result
                })
                .collect()
        });

        // Phase 3 — insert symbols into the index (sequential: SymbolIndex is &mut).
        let mut index = SymbolIndex::new();
        classification.record(&mut index);
        index.project_root = root.to_path_buf();
        index.c_family_files.extend(
            eligible
                .iter()
                .filter(|path| is_c_family_file(path))
                .cloned(),
        );
        let file_count = parsed.len();
        let total_symbols: usize = parsed.iter().map(|v| v.len()).sum();
        let insert_tick_interval = ((total_symbols / 20).max(100)).max(1); // every ~5%, min 100
        let mut inserted = 0usize;
        let mut next_insert_tick = insert_tick_interval;
        if let Some(cb) = on_phase3_progress {
            cb(Phase3Progress::InsertingSymbols {
                current: 0,
                total: total_symbols,
            });
        }
        for symbols in parsed {
            for symbol in symbols {
                index.insert(symbol);
                inserted += 1;
            }
            if let Some(cb) = on_phase3_progress {
                if inserted >= next_insert_tick || inserted == total_symbols {
                    cb(Phase3Progress::InsertingSymbols {
                        current: inserted,
                        total: total_symbols,
                    });
                    while next_insert_tick <= inserted {
                        next_insert_tick = next_insert_tick.saturating_add(insert_tick_interval);
                    }
                }
            }
        }

        // Notify: graph rebuild step.
        if let Some(cb) = on_phase3_progress {
            cb(Phase3Progress::RebuildingGraph { total_symbols });
        }
        index.rebuild_navigation_graph();

        Ok((index, file_count))
    }

    /// Re-index a single file.
    ///
    /// Note: this invalidates the navigation graph (`remove_file` resets it)
    /// but does NOT rebuild it. Use [`Self::reindex_files`] for batched
    /// updates, which rebuilds the graph exactly once after all files.
    pub fn reindex_file(
        &self,
        file_path: &Path,
        root: &Path,
        index: &mut SymbolIndex,
    ) -> anyhow::Result<()> {
        let path = if file_path.is_absolute() {
            file_path.to_owned()
        } else {
            root.join(file_path)
        };
        let database = Database::load(root);
        let files = if database.entries.is_empty() || !is_c_family_file(&path) {
            vec![path.clone()]
        } else {
            let excludes = Self::build_exclude_set(&default_index_exclude_patterns(root))?;
            eligible_files(root, &excludes, |ext| {
                c_family_is_cpp(ext, [] as [&str; 0]).is_some()
            })
            .collect()
        };
        let mut classification = Classification::new(database, &files);
        if path.extension().is_some_and(|ext| ext == "h")
            && classification.database.entries.is_empty()
        {
            classification.extensions = project_extensions(root);
        }
        self.reindex_file_with_classification(&path, root, index, &classification)?;
        index.compilation_languages.remove(&path);
        index.compilation_configurations.remove(&path);
        if path.exists() {
            if let Some(language) = classification.languages.get(&path) {
                index.compilation_languages.insert(path.clone(), *language);
            }
            if let Some(config) = classification.configurations.remove(&path) {
                index.compilation_configurations.insert(path, config);
            }
        }
        Ok(())
    }

    fn reindex_file_with_classification(
        &self,
        file_path: &Path,
        root: &Path,
        index: &mut SymbolIndex,
        classification: &Classification,
    ) -> anyhow::Result<()> {
        // Remove existing symbols for this file
        let abs_path = if file_path.is_absolute() {
            file_path.to_path_buf()
        } else {
            root.join(file_path)
        };

        index.remove_file(&abs_path);

        // Re-parse and insert
        if abs_path.exists() {
            let symbols = self.parse_file_with_classification(&abs_path, root, classification)?;
            if is_c_family_file(&abs_path) {
                index.c_family_files.insert(abs_path.clone());
            }
            for symbol in symbols {
                index.insert(symbol);
            }
        }

        Ok(())
    }

    /// Re-index a batch of files and rebuild the navigation graph exactly
    /// once. Rebuilding per file made watcher updates quadratic: each
    /// `reindex_file` discarded the graph and the rebuild rescanned every
    /// symbol's source from disk.
    pub fn reindex_files(
        &self,
        paths: &HashSet<std::path::PathBuf>,
        root: &Path,
        index: &mut SymbolIndex,
    ) {
        let exclude_set = match Self::build_exclude_set(&default_index_exclude_patterns(root)) {
            Ok(set) => set,
            Err(err) => {
                warn!(%err, "invalid exclusion patterns; using no header evidence");
                let classification = Classification::new(Database::load(root), &[]);
                return self.reindex_files_with_classification(paths, root, index, &classification);
            }
        };
        let mut paths = paths.clone();
        let classification =
            Self::prepare_header_reclassification(&mut paths, root, &exclude_set, index);
        self.reindex_files_with_classification(&paths, root, index, &classification);
    }

    /// Include every eligible header when a batch changes the project's C++
    /// evidence. A new compilation database can also change the grammar for
    /// translation units. Files that yielded zero symbols are absent from by_file.
    pub(crate) fn prepare_header_reclassification(
        paths: &mut HashSet<PathBuf>,
        root: &Path,
        exclude_set: &GlobSet,
        index: &SymbolIndex,
    ) -> Classification {
        let database = Database::load(root);
        let database_changed = database.fingerprint_hex() != index.compilation_fingerprint
            || database.diagnostics != index.compilation_diagnostics;
        let mut evidence_touched = false;
        let mut header_touched = false;
        for ext in paths.iter().filter_map(|path| path.extension()?.to_str()) {
            evidence_touched |= CPP_EVIDENCE_EXTENSIONS.contains(&ext);
            header_touched |= C_FAMILY_HEADER_EXTENSIONS.contains(&ext);
        }
        let build_context =
            !database.entries.is_empty() && paths.iter().any(|path| is_c_family_file(path));
        if !database_changed && !build_context && !evidence_touched && !header_touched {
            return Classification::new(database, &[]);
        }

        let files: Vec<_> = eligible_files(root, exclude_set, |ext| {
            c_family_is_cpp(ext, [] as [&str; 0]).is_some()
        })
        .collect();
        let classification = Classification::new(database, &files);
        if database_changed {
            paths.extend(files);
        } else if build_context
            || (evidence_touched
                && header_classification_is_cpp(index)
                    != Some(has_cpp_evidence(&classification.extensions)))
        {
            paths.extend(
                files
                    .into_iter()
                    .filter(|path| path.extension().is_some_and(|ext| ext == "h")),
            );
        }
        classification
    }

    pub(crate) fn reindex_files_with_classification(
        &self,
        paths: &HashSet<PathBuf>,
        root: &Path,
        index: &mut SymbolIndex,
        classification: &Classification,
    ) {
        classification.record(index);
        for path in paths {
            if let Err(e) = self.reindex_file_with_classification(path, root, index, classification)
            {
                tracing::warn!(file = %path.display(), error = %e, "reindex_file failed");
            }
        }
        index.rebuild_navigation_graph();
    }

    /// Select the grammar and extractor from build context or project evidence.
    fn parse_file_with_classification(
        &self,
        path: &Path,
        root: &Path,
        classification: &Classification,
    ) -> anyhow::Result<Vec<language::Symbol>> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");

        // Skip TypeScript declaration files (*.d.ts, *.d.mts, *.d.cts).
        // Also enforced in the eligible filter of index_project; this guard
        // covers the reindex_file path.
        if is_declaration_file(path) {
            return Ok(vec![]);
        }

        // Keep the grammar and extractor in sync for ambiguous headers.
        let effective_ext = match classification.is_cpp(path, ext) {
            Some(true) => "cpp",
            Some(false) => "c",
            None => ext,
        };

        let parser_idx = match self.ext_map.get(effective_ext) {
            Some(idx) => *idx,
            None => match self.ext_map.get(ext) {
                Some(idx) => *idx,
                None => return Ok(vec![]),
            },
        };

        // Guard against symlinks and oversized files (e.g. minified bundles).
        let Some(metadata) = regular_file_metadata(path)? else {
            return Ok(vec![]);
        };
        let file_size = metadata.len();
        if file_size > MAX_FILE_BYTES {
            warn!(file = %path.display(), limit = MAX_FILE_BYTES, "skipping oversized file");
            return Ok(vec![]);
        }

        debug!(file = %path.display(), bytes = file_size, "parsing file");
        let source = read_regular_file(path)?;
        let lang_parser = &self.parsers[parser_idx];

        let mut ts_parser = tree_sitter::Parser::new();
        let ts_lang = match tree_sitter_language_for_extension(effective_ext) {
            Some(lang) => lang,
            None => return Ok(vec![]),
        };
        ts_parser.set_language(&ts_lang)?;

        let tree = match ts_parser.parse(&source, None) {
            Some(t) => t,
            None => return Ok(vec![]),
        };

        // Use relative path for symbol IDs if possible
        let rel_path = path.strip_prefix(root).unwrap_or(path);

        let mut symbols = lang_parser.extract_symbols(&source, &tree, rel_path);

        // Update file to absolute path
        for sym in &mut symbols {
            sym.file = Arc::new(path.to_path_buf());
        }

        Ok(symbols)
    }
}

/// Returns true if a directory component name is a well-known dependency or build directory
/// that should never be indexed, regardless of where in the tree it appears.
/// Reads the `.gitignore` at `root` and converts each entry into glob patterns
/// compatible with the indexer's `GlobSet`-based exclusion system.
///
/// Handles the most common gitignore syntax:
/// - Blank lines and `#` comments are skipped.
/// - `!negation` patterns are skipped (too complex to invert reliably).
/// - `/pattern` (root-anchored) → `pattern` + `pattern/**`
/// - `pattern/` (dir-only) or plain name → `**/pattern` + `**/pattern/**`
/// - `path/with/sep` (relative path) → as-is + `path/with/sep/**`
/// - Globs containing `*` (e.g. `*.pyc`) → `**/*.pyc` only (no `/**` variant)
///
/// Returns an empty `Vec` if no `.gitignore` exists or it cannot be read.
pub fn load_gitignore_patterns(root: &Path) -> Vec<String> {
    let content = match std::fs::read_to_string(root.join(".gitignore")) {
        Ok(c) => c,
        Err(_) => return vec![],
    };

    let mut patterns = Vec::new();

    for raw in content.lines() {
        let line = raw.trim();

        // Skip blank lines, comments, and negation entries.
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }

        let (anchored, pat) = match line.strip_prefix('/') {
            Some(rest) => (true, rest),
            None => (false, line),
        };

        let dir_only = pat.ends_with('/');
        let pat = pat.trim_end_matches('/');

        if pat.is_empty() {
            continue;
        }

        if anchored {
            // Root-relative: match only from the project root.
            patterns.push(pat.to_string());
            patterns.push(format!("{}/**", pat));
        } else if pat.contains('/') {
            // Explicit sub-path (e.g. `packages/generated`): match as-is.
            patterns.push(pat.to_string());
            patterns.push(format!("{}/**", pat));
        } else {
            // Simple name or glob: match at any depth.
            patterns.push(format!("**/{}", pat));
            // Add a directory-contents variant unless the pattern is a file glob.
            if !pat.contains('*') || dir_only {
                patterns.push(format!("**/{}/**", pat));
            }
        }
    }

    patterns
}

/// Returns true for TypeScript declaration files (`*.d.ts`, `*.d.mts`, `*.d.cts`).
/// These are generated artifacts and should not be indexed.
pub fn is_declaration_file(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    matches!(ext, "ts" | "mts" | "cts")
        && path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.ends_with(".d"))
}

/// File extension sets shared by every consumer of C/C++ classification:
/// the extension registry, the language filters, and the header heuristic.
pub const CPP_SOURCE_EXTENSIONS: &[&str] =
    &["cpp", "cc", "cxx", "hpp", "hxx", "hh", "ipp", "tpp", "inl"];
pub const C_SOURCE_EXTENSIONS: &[&str] = &["c"];
/// Header extensions whose language is genuinely ambiguous.
pub const C_FAMILY_HEADER_EXTENSIONS: &[&str] = &["h"];
/// CUDA. Indexed syntactically as C/C++, never as CUDA semantics.
pub const CUDA_EXTENSIONS: &[&str] = &["cu", "cuh"];
/// Extensions that count as C++ evidence for ambiguous headers.
pub const CPP_EVIDENCE_EXTENSIONS: &[&str] = &[
    "cpp", "cc", "cxx", "hpp", "hxx", "hh", "ipp", "tpp", "inl", "cu", "cuh",
];

pub(crate) fn is_c_family_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            C_SOURCE_EXTENSIONS.contains(&ext)
                || CPP_EVIDENCE_EXTENSIONS.contains(&ext)
                || C_FAMILY_HEADER_EXTENSIONS.contains(&ext)
        })
}

fn has_cpp_evidence<S: AsRef<str>>(present_extensions: impl IntoIterator<Item = S>) -> bool {
    present_extensions
        .into_iter()
        .any(|e| CPP_EVIDENCE_EXTENSIONS.contains(&e.as_ref()))
}

/// Returns true if `ext` is a file extension supported by the indexer.
/// Single source of truth — update this when adding a new language.
pub fn is_supported_extension(ext: &str) -> bool {
    if CPP_SOURCE_EXTENSIONS.contains(&ext)
        || C_SOURCE_EXTENSIONS.contains(&ext)
        || C_FAMILY_HEADER_EXTENSIONS.contains(&ext)
        || CUDA_EXTENSIONS.contains(&ext)
    {
        return true;
    }
    matches!(
        ext,
        "rs" | "py"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "mts"
            | "cts"
            | "svelte"
            | "go"
            | "java"
            | "sh"
            | "bash"
            | "cs"
            | "rb"
            | "swift"
            | "m"
            | "mm"
            | "php"
            | "zig"
            | "kt"
            | "kts"
            | "luau"
            | "lua"
            | "sol"
    )
}

pub(crate) fn warn_walkdir_error(root: &Path, err: &walkdir::Error, context: &'static str) {
    let path = err.path().unwrap_or(root);
    warn!(
        root = %root.display(),
        path = %path.display(),
        error = %err,
        "{context}: skipping walkdir entry"
    );
}

/// Classifies a C/C++-family file into the tree-sitter language to use.
///
/// The project supplies the language for ambiguous headers:
///
/// - `h` is a C header when the project has no C++ sources, and a C++ header
///   otherwise (the ordinary `.cpp` + `.h` layout lives in a C++ project).
/// - CUDA sources and headers (`cu` and `cuh`) are always parsed as C++.
///
/// Evidence comes from project source extensions in `present_extensions`.
/// When it is empty (single-file lookups, unknown roots) `h` stays C, which is
/// the historical behavior.
pub fn c_family_is_cpp<S: AsRef<str>>(
    ext: &str,
    present_extensions: impl IntoIterator<Item = S>,
) -> Option<bool> {
    match ext {
        // Derived from the same evidence the filters use, so indexing and
        // `language=` search can never disagree for a given project.
        "h" => Some(has_cpp_evidence(present_extensions)),
        "cuh" => Some(true),
        "cu" => Some(true),
        _ if CPP_SOURCE_EXTENSIONS.contains(&ext) => {
            let _ = present_extensions;
            Some(true)
        }
        _ if C_SOURCE_EXTENSIONS.contains(&ext) => {
            let _ = present_extensions;
            Some(false)
        }
        _ => None,
    }
}

/// Extension list for a C/C++ language filter, sharing the classification
/// above so `language=cpp` includes `.h` in C++ projects and `language=c`
/// includes `.h` in C projects.
pub fn c_family_extensions<S: AsRef<str>>(
    cpp: bool,
    present_extensions: impl IntoIterator<Item = S>,
) -> Vec<&'static str> {
    // Membership is generated from the per-extension classifier rather than
    // from hand-maintained tables, so `.h`/`.cuh` follow the same rule as
    // indexing: a header is listed under exactly the language it will parse as.
    let present: Vec<String> = present_extensions
        .into_iter()
        .map(|e| e.as_ref().to_string())
        .collect();
    let mut candidates: Vec<&'static str> = CPP_SOURCE_EXTENSIONS.to_vec();
    candidates.extend(C_SOURCE_EXTENSIONS.iter().copied());
    candidates.extend(C_FAMILY_HEADER_EXTENSIONS.iter().copied());
    candidates.extend(CUDA_EXTENSIONS.iter().copied());
    candidates.sort_unstable();
    candidates.dedup();
    candidates
        .into_iter()
        .filter(|ext| c_family_is_cpp(ext, present.iter().map(String::as_str)) == Some(cpp))
        .collect()
}

/// Walk indexable files with the same pruning, file-type and size rules for
/// initial indexing, header reclassification and language filters.
fn eligible_files<'a>(
    root: &'a Path,
    exclude_set: &'a GlobSet,
    accept_extension: impl Fn(&str) -> bool + 'a,
) -> impl Iterator<Item = PathBuf> + 'a {
    let extra_excluded_dirs = extra_excluded_dir_names();
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(move |e| {
            let path = e.path();
            let rel = match path.strip_prefix(root) {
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
        .filter_map(move |entry| match entry {
            Ok(entry) => Some(entry),
            Err(err) => {
                warn_walkdir_error(root, &err, "index_project");
                None
            }
        })
        .filter(move |e| {
            let path = e.path();
            if !e.file_type().is_file() {
                return false;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !accept_extension(ext) {
                return false;
            }
            if is_declaration_file(path) {
                return false;
            }
            let rel = path.strip_prefix(root).unwrap_or(path);
            let rel_str = rel.to_string_lossy();
            if exclude_set.is_match(rel_str.as_ref()) || exclude_set.is_match(path) {
                return false;
            }
            let Some(metadata) = regular_file_metadata(path).ok().flatten() else {
                return false;
            };
            if metadata.len() > MAX_FILE_BYTES {
                warn!(file = %rel_str, limit = MAX_FILE_BYTES, "skipping oversized file");
                return false;
            }
            true
        })
        .map(|e| e.into_path())
}

fn file_extensions<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> Vec<String> {
    files
        .into_iter()
        .filter_map(|path| path.extension()?.to_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// Extensions present in a project tree, collected recursively while
/// honoring the same exclusions as indexing (`vendor/`, `target/`,
/// `.gitignore`, ...). Skipping excluded trees matters: a vendored `.cpp`
/// must not make every `.h` in a C project look like a C++ header.
pub fn project_extensions_with_excludes(root: &Path, exclude_set: &GlobSet) -> Vec<String> {
    eligible_files(root, exclude_set, is_supported_extension)
        .filter_map(|path| Some(path.extension()?.to_str()?.to_owned()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The exclusion patterns indexing applies by default for `root`:
/// built-in defaults plus `.gitignore`, plus `PITLANE_EXCLUDE_DIRS` names.
pub fn default_index_exclude_patterns(root: &Path) -> Vec<String> {
    let mut patterns = default_exclude_patterns();
    patterns.extend(load_gitignore_patterns(root));
    patterns
}

/// Use the exclusions of the last index run, falling back to project defaults.
/// Returns an empty list when the exclusions cannot be resolved, which keeps
/// `.h` classified as C — the historical, conservative default.
pub fn project_extensions(root: &Path) -> Vec<String> {
    let patterns = crate::index::format::load_project_meta(root)
        .ok()
        .map(|meta| meta.effective_excludes)
        .filter(|patterns| !patterns.is_empty())
        .unwrap_or_else(|| default_index_exclude_patterns(root));
    match Indexer::build_exclude_set(&patterns) {
        Ok(exclude_set) => project_extensions_with_excludes(root, &exclude_set),
        Err(e) => {
            warn!(root = %root.display(), error = %e, "project_extensions: invalid exclude patterns; using no evidence");
            Vec::new()
        }
    }
}

/// Version of the C/C++ header classification rules. Persisted indexes built
/// under a different version are stale even when every file mtime matches,
/// because the same file can yield different symbols for `.h`.
///
/// Bump this whenever header classification changes.
pub const HEADER_CLASSIFICATION_VERSION: u32 = 3;

/// The C/C++ header classification an index was built with, inferred from the
/// language its indexed `.h` symbols carry. `None` means the index has no
/// header evidence to compare against.
pub fn header_classification_is_cpp(index: &SymbolIndex) -> Option<bool> {
    let mut saw_header = false;
    for symbol in index.symbols.values() {
        if symbol.file.extension().and_then(|e| e.to_str()) != Some("h") {
            continue;
        }
        saw_header = true;
        if symbol.language == language::Language::Cpp {
            return Some(true);
        }
    }
    if saw_header {
        Some(false)
    } else {
        None
    }
}

/// Returns the tree-sitter language for a supported extension.
/// Keep this in sync with `is_supported_extension` so indexing and usage search
/// agree on which parser to use for each file type.
pub fn tree_sitter_language_for_extension(ext: &str) -> Option<tree_sitter::Language> {
    Some(match ext {
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "py" => tree_sitter_python::LANGUAGE.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        "ts" | "mts" | "cts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "svelte" => tree_sitter_svelte_ng::LANGUAGE.into(),
        "c" => tree_sitter_c::LANGUAGE.into(),
        "h" => tree_sitter_c::LANGUAGE.into(),
        "cpp" | "cc" | "cxx" | "hpp" | "hxx" | "hh" | "ipp" | "tpp" | "inl" | "cu" | "cuh" => {
            tree_sitter_cpp::LANGUAGE.into()
        }
        "go" => tree_sitter_go::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "sh" | "bash" => tree_sitter_bash::LANGUAGE.into(),
        "cs" => tree_sitter_c_sharp::LANGUAGE.into(),
        "rb" => tree_sitter_ruby::LANGUAGE.into(),
        "swift" => tree_sitter_swift::LANGUAGE.into(),
        "m" | "mm" => tree_sitter_objc::LANGUAGE.into(),
        "php" => tree_sitter_php::LANGUAGE_PHP.into(),
        "zig" => tree_sitter_zig::LANGUAGE.into(),
        "kt" | "kts" => tree_sitter_kotlin_ng::LANGUAGE.into(),
        "luau" | "lua" => tree_sitter_luau::LANGUAGE.into(),
        "sol" => tree_sitter_solidity::LANGUAGE.into(),
        _ => return None,
    })
}

fn is_builtin_excluded_dir_name(name: &str) -> bool {
    matches!(
        name,
        ".venv"
            | "venv"
            | ".env"
            | "env"
            | "node_modules"
            | "__pycache__"
            | ".git"
            | ".hg"
            | ".svn"
            | "site-packages"
            | "dist-packages"
            | ".tox"
            | ".mypy_cache"
            | ".pytest_cache"
            | ".ruff_cache"
            | ".eggs"
            | ".cache"
            | ".idea"
            | ".vscode"
            | "target"
            // JavaScript / TypeScript build and cache output
            | "dist"
            | "build"
            | "out"
            | "coverage"
            | ".next"
            | ".nuxt"
            | ".turbo"
            | ".svelte-kit"
            | ".parcel-cache"
            | "storybook-static"
    )
}

fn normalize_excluded_dir_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

pub fn extra_excluded_dir_names() -> HashSet<String> {
    let mut names = HashSet::new();
    if let Ok(value) = std::env::var(EXCLUDE_DIRS_ENV_VAR) {
        for raw in value.split(',') {
            if let Some(name) = normalize_excluded_dir_name(raw) {
                names.insert(name);
            }
        }
    }
    names
}

pub fn extra_excluded_dir_patterns() -> Vec<String> {
    let mut patterns = Vec::new();
    for name in extra_excluded_dir_names() {
        patterns.push(name.clone());
        patterns.push(format!("{name}/**"));
        patterns.push(format!("**/{name}"));
        patterns.push(format!("**/{name}/**"));
    }
    patterns
}

pub fn default_exclude_patterns() -> Vec<String> {
    let mut patterns = vec![
        "target/**".to_string(),
        ".git/**".to_string(),
        "__pycache__/**".to_string(),
        "node_modules/**".to_string(),
        ".venv/**".to_string(),
        "venv/**".to_string(),
        "*.pyc".to_string(),
    ];
    patterns.extend(extra_excluded_dir_patterns());
    patterns
}

pub fn is_excluded_dir_name_with_custom(name: &str, extra_excluded_dirs: &HashSet<String>) -> bool {
    is_builtin_excluded_dir_name(name) || extra_excluded_dirs.contains(&name.to_ascii_lowercase())
}

pub fn is_excluded_dir_name(name: &str) -> bool {
    let extra_excluded_dirs = extra_excluded_dir_names();
    is_excluded_dir_name_with_custom(name, &extra_excluded_dirs)
}

/// Mirrors the walk filter of `index_project_with_progress`: a path is
/// excluded when an exclude glob matches its project-relative path, or any
/// path component is an excluded directory name (built-in or custom).
///
/// The watcher uses this so incremental updates apply the same exclusion
/// policy as initial indexing.
pub fn path_is_excluded(
    path: &Path,
    root: &Path,
    exclude_set: &GlobSet,
    extra_excluded_dirs: &HashSet<String>,
) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    if rel == Path::new("") {
        return true;
    }
    let rel_str = rel.to_string_lossy();
    if exclude_set.is_match(rel_str.as_ref()) {
        return true;
    }
    rel.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|name| is_excluded_dir_name_with_custom(name, extra_excluded_dirs))
    })
}

#[cfg(test)]
pub fn test_env_var_lock() -> &'static tokio::sync::Mutex<()> {
    use std::sync::OnceLock;
    use tokio::sync::Mutex;

    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::registry;
    use tempfile::TempDir;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn create_indexer() -> Indexer {
        Indexer::new(registry::build_default_registry())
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
    fn test_is_excluded_dir_name_known() {
        let extra = HashSet::new();
        for name in &[
            "target",
            "node_modules",
            ".git",
            "__pycache__",
            ".venv",
            "venv",
            ".mypy_cache",
            // JS build dirs
            "dist",
            "build",
            "out",
            "coverage",
            ".next",
            ".nuxt",
            ".turbo",
            ".svelte-kit",
            ".parcel-cache",
            "storybook-static",
        ] {
            assert!(
                is_excluded_dir_name_with_custom(name, &extra),
                "{name} should be excluded"
            );
        }
    }

    #[test]
    fn test_is_excluded_dir_name_unknown() {
        let extra = HashSet::new();
        for name in &["src", "lib", "tests", "docs", "my_module"] {
            assert!(
                !is_excluded_dir_name_with_custom(name, &extra),
                "{name} should not be excluded"
            );
        }
    }

    #[test]
    fn test_extra_excluded_dir_names_from_env() {
        let _guard = test_env_var_lock().blocking_lock();
        std::env::set_var(
            EXCLUDE_DIRS_ENV_VAR,
            " vendor , tmp/ ,nested/path,,cache\\inner",
        );

        let names = extra_excluded_dir_names();

        assert!(names.contains("vendor"));
        assert!(names.contains("tmp"));
        assert_eq!(names.len(), 2);

        std::env::remove_var(EXCLUDE_DIRS_ENV_VAR);
    }

    #[test]
    fn test_is_excluded_dir_name_with_env_override() {
        let _guard = test_env_var_lock().blocking_lock();
        std::env::set_var(EXCLUDE_DIRS_ENV_VAR, "vendor");

        assert!(is_excluded_dir_name("vendor"));
        assert!(is_excluded_dir_name("Vendor"));
        assert!(!is_excluded_dir_name("src"));

        std::env::remove_var(EXCLUDE_DIRS_ENV_VAR);
    }

    #[test]
    fn test_index_project_respects_env_excluded_dir_names() {
        let _guard = test_env_var_lock().blocking_lock();
        std::env::set_var(EXCLUDE_DIRS_ENV_VAR, "vendor");

        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn root() {}\n").unwrap();
        std::fs::create_dir_all(dir.path().join("vendor")).unwrap();
        std::fs::write(
            dir.path().join("vendor/ignored.rs"),
            b"pub fn ignored() {}\n",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        assert_eq!(index.symbol_count(), 1);

        std::env::remove_var(EXCLUDE_DIRS_ENV_VAR);
    }

    #[test]
    fn test_index_project_respects_env_excluded_dir_names_case_insensitively() {
        let _guard = test_env_var_lock().blocking_lock();
        std::env::set_var(EXCLUDE_DIRS_ENV_VAR, "vendor");

        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn root() {}\n").unwrap();
        std::fs::create_dir_all(dir.path().join("Vendor")).unwrap();
        std::fs::write(
            dir.path().join("Vendor/ignored.rs"),
            b"pub fn ignored() {}\n",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        assert_eq!(index.symbol_count(), 1);

        std::env::remove_var(EXCLUDE_DIRS_ENV_VAR);
    }

    #[test]
    fn test_index_project_rust_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            b"pub fn hello() {}\npub struct World;",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        assert_eq!(index.symbol_count(), 2);
    }

    #[test]
    fn test_index_project_python_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("main.py"),
            b"def foo():\n    pass\n\nclass Bar:\n    pass\n",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        assert_eq!(index.symbol_count(), 2);
    }

    #[test]
    fn test_index_project_luau_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("init.luau"),
            b"local function greet()\nend\nexport type Point = { x: number, y: number }\n",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"greet"));
        assert!(names.contains(&"Point"));
    }

    #[test]
    fn test_index_project_lua_extension_uses_luau_parser() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("module.lua"),
            b"function Greeter:speak()\nend\n",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let method = index
            .symbols
            .values()
            .find(|s| s.name == "speak")
            .expect("Lua method should be indexed");
        assert_eq!(method.language, language::Language::Lua);
    }

    #[test]
    fn test_index_project_multiple_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.rs"), b"fn func_a() {}").unwrap();
        std::fs::write(dir.path().join("b.py"), b"def func_b():\n    pass\n").unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 2);
        assert_eq!(index.symbol_count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn test_index_project_skips_walkdir_permission_denied_entries() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"pub fn visible() {}\n").unwrap();
        let _restricted = RestrictedDir::new(&dir, "blocked");

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        assert!(index
            .symbols
            .values()
            .any(|symbol| symbol.name == "visible"));
        assert!(!index.symbols.values().any(|symbol| symbol.name == "hidden"));
    }

    #[test]
    fn test_index_project_js_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("app.js"),
            b"function hello() {}\nconst greet = () => {};",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        assert_eq!(index.symbol_count(), 2);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"hello"));
        assert!(names.contains(&"greet"));
    }

    #[test]
    fn test_index_project_ts_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.ts"),
            b"interface Foo {}\ntype Bar = string;\nfunction baz(): void {}",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        assert_eq!(index.symbol_count(), 3);
    }

    #[test]
    fn test_index_project_c_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.c"),
            b"#define MAX 100\ntypedef int Status;\nstruct Node { int val; };\nenum Dir { NORTH, SOUTH };\nint process(int x) { return x; }",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"MAX"));
        assert!(names.contains(&"Status"));
        assert!(names.contains(&"Node"));
        assert!(names.contains(&"Dir"));
        assert!(names.contains(&"process"));
    }

    #[test]
    fn test_index_project_c_header_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("utils.h"),
            b"typedef unsigned int uint32;\nstruct Config { int debug; };\nvoid init(void);",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"uint32"));
        assert!(names.contains(&"Config"));
    }

    #[test]
    fn test_cpp_header_in_cpp_project_uses_cpp_parser() {
        // The ordinary `.cpp` + `.h` layout: the header holds C++ only syntax
        // (a class with a method), so parsing it as C would drop the method.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("widget.h"),
            b"class Widget {\npublic:\n    void render();\n};\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("widget.cpp"),
            b"#include \"widget.h\"\nvoid Widget::render() {}\n",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 2);
        let header_symbols: Vec<_> = index
            .symbols
            .values()
            .filter(|s| s.file.ends_with("widget.h"))
            .map(|s| (s.name.as_str(), s.language.clone()))
            .collect();
        assert!(
            header_symbols.iter().any(|(name, _)| *name == "Widget"),
            "class in header should be indexed: {header_symbols:?}"
        );
        // `class` is invalid C, so the C parser would yield nothing for this
        // header: a C++-classified header is what makes the class visible.
        // Declaration-only members are covered by the declaration issues.
        assert!(
            header_symbols
                .iter()
                .all(|(_, lang)| *lang == language::Language::Cpp),
            "C++ header must be parsed and extracted as C++, got {header_symbols:?}"
        );
    }

    #[test]
    fn test_c_header_in_c_project_stays_c() {
        // Pure C projects keep C header classification.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("main.c"), b"int main(void) { return 0; }").unwrap();
        std::fs::write(
            dir.path().join("util.h"),
            b"struct Point { int x; int y; };\nvoid move(struct Point *p);\n",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 2);
        let header_langs: Vec<_> = index
            .symbols
            .values()
            .filter(|s| s.file.ends_with("util.h"))
            .map(|s| s.language.clone())
            .collect();
        assert!(!header_langs.is_empty());
        assert!(
            header_langs
                .iter()
                .all(|lang| *lang == language::Language::C),
            "C header in a C project must stay C, got {header_langs:?}"
        );
    }

    #[test]
    fn test_mixed_project_header_follows_cpp_evidence() {
        // Mixed project: a `.cpp` file anywhere makes `.h` a C++ header.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("legacy.c"),
            b"int legacy(void) { return 1; }",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("modern.cpp"),
            b"namespace app { int modern() { return 2; } }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("shared.h"),
            b"namespace app { class Shared { public: void go(); }; }\n",
        )
        .unwrap();

        let (index, _) = create_indexer().index_project(dir.path(), &[]).unwrap();

        let shared_langs: Vec<_> = index
            .symbols
            .values()
            .filter(|s| s.file.ends_with("shared.h"))
            .map(|s| (s.name.clone(), s.language.clone()))
            .collect();
        assert!(
            shared_langs
                .iter()
                .all(|(_, lang)| *lang == language::Language::Cpp),
            "mixed project header should be C++, got {shared_langs:?}"
        );
        assert!(
            shared_langs.iter().any(|(name, _)| name == "Shared"),
            "namespace + class from header should be extracted: {shared_langs:?}"
        );
    }

    #[test]
    fn test_nested_cpp_source_counts_as_evidence() {
        // Review finding 1: `src/example.cpp` + `include/example.h` must not
        // classify the header as C just because the `.cpp` is in a subdirectory.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("include")).unwrap();
        std::fs::write(
            dir.path().join("src/example.cpp"),
            b"struct Widget { int x; };",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("include/example.h"),
            b"struct Widget { int y; };\n",
        )
        .unwrap();

        let exts = project_extensions(dir.path());
        assert!(exts.contains(&"cpp".to_string()), "exts={exts:?}");
        assert_eq!(c_family_is_cpp("h", &exts), Some(true));

        let (index, _) = create_indexer().index_project(dir.path(), &[]).unwrap();
        let header_langs: Vec<_> = index
            .symbols
            .values()
            .filter(|s| s.file.ends_with("example.h"))
            .map(|s| s.language.clone())
            .collect();
        assert_eq!(header_langs, vec![language::Language::Cpp]);
    }

    #[test]
    fn test_vendored_cpp_does_not_count_as_evidence() {
        // A `.cpp` under an excluded directory must not flip a C project.
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("vendor")).unwrap();
        // `vendor/` is excluded because it is gitignored, like a real checkout.
        std::fs::write(dir.path().join(".gitignore"), b"vendor/\n").unwrap();
        std::fs::write(dir.path().join("main.c"), b"int main(void) { return 0; }").unwrap();
        std::fs::write(
            dir.path().join("vendor/dep.cpp"),
            b"int dep() { return 1; }",
        )
        .unwrap();
        std::fs::write(dir.path().join("util.h"), b"struct P { int x; };\n").unwrap();

        let exts = project_extensions(dir.path());
        assert!(!exts.contains(&"cpp".to_string()), "exts={exts:?}");
        assert_eq!(c_family_is_cpp("h", &exts), Some(false));
    }

    #[test]
    fn test_cuda_files_reach_the_cpp_parser() {
        // Review finding 2: `.cu`/`.cuh` are supported and parsed as C++.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("kernel.cu"),
            b"__global__ void addOne(int *x) { *x += 1; }\nstruct Vec { int a; };\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("types.cuh"), b"struct Thing { int b; };\n").unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 2, "both CUDA files must be indexed");
        let cu_symbols: Vec<_> = index
            .symbols
            .values()
            .filter(|s| s.file.ends_with("kernel.cu"))
            .map(|s| (s.name.clone(), s.language.clone()))
            .collect();
        assert!(cu_symbols.iter().any(|(n, _)| n == "Vec"), "{cu_symbols:?}");
        assert!(
            cu_symbols.iter().any(|(n, _)| n == "addOne"),
            "{cu_symbols:?}"
        );
        assert!(cu_symbols
            .iter()
            .all(|(_, l)| *l == language::Language::Cpp));
        assert!(index
            .symbols
            .values()
            .any(|s| s.file.ends_with("types.cuh") && s.name == "Thing"));
    }

    #[test]
    fn test_incremental_reindex_reclassifies_headers() {
        // Review finding 3: adding the first `.cpp` must reclassify existing
        // `.h` files, matching what a fresh index of the same tree yields.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("shared.h"),
            b"class Shared { void go(); };\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("legacy.c"),
            b"int legacy(void) { return 1; }",
        )
        .unwrap();

        let indexer = create_indexer();
        let (mut index, _) = indexer.index_project(dir.path(), &[]).unwrap();
        let before: Vec<_> = index
            .symbols
            .values()
            .filter(|s| s.file.ends_with("shared.h"))
            .map(|s| s.language.clone())
            .collect();
        assert!(
            before.iter().all(|l| *l == language::Language::C),
            "{before:?}"
        );

        std::fs::write(
            dir.path().join("modern.cpp"),
            b"int modern() { return 2; }\n",
        )
        .unwrap();
        let changed: HashSet<_> = [dir.path().join("modern.cpp")].into_iter().collect();
        indexer.reindex_files(&changed, dir.path(), &mut index);

        let after: Vec<_> = index
            .symbols
            .values()
            .filter(|s| s.file.ends_with("shared.h"))
            .map(|s| s.language.clone())
            .collect();
        assert!(
            !after.is_empty() && after.iter().all(|l| *l == language::Language::Cpp),
            "header must be reclassified to C++ after the first C++ source: {after:?}"
        );

        // Same tree from scratch must agree with the incremental result.
        let (fresh, _) = create_indexer().index_project(dir.path(), &[]).unwrap();
        let fresh_cpp = fresh
            .symbols
            .values()
            .filter(|s| s.file.ends_with("shared.h"))
            .all(|s| s.language == language::Language::Cpp);
        assert!(fresh_cpp);
    }

    #[test]
    fn test_cuda_only_project_language_filters_agree() {
        // Review finding 6: filter membership must follow the same rule as
        // classification, so `.cuh` is never classified C++ but omitted.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("kernel.cuh"), b"struct K { int a; };\n").unwrap();
        std::fs::write(dir.path().join("types.h"), b"struct T { int b; };\n").unwrap();

        let exts = project_extensions(dir.path());
        for ext in ["cuh", "h"] {
            let expected = c_family_is_cpp(ext, &exts).unwrap();
            let cpp_filter = c_family_extensions(true, &exts);
            let c_filter = c_family_extensions(false, &exts);
            assert_eq!(
                cpp_filter.contains(&ext),
                expected,
                "{ext} cpp filter membership must match classification"
            );
            assert_eq!(c_filter.contains(&ext), !expected, "{ext}");
        }
        assert_eq!(c_family_is_cpp("cuh", &exts), Some(true));
        assert!(c_family_extensions(true, &exts).contains(&"cuh"));
        assert!(!c_family_extensions(false, &exts).contains(&"cuh"));
    }

    #[test]
    fn test_header_classification_version_invalidates_index() {
        // Review finding 5: an index built under different classification
        // rules must not be reused just because mtimes match.
        assert_eq!(
            crate::index::format::IndexMeta::new(Path::new("/tmp/x")).header_classification,
            HEADER_CLASSIFICATION_VERSION
        );
        let mut meta = crate::index::format::IndexMeta::new(Path::new("/tmp/x"));
        meta.header_classification = HEADER_CLASSIFICATION_VERSION.wrapping_sub(1);
        let dir = TempDir::new().unwrap();
        assert!(!crate::tools::index_project::is_index_up_to_date(
            dir.path(),
            &meta,
            &[]
        ));
    }

    #[test]
    fn test_c_family_is_cpp_rule() {
        // No evidence: `.h` keeps the historical C behavior.
        assert_eq!(c_family_is_cpp("h", [] as [&str; 0]), Some(false));
        // C++ source present: `.h` is C++.
        assert_eq!(c_family_is_cpp("h", ["cpp"]), Some(true));
        assert_eq!(c_family_is_cpp("h", ["c", "hpp"]), Some(true));
        // C-only project.
        assert_eq!(c_family_is_cpp("h", ["c"]), Some(false));
        // Unambiguous extensions ignore the evidence.
        assert_eq!(c_family_is_cpp("c", ["cpp"]), Some(false));
        assert_eq!(c_family_is_cpp("cpp", ["c"]), Some(true));
        assert_eq!(c_family_is_cpp("hh", [] as [&str; 0]), Some(true));
        assert_eq!(c_family_is_cpp("ipp", [] as [&str; 0]), Some(true));
        assert_eq!(c_family_is_cpp("tpp", [] as [&str; 0]), Some(true));
        assert_eq!(c_family_is_cpp("inl", [] as [&str; 0]), Some(true));
        assert_eq!(c_family_is_cpp("cu", [] as [&str; 0]), Some(true));
        assert_eq!(c_family_is_cpp("cuh", [] as [&str; 0]), Some(true));
        // Not a C/C++-family file.
        assert_eq!(c_family_is_cpp("rs", ["cpp"]), None);
    }

    #[test]
    fn test_c_family_extensions_share_classification() {
        // C++ project: `.h` is included in the cpp filter, not the c filter.
        let cpp_project = ["cpp", "h"];
        assert!(c_family_extensions(true, cpp_project).contains(&"h"));
        assert!(!c_family_extensions(false, cpp_project).contains(&"h"));
        // C project: `.h` is included in the c filter.
        let c_project = ["c", "h"];
        assert!(c_family_extensions(false, c_project).contains(&"h"));
        assert!(!c_family_extensions(true, c_project).contains(&"h"));
        // Shared extension sets are always present.
        for ext in CPP_SOURCE_EXTENSIONS {
            assert!(c_family_extensions(true, cpp_project).contains(ext));
        }
        assert!(c_family_extensions(false, c_project).contains(&"c"));
        // CUDA is exposed as C++ but never as C.
        assert!(c_family_extensions(true, cpp_project).contains(&"cu"));
        assert!(!c_family_extensions(false, c_project).contains(&"cu"));
    }

    #[test]
    fn test_upper_case_extensions_are_distinct() {
        // `.C` is a C++ source, `.c` is C: case-sensitive meaning is preserved.
        assert_eq!(c_family_is_cpp("C", [] as [&str; 0]), None);
        assert_eq!(c_family_is_cpp("H", [] as [&str; 0]), None);
        assert!(is_supported_extension("hh"));
        assert!(is_supported_extension("ipp"));
        assert!(is_supported_extension("cuh"));
        assert!(tree_sitter_language_for_extension("hh").is_some());
    }

    #[test]
    fn test_index_project_cpp_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("greeter.cpp"),
            b"class Greeter {\npublic:\n    void hello() {}\n    void bye() {}\n};\nint main() { return 0; }",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"Greeter"), "class should be extracted");
        assert!(names.contains(&"hello"), "method should be extracted");
        assert!(names.contains(&"bye"), "method should be extracted");
        assert!(names.contains(&"main"));
    }

    #[test]
    fn test_index_project_cpp_header_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("math.hpp"),
            b"namespace math {\n    int add(int a, int b) { return a + b; }\n}\n",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"add"),
            "function in namespace should be extracted"
        );
        assert!(
            !names.contains(&"math"),
            "namespace itself should not be a symbol"
        );
    }

    #[test]
    fn test_index_project_ruby_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("greeter.rb"),
            b"module Greetable\n  def greet(name)\n  end\nend\n\nclass Greeter\n  include Greetable\n\n  def self.create\n  end\nend\n",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"Greetable"), "module should be extracted");
        assert!(
            names.contains(&"greet"),
            "instance method should be extracted"
        );
        assert!(names.contains(&"Greeter"), "class should be extracted");
        assert!(
            names.contains(&"create"),
            "singleton method should be extracted"
        );
    }

    #[test]
    fn test_index_project_skips_dts_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.ts"), b"function real(): void {}").unwrap();
        std::fs::write(
            dir.path().join("lib.d.ts"),
            b"declare function real(): void;",
        )
        .unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        // Only lib.ts counts; lib.d.ts is silently skipped
        assert_eq!(file_count, 1);
        assert_eq!(index.symbol_count(), 1);
    }

    #[test]
    fn test_index_project_excludes_dist_dir() {
        let dir = TempDir::new().unwrap();
        let dist = dir.path().join("dist");
        std::fs::create_dir(&dist).unwrap();
        std::fs::write(dist.join("bundle.js"), b"function compiled() {}").unwrap();
        std::fs::write(dir.path().join("src.js"), b"function source() {}").unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"source"));
        assert!(!names.contains(&"compiled"));
    }

    #[test]
    fn test_index_project_skips_unknown_extensions() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"hello world").unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"fn hello() {}").unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        assert_eq!(index.symbol_count(), 1);
    }

    #[test]
    fn test_index_project_excludes_target_dir() {
        let dir = TempDir::new().unwrap();
        let target_dir = dir.path().join("target");
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::write(target_dir.join("generated.rs"), b"fn generated() {}").unwrap();
        std::fs::write(dir.path().join("main.rs"), b"fn main() {}").unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"main"));
        assert!(!names.contains(&"generated"));
    }

    #[test]
    fn test_index_project_custom_exclude_pattern() {
        let dir = TempDir::new().unwrap();
        let vendor_dir = dir.path().join("vendor");
        std::fs::create_dir(&vendor_dir).unwrap();
        std::fs::write(vendor_dir.join("dep.rs"), b"fn dep_fn() {}").unwrap();
        std::fs::write(dir.path().join("main.rs"), b"fn main() {}").unwrap();

        let excludes = vec!["vendor/**".to_string()];
        let (index, file_count) = create_indexer()
            .index_project(dir.path(), &excludes)
            .unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"main"));
        assert!(!names.contains(&"dep_fn"));
    }

    #[test]
    fn test_reindex_file_replaces_symbols() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("lib.rs");
        std::fs::write(&file_path, b"fn original() {}").unwrap();

        let indexer = create_indexer();
        let (mut index, _) = indexer.index_project(dir.path(), &[]).unwrap();
        assert_eq!(index.symbol_count(), 1);

        std::fs::write(&file_path, b"fn updated() {}\nfn added() {}").unwrap();
        indexer
            .reindex_file(&file_path, dir.path(), &mut index)
            .unwrap();

        assert_eq!(index.symbol_count(), 2);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"updated"));
        assert!(names.contains(&"added"));
        assert!(!names.contains(&"original"));
    }

    #[test]
    fn test_reindex_file_deleted_removes_symbols() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("lib.rs");
        std::fs::write(&file_path, b"fn foo() {}").unwrap();

        let indexer = create_indexer();
        let (mut index, _) = indexer.index_project(dir.path(), &[]).unwrap();
        assert_eq!(index.symbol_count(), 1);

        std::fs::remove_file(&file_path).unwrap();
        indexer
            .reindex_file(&file_path, dir.path(), &mut index)
            .unwrap();

        assert_eq!(index.symbol_count(), 0);
    }

    #[test]
    fn test_index_project_skips_oversized_file() {
        let dir = TempDir::new().unwrap();
        // Normal file that should be indexed
        std::fs::write(dir.path().join("small.rs"), b"fn small() {}").unwrap();
        // Oversized file: MAX_FILE_BYTES + 1 bytes
        let big_content = vec![b'x'; MAX_FILE_BYTES as usize + 1];
        std::fs::write(dir.path().join("big.rs"), &big_content).unwrap();

        let (index, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1, "oversized file should not count as indexed");
        assert_eq!(index.symbol_count(), 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"small"));
    }

    #[test]
    fn test_index_project_allows_file_at_size_limit() {
        let dir = TempDir::new().unwrap();
        // A file exactly at the limit should be indexed, not skipped
        let at_limit = vec![b' '; MAX_FILE_BYTES as usize];
        std::fs::write(dir.path().join("exact.rs"), &at_limit).unwrap();

        let (_, file_count) = create_indexer().index_project(dir.path(), &[]).unwrap();

        assert_eq!(file_count, 1, "file at exactly the limit should be indexed");
    }

    #[test]
    fn test_reindex_file_skips_oversized_file() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("lib.rs");
        std::fs::write(&file_path, b"fn original() {}").unwrap();

        let indexer = create_indexer();
        let (mut index, _) = indexer.index_project(dir.path(), &[]).unwrap();
        assert_eq!(index.symbol_count(), 1);

        // Replace with an oversized file
        let big_content = vec![b'x'; MAX_FILE_BYTES as usize + 1];
        std::fs::write(&file_path, &big_content).unwrap();
        indexer
            .reindex_file(&file_path, dir.path(), &mut index)
            .unwrap();

        // Previous symbols removed, oversized file produces no new symbols
        assert_eq!(index.symbol_count(), 0);
    }

    #[test]
    fn test_reindex_files_rebuilds_graph_once_and_keeps_edges_correct() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            b"fn callee() {}\nfn root() { callee(); }\n",
        )
        .unwrap();
        let other = dir.path().join("other.rs");
        std::fs::write(&other, b"fn other_root() { callee(); }\n").unwrap();

        let indexer = create_indexer();
        let (mut index, _) = indexer.index_project(dir.path(), &[]).unwrap();
        assert!(index.graph.built);
        assert_eq!(index.symbol_count(), 3);

        // Edit both files: callee renames, both callers change.
        std::fs::write(
            dir.path().join("lib.rs"),
            b"fn renamed_callee() {}\nfn root() { renamed_callee(); }\n",
        )
        .unwrap();
        std::fs::write(&other, b"fn other_root() { renamed_callee(); }\n").unwrap();

        let changed: HashSet<std::path::PathBuf> =
            [dir.path().join("lib.rs"), other.clone()].into();
        indexer.reindex_files(&changed, dir.path(), &mut index);

        // Graph is rebuilt and consistent with the new content.
        assert!(index.graph.built);
        assert_eq!(index.symbol_count(), 3);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"renamed_callee"));
        assert!(!names.contains(&"callee"));

        // Edges point at the renamed symbol, not a stale one.
        let callee_id = index
            .symbols
            .values()
            .find(|s| s.name == "renamed_callee")
            .unwrap()
            .id
            .clone();
        let incoming_count = index
            .graph
            .incoming
            .get(&callee_id)
            .map(|edges| edges.len())
            .unwrap_or(0);
        assert_eq!(
            incoming_count, 2,
            "both callers must reference the renamed symbol"
        );
    }

    #[test]
    fn test_reindex_file_leaves_graph_unbuilt_until_explicit_rebuild() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("lib.rs");
        std::fs::write(&file_path, b"fn alpha() {}\n").unwrap();

        let indexer = create_indexer();
        let (mut index, _) = indexer.index_project(dir.path(), &[]).unwrap();
        assert!(index.graph.built);

        std::fs::write(&file_path, b"fn beta() {}\n").unwrap();
        indexer
            .reindex_file(&file_path, dir.path(), &mut index)
            .unwrap();

        // reindex_file invalidates but does not rebuild the graph; callers
        // doing single-file updates must call rebuild_navigation_graph().
        assert!(!index.graph.built);
        index.rebuild_navigation_graph();
        assert!(index.graph.built);
    }

    #[cfg(unix)]
    #[test]
    fn test_index_project_skips_file_symlink_escape() {
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let outside_file = outside.path().join("secret.rs");
        std::fs::write(&outside_file, b"fn outside_secret() {}\n").unwrap();
        std::fs::write(project.path().join("lib.rs"), b"fn inside() {}\n").unwrap();
        symlink(&outside_file, project.path().join("linked_secret.rs")).unwrap();

        let (index, file_count) = create_indexer().index_project(project.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"inside"));
        assert!(!names.contains(&"outside_secret"));
    }

    #[cfg(unix)]
    #[test]
    fn test_index_project_skips_in_project_file_symlink() {
        use std::os::unix::fs::symlink;

        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("real.rs"), b"fn real() {}\n").unwrap();
        symlink("real.rs", project.path().join("linked_real.rs")).unwrap();

        let (index, file_count) = create_indexer().index_project(project.path(), &[]).unwrap();

        assert_eq!(file_count, 1);
        let files: Vec<_> = index
            .symbols
            .values()
            .map(|s| s.file.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(files.contains(&"real.rs".to_string()));
        assert!(!files.contains(&"linked_real.rs".to_string()));
    }

    // ── load_gitignore_patterns ──────────────────────────────────────────────

    #[test]
    fn test_gitignore_missing_returns_empty() {
        let dir = TempDir::new().unwrap();
        assert!(load_gitignore_patterns(dir.path()).is_empty());
    }

    #[test]
    fn test_gitignore_skips_comments_and_blanks() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "# comment\n\n  \n").unwrap();
        assert!(load_gitignore_patterns(dir.path()).is_empty());
    }

    #[test]
    fn test_gitignore_skips_negation() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "!important.rs\n").unwrap();
        assert!(load_gitignore_patterns(dir.path()).is_empty());
    }

    #[test]
    fn test_gitignore_simple_name() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "cdk.out\n").unwrap();
        let pats = load_gitignore_patterns(dir.path());
        assert!(pats.contains(&"**/cdk.out".to_string()));
        assert!(pats.contains(&"**/cdk.out/**".to_string()));
    }

    #[test]
    fn test_gitignore_dir_only_trailing_slash() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "dist/\n").unwrap();
        let pats = load_gitignore_patterns(dir.path());
        assert!(pats.contains(&"**/dist".to_string()));
        assert!(pats.contains(&"**/dist/**".to_string()));
    }

    #[test]
    fn test_gitignore_root_anchored() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "/build\n").unwrap();
        let pats = load_gitignore_patterns(dir.path());
        assert!(pats.contains(&"build".to_string()));
        assert!(pats.contains(&"build/**".to_string()));
        // Must NOT produce a `**/build` variant
        assert!(!pats.contains(&"**/build".to_string()));
    }

    #[test]
    fn test_gitignore_file_glob_no_dir_variant() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "*.pyc\n").unwrap();
        let pats = load_gitignore_patterns(dir.path());
        assert!(pats.contains(&"**/*.pyc".to_string()));
        // Should not produce a `**/*.pyc/**` variant
        assert!(!pats.contains(&"**/*.pyc/**".to_string()));
    }

    #[test]
    fn test_gitignore_sub_path() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "packages/generated\n").unwrap();
        let pats = load_gitignore_patterns(dir.path());
        assert!(pats.contains(&"packages/generated".to_string()));
        assert!(pats.contains(&"packages/generated/**".to_string()));
    }

    #[test]
    fn test_index_project_respects_gitignore() {
        let dir = TempDir::new().unwrap();

        // Source file that should be indexed
        std::fs::write(dir.path().join("main.rs"), b"fn main() {}").unwrap();

        // Directory that .gitignore excludes
        let cdk_out = dir.path().join("cdk.out");
        std::fs::create_dir(&cdk_out).unwrap();
        std::fs::write(cdk_out.join("generated.rs"), b"fn generated() {}").unwrap();

        std::fs::write(dir.path().join(".gitignore"), "cdk.out/\n").unwrap();

        let gitignore_pats = load_gitignore_patterns(dir.path());
        let (index, file_count) = create_indexer()
            .index_project(dir.path(), &gitignore_pats)
            .unwrap();

        assert_eq!(file_count, 1);
        let names: Vec<_> = index.symbols.values().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"main"));
        assert!(!names.contains(&"generated"));
    }

    #[test]
    fn test_phase3_progress_reports_start_intermediate_completion_and_graph() {
        let dir = TempDir::new().unwrap();
        for file_idx in 0..3 {
            let source = (0..60)
                .map(|fn_idx| format!("fn f_{file_idx}_{fn_idx}() {{}}\n"))
                .collect::<String>();
            std::fs::write(dir.path().join(format!("f{file_idx}.rs")), source).unwrap();
        }

        let events = std::sync::Mutex::new(Vec::new());
        let record = |progress| events.lock().unwrap().push(progress);
        create_indexer()
            .index_project_with_progress(dir.path(), &[], usize::MAX, None, Some(&record))
            .unwrap();

        let events = events.into_inner().unwrap();
        assert_eq!(
            events.first(),
            Some(&Phase3Progress::InsertingSymbols {
                current: 0,
                total: 180,
            })
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Phase3Progress::InsertingSymbols { current, total }
                if *current > 0 && current < total
        )));
        assert_eq!(
            events.get(events.len() - 2),
            Some(&Phase3Progress::InsertingSymbols {
                current: 180,
                total: 180,
            })
        );
        assert_eq!(
            events.last(),
            Some(&Phase3Progress::RebuildingGraph { total_symbols: 180 })
        );
    }

    #[test]
    fn test_index_project_enforces_max_files_cap() {
        let dir = TempDir::new().unwrap();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("f{i}.rs")), b"fn f() {}").unwrap();
        }

        // Cap of 3 should fail: we have 5 eligible files.
        let err = create_indexer()
            .index_project_with_progress(dir.path(), &[], 3, None, None)
            .unwrap_err();
        let tool_err = err.downcast_ref::<crate::error::ToolError>().unwrap();
        assert!(matches!(
            tool_err,
            crate::error::ToolError::FileLimitExceeded { limit: 3, .. }
        ));

        // Cap of 5 should succeed.
        let (_, file_count) = create_indexer()
            .index_project_with_progress(dir.path(), &[], 5, None, None)
            .unwrap();
        assert_eq!(file_count, 5);
    }
}
