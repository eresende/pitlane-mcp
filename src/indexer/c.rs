use std::collections::HashMap;
use std::sync::Arc;

use tree_sitter::{Node, Tree};

use super::c_family::{declaration_signature, is_forward, is_function, occurrence_id};

use crate::indexer::language::{
    make_symbol_id, Language, LanguageParser, Symbol, SymbolKind, SymbolRole,
};

pub struct CParser;

impl LanguageParser for CParser {
    fn language(&self) -> Language {
        Language::C
    }

    fn extensions(&self) -> &[&str] {
        crate::indexer::C_SOURCE_EXTENSIONS
    }

    fn extract_symbols(&self, source: &[u8], tree: &Tree, path: &std::path::Path) -> Vec<Symbol> {
        let mut symbols = Vec::new();
        extract_from_node(source, tree.root_node(), path, &mut symbols);
        let mut occurrences = HashMap::new();
        for symbol in &mut symbols {
            if symbol.role == SymbolRole::Declaration || symbol.kind == SymbolKind::Function {
                symbol.id = occurrence_id(
                    &mut occurrences,
                    path,
                    &symbol.qualified,
                    &symbol.kind,
                    symbol.role,
                    symbol.signature.as_deref().unwrap_or_default(),
                );
            }
        }
        symbols
    }
}

fn node_text<'a>(source: &'a [u8], node: Node) -> &'a str {
    node.utf8_text(source).unwrap_or("")
}

fn get_signature(source: &[u8], node: Node) -> Option<String> {
    if node.kind() == "function_definition" {
        let body = node.child_by_field_name("body")?;
        return Some(
            String::from_utf8_lossy(&source[node.start_byte()..body.start_byte()])
                .trim()
                .to_owned(),
        );
    }
    let text = node_text(source, node);
    Some(text.lines().next()?.trim_end().to_string())
}

/// Recursively unwrap declarator chains (pointer_declarator, function_declarator, etc.)
/// to find the innermost identifier. Returns the simple name.
fn declarator_name(source: &[u8], node: Node) -> Option<String> {
    match node.kind() {
        "identifier" | "field_identifier" | "type_identifier" => {
            Some(node_text(source, node).to_string())
        }
        "parenthesized_declarator" => {
            let mut cursor = node.walk();
            let inner = node.named_children(&mut cursor).find(|n| !n.is_extra())?;
            declarator_name(source, inner)
        }
        _ => node
            .child_by_field_name("declarator")
            .and_then(|d| declarator_name(source, d)),
    }
}

fn push_symbol(
    source: &[u8],
    node: Node,
    path: &std::path::Path,
    name: String,
    qualified: String,
    kind: SymbolKind,
    symbols: &mut Vec<Symbol>,
) {
    let id = make_symbol_id(path, &qualified, &kind);
    let role = if node.kind() == "declaration"
        || (matches!(kind, SymbolKind::Struct | SymbolKind::Enum)
            && node.child_by_field_name("body").is_none())
    {
        SymbolRole::Declaration
    } else {
        SymbolRole::Definition
    };
    let signature = if role == SymbolRole::Declaration && kind != SymbolKind::Function {
        Some(node_text(source, node).trim().to_owned())
    } else {
        get_signature(source, node)
    };
    let start_pos = node.start_position();
    let end_pos = node.end_position();
    symbols.push(Symbol {
        role,
        id,
        name,
        qualified,
        kind,
        language: Language::C,
        file: Arc::new(path.to_path_buf()),
        byte_start: node.start_byte(),
        byte_end: node.end_byte(),
        line_start: start_pos.row as u32 + 1,
        line_end: end_pos.row as u32 + 1,
        signature,
        doc: None,
    });
}

fn extract_from_node(source: &[u8], node: Node, path: &std::path::Path, symbols: &mut Vec<Symbol>) {
    match node.kind() {
        "function_definition" => {
            if let Some(decl) = node
                .child_by_field_name("declarator")
                .filter(|n| is_function(*n))
            {
                if let Some(name) = declarator_name(source, decl) {
                    push_symbol(
                        source,
                        node,
                        path,
                        name.clone(),
                        name,
                        SymbolKind::Function,
                        symbols,
                    );
                }
            }
            // Don't recurse into function body
        }
        "declaration" => {
            if let Some(ty) = node.child_by_field_name("type") {
                extract_from_node(source, ty, path, symbols);
            }
            let mut cursor = node.walk();
            for decl in node
                .children_by_field_name("declarator", &mut cursor)
                .filter(|n| is_function(*n))
            {
                if let Some(name) = declarator_name(source, decl) {
                    push_symbol(
                        source,
                        node,
                        path,
                        name.clone(),
                        name,
                        SymbolKind::Function,
                        symbols,
                    );
                    symbols.last_mut().unwrap().signature =
                        Some(declaration_signature(source, node, decl));
                }
            }
        }
        "struct_specifier" | "enum_specifier" => {
            if node.child_by_field_name("body").is_some() || is_forward(node) {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = node_text(source, name_node).to_owned();
                    let kind = if node.kind() == "struct_specifier" {
                        SymbolKind::Struct
                    } else {
                        SymbolKind::Enum
                    };
                    push_symbol(source, node, path, name.clone(), name, kind, symbols);
                }
            }
        }
        "type_definition" => {
            // typedef — name comes from the declarator
            if let Some(decl) = node.child_by_field_name("declarator") {
                if let Some(name) = declarator_name(source, decl) {
                    push_symbol(
                        source,
                        node,
                        path,
                        name.clone(),
                        name,
                        SymbolKind::TypeAlias,
                        symbols,
                    );
                }
            }
            // Don't recurse further — avoids double-extracting named structs inside typedefs
        }
        "preproc_def" | "preproc_function_def" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(source, name_node).to_string();
                push_symbol(
                    source,
                    node,
                    path,
                    name.clone(),
                    name,
                    SymbolKind::Macro,
                    symbols,
                );
            }
        }
        // Skip these to avoid descending into function/struct internals
        "compound_statement" | "field_declaration_list" | "enumerator_list" => {}
        _ => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                extract_from_node(source, child, path, symbols);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::language::SymbolKind;
    use std::path::Path;

    fn parse_and_extract(source: &[u8]) -> Vec<Symbol> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_c::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        CParser.extract_symbols(source, &tree, Path::new("test.c"))
    }

    #[test]
    fn test_extract_function() {
        let symbols = parse_and_extract(b"int add(int a, int b) { return a + b; }");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "add");
        assert!(matches!(symbols[0].kind, SymbolKind::Function));
    }

    #[test]
    fn test_extract_void_function() {
        let symbols = parse_and_extract(b"void greet(const char *name) {}");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "greet");
        assert!(matches!(symbols[0].kind, SymbolKind::Function));
    }

    #[test]
    fn test_extract_pointer_return_function() {
        let symbols = parse_and_extract(b"char *get_name(void) { return \"hello\"; }");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "get_name");
        assert!(matches!(symbols[0].kind, SymbolKind::Function));
    }

    #[test]
    fn test_extract_struct() {
        let symbols = parse_and_extract(b"struct Point { int x; int y; };");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "Point");
        assert!(matches!(symbols[0].kind, SymbolKind::Struct));
    }

    #[test]
    fn test_extract_enum() {
        let symbols = parse_and_extract(b"enum Color { RED, GREEN, BLUE };");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "Color");
        assert!(matches!(symbols[0].kind, SymbolKind::Enum));
    }

    #[test]
    fn test_extract_typedef_simple() {
        let symbols = parse_and_extract(b"typedef int MyInt;");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "MyInt");
        assert!(matches!(symbols[0].kind, SymbolKind::TypeAlias));
    }

    #[test]
    fn test_extract_typedef_struct() {
        let symbols = parse_and_extract(b"typedef struct { int x; int y; } Point;");
        // anonymous struct inside typedef — only the typedef alias should be extracted
        let aliases: Vec<_> = symbols
            .iter()
            .filter(|s| matches!(s.kind, SymbolKind::TypeAlias))
            .collect();
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].name, "Point");
    }

    #[test]
    fn test_extract_macro_define() {
        let symbols = parse_and_extract(b"#define MAX 100\n");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "MAX");
        assert!(matches!(symbols[0].kind, SymbolKind::Macro));
    }

    #[test]
    fn test_extract_macro_function() {
        let symbols = parse_and_extract(b"#define SQUARE(x) ((x) * (x))\n");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "SQUARE");
        assert!(matches!(symbols[0].kind, SymbolKind::Macro));
    }

    #[test]
    fn test_no_nested_function_symbols() {
        // Inner declarations inside a function body should not be extracted
        let source = b"int outer(void) { int inner_var = 0; return inner_var; }";
        let symbols = parse_and_extract(source);
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "outer");
    }

    #[test]
    fn test_multiple_top_level() {
        let source =
            b"int add(int a, int b) { return a + b; }\nint sub(int a, int b) { return a - b; }";
        let symbols = parse_and_extract(source);
        assert_eq!(symbols.len(), 2);
        let names: Vec<_> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"add"));
        assert!(names.contains(&"sub"));
    }

    #[test]
    fn test_line_numbers() {
        let source = b"int first(void) {}\nint second(void) {}";
        let symbols = parse_and_extract(source);
        assert_eq!(symbols.len(), 2);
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
    fn test_forward_declarations_and_prototypes() {
        let symbols = parse_and_extract(
            br#"struct Opaque;
enum State;
#ifdef API
extern int read(
    struct Opaque *item,
    int (*callback)(int));
#else
extern int read(int);
#endif
int read(int) { return 0; }
int (*callback)(int);
int (*factory(void))(int);
int first(void), second(int), (*variable)(int);
struct Other *value;
"#,
        );
        let names: Vec<_> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["Opaque", "State", "read", "read", "read", "factory", "first", "second"]
        );
        assert_eq!(symbols[2].line_start, 4);
        assert_eq!(symbols[2].line_end, 6);
        assert_eq!(
            symbols[2].signature.as_deref(),
            Some("extern int read(\n    struct Opaque *item,\n    int (*callback)(int))")
        );
        assert_eq!(symbols[7].signature.as_deref(), Some("int second(int)"));
        for (i, sym) in symbols.iter().enumerate() {
            assert_eq!(sym.language, Language::C);
            assert_eq!(
                sym.role,
                if i == 4 {
                    SymbolRole::Definition
                } else {
                    SymbolRole::Declaration
                }
            );
        }
        assert_ne!(symbols[3].id, symbols[4].id);
    }

    #[test]
    fn test_mixed_c_file() {
        let source = b"\
#define VERSION 1\n\
typedef int Status;\n\
struct Node { int val; struct Node *next; };\n\
enum Dir { NORTH, SOUTH };\n\
int process(struct Node *n) { return n->val; }\n";
        let symbols = parse_and_extract(source);
        let names: Vec<_> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"VERSION"));
        assert!(names.contains(&"Status"));
        assert!(names.contains(&"Node"));
        assert!(names.contains(&"Dir"));
        assert!(names.contains(&"process"));
    }
}
