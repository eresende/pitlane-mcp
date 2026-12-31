use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tree_sitter::Tree;

use super::normalize_path;
use crate::index::SymbolIndex;
use crate::indexer::compile_commands::Configuration;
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
    pub name: Option<String>,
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
                    let ext = path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .unwrap_or_default();
                    if index.effective_extension(path, ext) == "c" {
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

fn parse(source: &str, tree: &Tree) -> File {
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
            file.includes.push(Include {
                line: node.start_position().row + 1,
                evidence: source[node.byte_range()].trim_end().to_owned(),
                kind,
                name: name.map(str::to_owned),
                target: None,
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

impl Include {
    fn resolve(
        &self,
        from: &Path,
        configuration: &Configuration,
        files: &HashSet<PathBuf>,
    ) -> Option<PathBuf> {
        configuration.resolve_include(
            from,
            self.name.as_deref()?,
            self.kind == IncludeKind::Quoted,
            files,
        )
    }

    fn heuristic_target(&self, index: &SymbolIndex, from: &Path) -> Option<PathBuf> {
        let name = self.name.as_deref()?;
        let local = from.parent().filter(|_| self.kind == IncludeKind::Quoted);
        local
            .into_iter()
            .chain(std::iter::once(index.project_root.as_path()))
            .map(|dir| normalize_path(&dir.join(name)))
            .find(|candidate| index.c_family_files.contains(candidate))
    }
}

/// Resolve an inclusion chain using one unit's search paths throughout.
fn configured_closure(
    unit: &Path,
    configuration: &Configuration,
    eligible: &HashSet<PathBuf>,
    mut visit: impl FnMut(&Path, &Configuration, &HashSet<PathBuf>, &mut Vec<PathBuf>) -> bool,
) -> Closure {
    let mut closure = Closure::default();
    let mut pending = vec![unit.to_path_buf()];
    while let Some(path) = pending.pop() {
        if closure.files.insert(path.clone()) {
            closure.incomplete |= visit(&path, configuration, eligible, &mut pending);
        }
    }
    closure
}

/// Follow a unit's literal includes before choosing the grammar for ambiguous
/// headers. The provider may be a revision snapshot. Each file's directives are
/// extracted once, while path lookup is repeated under each unit's configuration.
pub(crate) fn infer_headers(
    files: &[PathBuf],
    configurations: &BTreeMap<PathBuf, Configuration>,
    languages: &mut BTreeMap<PathBuf, bool>,
    source: impl Fn(&Path) -> Option<String>,
) {
    if configurations.is_empty() {
        return;
    }
    let eligible: HashSet<_> = files
        .iter()
        .filter(|path| crate::indexer::is_c_family_file(path))
        .cloned()
        .collect();
    let mut directives = HashMap::new();
    for (unit, configuration) in configurations {
        if !is_unit(unit) {
            continue;
        }
        let Some(cpp) = configuration.is_cpp().or_else(|| {
            crate::indexer::c_family_is_cpp(unit.extension()?.to_str()?, [] as [&str; 0])
        }) else {
            continue;
        };
        let closure = configured_closure(
            unit,
            configuration,
            &eligible,
            |path, config, eligible, pending| {
                let includes = directives.entry(path.to_owned()).or_insert_with(|| {
                    source(path)
                        .and_then(|text| {
                            let tree = super::cpp::parse(&text, &Language::Cpp)?;
                            Some(parse(&text, &tree).includes)
                        })
                        .unwrap_or_default()
                });
                pending.extend(
                    includes
                        .iter()
                        .filter_map(|include| include.resolve(path, config, eligible)),
                );
                false
            },
        );
        for path in closure.files {
            if path.extension().is_some_and(|ext| ext == "h")
                && configurations
                    .get(&path)
                    .is_none_or(|config| config.language.is_none())
            {
                // A shared header has one symbol inventory. Prefer the C++ grammar
                // for mixed consumers and keep separate visibility per unit.
                *languages.entry(path).or_default() |= cpp;
            }
        }
    }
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
    configured_units: HashSet<PathBuf>,
    configured_roots: HashMap<PathBuf, Vec<PathBuf>>,
    configured_targets: HashMap<(PathBuf, usize), Option<PathBuf>>,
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
            let mut file = parse(&sources[path], tree);
            for include in &mut file.includes {
                include.target = include.heuristic_target(index, path);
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
        visibility.configure(index);
        visibility
    }

    fn configure(&mut self, index: &SymbolIndex) {
        for (unit, configuration) in &index.compilation_configurations {
            if !is_unit(unit) {
                continue;
            }
            self.configured_units.insert(unit.clone());
            let closure = configured_closure(
                unit,
                configuration,
                &index.c_family_files,
                |path, config, eligible, pending| {
                    if !is_unit(path) {
                        self.configured_roots
                            .entry(path.to_owned())
                            .or_default()
                            .push(unit.clone());
                    }
                    let Some(file) = self.files.get(path) else {
                        return true;
                    };
                    let mut incomplete = file.incomplete;
                    for (offset, include) in file.includes.iter().enumerate() {
                        let target = include.resolve(path, config, eligible);
                        incomplete |= include.conditional || target.is_none();
                        if let Some(target) = &target {
                            pending.push(target.clone());
                        }
                        // A shared directive has no unique target when units disagree.
                        self.configured_targets
                            .entry((path.to_owned(), offset))
                            .and_modify(|previous| {
                                if *previous != target {
                                    *previous = None;
                                }
                            })
                            .or_insert(target);
                    }
                    incomplete
                },
            );
            self.closures.get_mut().insert(unit.clone(), closure);
        }
    }

    pub(super) fn into_evidence(mut self) -> HashMap<PathBuf, Vec<Include>> {
        for ((path, offset), target) in self.configured_targets {
            if let Some(file) = self.files.get_mut(&path) {
                file.includes[offset].target = target;
            }
        }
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
        let mut roots = self.configured_roots.get(path).cloned().unwrap_or_default();
        while let Some(current) = pending.pop() {
            if !seen.insert(current) {
                continue;
            }
            if is_unit(current) {
                if !self.configured_units.contains(current) {
                    roots.push(current.to_owned());
                }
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
                    || candidate.language != caller.language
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
