mod declarations;
pub(super) use declarations::match_declarations;

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use tree_sitter::{Node, Parser};

use super::{
    finish_scan, CandidateIndex, DeclarationLink, DirectReference, EdgeResolution, ScanResult,
    UnresolvedCall, AMBIGUOUS_CONFIDENCE_CAP,
};
use crate::index::SymbolIndex;
use crate::indexer::language::{Language, Symbol, SymbolKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Call,
    Constructor,
    Operator,
    Indirect,
    Type,
    Value,
}

#[derive(Debug)]
pub(super) struct Site<'a> {
    kind: Kind,
    name: &'a str,
    qualifier: Option<&'a str>,
    receiver: Option<&'a str>,
    receiver_type: Option<&'a str>,
    owner: Option<usize>,
    range: Range<usize>,
    evidence: &'a str,
    uncertain: bool,
    arity: Option<usize>,
}

pub(super) fn parse(source: &str, language: &Language) -> Option<tree_sitter::Tree> {
    let grammar = match language {
        Language::C => tree_sitter_c::LANGUAGE.into(),
        Language::Cpp => tree_sitter_cpp::LANGUAGE.into(),
        _ => return None,
    };
    let mut parser = Parser::new();
    parser.set_language(&grammar).ok()?;
    parser.parse(source, None)
}

pub(super) fn extract<'a>(source: &'a str, language: &Language) -> Option<Vec<Site<'a>>> {
    let tree = parse(source, language)?;
    Some(extract_sites(source, &tree, language))
}

pub(super) fn extract_sites<'a>(
    source: &'a str,
    tree: &tree_sitter::Tree,
    language: &Language,
) -> Vec<Site<'a>> {
    let mut sites = Vec::new();
    let mut consumed = HashSet::new();
    let mut macros = HashSet::new();
    let mut bindings = HashMap::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
        let target = match node.kind() {
            "preproc_def" | "preproc_function_def" => {
                if let Some(name) = node.child_by_field_name("name") {
                    macros.insert(&source[name.byte_range()]);
                }
                continue;
            }
            "call_expression" if !node.has_error() => node
                .child_by_field_name("function")
                .map(|target| (Kind::Call, target)),
            "new_expression" | "compound_literal_expression" if *language == Language::Cpp => node
                .child_by_field_name("type")
                .map(|target| (Kind::Constructor, target)),
            "init_declarator" if *language == Language::Cpp => {
                let direct = node.child_by_field_name("value").is_some_and(|value| {
                    matches!(value.kind(), "argument_list" | "initializer_list")
                });
                if !direct
                    || node
                        .child_by_field_name("declarator")
                        .is_none_or(|d| d.kind() != "identifier")
                {
                    continue;
                }
                node.parent()
                    .and_then(|parent| parent.child_by_field_name("type"))
                    .map(|target| (Kind::Constructor, target))
            }
            "binary_expression" | "assignment_expression" | "update_expression"
                if *language == Language::Cpp =>
            {
                let Some(operator) = node.child_by_field_name("operator") else {
                    continue;
                };
                let name = match &source[operator.byte_range()] {
                    "+" => "operator+",
                    "-" => "operator-",
                    "*" => "operator*",
                    "/" => "operator/",
                    "==" => "operator==",
                    "!=" => "operator!=",
                    "=" => "operator=",
                    "+=" => "operator+=",
                    "-=" => "operator-=",
                    "++" => "operator++",
                    "--" => "operator--",
                    _ => continue,
                };
                sites.push(Site {
                    kind: Kind::Operator,
                    name,
                    qualifier: None,
                    receiver: None,
                    receiver_type: None,
                    owner: enclosing_function(node),
                    range: node.byte_range(),
                    evidence: &source[node.byte_range()],
                    uncertain: true,
                    arity: None,
                });
                continue;
            }
            "qualified_identifier" | "field_expression" if is_use(node) && !node.has_error() => {
                Some((Kind::Value, node))
            }
            "type_identifier" if !consumed.contains(&node.id()) && is_use(node) => {
                Some((Kind::Type, node))
            }
            "identifier" if is_binding(node) => {
                let key = (enclosing_function(node), &source[node.byte_range()]);
                let ty = declared_type(source, node);
                bindings
                    .entry(key)
                    .and_modify(|previous| *previous = None)
                    .or_insert(ty);
                continue;
            }
            "identifier" | "field_identifier" if !consumed.contains(&node.id()) && is_use(node) => {
                Some((Kind::Value, node))
            }
            _ => continue,
        };
        let Some((kind, target)) = target else {
            continue;
        };
        if let Some((site, name)) = site(source, node, target, kind) {
            if matches!(kind, Kind::Type | Kind::Value) && consumed.contains(&name.id()) {
                continue;
            }
            consumed.insert(name.id());
            sites.push(site);
        }
    }
    for site in &mut sites {
        site.uncertain |= macros.contains(site.name);
        if let Some(receiver) = site.receiver {
            site.receiver_type = bindings.get(&(site.owner, receiver)).copied().flatten();
        }
        // A bare call may invoke a function pointer or a callable object.
        if site.kind == Kind::Call
            && site.receiver.is_none()
            && site.qualifier.is_none()
            && (bindings.contains_key(&(site.owner, site.name))
                || bindings.contains_key(&(None, site.name)))
        {
            site.kind = Kind::Indirect;
            site.uncertain = true;
        }
    }
    sites.sort_by_key(|site| site.range.start);
    sites
}

fn enclosing_function(mut node: Node) -> Option<usize> {
    while let Some(parent) = node.parent() {
        if parent.kind() == "function_definition" {
            return Some(parent.start_byte());
        }
        node = parent;
    }
    None
}

// Only a direct by-value declaration supplies a concrete receiver type.
// Pointers, references, inferred types and repeated bindings stay unknown.
fn declared_type<'a>(source: &'a str, node: Node) -> Option<&'a str> {
    let mut declaration = node.parent()?;
    if declaration.kind() == "init_declarator" {
        declaration = declaration.parent()?;
    }
    if !matches!(declaration.kind(), "declaration" | "parameter_declaration") {
        return None;
    }
    let ty = declaration.child_by_field_name("type")?;
    if !matches!(ty.kind(), "type_identifier" | "qualified_identifier") {
        return None;
    }
    Some(&source[ty.byte_range()])
}

fn is_binding(node: Node) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if parent.kind() == "parenthesized_declarator" {
        return true;
    }
    parent.kind() != "function_declarator" && parent.child_by_field_name("declarator") == Some(node)
}

fn is_use(node: Node) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if matches!(
        parent.kind(),
        "preproc_def"
            | "preproc_function_def"
            | "preproc_params"
            | "namespace_definition"
            | "labeled_statement"
            | "goto_statement"
    ) {
        return false;
    }
    if parent.kind() == "field_expression" && parent.child_by_field_name("field") == Some(node) {
        return false;
    }
    !["name", "declarator", "label"]
        .iter()
        .any(|field| parent.child_by_field_name(field) == Some(node))
}

fn site<'tree, 'a>(
    source: &'a str,
    expression: Node<'tree>,
    mut target: Node<'tree>,
    mut kind: Kind,
) -> Option<(Site<'a>, Node<'tree>)> {
    let mut receiver = None;
    let mut qualifier = None;
    let mut uncertain = false;
    if target.kind() == "field_expression" {
        receiver = Some(&source[target.child_by_field_name("argument")?.byte_range()]);
        target = target.child_by_field_name("field")?;
    }
    if target.kind() == "qualified_identifier" {
        let start = target.start_byte();
        while target.kind() == "qualified_identifier" {
            target = target.child_by_field_name("name")?;
        }
        let scope = source[start..target.start_byte()].trim_end();
        qualifier = Some(scope.strip_suffix("::")?.trim_end());
        uncertain |= scope.contains('<');
    }
    if target.kind() == "dependent_name" {
        target = target.named_child(0)?;
        uncertain = true;
    }
    if matches!(
        target.kind(),
        "template_function" | "template_method" | "template_type"
    ) {
        target = target.child_by_field_name("name")?;
        uncertain = true;
    }
    match target.kind() {
        "type_identifier" if kind == Kind::Value => kind = Kind::Type,
        "identifier" | "field_identifier" | "type_identifier" => {}
        "operator_name" => kind = Kind::Operator,
        _ if kind == Kind::Call => {
            kind = Kind::Indirect;
            uncertain = true;
        }
        _ => return None,
    }
    let arity = expression
        .child_by_field_name("arguments")
        .or_else(|| expression.child_by_field_name("value"))
        .filter(|value| matches!(value.kind(), "argument_list" | "initializer_list"))
        .map(|arguments| {
            let mut cursor = arguments.walk();
            arguments
                .named_children(&mut cursor)
                .filter(|child| !child.is_extra())
                .count()
        });
    let site = Site {
        arity,
        kind,
        name: &source[target.byte_range()],
        qualifier,
        receiver,
        receiver_type: None,
        owner: enclosing_function(expression),
        range: expression.byte_range(),
        evidence: &source[expression.byte_range()],
        uncertain,
    };
    Some((site, target))
}

pub(super) fn resolve(
    index: &SymbolIndex,
    caller: &Symbol,
    sites: &[Site<'_>],
    range: Range<usize>,
    candidates: &CandidateIndex,
) -> ScanResult {
    let mut references = Vec::new();
    let mut unresolved = Vec::new();
    let mut seen = HashSet::new();
    let start = sites.partition_point(|site| site.range.start < range.start);
    let scope = owner(caller);
    for site in &sites[start..] {
        if site.range.start >= range.end {
            break;
        }
        if site.range.end > range.end || site.owner.is_some_and(|offset| offset < range.start) {
            continue;
        }
        let call = !matches!(site.kind, Kind::Type | Kind::Value);
        let reason = |reason: &str| UnresolvedCall {
            name: site.name.to_owned(),
            receiver: site.receiver.map(str::to_owned),
            evidence: evidence(site),
            confidence: AMBIGUOUS_CONFIDENCE_CAP,
            reason: reason.to_owned(),
        };
        let namespace = match site.receiver {
            Some("this") if !scope.is_empty() => scope,
            Some(_) => match site.receiver_type {
                Some(ty) => ty,
                None => {
                    if call {
                        unresolved.push(reason("dynamic_receiver"));
                    }
                    continue;
                }
            },
            None => site.qualifier.unwrap_or(scope),
        };
        if site.uncertain {
            if call
                && (site.kind != Kind::Operator
                    || !candidates
                        .lookup(index, caller.language.clone(), site.name, "")
                        .is_empty())
            {
                unresolved.push(reason("unsupported_call"));
            }
            continue;
        }
        // Identical sites in one caller contribute the same graph edges.
        if !seen.insert((site.kind, site.name, namespace, site.receiver, site.arity)) {
            continue;
        }
        let mut matches = candidates.lookup(index, caller.language.clone(), site.name, "");
        if !index.compilation_configurations.is_empty() {
            // A single shared-header inventory can represent both C and C++
            // consumers. Visibility checks the unit and marks cross-grammar
            // matches uncertain before declaration links are applied.
            let other = if caller.language == Language::C {
                Language::Cpp
            } else {
                Language::C
            };
            matches.extend(candidates.lookup(index, other, site.name, ""));
        }
        matches.retain(|target| {
            let target_scope = owner(target);
            let constructor = target.kind == SymbolKind::Method
                && target_scope.rsplit("::").next() == Some(site.name);
            if constructor && matches!(site.kind, Kind::Constructor | Kind::Call) {
                return target_scope
                    .rsplit_once("::")
                    .map_or("", |(parent, _)| parent)
                    == namespace;
            }
            if target_scope != namespace {
                return false;
            }
            match site.kind {
                Kind::Type | Kind::Constructor => matches!(
                    target.kind,
                    SymbolKind::Class
                        | SymbolKind::Struct
                        | SymbolKind::Enum
                        | SymbolKind::TypeAlias
                ),
                Kind::Call | Kind::Operator => {
                    matches!(target.kind, SymbolKind::Function | SymbolKind::Method)
                }
                Kind::Value => true,
                Kind::Indirect => false,
            }
        });
        if matches
            .iter()
            .any(|target| target.kind == SymbolKind::Method)
            && site.kind == Kind::Constructor
        {
            matches.retain(|target| target.kind == SymbolKind::Method);
        }
        let incomplete = candidates.visible_cpp(caller, site.range.start, &mut matches);
        if matches.is_empty() {
            if call {
                unresolved.push(reason(if incomplete {
                    "incomplete_include_context"
                } else {
                    "no_visible_target"
                }));
            }
            continue;
        }
        if call
            && matches.iter().any(|target| {
                target.kind == SymbolKind::Method
                    && target.signature.as_deref().is_some_and(|signature| {
                        signature
                            .split_whitespace()
                            .any(|token| matches!(token, "virtual" | "override" | "final"))
                    })
            })
        {
            unresolved.push(reason("virtual_dispatch"));
            continue;
        }
        candidates.canonicalize(index, &mut matches);
        if call && matches.len() == 1 {
            let unresolved_reason = match candidates.declaration_links.get(&matches[0].id) {
                Some(DeclarationLink::External) => Some("external_declaration"),
                Some(DeclarationLink::Unsupported) => Some("unsupported_declaration"),
                Some(DeclarationLink::Ambiguous) => Some("ambiguous_definition"),
                _ => None,
            };
            if let Some(why) = unresolved_reason {
                unresolved.push(reason(why));
                continue;
            }
        }
        let ambiguous = matches.len() > 1 || incomplete;
        if call && ambiguous {
            unresolved.push(reason(if incomplete {
                "incomplete_include_context"
            } else {
                "ambiguous_overload"
            }));
        }
        for target in matches {
            let callable = call && matches!(target.kind, SymbolKind::Function | SymbolKind::Method);
            references.push(DirectReference {
                id: target.id.clone(),
                name: target.name.clone(),
                kind: target.kind.to_string(),
                file: target.file.to_string_lossy().replace('\\', "/"),
                line_start: target.line_start,
                evidence: evidence(site),
                confidence: if callable && !ambiguous {
                    0.99
                } else {
                    AMBIGUOUS_CONFIDENCE_CAP
                },
                resolution: if ambiguous {
                    EdgeResolution::Ambiguous
                } else {
                    EdgeResolution::Resolved
                },
            });
        }
    }
    finish_scan(references, unresolved)
}

fn owner(symbol: &Symbol) -> &str {
    symbol
        .qualified
        .rsplit_once("::")
        .map_or("", |(scope, _)| scope)
}

fn evidence(site: &Site<'_>) -> String {
    site.evidence.chars().take(240).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_calls_preserve_scope_receiver_and_evidence() {
        let source = r#"
            namespace ns {
                struct C {
                    void run(int n) {
                        ::work(n);
                        ns::io::work();
                        obj->work();
                        this->work();
                        factory().work();
                    }
                };
            }
        "#;
        let sites = extract(source, &Language::Cpp).unwrap();
        let calls: Vec<_> = sites.iter().filter(|s| s.kind == Kind::Call).collect();
        assert_eq!(calls.len(), 6);
        assert_eq!(calls[0].qualifier, Some(""));
        assert_eq!(calls[1].qualifier, Some("ns::io"));
        assert_eq!(calls[2].receiver, Some("obj"));
        assert_eq!(calls[3].receiver, Some("this"));
        assert_eq!(calls[4].receiver, Some("factory()"));
        assert_eq!(calls[5].name, "factory");
        for site in calls {
            assert_eq!(site.evidence, &source[site.range.clone()]);
        }
    }

    #[test]
    fn declarations_literals_and_comments_are_not_calls() {
        let source = r#"
            struct Item;
            void run(Item *item);
            void run(Item *item) {
                // fake();
                auto s = "fake()";
                auto raw = R"(fake())";
                auto ptr = run;
                Item value;
                void other(int);
                item->count;
            }
        "#;
        let sites = extract(source, &Language::Cpp).unwrap();
        assert!(sites
            .iter()
            .all(|s| matches!(s.kind, Kind::Type | Kind::Value)));
        assert!(sites
            .iter()
            .any(|s| s.kind == Kind::Type && s.name == "Item"));
        assert!(sites
            .iter()
            .any(|s| s.kind == Kind::Value && s.name == "run"));
        assert!(!sites
            .iter()
            .any(|s| matches!(s.name, "fake" | "other" | "value")));
    }

    #[test]
    fn constructors_and_operators_have_distinct_evidence() {
        let source = r#"
            void f() {
                ns::Box box(42);
                Box other{1};
                auto ptr = new Box(2);
                auto copy = ns::Box{3};
                auto sum = ns::operator+(box, other);
                auto diff = box - other;
            }
        "#;
        let sites = extract(source, &Language::Cpp).unwrap();
        let constructors: Vec<_> = sites
            .iter()
            .filter(|s| s.kind == Kind::Constructor)
            .collect();
        assert_eq!(constructors.len(), 4);
        assert_eq!(constructors[0].qualifier, Some("ns"));
        assert_eq!(constructors[0].evidence, "box(42)");
        assert!(constructors.iter().all(|s| s.name == "Box"));
        let operators: Vec<_> = sites.iter().filter(|s| s.kind == Kind::Operator).collect();
        assert_eq!(operators.len(), 2);
        assert_eq!(operators[0].name, "operator+");
        assert_eq!(operators[0].qualifier, Some("ns"));
        assert_eq!(operators[1].name, "operator-");
        assert!(operators[1].uncertain);
    }

    #[test]
    fn dependent_calls_macros_and_indirect_targets_stay_uncertain() {
        let source = r#"
            #define APPLY(x) hidden(x)
            template<typename T> void run(T obj, void (*ptr)(int)) {
                APPLY(1);
                obj.template go<T>();
                call<T>(obj);
                (*ptr)(1);
                ptr(2);
            }
        "#;
        let sites = extract(source, &Language::Cpp).unwrap();
        assert!(!sites.iter().any(|s| s.name == "hidden"));
        for name in ["APPLY", "go", "call", "(*ptr)", "ptr"] {
            assert!(
                sites.iter().any(|s| s.name == name && s.uncertain),
                "{name}"
            );
        }
    }

    #[test]
    fn qualified_values_and_types_preserve_scope_without_duplicate_calls() {
        let source = "void f() { ns::Box x; auto ptr = &ns::run; x.value; ns::run(x, /* a */ 2); }";
        let sites = extract(source, &Language::Cpp).unwrap();
        assert!(sites
            .iter()
            .any(|s| s.kind == Kind::Type && s.name == "Box" && s.qualifier == Some("ns")));
        assert!(sites
            .iter()
            .any(|s| s.kind == Kind::Value && s.name == "run" && s.qualifier == Some("ns")));
        assert!(sites
            .iter()
            .any(|s| s.kind == Kind::Value && s.name == "value" && s.receiver == Some("x")));
        let calls: Vec<_> = sites.iter().filter(|s| s.kind == Kind::Call).collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arity, Some(2));
        assert_eq!(sites.iter().filter(|s| s.name == "run").count(), 2);
    }

    #[test]
    fn c_uses_its_own_grammar() {
        let source = "void f(struct Item *p) { use(p); int n = p->x + 1; }";
        let sites = extract(source, &Language::C).unwrap();
        assert_eq!(sites.iter().filter(|s| s.kind == Kind::Call).count(), 1);
        assert!(!sites.iter().any(|s| s.kind == Kind::Operator));
    }
}
