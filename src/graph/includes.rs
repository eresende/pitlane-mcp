use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tree_sitter::Tree;

use super::normalize_path;
use crate::index::SymbolIndex;
use crate::indexer::language::{Language, Symbol, SymbolKind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IncludeKind {
    Quoted,
    System,
    Macro,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Include {
    pub line: usize,
    pub evidence: String,
    pub kind: IncludeKind,
    pub target: Option<PathBuf>,
    pub conditional: bool,
}

#[derive(Default)]
struct File {
    includes: Vec<Include>,
    conditional_offsets: HashSet<usize>,
    incomplete: bool,
}

pub(super) fn trees(
    index: &SymbolIndex,
    sources: &HashMap<PathBuf, String>,
) -> HashMap<PathBuf, Tree> {
    index
        .c_family_files
        .iter()
        .filter_map(|path| {
            let language = index
                .by_file
                .get(path)
                .and_then(|ids| ids.first())
                .and_then(|id| index.symbols.get(id))
                .map(|symbol| &symbol.language)
                .unwrap_or_else(|| {
                    if path.extension().is_some_and(|ext| ext == "c") {
                        &Language::C
                    } else {
                        &Language::Cpp
                    }
                });
            let tree = super::cpp::parse(sources.get(path)?, language)?;
            Some((path.clone(), tree))
        })
        .collect()
}

fn is_unit(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("c" | "cpp" | "cc" | "cxx" | "cu")
    )
}

fn parse(index: &SymbolIndex, path: &Path, source: &str, tree: &Tree) -> File {
    let mut file = File::default();
    let root = tree.root_node();
    let mut stack = vec![(root, false)];
    while let Some((node, conditional)) = stack.pop() {
        file.incomplete |= node.is_error() || node.is_missing();
        let conditional = conditional || matches!(node.kind(), "preproc_if" | "preproc_ifdef");
        if conditional && node.is_named() {
            file.conditional_offsets.insert(node.start_byte());
        }
        if node.kind() == "preproc_include" {
            // Tree-sitter inserts a missing newline token at the end of a
            // complete directive in a file without a trailing newline.
            file.incomplete |= node.has_error() && node.end_byte() != source.len();
            let value = node
                .child_by_field_name("path")
                .map(|n| &source[n.byte_range()]);
            let (kind, name) = match value {
                Some(value)
                    if value.starts_with('"') && value.ends_with('"') && value.len() > 1 =>
                {
                    (IncludeKind::Quoted, Some(&value[1..value.len() - 1]))
                }
                Some(value) if value.starts_with('<') && value.ends_with('>') => {
                    (IncludeKind::System, Some(&value[1..value.len() - 1]))
                }
                _ => (IncludeKind::Macro, None),
            };
            let target = name.and_then(|name| {
                let local = path.parent().filter(|_| kind == IncludeKind::Quoted);
                local
                    .into_iter()
                    .chain(std::iter::once(index.project_root.as_path()))
                    .map(|dir| normalize_path(&dir.join(name)))
                    .find(|candidate| index.c_family_files.contains(candidate))
            });
            file.includes.push(Include {
                line: node.start_position().row + 1,
                evidence: source[node.byte_range()].trim_end().to_owned(),
                kind,
                target,
                conditional,
            });
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor).map(|child| (child, conditional)));
    }
    file.includes.sort_by_key(|include| include.line);
    file
}

#[derive(Default)]
struct Closure {
    files: HashSet<PathBuf>,
    incomplete: bool,
}

/// Build-local cache. Each translation unit retains its own set of reachable
/// files even when several units include the same header.
#[derive(Default)]
pub(super) struct Visibility {
    files: HashMap<PathBuf, File>,
    parents: HashMap<PathBuf, Vec<PathBuf>>,
    closures: RefCell<HashMap<PathBuf, Closure>>,
    contexts: RefCell<HashMap<PathBuf, Vec<PathBuf>>>,
}

impl Visibility {
    pub(super) fn build(
        index: &SymbolIndex,
        sources: &HashMap<PathBuf, String>,
        trees: &HashMap<PathBuf, Tree>,
    ) -> Self {
        let mut visibility = Self::default();
        for (path, tree) in trees {
            let file = parse(index, path, &sources[path], tree);
            for include in &file.includes {
                if let Some(target) = &include.target {
                    visibility
                        .parents
                        .entry(target.clone())
                        .or_default()
                        .push(path.clone());
                }
            }
            visibility.files.insert(path.clone(), file);
        }
        visibility
    }

    pub(super) fn into_evidence(self) -> HashMap<PathBuf, Vec<Include>> {
        self.files
            .into_iter()
            .filter(|(_, file)| !file.includes.is_empty())
            .map(|(path, file)| (path, file.includes))
            .collect()
    }

    fn roots(&self, path: &Path) -> Vec<PathBuf> {
        if is_unit(path) {
            return vec![path.to_owned()];
        }
        let mut seen = HashSet::new();
        let mut pending = vec![path];
        let mut roots = Vec::new();
        while let Some(current) = pending.pop() {
            if !seen.insert(current) {
                continue;
            }
            if is_unit(current) {
                roots.push(current.to_owned());
            } else if let Some(parents) = self.parents.get(current) {
                pending.extend(parents.iter().map(PathBuf::as_path));
            }
        }
        roots.sort();
        roots
    }

    fn closure(&self, root: &Path) -> Closure {
        let mut closure = Closure::default();
        let mut pending = vec![root];
        while let Some(path) = pending.pop() {
            if !closure.files.insert(path.to_owned()) {
                continue;
            }
            let Some(file) = self.files.get(path) else {
                closure.incomplete = true;
                continue;
            };
            closure.incomplete |= file.incomplete;
            for include in &file.includes {
                closure.incomplete |= include.conditional || include.kind != IncludeKind::Quoted;
                if let Some(target) = &include.target {
                    pending.push(target);
                } else {
                    closure.incomplete = true;
                }
            }
        }
        closure
    }

    /// Keep candidates visible in at least one context. A missing or
    /// conditional include, or disagreement across units, prevents a precise call.
    pub(super) fn filter(
        &self,
        caller: &Symbol,
        offset: usize,
        matches: &mut Vec<&Symbol>,
        inherited: &HashSet<String>,
    ) -> bool {
        let mut contexts = self.contexts.borrow_mut();
        let roots = contexts
            .entry((*caller.file).clone())
            .or_insert_with(|| self.roots(&caller.file));
        let mut closures = self.closures.borrow_mut();
        let mut incomplete = false;
        let mut visible = Vec::new();
        for root in roots
            .iter()
            .chain(roots.is_empty().then_some(caller.file.as_ref()))
        {
            let closure = closures
                .entry(root.clone())
                .or_insert_with(|| self.closure(root));
            incomplete |= closure.incomplete;
            visible.push(root);
        }
        matches.retain(|candidate| {
            let count = visible
                .iter()
                .filter(|closure| {
                    closures[**closure].files.contains(candidate.file.as_ref())
                        && (!is_unit(&candidate.file)
                            || candidate.file.as_ref() == caller.file.as_ref()
                            || (!file_local(candidate) && !inherited.contains(&candidate.id)))
                })
                .count();
            if count > 0 {
                incomplete |= count != visible.len()
                    || self.conditional(candidate, candidate.byte_start)
                    || (roots.is_empty() && candidate.file != caller.file);
            }
            count > 0
        });
        incomplete || self.conditional(caller, offset) || (roots.is_empty() && matches.is_empty())
    }

    fn conditional(&self, symbol: &Symbol, offset: usize) -> bool {
        self.files
            .get(symbol.file.as_ref())
            .is_some_and(|file| file.conditional_offsets.contains(&offset))
    }
}

fn file_local(symbol: &Symbol) -> bool {
    symbol.qualified.contains("(anonymous namespace)")
        || (symbol.kind == SymbolKind::Function
            && symbol.signature.as_deref().is_some_and(|signature| {
                signature
                    .split('(')
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .any(|token| token == "static")
            }))
}
