use std::collections::{HashMap, HashSet};
use std::path::Path;

use tree_sitter::{Node, Parser};

use crate::index::SymbolIndex;
use crate::indexer::language::{Language, Symbol, SymbolId, SymbolKind, SymbolRole};

use super::super::DeclarationLink;

#[derive(Default)]
struct Group<'a> {
    declarations: Vec<&'a Symbol>,
    definitions: Vec<&'a Symbol>,
    local_files: HashSet<&'a Path>,
}

// The key is independent of occurrence IDs. Keep token boundaries so e.g.
// "unsigned long" and "unsignedlong" cannot collide.
fn signature(
    parser: &mut Parser,
    language: &Language,
    kind: &SymbolKind,
    header: &str,
) -> Option<(Vec<String>, bool)> {
    let mut source = format!("{header};");
    let mut tree = parser.parse(&source, None)?;
    // Class-only specifiers and unqualified constructors require a class context.
    let wrapped = *kind == SymbolKind::Method
        && (tree.root_node().has_error()
            || tree.root_node().named_child(0)?.kind() != "declaration");
    if wrapped {
        source = format!("struct Scope {{ {header}; }};");
        tree = parser.parse(&source, None)?;
    }
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let declaration = if wrapped {
        root.named_child(0)?
            .child_by_field_name("body")?
            .named_child(0)?
    } else {
        root.named_child(0)?
    };
    if !matches!(declaration.kind(), "declaration" | "field_declaration") {
        return None;
    }
    let mut declarator = declaration.child_by_field_name("declarator")?;
    while matches!(
        declarator.kind(),
        "pointer_declarator" | "reference_declarator"
    ) {
        declarator = declarator
            .child_by_field_name("declarator")
            .or_else(|| declarator.named_child(0))?;
    }
    if declarator.kind() != "function_declarator" {
        return None;
    }
    let name = declarator.child_by_field_name("declarator")?;
    if !matches!(
        name.kind(),
        "identifier"
            | "field_identifier"
            | "qualified_identifier"
            | "destructor_name"
            | "operator_name"
    ) {
        return None;
    }
    let params = declarator.child_by_field_name("parameters")?;
    if *language == Language::C
        && params
            .named_children(&mut params.walk())
            .all(|child| child.is_extra())
    {
        // An empty parameter list in C may mean unspecified arguments.
        return None;
    }
    let mut tokens = Vec::new();
    let mut is_static = false;
    let mut cursor = declaration.walk();
    for child in declaration.children(&mut cursor) {
        if child.kind() == "storage_class_specifier" {
            match &source[child.byte_range()] {
                "static" => is_static = true,
                "extern" | "inline" => (),
                _ => return None,
            }
        } else if !matches!(
            child.kind(),
            "virtual" | "explicit" | ";" | "pure_virtual_clause"
        ) {
            collect_tokens(child, &source, name, &mut tokens)?;
        }
    }
    Some((tokens, is_static))
}

fn collect_tokens(node: Node, source: &str, name: Node, tokens: &mut Vec<String>) -> Option<()> {
    if node == name || node.is_extra() || node.kind() == "virtual_specifier" {
        return Some(());
    }
    if matches!(
        node.kind(),
        "parameter_declaration" | "optional_parameter_declaration"
    ) {
        // Drop the complete default expression, including nested calls and commas.
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "=" {
                break;
            }
            if node.child_by_field_name("declarator") == Some(child) {
                parameter_declarator(child, source, tokens)?;
            } else {
                collect_tokens(child, source, name, tokens)?;
            }
        }
        return Some(());
    }
    if matches!(
        node.kind(),
        "template_declaration"
            | "requires_clause"
            | "attribute_specifier"
            | "attribute_declaration"
    ) {
        return None;
    }
    if node.child_count() == 0 {
        tokens.push(source[node.byte_range()].to_owned());
    } else {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            collect_tokens(child, source, name, tokens)?;
        }
    }
    Some(())
}

// A parameter name occurs only at the end of the declarator chain. Retain
// type identifiers, pointer qualifiers and reference operators.
fn parameter_declarator(node: Node, source: &str, tokens: &mut Vec<String>) -> Option<()> {
    match node.kind() {
        "identifier" | "field_identifier" | "comment" => (),
        "pointer_declarator"
        | "abstract_pointer_declarator"
        | "reference_declarator"
        | "abstract_reference_declarator" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                parameter_declarator(child, source, tokens)?;
            }
        }
        "*" | "&" | "&&" | "type_qualifier" => tokens.push(source[node.byte_range()].to_owned()),
        _ => return None,
    }
    Some(())
}

pub(in crate::graph) fn match_declarations(
    index: &SymbolIndex,
    file_local: &mut HashSet<SymbolId>,
) -> HashMap<SymbolId, DeclarationLink> {
    let mut links = HashMap::new();
    for language in [Language::C, Language::Cpp] {
        let Some(ids) = index.by_language.get(&language) else {
            continue;
        };
        // Avoid reparsing headers for names with no indexed declarations.
        let declared: HashSet<_> = ids
            .iter()
            .filter_map(|id| index.symbols.get(id))
            .filter(|s| s.role == SymbolRole::Declaration)
            .map(|s| (&s.qualified, &s.kind))
            .collect();
        if declared.is_empty() {
            continue;
        }
        let mut parser = Parser::new();
        let grammar = match language {
            Language::C => tree_sitter_c::LANGUAGE.into(),
            _ => tree_sitter_cpp::LANGUAGE.into(),
        };
        if parser.set_language(&grammar).is_err() {
            continue;
        }
        let mut groups = HashMap::new();
        for symbol in ids.iter().filter_map(|id| index.symbols.get(id)) {
            if !declared.contains(&(&symbol.qualified, &symbol.kind)) {
                continue;
            }
            if symbol.role == SymbolRole::Declaration {
                links.insert(symbol.id.clone(), DeclarationLink::Unsupported);
            }
            let (tokens, is_static) =
                match symbol.kind {
                    SymbolKind::Function | SymbolKind::Method => {
                        let Some(key) = symbol.signature.as_deref().and_then(|header| {
                            signature(&mut parser, &language, &symbol.kind, header)
                        }) else {
                            continue;
                        };
                        key
                    }
                    SymbolKind::Class | SymbolKind::Struct | SymbolKind::Enum => {
                        if symbol
                            .signature
                            .as_deref()
                            .is_some_and(|s| s.starts_with("template"))
                        {
                            continue;
                        }
                        (Vec::new(), false)
                    }
                    _ => continue,
                };
            let group = groups
                .entry((&symbol.qualified, &symbol.kind, tokens))
                .or_insert_with(Group::default);
            if symbol.qualified.contains("(anonymous ")
                || (is_static && symbol.kind == SymbolKind::Function)
            {
                group.local_files.insert(symbol.file.as_path());
            }
            match symbol.role {
                SymbolRole::Declaration => group.declarations.push(symbol),
                SymbolRole::Definition => group.definitions.push(symbol),
                SymbolRole::Unknown => (),
            }
        }
        for group in groups.into_values() {
            let mut definitions = HashMap::new();
            for symbol in group.definitions {
                let file = symbol.file.as_path();
                let key = group.local_files.contains(file).then_some(file);
                if key.is_some() {
                    file_local.insert(symbol.id.clone());
                }
                definitions
                    .entry(key)
                    .and_modify(|link| *link = DeclarationLink::Ambiguous)
                    .or_insert_with(|| DeclarationLink::Linked(symbol.id.clone()));
            }
            for symbol in group.declarations {
                let file = symbol.file.as_path();
                let key = group.local_files.contains(file).then_some(file);
                if key.is_some() {
                    file_local.insert(symbol.id.clone());
                }
                let link = definitions
                    .get(&key)
                    .cloned()
                    .unwrap_or(DeclarationLink::External);
                links.insert(symbol.id.clone(), link);
            }
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{build_navigation_graph_with_source, EdgeRelation, EdgeResolution};
    use crate::indexer::language::LanguageParser;
    use crate::indexer::{c::CParser, cpp::CppParser};

    fn add(index: &mut SymbolIndex, file: &str, source: &str) {
        let mut parser = Parser::new();
        let (grammar, extractor): (_, &dyn LanguageParser) =
            if file.ends_with(".c") || file.ends_with(".h") {
                (tree_sitter_c::LANGUAGE.into(), &CParser)
            } else {
                (tree_sitter_cpp::LANGUAGE.into(), &CppParser)
            };
        parser.set_language(&grammar).unwrap();
        let tree = parser.parse(source, None).unwrap();
        for symbol in extractor.extract_symbols(source.as_bytes(), &tree, Path::new(file)) {
            index.insert(symbol);
        }
    }

    fn declarations(index: &SymbolIndex) -> impl Iterator<Item = &Symbol> {
        index
            .symbols
            .values()
            .filter(|s| s.role == SymbolRole::Declaration)
    }

    #[test]
    fn c_prototypes_link_both_ways_and_calls_resolve_once_in_snapshots() {
        let mut index = SymbolIndex::new();
        let header = "extern int sum(const int *a, int n);\nint sum(const int *, int);";
        let implementation = "int sum(const int *values, int size) { return values[0]; }\nint run(void) { return sum(0, 0); }";
        add(&mut index, "api.h", header);
        add(&mut index, "api.c", implementation);
        let graph = build_navigation_graph_with_source(&index, |s| {
            Ok(if s.ends_with("api.h") {
                header
            } else {
                implementation
            }
            .to_owned())
        });
        let target = index
            .symbols
            .values()
            .find(|s| s.name == "sum" && s.role == SymbolRole::Definition)
            .unwrap();
        let caller = index.symbols.values().find(|s| s.name == "run").unwrap();
        assert_eq!(graph.declaration_links.len(), 2);
        for declaration in declarations(&index) {
            assert_eq!(
                graph.declaration_links[&declaration.id],
                DeclarationLink::Linked(target.id.clone())
            );
            for (from, to) in [(declaration, target), (target, declaration)] {
                let edge = graph.outgoing[&from.id]
                    .iter()
                    .find(|edge| edge.symbol_id == to.id)
                    .unwrap();
                assert_eq!(edge.relation, EdgeRelation::References);
                assert!(edge.evidence.starts_with("matching "));
                assert!(graph.incoming[&to.id]
                    .iter()
                    .any(|edge| edge.symbol_id == from.id));
            }
        }
        let calls = &graph.outgoing[&caller.id];
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].symbol_id, target.id);
        assert_eq!(calls[0].resolution, EdgeResolution::Resolved);
        assert_eq!(calls[0].relation, EdgeRelation::Calls);
    }

    #[test]
    fn cpp_methods_keep_overloads_qualifiers_and_default_expressions_distinct() {
        let mut index = SymbolIndex::new();
        add(
            &mut index,
            "api.hpp",
            r#"
            namespace ns {
                struct Box {
                    int get(int n = default_value(1, 2)) const &;
                    int get(int n) &&;
                    int get(double d) const &;
                    static void run(const Box& item);
                    Box();
                    ~Box();
                };
                struct Item;
                int header_only(int x);
                inline int header_only(int x) { return x; }
            }
        "#,
        );
        add(
            &mut index,
            "api.cpp",
            r#"
            int ns::Box::get(int a) const & { return a; }
            int ns::Box::get(int b) && { return b; }
            int ns::Box::get(double value) const & { return 0; }
            void ns::Box::run(const Box &other) {}
            ns::Box::Box() {}
            ns::Box::~Box() {}
            namespace ns { struct Item {}; }
        "#,
        );
        let links = match_declarations(&index, &mut HashSet::new());
        assert_eq!(links.len(), 8);
        let mut targets = HashSet::new();
        for declaration in declarations(&index) {
            let DeclarationLink::Linked(id) = &links[&declaration.id] else {
                panic!("{:?}: {:?}", declaration.signature, links[&declaration.id]);
            };
            assert!(targets.insert(id));
            assert_eq!(index.symbols[id].qualified, declaration.qualified);
            let target = &index.symbols[id];
            if declaration.name == "header_only" {
                assert!(target.file.ends_with("api.hpp"));
            } else {
                assert!(target.file.ends_with("api.cpp"));
            }
            if declaration.name == "get" {
                let header = declaration.signature.as_deref().unwrap();
                let implementation = target.signature.as_deref().unwrap();
                for qualifier in ["int ", "double", "const &", "&&"] {
                    assert_eq!(
                        header.contains(qualifier),
                        implementation.contains(qualifier)
                    );
                }
            }
        }
    }

    #[test]
    fn incompatible_and_file_local_declarations_stay_separate() {
        let mut index = SymbolIndex::new();
        add(
            &mut index,
            "api.hpp",
            r#"
            static int local(int);
            namespace { void hidden(); }
            namespace other { int scoped(int); }
            int external(int);
            int duplicate(int);
            int mixed(int);
            struct M { int read() const &; int write() &&; };
            template<typename T> T generic(T);
        "#,
        );
        add(
            &mut index,
            "api.cpp",
            r#"
            static int local(int n) { return n; }
            namespace { void hidden() {} }
            int scoped(int n) { return n; }
            int M::read() & { return 1; }
            int M::write() const && { return 1; }
            int external(double n) { return 0; }
            int duplicate(int n) { return n; }
        "#,
        );
        add(
            &mut index,
            "other.cpp",
            "int duplicate(int x) { return x; }",
        );
        add(&mut index, "other.c", "int mixed(int n) { return n; }");
        let links = match_declarations(&index, &mut HashSet::new());
        for declaration in declarations(&index) {
            let expected = match declaration.name.as_str() {
                "duplicate" => DeclarationLink::Ambiguous,
                "generic" => DeclarationLink::Unsupported,
                _ => DeclarationLink::External,
            };
            assert_eq!(links[&declaration.id], expected, "{}", declaration.name);
        }
    }

    #[test]
    fn static_prototype_restricts_definition_even_when_static_is_omitted() {
        let mut index = SymbolIndex::new();
        let source =
            "static int local(int); int local(int x) { return x; } int run() { return local(1); }";
        let other = "int other() { return local(1); }";
        add(&mut index, "api.cpp", source);
        add(&mut index, "other.cpp", other);
        let graph = build_navigation_graph_with_source(&index, |s| {
            Ok(if s.ends_with("api.cpp") {
                source
            } else {
                other
            }
            .to_owned())
        });
        let caller = index.symbols.values().find(|s| s.name == "run").unwrap();
        let outside = index.symbols.values().find(|s| s.name == "other").unwrap();
        assert_eq!(graph.outgoing[&caller.id][0].relation, EdgeRelation::Calls);
        assert!(!graph.outgoing.contains_key(&outside.id));
        assert_eq!(
            graph.unresolved_calls[&outside.id][0].reason,
            "no_visible_target"
        );
    }

    #[test]
    fn declaration_only_calls_remain_unresolved() {
        let mut index = SymbolIndex::new();
        let source = "int external(int); template<typename T> T generic(T); int run() { return external(1) + generic(2); }";
        add(&mut index, "api.cpp", source);
        let graph = build_navigation_graph_with_source(&index, |_| Ok(source.to_owned()));
        let caller = index.symbols.values().find(|s| s.name == "run").unwrap();
        assert!(!graph.outgoing.contains_key(&caller.id));
        let reasons: HashSet<_> = graph.unresolved_calls[&caller.id]
            .iter()
            .map(|call| call.reason.as_str())
            .collect();
        assert_eq!(
            reasons,
            HashSet::from(["external_declaration", "unsupported_declaration"])
        );
    }

    #[test]
    fn incremental_replacements_remove_stale_links() {
        let mut index = SymbolIndex::new();
        add(&mut index, "api.hpp", "int f(int);");
        let id = declarations(&index).next().unwrap().id.clone();
        let build =
            |index: &SymbolIndex| build_navigation_graph_with_source(index, |_| Ok(String::new()));
        add(&mut index, "api.cpp", "int f(int n) { return n; }");
        index.graph = build(&index);
        assert!(matches!(
            index.graph.declaration_links[&id],
            DeclarationLink::Linked(_)
        ));
        index.remove_file(&"api.cpp".into());
        assert!(!index.graph.built);
        add(&mut index, "api.cpp", "int f(double n) { return 0; }");
        index.graph = build(&index);
        assert_eq!(
            index.graph.declaration_links[&id],
            DeclarationLink::External
        );
        assert!(!index.graph.outgoing.contains_key(&id));
        index.remove_file(&"api.cpp".into());
        assert_eq!(
            build(&index).declaration_links[&id],
            DeclarationLink::External
        );
    }

    #[test]
    fn included_declaration_resolves_to_external_definition_only_when_visible() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, source) in [
            ("api.h", "int work(int);"),
            ("api.c", "int work(int x) { return x; }"),
            (
                "main.c",
                "#include \"api.h\"\nint run(void) { return work(1); }",
            ),
            ("other.c", "int outside(void) { return work(1); }"),
        ] {
            std::fs::write(root.join(name), source).unwrap();
        }
        let indexer =
            crate::indexer::Indexer::new(crate::indexer::registry::build_default_registry());
        let (index, _) = indexer.index_project(root, &[]).unwrap();
        let caller = index.symbols.values().find(|s| s.name == "run").unwrap();
        let outside = index
            .symbols
            .values()
            .find(|s| s.name == "outside")
            .unwrap();
        let edge = &index.graph.outgoing[&caller.id][0];
        assert_eq!(edge.relation, crate::graph::EdgeRelation::Calls);
        assert!(index.symbols[&edge.symbol_id].file.ends_with("api.c"));
        assert!(!index.graph.outgoing.contains_key(&outside.id));
    }
}
