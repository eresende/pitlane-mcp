use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tree_sitter::{Node, Tree};

use super::c_family::{declaration_signature, header_node, is_forward, is_function, occurrence_id};
use crate::indexer::language::{Language, LanguageParser, Symbol, SymbolKind, SymbolRole};

/// Bump when C++ extraction changes which symbols or identities are persisted.
pub const IDENTITY_VERSION: u32 = 2;

pub struct CppParser;

impl LanguageParser for CppParser {
    fn language(&self) -> Language {
        Language::Cpp
    }

    fn extensions(&self) -> &[&str] {
        // CUDA sources are parsed with the C++ grammar: `.cu`/`.cuh` are
        // syntactic C++ only, never CUDA semantics.
        &[
            "cpp", "cc", "cxx", "hpp", "hxx", "hh", "ipp", "tpp", "inl", "cu", "cuh",
        ]
    }

    fn extract_symbols(&self, source: &[u8], tree: &Tree, path: &Path) -> Vec<Symbol> {
        let mut extractor = Extractor {
            source,
            file: Arc::new(path.to_path_buf()),
            symbols: Vec::new(),
            occurrences: HashMap::new(),
            anonymous_types: HashMap::new(),
        };
        extractor.visit(tree.root_node(), "", false);
        extractor.symbols
    }
}

fn node_text<'a>(source: &'a [u8], node: Node) -> &'a str {
    node.utf8_text(source).unwrap_or("")
}

/// Keep the entire syntactic header, including template parameters and
/// qualifiers. Constructor initializers and function bodies are implementation.
fn signature(source: &[u8], node: Node) -> String {
    let start = header_node(node);
    let mut cursor = node.walk();
    let end = node
        .children(&mut cursor)
        .find(|child| {
            matches!(
                child.kind(),
                "field_initializer_list" | "compound_statement" | "try_statement"
            )
        })
        .or_else(|| node.child_by_field_name("body"))
        .map_or(node.end_byte(), |child| child.start_byte());
    String::from_utf8_lossy(&source[start.start_byte()..end])
        .trim()
        .trim_end_matches(';')
        .trim_end()
        .to_owned()
}

fn qualify(scope: &str, name: &str) -> String {
    if let Some(global) = name.strip_prefix("::") {
        global.to_owned()
    } else if scope.is_empty() {
        name.to_owned()
    } else {
        format!("{scope}::{name}")
    }
}

/// Returns the immediately preceding doc comment (`/** ... */` or `///`), if any.
fn get_doc_comment(source: &[u8], node: Node) -> Option<String> {
    let parent = node.parent()?;
    let mut cursor = parent.walk();
    let mut prev_nodes: Vec<Node> = Vec::new();

    for child in parent.children(&mut cursor) {
        if child.id() == node.id() {
            break;
        }
        prev_nodes.push(child);
    }

    for sibling in prev_nodes.iter().rev() {
        if sibling.kind() == "comment" {
            let text = node_text(source, *sibling);
            if text.starts_with("/**") || text.starts_with("///") {
                return Some(text.to_string());
            }
            break;
        } else if !sibling.is_extra() {
            break;
        }
    }

    None
}

/// Returns `(byte_end, line_end)` for a C++ class or struct node.
///
/// For classes/structs with inline method definitions, trims to just the header
/// line so that `get_symbol` returns only the declaration, not the full body.
/// Classes/structs with no inline methods (field-only or empty) are returned
/// at full extent.
fn class_symbol_end(source: &[u8], node: Node) -> (usize, u32) {
    let full = (node.end_byte(), node.end_position().row as u32 + 1);

    let Some(body) = node.child_by_field_name("body") else {
        return full;
    };

    let has_methods = {
        let mut cursor = body.walk();
        let x = body
            .children(&mut cursor)
            .any(|child| child.kind() == "function_definition");
        x
    };

    if !has_methods {
        return full;
    }

    // Trim to end of the header line (the line containing the opening `{`).
    let body_start_byte = body.start_byte();
    let body_start_row = body.start_position().row;
    let after_open = &source[body_start_byte..node.end_byte()];
    for (i, &b) in after_open.iter().enumerate() {
        if b == b'\n' {
            return (body_start_byte + i + 1, body_start_row as u32 + 1);
        }
    }

    full
}

/// Recursively unwrap declarator chains to find the innermost name.
/// Returns `(simple_name, qualified_name)`.
///
/// For plain identifiers: `("foo", "foo")`
/// For qualified identifiers (`MyClass::method`): `("method", "MyClass::method")`
fn declarator_name(source: &[u8], node: Node) -> Option<(String, String)> {
    match node.kind() {
        "identifier" | "field_identifier" | "type_identifier" => {
            let name = node_text(source, node).to_string();
            Some((name.clone(), name))
        }
        "qualified_identifier" => {
            let (simple, name) = declarator_name(source, node.child_by_field_name("name")?)?;
            let scope = node
                .child_by_field_name("scope")
                .map_or("", |n| node_text(source, n));
            Some((simple, format!("{scope}::{name}")))
        }
        "template_function" | "template_method" | "template_type" => {
            let name = node.child_by_field_name("name")?;
            Some((
                node_text(source, name).to_owned(),
                node_text(source, node).to_owned(),
            ))
        }
        "operator_cast" => {
            let mut inner = node.child_by_field_name("declarator")?;
            while inner.kind() != "abstract_function_declarator" {
                inner = inner.child_by_field_name("declarator")?;
            }
            let name = String::from_utf8_lossy(&source[node.start_byte()..inner.start_byte()])
                .trim()
                .to_owned();
            Some((name.clone(), name))
        }
        "destructor_name" | "operator_name" => {
            let name = node_text(source, node).to_string();
            Some((name.clone(), name))
        }
        "reference_declarator" | "parenthesized_declarator" => {
            let mut cursor = node.walk();
            let inner = node.named_children(&mut cursor).find(|n| !n.is_extra())?;
            declarator_name(source, inner)
        }
        _ => node
            .child_by_field_name("declarator")
            .and_then(|d| declarator_name(source, d)),
    }
}

struct Extractor<'a> {
    source: &'a [u8],
    file: Arc<PathBuf>,
    symbols: Vec<Symbol>,
    occurrences: HashMap<String, usize>,
    anonymous_types: HashMap<String, usize>,
}

impl Extractor<'_> {
    fn push(&mut self, node: Node, name: String, qualified: String, kind: SymbolKind) {
        let role = if (matches!(
            kind,
            SymbolKind::Class | SymbolKind::Struct | SymbolKind::Enum
        ) && node.child_by_field_name("body").is_none())
            || (node.kind() == "function_definition"
                && node
                    .named_children(&mut node.walk())
                    .any(|n| n.kind() == "pure_virtual_clause"))
        {
            SymbolRole::Declaration
        } else {
            SymbolRole::Definition
        };
        self.push_header(
            node,
            name,
            qualified,
            kind,
            role,
            signature(self.source, node),
        );
    }

    fn push_header(
        &mut self,
        node: Node,
        name: String,
        qualified: String,
        kind: SymbolKind,
        role: SymbolRole,
        header: String,
    ) {
        let id = occurrence_id(
            &mut self.occurrences,
            &self.file,
            &qualified,
            &kind,
            role,
            &header,
        );
        let start = if role == SymbolRole::Declaration {
            header_node(node)
        } else {
            node
        };
        let is_type = matches!(kind, SymbolKind::Class | SymbolKind::Struct);
        let (byte_end, line_end) = if is_type {
            class_symbol_end(self.source, node)
        } else {
            (node.end_byte(), node.end_position().row as u32 + 1)
        };
        self.symbols.push(Symbol {
            role,
            id,
            name,
            qualified,
            kind,
            language: Language::Cpp,
            file: self.file.clone(),
            byte_start: start.start_byte(),
            byte_end,
            line_start: start.start_position().row as u32 + 1,
            line_end,
            signature: Some(header),
            doc: is_type
                .then(|| get_doc_comment(self.source, node))
                .flatten(),
        });
    }

    fn visit(&mut self, node: Node, scope: &str, in_class: bool) {
        match node.kind() {
            "declaration" | "field_declaration" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    self.visit(ty, scope, in_class);
                }
                let mut cursor = node.walk();
                for decl in node
                    .children_by_field_name("declarator", &mut cursor)
                    .filter(|n| is_function(*n))
                {
                    let Some((simple, name)) = declarator_name(self.source, decl) else {
                        continue;
                    };
                    let kind = if in_class || name.contains("::") {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    self.push_header(
                        node,
                        simple,
                        qualify(scope, &name),
                        kind,
                        SymbolRole::Declaration,
                        declaration_signature(self.source, node, decl),
                    );
                }
            }
            "function_definition" | "type_definition" => {
                let Some(decl) = node.child_by_field_name("declarator") else {
                    return;
                };
                if node.kind() == "function_definition" && !is_function(decl) {
                    return;
                }
                let Some((simple, name)) = declarator_name(self.source, decl) else {
                    return;
                };
                let kind = if node.kind() == "type_definition" {
                    SymbolKind::TypeAlias
                } else if in_class || name.contains("::") {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                self.push(node, simple, qualify(scope, &name), kind);
            }
            "namespace_definition" => {
                let Some(body) = node.child_by_field_name("body") else {
                    return;
                };
                let name = node
                    .child_by_field_name("name")
                    .map(|n| {
                        node_text(self.source, n)
                            .split("::")
                            .map(str::trim)
                            .collect::<Vec<_>>()
                            .join("::")
                    })
                    .unwrap_or_else(|| "(anonymous namespace)".to_owned());
                self.visit(body, &qualify(scope, &name), false);
            }
            "class_specifier" | "struct_specifier" => {
                let kind = if node.kind() == "class_specifier" {
                    SymbolKind::Class
                } else {
                    SymbolKind::Struct
                };
                let body = node.child_by_field_name("body");
                if body.is_none() && !is_forward(node) {
                    return;
                }
                let qualified = if let Some(name) = node.child_by_field_name("name") {
                    let Some((simple, name)) = declarator_name(self.source, name) else {
                        return;
                    };
                    let qualified = qualify(scope, &name);
                    self.push(node, simple, qualified.clone(), kind);
                    qualified
                } else {
                    let count = self
                        .anonymous_types
                        .entry(qualify(scope, &kind.to_string()))
                        .or_default();
                    *count += 1;
                    qualify(scope, &format!("(anonymous {kind} {count})"))
                };
                if let Some(body) = body {
                    self.visit(body, &qualified, true);
                }
            }
            "enum_specifier" => {
                if node.child_by_field_name("body").is_none() && !is_forward(node) {
                    return;
                }
                if let Some(name) = node.child_by_field_name("name") {
                    let name = node_text(self.source, name);
                    self.push(
                        node,
                        name.to_owned(),
                        qualify(scope, name),
                        SymbolKind::Enum,
                    );
                }
            }
            "preproc_def" | "preproc_function_def" => {
                if let Some(name) = node.child_by_field_name("name") {
                    let name = node_text(self.source, name);
                    self.push(node, name.to_owned(), name.to_owned(), SymbolKind::Macro);
                }
            }
            "compound_statement" | "enumerator_list" => {}
            _ => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.visit(child, scope, in_class);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::language::SymbolKind;

    fn parse_and_extract(source: &[u8]) -> Vec<Symbol> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_cpp::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        CppParser.extract_symbols(source, &tree, Path::new("test.cpp"))
    }

    #[test]
    fn header_declarations_preserve_scope_signatures_and_occurrences() {
        let source = r#"namespace api {
class Handle;
template<class T> struct Box;
enum class State : int;
struct Reader {
    struct Result;
    Reader();
    virtual ~Reader() = 0;
    virtual int read(
        int value) const & noexcept = 0;
    int read(double value);
    int operator()(int);
    explicit operator bool() const;
    int (*callback)(int);
    void reset() = delete;
};
template<class T>
T convert(T value);
#ifdef FEATURE
void run(int);
#else
void run(int);
#endif
void run(int) {}
void (*handler)(int);
struct Other *value;
}"#;
        let symbols = parse_and_extract(source.as_bytes());
        let names: Vec<_> = symbols.iter().map(|s| s.qualified.as_str()).collect();
        assert_eq!(
            names,
            [
                "api::Handle",
                "api::Box",
                "api::State",
                "api::Reader",
                "api::Reader::Result",
                "api::Reader::Reader",
                "api::Reader::~Reader",
                "api::Reader::read",
                "api::Reader::read",
                "api::Reader::operator()",
                "api::Reader::operator bool",
                "api::Reader::reset",
                "api::convert",
                "api::run",
                "api::run",
                "api::run"
            ]
        );
        for (i, sym) in symbols.iter().enumerate() {
            assert_eq!(sym.language, Language::Cpp);
            assert_eq!(
                sym.role,
                if [3, 11, 15].contains(&i) {
                    SymbolRole::Definition
                } else {
                    SymbolRole::Declaration
                }
            );
        }
        assert_eq!(symbols[7].kind, SymbolKind::Method);
        assert_eq!(
            symbols[7].signature.as_deref(),
            Some("virtual int read(\n        int value) const & noexcept = 0")
        );
        assert_eq!(symbols[12].kind, SymbolKind::Function);
        assert_eq!(
            symbols[12].signature.as_deref(),
            Some("template<class T>\nT convert(T value)")
        );
        assert_eq!(symbols[12].line_start, 17);
        let shifted = parse_and_extract(format!("// unrelated\n{source}").as_bytes());
        let mut index = crate::index::SymbolIndex::new();
        for (old, new) in symbols.iter().zip(&shifted) {
            assert_eq!(old.id, new.id);
            index.insert(old.clone());
        }
        assert_eq!(index.symbol_count(), symbols.len());
    }

    #[test]
    fn test_extract_function() {
        let symbols = parse_and_extract(b"int add(int a, int b) { return a + b; }");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "add");
        assert!(matches!(symbols[0].kind, SymbolKind::Function));
    }

    #[test]
    fn test_extract_class_and_methods() {
        let source = b"\
class Greeter {\n\
public:\n\
    void hello() {}\n\
    void bye() {}\n\
};\n";
        let symbols = parse_and_extract(source);

        let class_sym = symbols
            .iter()
            .find(|s| matches!(s.kind, SymbolKind::Class))
            .unwrap();
        assert_eq!(class_sym.name, "Greeter");

        let methods: Vec<_> = symbols
            .iter()
            .filter(|s| matches!(s.kind, SymbolKind::Method))
            .collect();
        assert_eq!(methods.len(), 2);
        assert!(methods.iter().any(|m| m.qualified == "Greeter::hello"));
        assert!(methods.iter().any(|m| m.qualified == "Greeter::bye"));
    }

    #[test]
    fn test_extract_struct_with_methods() {
        let source = b"\
struct Point {\n\
    int x, y;\n\
    int sum() { return x + y; }\n\
};\n";
        let symbols = parse_and_extract(source);

        let struct_sym = symbols
            .iter()
            .find(|s| matches!(s.kind, SymbolKind::Struct))
            .unwrap();
        assert_eq!(struct_sym.name, "Point");

        let method = symbols
            .iter()
            .find(|s| matches!(s.kind, SymbolKind::Method))
            .unwrap();
        assert_eq!(method.qualified, "Point::sum");
    }

    #[test]
    fn test_extract_out_of_class_method() {
        let source = b"void Greeter::hello() {}";
        let symbols = parse_and_extract(source);
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "hello");
        assert_eq!(symbols[0].qualified, "Greeter::hello");
        assert!(matches!(symbols[0].kind, SymbolKind::Method));
    }

    #[test]
    fn test_extract_enum() {
        let symbols = parse_and_extract(b"enum Color { RED, GREEN, BLUE };");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "Color");
        assert!(matches!(symbols[0].kind, SymbolKind::Enum));
    }

    #[test]
    fn test_extract_typedef() {
        let symbols = parse_and_extract(b"typedef int MyInt;");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "MyInt");
        assert!(matches!(symbols[0].kind, SymbolKind::TypeAlias));
    }

    #[test]
    fn test_extract_macro() {
        let symbols = parse_and_extract(b"#define MAX 100\n");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "MAX");
        assert!(matches!(symbols[0].kind, SymbolKind::Macro));
    }

    #[test]
    fn test_namespace_contents_extracted() {
        let source = b"\
namespace math {\n\
    int add(int a, int b) { return a + b; }\n\
}\n";
        let symbols = parse_and_extract(source);
        // Namespace itself is not a symbol, but its contents are
        assert!(
            symbols.iter().all(|s| s.name != "math"),
            "namespace should not produce a symbol"
        );
        let func = symbols.iter().find(|s| s.name == "add");
        assert!(
            func.is_some(),
            "function inside namespace should be extracted"
        );
    }

    #[test]
    fn scoped_names_include_nested_classes_and_out_of_class_methods() {
        let symbols = parse_and_extract(
            br#"
            namespace a :: b {
                struct Outer { class Inner { void run() {} }; };
                void Outer::Inner::run(int x) {}
                enum Color { Green };
                typedef int Count;
                void run() {}
            }
            namespace c { void run() {} }
            void a::b::Outer::Inner::run(double x) {}
        "#,
        );
        let names: Vec<_> = symbols.iter().map(|s| s.qualified.as_str()).collect();
        assert_eq!(
            names,
            [
                "a::b::Outer",
                "a::b::Outer::Inner",
                "a::b::Outer::Inner::run",
                "a::b::Outer::Inner::run",
                "a::b::Color",
                "a::b::Count",
                "a::b::run",
                "c::run",
                "a::b::Outer::Inner::run",
            ]
        );
        assert_eq!(symbols[6].kind, SymbolKind::Function);
        assert_eq!(symbols[8].name, "run");
        assert_eq!(symbols[8].kind, SymbolKind::Method);
    }

    #[test]
    fn overloads_and_repeated_headers_survive_unrelated_insertions() {
        let source = r#"
            struct Box {
                int read() & { return 1; }
                int read() const & { return 2; }
                int read() && { return 3; }
            };
            template<class T>
            void run(T x) {}
            template<class T, class U>
            void run(T x) {}
            void run(int x) {}
            void run(float x) {}
            void run(int x) {}
        "#;
        let symbols = parse_and_extract(source.as_bytes());
        assert_eq!(symbols.len(), 9);
        assert_eq!(
            symbols[4].signature.as_deref(),
            Some("template<class T>\n            void run(T x)")
        );
        let mut index = crate::index::SymbolIndex::new();
        for symbol in &symbols {
            index.insert(symbol.clone());
        }
        assert_eq!(index.symbol_count(), symbols.len());
        assert_eq!(index.by_kind[&SymbolKind::Function].len(), 5);
        let shifted = format!("// comment\nvoid other() {{}}\n{source}");
        let after = parse_and_extract(shifted.as_bytes());
        for (original, updated) in symbols.iter().zip(&after[1..]) {
            assert_eq!(original.id, updated.id);
            assert_eq!(original.line_start + 2, updated.line_start);
        }
    }

    #[test]
    fn anonymous_namespaces_reopen_and_anonymous_types_have_distinct_scopes() {
        let symbols = parse_and_extract(
            br#"
            namespace a {
                namespace { void run() {} }
                namespace { void run() {} }
                struct { void run() {} } first;
                struct { void run() {} } second;
            }
            namespace { void run() {} }
        "#,
        );
        let names: Vec<_> = symbols.iter().map(|s| s.qualified.as_str()).collect();
        assert_eq!(
            names,
            [
                "a::(anonymous namespace)::run",
                "a::(anonymous namespace)::run",
                "a::(anonymous struct 1)::run",
                "a::(anonymous struct 2)::run",
                "(anonymous namespace)::run",
            ]
        );
        assert_ne!(symbols[0].id, symbols[1].id);
    }

    #[test]
    fn test_no_nested_function_body_symbols() {
        let source = b"int outer() { int x = 0; return x; }";
        let symbols = parse_and_extract(source);
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "outer");
    }

    #[test]
    fn test_line_numbers() {
        let source = b"int first() {}\nint second() {}";
        let symbols = parse_and_extract(source);
        let first = symbols.iter().find(|s| s.name == "first").unwrap();
        let second = symbols.iter().find(|s| s.name == "second").unwrap();
        assert_eq!(first.line_start, 1);
        assert_eq!(second.line_start, 2);
    }

    #[test]
    fn test_signature_is_complete_header() {
        let source = b"int add(\n    int a,\n    int b\n) {\n    return a + b;\n}";
        let symbols = parse_and_extract(source);
        assert_eq!(symbols.len(), 1);
        let sig = symbols[0].signature.as_deref().unwrap_or("");
        assert_eq!(sig, "int add(\n    int a,\n    int b\n)");
    }

    #[test]
    fn test_mixed_cpp_file() {
        let source = b"\
#define VERSION 2\n\
typedef int Status;\n\
enum Dir { NORTH, SOUTH };\n\
class Router {\n\
public:\n\
    void route() {}\n\
};\n\
int main() { return 0; }\n";
        let symbols = parse_and_extract(source);
        let names: Vec<_> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"VERSION"));
        assert!(names.contains(&"Status"));
        assert!(names.contains(&"Dir"));
        assert!(names.contains(&"Router"));
        assert!(names.contains(&"route"));
        assert!(names.contains(&"main"));
    }

    #[test]
    fn test_pointer_return_function() {
        let symbols = parse_and_extract(b"char *get_name() { return \"hello\"; }");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "get_name");
        assert!(matches!(symbols[0].kind, SymbolKind::Function));
    }

    /// A class with inline methods should be trimmed to just the header line.
    #[test]
    fn test_class_with_methods_trimmed_to_header() {
        let source = b"class Greeter {\npublic:\n    void hello() {}\n    void bye() {}\n};\n";
        let symbols = parse_and_extract(source);
        let class_sym = symbols
            .iter()
            .find(|s| matches!(s.kind, SymbolKind::Class))
            .unwrap();
        assert_eq!(class_sym.line_start, 1);
        assert_eq!(
            class_sym.line_end, 1,
            "class symbol should be trimmed to header only"
        );
        let source_str =
            std::str::from_utf8(&source[class_sym.byte_start..class_sym.byte_end]).unwrap();
        assert!(
            source_str.starts_with("class Greeter {"),
            "got: {source_str:?}"
        );
        assert!(!source_str.contains("hello"), "body should not be included");
    }

    /// A struct with inline methods should be trimmed to just the header line.
    #[test]
    fn test_struct_with_methods_trimmed_to_header() {
        let source = b"struct Point {\n    int x, y;\n    int sum() { return x + y; }\n};\n";
        let symbols = parse_and_extract(source);
        let struct_sym = symbols
            .iter()
            .find(|s| matches!(s.kind, SymbolKind::Struct))
            .unwrap();
        assert_eq!(struct_sym.line_start, 1);
        assert_eq!(
            struct_sym.line_end, 1,
            "struct symbol should be trimmed to header only"
        );
        let source_str =
            std::str::from_utf8(&source[struct_sym.byte_start..struct_sym.byte_end]).unwrap();
        assert!(
            source_str.starts_with("struct Point {"),
            "got: {source_str:?}"
        );
        assert!(!source_str.contains("sum"), "body should not be included");
    }

    /// A multi-line class with only field declarations should NOT be trimmed.
    #[test]
    fn test_field_only_class_not_trimmed() {
        let source = b"class Config {\npublic:\n    int timeout;\n    int retries;\n};\n";
        let symbols = parse_and_extract(source);
        let class_sym = symbols
            .iter()
            .find(|s| matches!(s.kind, SymbolKind::Class))
            .unwrap();
        assert!(
            class_sym.line_end > class_sym.line_start,
            "field-only class should not be trimmed (line_start={} line_end={})",
            class_sym.line_start,
            class_sym.line_end,
        );
        let source_str =
            std::str::from_utf8(&source[class_sym.byte_start..class_sym.byte_end]).unwrap();
        assert!(source_str.contains("retries"), "fields should be included");
    }

    /// A multi-line struct with only field declarations should NOT be trimmed.
    #[test]
    fn test_field_only_struct_not_trimmed() {
        let source = b"struct Rect {\n    int x;\n    int y;\n    int w;\n    int h;\n};\n";
        let symbols = parse_and_extract(source);
        let struct_sym = symbols
            .iter()
            .find(|s| matches!(s.kind, SymbolKind::Struct))
            .unwrap();
        assert!(
            struct_sym.line_end > struct_sym.line_start,
            "field-only struct should not be trimmed (line_start={} line_end={})",
            struct_sym.line_start,
            struct_sym.line_end,
        );
        let source_str =
            std::str::from_utf8(&source[struct_sym.byte_start..struct_sym.byte_end]).unwrap();
        assert!(source_str.contains("int h"), "fields should be included");
    }

    /// A Doxygen block comment preceding a class should be captured as `doc`.
    #[test]
    fn test_doxygen_block_comment_on_class() {
        let source =
            b"/** Manages connections. */\nclass ConnManager {\n    void connect() {}\n};\n";
        let symbols = parse_and_extract(source);
        let class_sym = symbols
            .iter()
            .find(|s| matches!(s.kind, SymbolKind::Class))
            .unwrap();
        let doc = class_sym.doc.as_deref().unwrap_or("");
        assert!(
            doc.contains("Manages connections"),
            "doc should contain class comment, got: {doc:?}"
        );
    }

    /// A `///` line comment preceding a struct should be captured as `doc`.
    #[test]
    fn test_doxygen_line_comment_on_struct() {
        let source = b"/// A 2-D point.\nstruct Vec2 {\n    float x;\n    float y;\n};\n";
        let symbols = parse_and_extract(source);
        let struct_sym = symbols
            .iter()
            .find(|s| matches!(s.kind, SymbolKind::Struct))
            .unwrap();
        let doc = struct_sym.doc.as_deref().unwrap_or("");
        assert!(
            doc.contains("2-D point"),
            "doc should contain struct comment, got: {doc:?}"
        );
    }
}
