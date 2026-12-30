pub mod bm25;
pub mod format;
pub mod knowledge_bm25;
pub mod repo_profile;

use crate::graph::NavigationGraph;
use crate::indexer::language::{Language, Symbol, SymbolId, SymbolKind};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Default, Clone)]
pub struct SymbolIndex {
    pub symbols: HashMap<SymbolId, Symbol>,
    pub by_file: HashMap<PathBuf, Vec<SymbolId>>,
    pub by_kind: HashMap<SymbolKind, Vec<SymbolId>>,
    pub by_language: HashMap<Language, Vec<SymbolId>>,
    pub graph: NavigationGraph,
    /// Build input used for this snapshot, persisted separately in IndexMeta.
    pub(crate) compilation_fingerprint: Option<String>,
    pub(crate) compilation_diagnostics: Vec<String>,
    pub(crate) compilation_languages: BTreeMap<PathBuf, bool>,
    pub(crate) compilation_configurations:
        BTreeMap<PathBuf, crate::indexer::compile_commands::Configuration>,
    /// Includes forwarding headers and translation units with no indexed symbols.
    pub(crate) c_family_files: HashSet<PathBuf>,
    pub(crate) project_root: PathBuf,
    /// Index revision loaded from `IndexMeta.revision` and bumped by the
    /// watcher on every flush. Not part of the on-disk index serialization.
    /// Not serialized; navigation responses surface this as `index_revision`.
    pub revision: u64,
    /// Intern table: deduplicated Arc<PathBuf> per unique file path.
    /// Not serialized; rebuilt by rebuild_secondary_indexes after loading.
    file_interner: HashMap<PathBuf, Arc<PathBuf>>,
}

fn remove_membership<K: Eq + std::hash::Hash>(
    index: &mut HashMap<K, Vec<SymbolId>>,
    key: &K,
    id: &SymbolId,
) {
    if let Some(ids) = index.get_mut(key) {
        ids.retain(|other| other != id);
        if ids.is_empty() {
            index.remove(key);
        }
    }
}

fn update_membership<K: Clone + Eq + std::hash::Hash>(
    index: &mut HashMap<K, Vec<SymbolId>>,
    id: &SymbolId,
    previous: Option<&K>,
    key: &K,
) {
    if let Some(old) = previous {
        if old == key {
            return;
        }
        remove_membership(index, old, id);
    }
    index.entry(key.clone()).or_default().push(id.clone());
}

impl SymbolIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn effective_extension<'a>(&self, path: &std::path::Path, ext: &'a str) -> &'a str {
        match self.compilation_languages.get(path) {
            Some(true) => "cpp",
            Some(false) => "c",
            None => ext,
        }
    }

    pub fn insert(&mut self, mut symbol: Symbol) {
        // Intern the file path so all symbols from the same file share one Arc allocation.
        let interned = self
            .file_interner
            .entry((*symbol.file).clone())
            .or_insert_with(|| symbol.file.clone())
            .clone();
        symbol.file = interned;

        if matches!(symbol.language, Language::C | Language::Cpp) {
            self.c_family_files.insert((*symbol.file).clone());
        }
        let id = symbol.id.clone();
        let previous = self.symbols.get(&id);
        update_membership(
            &mut self.by_file,
            &id,
            previous.map(|s| s.file.as_ref()),
            symbol.file.as_ref(),
        );
        update_membership(
            &mut self.by_kind,
            &id,
            previous.map(|s| &s.kind),
            &symbol.kind,
        );
        update_membership(
            &mut self.by_language,
            &id,
            previous.map(|s| &s.language),
            &symbol.language,
        );
        if let Some(old) = previous {
            if !self.by_file.contains_key(old.file.as_ref()) {
                self.file_interner.remove(old.file.as_ref());
            }
        }
        self.symbols.insert(id, symbol);
        self.graph = NavigationGraph::default();
    }

    pub fn remove_file(&mut self, path: &PathBuf) {
        self.c_family_files.remove(path);
        if let Some(ids) = self.by_file.remove(path) {
            self.file_interner.remove(path);
            for id in &ids {
                if let Some(sym) = self.symbols.remove(id) {
                    remove_membership(&mut self.by_kind, &sym.kind, id);
                    remove_membership(&mut self.by_language, &sym.language, id);
                }
            }
        }
        self.graph = NavigationGraph::default();
    }

    pub fn rebuild_secondary_indexes(&mut self) {
        self.by_file.clear();
        self.by_kind.clear();
        self.by_language.clear();
        self.file_interner.clear();

        // Pass 1: build the interner from all unique paths present in symbols.
        for sym in self.symbols.values() {
            self.file_interner
                .entry((*sym.file).clone())
                .or_insert_with(|| sym.file.clone());
        }

        // Pass 2: point every symbol's file at the shared Arc.
        for sym in self.symbols.values_mut() {
            if let Some(interned) = self.file_interner.get(sym.file.as_ref()) {
                sym.file = interned.clone();
            }
        }

        // Pass 3: rebuild the secondary indexes.
        for sym in self.symbols.values() {
            if matches!(sym.language, Language::C | Language::Cpp) {
                self.c_family_files.insert((*sym.file).clone());
            }
            let id = sym.id.clone();
            self.by_file
                .entry((*sym.file).clone())
                .or_default()
                .push(id.clone());
            self.by_kind
                .entry(sym.kind.clone())
                .or_default()
                .push(id.clone());
            self.by_language
                .entry(sym.language.clone())
                .or_default()
                .push(id.clone());
        }
    }

    pub fn symbol_count(&self) -> usize {
        self.symbols.len()
    }

    pub fn file_count(&self) -> usize {
        self.by_file.len()
    }

    pub fn rebuild_navigation_graph(&mut self) {
        self.graph = crate::graph::build_navigation_graph(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::language::{make_symbol_id, Language, Symbol, SymbolKind};
    use std::sync::Arc;

    fn make_test_symbol(name: &str, kind: SymbolKind, file: &str) -> Symbol {
        let path = PathBuf::from(file);
        let id = make_symbol_id(&path, name, &kind);
        Symbol {
            role: crate::indexer::language::SymbolRole::Unknown,
            id,
            name: name.to_string(),
            qualified: name.to_string(),
            kind,
            language: Language::Rust,
            file: Arc::new(path),
            byte_start: 0,
            byte_end: 10,
            line_start: 1,
            line_end: 3,
            signature: None,
            doc: None,
        }
    }

    #[test]
    fn test_new_index_is_empty() {
        let index = SymbolIndex::new();
        assert_eq!(index.symbol_count(), 0);
        assert_eq!(index.file_count(), 0);
    }

    #[test]
    fn replacement_updates_each_secondary_index_once() {
        let mut index = SymbolIndex::new();
        let mut symbol = make_test_symbol("f", SymbolKind::Function, "old.rs");
        index.insert(symbol.clone());
        symbol.line_start = 42;
        index.insert(symbol.clone());
        assert_eq!(index.symbols[&symbol.id].line_start, 42);
        assert_eq!(index.by_file[&PathBuf::from("old.rs")], [symbol.id.clone()]);
        assert_eq!(index.by_kind[&SymbolKind::Function], [symbol.id.clone()]);
        assert_eq!(index.by_language[&Language::Rust], [symbol.id.clone()]);

        symbol.file = Arc::new(PathBuf::from("new.cpp"));
        symbol.kind = SymbolKind::Method;
        symbol.language = Language::Cpp;
        index.insert(symbol.clone());
        assert_eq!(index.file_count(), 1);
        assert_eq!(index.by_file[symbol.file.as_ref()], [symbol.id.clone()]);
        assert_eq!(index.by_kind.len(), 1);
        assert_eq!(index.by_kind[&SymbolKind::Method], [symbol.id.clone()]);
        assert_eq!(index.by_language.len(), 1);
        assert_eq!(index.by_language[&Language::Cpp], [symbol.id.clone()]);
        index.remove_file(symbol.file.as_ref());
        assert!(index.symbols.is_empty());
        assert!(index.by_kind.is_empty());
        assert!(index.by_language.is_empty());
        assert!(index.file_interner.is_empty());
    }

    #[test]
    fn test_insert_and_counts() {
        let mut index = SymbolIndex::new();
        index.insert(make_test_symbol("Foo", SymbolKind::Struct, "src/lib.rs"));
        index.insert(make_test_symbol("Bar", SymbolKind::Struct, "src/lib.rs"));
        index.insert(make_test_symbol(
            "baz",
            SymbolKind::Function,
            "src/other.rs",
        ));

        assert_eq!(index.symbol_count(), 3);
        assert_eq!(index.file_count(), 2);
    }

    #[test]
    fn test_by_kind_index() {
        let mut index = SymbolIndex::new();
        index.insert(make_test_symbol("Foo", SymbolKind::Struct, "a.rs"));
        index.insert(make_test_symbol("Bar", SymbolKind::Struct, "a.rs"));
        index.insert(make_test_symbol("baz", SymbolKind::Function, "a.rs"));

        assert_eq!(index.by_kind[&SymbolKind::Struct].len(), 2);
        assert_eq!(index.by_kind[&SymbolKind::Function].len(), 1);
    }

    #[test]
    fn test_by_language_index() {
        let mut index = SymbolIndex::new();
        index.insert(make_test_symbol("foo", SymbolKind::Function, "a.rs"));

        assert_eq!(index.by_language[&Language::Rust].len(), 1);
    }

    #[test]
    fn test_remove_file() {
        let mut index = SymbolIndex::new();
        let path = PathBuf::from("src/lib.rs");
        index.insert(make_test_symbol("Foo", SymbolKind::Struct, "src/lib.rs"));
        index.insert(make_test_symbol(
            "bar",
            SymbolKind::Function,
            "src/other.rs",
        ));

        index.remove_file(&path);

        assert_eq!(index.symbol_count(), 1);
        assert_eq!(index.file_count(), 1);
        assert!(!index.by_file.contains_key(&path));
        // Remaining symbol is from other.rs
        assert!(index.symbols.values().all(|s| *s.file != path));
    }

    #[test]
    fn test_remove_file_cleans_kind_index() {
        let mut index = SymbolIndex::new();
        let path = PathBuf::from("a.rs");
        index.insert(make_test_symbol("Foo", SymbolKind::Struct, "a.rs"));

        index.remove_file(&path);

        assert!(index
            .by_kind
            .get(&SymbolKind::Struct)
            .is_none_or(|v| v.is_empty()));
    }

    #[test]
    fn test_rebuild_secondary_indexes() {
        let mut index = SymbolIndex::new();
        index.insert(make_test_symbol("Foo", SymbolKind::Struct, "a.rs"));
        index.insert(make_test_symbol("bar", SymbolKind::Function, "b.rs"));

        // Corrupt secondary indexes
        index.by_file.clear();
        index.by_kind.clear();
        index.by_language.clear();

        index.rebuild_secondary_indexes();

        assert_eq!(index.file_count(), 2);
        assert_eq!(index.by_kind[&SymbolKind::Struct].len(), 1);
        assert_eq!(index.by_kind[&SymbolKind::Function].len(), 1);
    }
}
