use std::collections::HashMap;
use std::path::Path;

use tree_sitter::Node;

use super::language::{make_symbol_id, SymbolKind, SymbolRole};

/// The operator closest to the name determines what is declared.
/// In (*callback)(int) that is a pointer, but in (*factory())(int)
/// it is a function. Parentheses themselves are transparent.
pub fn is_function(mut node: Node) -> bool {
    let mut callable = false;
    loop {
        match node.kind() {
            "identifier" | "field_identifier" | "operator_name" | "destructor_name"
            | "template_function" | "template_method" => return callable,
            "operator_cast" => return true,
            "function_declarator" => callable = true,
            "pointer_declarator"
            | "pointer_type_declarator"
            | "reference_declarator"
            | "array_declarator" => callable = false,
            "qualified_identifier" => {
                let Some(name) = node.child_by_field_name("name") else {
                    return false;
                };
                node = name;
                continue;
            }
            _ => {}
        }
        let mut cursor = node.walk();
        let Some(inner) = node.child_by_field_name("declarator").or_else(|| {
            matches!(
                node.kind(),
                "parenthesized_declarator" | "reference_declarator"
            )
            .then(|| node.named_children(&mut cursor).find(|n| !n.is_extra()))
            .flatten()
        }) else {
            return false;
        };
        node = inner;
    }
}

pub fn header_node(mut node: Node) -> Node {
    while let Some(parent) = node.parent().filter(|n| n.kind() == "template_declaration") {
        node = parent;
    }
    node
}

/// A standalone type specifier is a forward declaration. A type used in
/// a parameter, return type or variable declaration is only a reference.
pub fn is_forward(node: Node) -> bool {
    let Some(parent) = header_node(node).parent() else {
        return false;
    };
    match parent.kind() {
        "translation_unit" | "declaration_list" | "preproc_if" | "preproc_ifdef"
        | "preproc_else" | "preproc_elif" | "preproc_elifdef" => true,
        "field_declaration" | "declaration" => parent.child_by_field_name("declarator").is_none(),
        _ => false,
    }
}

/// Keep each declarator's own signature when several share a type specifier.
pub fn declaration_signature(source: &[u8], node: Node, declarator: Node) -> String {
    let start = header_node(node).start_byte();
    let first = node.child_by_field_name("declarator").unwrap_or(declarator);
    let mut cursor = node.walk();
    let end = node
        .children(&mut cursor)
        .find(|child| {
            child.start_byte() >= declarator.end_byte() && matches!(child.kind(), "," | ";")
        })
        .map_or(node.end_byte(), |child| child.start_byte());
    let prefix = String::from_utf8_lossy(&source[start..first.start_byte()]);
    let suffix = String::from_utf8_lossy(&source[declarator.start_byte()..end]);
    format!("{prefix}{suffix}").trim().to_owned()
}

pub fn occurrence_id(
    occurrences: &mut HashMap<String, usize>,
    path: &Path,
    qualified: &str,
    kind: &SymbolKind,
    role: SymbolRole,
    header: &str,
) -> String {
    let id = make_symbol_id(path, qualified, kind);
    let digest = blake3::hash(header.as_bytes()).to_hex();
    let suffix = match role {
        SymbolRole::Definition | SymbolRole::Unknown => "",
        SymbolRole::Declaration => ":decl",
    };
    let key = format!("{id}@{}{suffix}", &digest[..32]);
    let ordinal = occurrences.entry(key.clone()).or_default();
    *ordinal += 1;
    format!("{key}:{ordinal}")
}
