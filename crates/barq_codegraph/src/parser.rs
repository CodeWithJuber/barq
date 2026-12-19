use crate::error::CodeGraphError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use tree_sitter::{Language, Node, Parser};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupportedLanguage {
    Rust,
    TypeScript,
    Tsx,
    Python,
    Go,
}

impl SupportedLanguage {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension().and_then(|value| value.to_str())?;
        match ext.to_ascii_lowercase().as_str() {
            "rs" => Some(Self::Rust),
            "ts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "py" => Some(Self::Python),
            "go" => Some(Self::Go),
            _ => None,
        }
    }

    fn tree_sitter_language(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolChunk {
    pub id: String,
    pub file_path: String,
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub body: String,
    pub start_line: u32,
    pub end_line: u32,
    pub is_test: bool,
    pub calls: Vec<String>,
    #[serde(default)]
    pub impl_targets: Vec<String>,
    #[serde(default)]
    pub routes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedFile {
    pub file_path: String,
    pub language: SupportedLanguage,
    pub has_error: bool,
    pub symbols: Vec<SymbolChunk>,
}

pub fn parse_source_file(relative_path: &str, source: &str) -> Result<ParsedFile, CodeGraphError> {
    let language = SupportedLanguage::from_path(Path::new(relative_path))
        .ok_or_else(|| CodeGraphError::UnsupportedLanguage(relative_path.to_string()))?;

    let mut parser = Parser::new();
    parser
        .set_language(&language.tree_sitter_language())
        .map_err(|err| CodeGraphError::ParseError(err.to_string()))?;

    let tree = parser
        .parse(source, None)
        .ok_or_else(|| CodeGraphError::ParseError(format!("failed to parse {relative_path}")))?;

    let root = tree.root_node();
    let has_error = root.has_error();
    let mut symbols = Vec::new();
    collect_symbols(relative_path, language, root, source, false, &mut symbols);

    Ok(ParsedFile {
        file_path: relative_path.to_string(),
        language,
        has_error,
        symbols,
    })
}

fn collect_symbols(
    file_path: &str,
    language: SupportedLanguage,
    node: Node<'_>,
    source: &str,
    inside_symbol: bool,
    output: &mut Vec<SymbolChunk>,
) {
    if let Some((kind_label, name)) = classify_symbol_node(language, node, source) {
        let start_line = node.start_position().row as u32 + 1;
        let end_line = node.end_position().row as u32 + 1;
        let body = node_text(node, source).to_string();
        let signature = body.lines().next().unwrap_or_default().trim().to_string();
        let is_test = detect_is_test(language, &name, node, source);

        let mut call_set = BTreeSet::new();
        collect_calls(language, node, source, &name, true, &mut call_set);

        let impl_targets = collect_impl_targets(language, node, source);
        let routes = collect_symbol_routes(language, node, source);

        output.push(SymbolChunk {
            id: format!("{file_path}:{name}:{start_line}"),
            file_path: file_path.to_string(),
            name,
            kind: kind_label.to_string(),
            signature,
            body,
            start_line,
            end_line,
            is_test,
            calls: call_set.into_iter().collect(),
            impl_targets,
            routes,
        });

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            collect_symbols(file_path, language, child, source, true, output);
        }
        return;
    }

    if !inside_symbol && is_top_level_route_statement(language, node) {
        let mut route_set = BTreeSet::new();
        collect_body_routes(language, node, source, true, &mut route_set);
        if !route_set.is_empty() {
            let start_line = node.start_position().row as u32 + 1;
            let end_line = node.end_position().row as u32 + 1;
            let body = node_text(node, source).to_string();
            let signature = body.lines().next().unwrap_or_default().trim().to_string();
            let first_route = route_set.iter().next().cloned().unwrap_or_default();
            let name = format!("route:{first_route}");
            let mut call_set = BTreeSet::new();
            collect_calls(language, node, source, &name, true, &mut call_set);

            output.push(SymbolChunk {
                id: format!("{file_path}:{name}:{start_line}"),
                file_path: file_path.to_string(),
                name,
                kind: "route".to_string(),
                signature,
                body,
                start_line,
                end_line,
                is_test: false,
                calls: call_set.into_iter().collect(),
                impl_targets: Vec::new(),
                routes: route_set.into_iter().collect(),
            });

            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                collect_symbols(file_path, language, child, source, true, output);
            }
            return;
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_symbols(file_path, language, child, source, inside_symbol, output);
    }
}

fn classify_symbol_node(
    language: SupportedLanguage,
    node: Node<'_>,
    source: &str,
) -> Option<(&'static str, String)> {
    let kind = node.kind();
    if language == SupportedLanguage::Rust && kind == "impl_item" {
        let type_name = node
            .child_by_field_name("type")
            .map(|type_node| extract_rust_type_name(type_node, source))
            .filter(|text| !text.is_empty())?;
        let name = match node
            .child_by_field_name("trait")
            .map(|trait_node| extract_rust_type_name(trait_node, source))
            .filter(|text| !text.is_empty())
        {
            Some(trait_name) => format!("impl {trait_name} for {type_name}"),
            None => format!("impl {type_name}"),
        };
        return Some(("impl", name));
    }

    let symbol_kind = match language {
        SupportedLanguage::Rust => match kind {
            "function_item" => Some("function"),
            "struct_item" => Some("struct"),
            "enum_item" => Some("enum"),
            "trait_item" => Some("trait"),
            _ => None,
        },
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx => match kind {
            "function_declaration" => Some("function"),
            "method_definition" => Some("method"),
            "class_declaration" => Some("class"),
            "interface_declaration" => Some("interface"),
            _ => None,
        },
        SupportedLanguage::Python => match kind {
            "function_definition" => Some("function"),
            "class_definition" => Some("class"),
            _ => None,
        },
        SupportedLanguage::Go => match kind {
            "function_declaration" => Some("function"),
            "method_declaration" => Some("method"),
            "type_spec" => Some("type"),
            _ => None,
        },
    }?;

    let name_node = node.child_by_field_name("name")?;
    let name = node_text(name_node, source).trim().to_string();
    if name.is_empty() {
        return None;
    }
    Some((symbol_kind, name))
}

fn detect_is_test(language: SupportedLanguage, name: &str, node: Node<'_>, source: &str) -> bool {
    match language {
        SupportedLanguage::Rust => {
            if name.starts_with("test_") {
                return true;
            }
            let mut prev = node.prev_sibling();
            while let Some(sibling) = prev {
                if sibling.kind() == "attribute_item" {
                    let attr = node_text(sibling, source);
                    if attr.contains("test") {
                        return true;
                    }
                    prev = sibling.prev_sibling();
                } else {
                    break;
                }
            }
            false
        }
        SupportedLanguage::Python => name.starts_with("test_"),
        SupportedLanguage::Go => name.starts_with("Test"),
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx => {
            name.starts_with("test") || name.contains("Spec")
        }
    }
}

fn collect_calls(
    language: SupportedLanguage,
    node: Node<'_>,
    source: &str,
    enclosing_name: &str,
    is_root: bool,
    calls: &mut BTreeSet<String>,
) {
    if !is_root && classify_symbol_node(language, node, source).is_some() {
        return;
    }

    let kind = node.kind();
    let is_call = match language {
        SupportedLanguage::Rust => kind == "call_expression",
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx => kind == "call_expression",
        SupportedLanguage::Python => kind == "call",
        SupportedLanguage::Go => kind == "call_expression",
    };

    if is_call {
        if let Some(callee_node) = node.child_by_field_name("function") {
            if let Some(identifier) = extract_callee_identifier(callee_node, source) {
                if identifier != enclosing_name {
                    calls.insert(identifier);
                }
            }
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_calls(language, child, source, enclosing_name, false, calls);
    }
}

fn is_top_level_route_statement(language: SupportedLanguage, node: Node<'_>) -> bool {
    matches!(
        language,
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx | SupportedLanguage::Python
    ) && node.kind() == "expression_statement"
}

fn collect_impl_targets(language: SupportedLanguage, node: Node<'_>, source: &str) -> Vec<String> {
    let mut targets = BTreeSet::new();
    match language {
        SupportedLanguage::Rust => {
            if node.kind() == "impl_item" {
                if let Some(trait_node) = node.child_by_field_name("trait") {
                    let trait_name = extract_rust_type_name(trait_node, source);
                    if !trait_name.is_empty() {
                        targets.insert(trait_name);
                    }
                }
            }
        }
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx => {
            if node.kind() == "class_declaration" {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    if child.kind() == "class_heritage" {
                        let mut heritage_cursor = child.walk();
                        for clause in child.children(&mut heritage_cursor) {
                            if matches!(clause.kind(), "extends_clause" | "implements_clause") {
                                extract_ts_heritage_targets(clause, source, &mut targets);
                            }
                        }
                    }
                }
            }
        }
        SupportedLanguage::Python => {
            if node.kind() == "class_definition" {
                if let Some(superclasses) = node.child_by_field_name("superclasses") {
                    let mut cursor = superclasses.walk();
                    for child in superclasses.named_children(&mut cursor) {
                        if let Some(target) = extract_python_superclass_name(child, source) {
                            if !target.is_empty() {
                                targets.insert(target);
                            }
                        }
                    }
                }
            }
        }
        SupportedLanguage::Go => {}
    }
    targets.into_iter().collect()
}

fn extract_rust_type_name(node: Node<'_>, source: &str) -> String {
    match node.kind() {
        "type_identifier" | "identifier" => node_text(node, source).trim().to_string(),
        "scoped_type_identifier" | "scoped_identifier" => node
            .child_by_field_name("name")
            .map(|child| extract_rust_type_name(child, source))
            .unwrap_or_else(|| node_text(node, source).trim().to_string()),
        "generic_type" => node
            .child_by_field_name("type")
            .map(|child| extract_rust_type_name(child, source))
            .unwrap_or_else(|| node_text(node, source).trim().to_string()),
        _ => node_text(node, source).trim().to_string(),
    }
}

fn extract_ts_heritage_targets(clause: Node<'_>, source: &str, targets: &mut BTreeSet<String>) {
    let mut cursor = clause.walk();
    for child in clause.named_children(&mut cursor) {
        if child.kind() == "type_arguments" {
            continue;
        }
        if let Some(target) = extract_ts_target_name(child, source) {
            if !target.is_empty() {
                targets.insert(target);
            }
        }
    }
}

fn extract_ts_target_name(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "identifier" | "type_identifier" => Some(node_text(node, source).trim().to_string()),
        "generic_type" => node
            .child_by_field_name("name")
            .or_else(|| node.child_by_field_name("type"))
            .or_else(|| node.named_child(0))
            .and_then(|child| extract_ts_target_name(child, source)),
        "nested_type_identifier" => node
            .child_by_field_name("name")
            .or_else(|| last_named_child(node))
            .and_then(|child| extract_ts_target_name(child, source)),
        "member_expression" => node
            .child_by_field_name("property")
            .or_else(|| last_named_child(node))
            .and_then(|child| extract_ts_target_name(child, source)),
        "expression_with_type_arguments" => node
            .named_child(0)
            .and_then(|child| extract_ts_target_name(child, source)),
        _ => None,
    }
}

fn extract_python_superclass_name(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "identifier" => Some(node_text(node, source).trim().to_string()),
        "attribute" => node
            .child_by_field_name("attribute")
            .or_else(|| last_named_child(node))
            .map(|child| node_text(child, source).trim().to_string()),
        "subscript" => node
            .child_by_field_name("value")
            .and_then(|child| extract_python_superclass_name(child, source)),
        _ => None,
    }
}

fn last_named_child<'a>(node: Node<'a>) -> Option<Node<'a>> {
    u32::try_from(node.named_child_count().saturating_sub(1))
        .ok()
        .and_then(|index| node.named_child(index))
}

fn collect_symbol_routes(language: SupportedLanguage, node: Node<'_>, source: &str) -> Vec<String> {
    let mut routes = BTreeSet::new();
    match language {
        SupportedLanguage::Rust => collect_rust_attribute_routes(node, source, &mut routes),
        SupportedLanguage::Python => collect_python_decorator_routes(node, source, &mut routes),
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx => {
            collect_ts_decorator_routes(node, source, &mut routes);
        }
        SupportedLanguage::Go => {}
    }
    collect_body_routes(language, node, source, true, &mut routes);
    routes.into_iter().collect()
}

fn collect_rust_attribute_routes(node: Node<'_>, source: &str, routes: &mut BTreeSet<String>) {
    let mut prev = node.prev_sibling();
    while let Some(sibling) = prev {
        match sibling.kind() {
            "attribute_item" => {
                if let Some(route) = extract_rust_attribute_route(sibling, source) {
                    routes.insert(route);
                }
                prev = sibling.prev_sibling();
            }
            "line_comment" | "block_comment" => {
                prev = sibling.prev_sibling();
            }
            _ => break,
        }
    }
}

fn extract_rust_attribute_route(attr_item: Node<'_>, source: &str) -> Option<String> {
    let attr = attr_item
        .named_child(0)
        .filter(|child| child.kind() == "attribute")?;
    let name_node = attr.named_child(0)?;
    let attr_name = match name_node.kind() {
        "identifier" => node_text(name_node, source).trim(),
        "scoped_identifier" => name_node
            .child_by_field_name("name")
            .map(|child| node_text(child, source).trim())
            .unwrap_or(""),
        _ => return None,
    };
    if !matches!(
        attr_name.to_ascii_lowercase().as_str(),
        "get" | "post" | "put" | "delete" | "patch" | "head" | "options" | "route"
    ) {
        return None;
    }
    let args = attr
        .child_by_field_name("arguments")
        .or_else(|| find_descendant_by_kind(attr, "token_tree"))?;
    find_first_string_literal(args, source).filter(|route| !route.is_empty())
}

fn collect_python_decorator_routes(node: Node<'_>, source: &str, routes: &mut BTreeSet<String>) {
    let Some(parent) = node.parent() else {
        return;
    };
    if parent.kind() != "decorated_definition" {
        return;
    }
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        if child.kind() == "decorator" {
            if let Some(route) = extract_python_decorator_route(child, source) {
                routes.insert(route);
            }
        }
    }
}

fn extract_python_decorator_route(decorator: Node<'_>, source: &str) -> Option<String> {
    let call_node = find_descendant_by_kind(decorator, "call")?;
    let callee = call_node
        .child_by_field_name("function")
        .and_then(|function| extract_callee_identifier(function, source))?;
    if !matches!(
        callee.to_ascii_lowercase().as_str(),
        "get" | "post" | "put" | "delete" | "patch" | "head" | "options" | "route"
    ) {
        return None;
    }
    let args = call_node.child_by_field_name("arguments")?;
    extract_first_route_arg(args, source, false)
}

fn collect_ts_decorator_routes(node: Node<'_>, source: &str, routes: &mut BTreeSet<String>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "decorator" {
            if let Some(route) = extract_ts_decorator_route(child, source) {
                routes.insert(route);
            }
        }
    }

    collect_ts_preceding_decorator_routes(node, source, routes);
    if let Some(parent) = node.parent() {
        if parent.kind() == "export_statement" {
            let mut parent_cursor = parent.walk();
            for child in parent.children(&mut parent_cursor) {
                if child.kind() == "decorator" {
                    if let Some(route) = extract_ts_decorator_route(child, source) {
                        routes.insert(route);
                    }
                }
            }
            collect_ts_preceding_decorator_routes(parent, source, routes);
        }
    }
}

fn collect_ts_preceding_decorator_routes(
    node: Node<'_>,
    source: &str,
    routes: &mut BTreeSet<String>,
) {
    let mut prev = node.prev_sibling();
    while let Some(sibling) = prev {
        match sibling.kind() {
            "decorator" => {
                if let Some(route) = extract_ts_decorator_route(sibling, source) {
                    routes.insert(route);
                }
                prev = sibling.prev_sibling();
            }
            "comment" => {
                prev = sibling.prev_sibling();
            }
            _ => break,
        }
    }
}

fn extract_ts_decorator_route(decorator: Node<'_>, source: &str) -> Option<String> {
    let call_node = find_descendant_by_kind(decorator, "call_expression")?;
    let callee = call_node
        .child_by_field_name("function")
        .and_then(|function| extract_callee_identifier(function, source))?;
    if !matches!(
        callee.to_ascii_lowercase().as_str(),
        "get" | "post" | "put" | "delete" | "patch" | "head" | "options" | "all" | "route"
    ) {
        return None;
    }
    let args = call_node.child_by_field_name("arguments")?;
    extract_first_route_arg(args, source, false)
}

fn collect_body_routes(
    language: SupportedLanguage,
    node: Node<'_>,
    source: &str,
    is_root: bool,
    routes: &mut BTreeSet<String>,
) {
    if !is_root && classify_symbol_node(language, node, source).is_some() {
        return;
    }

    let is_call = match language {
        SupportedLanguage::Python => node.kind() == "call",
        SupportedLanguage::Rust
        | SupportedLanguage::TypeScript
        | SupportedLanguage::Tsx
        | SupportedLanguage::Go => node.kind() == "call_expression",
    };

    if is_call {
        if let Some(route) = extract_call_route(language, node, source) {
            routes.insert(route);
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_body_routes(language, child, source, false, routes);
    }
}

fn extract_call_route(
    language: SupportedLanguage,
    call_node: Node<'_>,
    source: &str,
) -> Option<String> {
    let callee = call_node
        .child_by_field_name("function")
        .and_then(|function| extract_callee_identifier(function, source))?;
    let args = call_node.child_by_field_name("arguments")?;

    let (is_route_call, require_leading_slash) = match language {
        SupportedLanguage::Rust => match callee.as_str() {
            "route" => (true, false),
            "get" | "post" | "put" | "delete" | "patch" | "head" | "options" => (true, true),
            _ => (false, false),
        },
        SupportedLanguage::Python => match callee.as_str() {
            "route" | "add_url_rule" | "add_api_route" => (true, true),
            "get" | "post" | "put" | "delete" | "patch" | "head" | "options" => (true, true),
            _ => (false, false),
        },
        SupportedLanguage::TypeScript | SupportedLanguage::Tsx => match callee.as_str() {
            "route" => (true, false),
            "get" | "post" | "put" | "delete" | "patch" | "head" | "options" | "all" => {
                (true, true)
            }
            _ => (false, false),
        },
        SupportedLanguage::Go => match callee.as_str() {
            "HandleFunc" | "Handle" | "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD"
            | "OPTIONS" | "Route" => (true, false),
            "get" | "post" | "put" | "delete" | "patch" => (true, true),
            _ => (false, false),
        },
    };

    if !is_route_call {
        return None;
    }

    extract_first_route_arg(args, source, require_leading_slash)
}

fn extract_first_route_arg(
    args: Node<'_>,
    source: &str,
    require_leading_slash: bool,
) -> Option<String> {
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        let candidate = if child.kind() == "keyword_argument" {
            let key = child
                .child_by_field_name("name")
                .map(|name| node_text(name, source).trim())
                .unwrap_or("");
            if matches!(key, "rule" | "path") {
                child
                    .child_by_field_name("value")
                    .and_then(|value| extract_string_literal(value, source))
            } else {
                None
            }
        } else {
            extract_string_literal(child, source)
        };

        if let Some(route) = candidate {
            if !route.is_empty() && (!require_leading_slash || route.starts_with('/')) {
                return Some(route);
            }
            return None;
        }
    }
    None
}

fn find_first_string_literal(node: Node<'_>, source: &str) -> Option<String> {
    if let Some(value) = extract_string_literal(node, source) {
        return Some(value);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(value) = find_first_string_literal(child, source) {
            return Some(value);
        }
    }
    None
}

fn extract_string_literal(node: Node<'_>, source: &str) -> Option<String> {
    let text = node_text(node, source).trim();
    match node.kind() {
        "string_literal" | "interpreted_string_literal" => text
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .map(str::to_string),
        "raw_string_literal" => {
            if let Some(inner) = text
                .strip_prefix('`')
                .and_then(|rest| rest.strip_suffix('`'))
            {
                return Some(inner.to_string());
            }
            let without_r = text.strip_prefix('r')?;
            let hashes = without_r.bytes().take_while(|byte| *byte == b'#').count();
            let prefix = format!("{}\"", "#".repeat(hashes));
            let suffix = format!("\"{}", "#".repeat(hashes));
            without_r
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(&suffix))
                .map(str::to_string)
        }
        "string" => {
            let has_interpolation = (0..node.named_child_count()).any(|index| {
                u32::try_from(index)
                    .ok()
                    .and_then(|idx| node.named_child(idx))
                    .is_some_and(|child| child.kind() == "interpolation")
            });
            if has_interpolation {
                return None;
            }
            for index in 0..node.named_child_count() {
                if let Some(child) = u32::try_from(index)
                    .ok()
                    .and_then(|idx| node.named_child(idx))
                {
                    if child.kind() == "string_content" {
                        return Some(node_text(child, source).to_string());
                    }
                }
            }
            let trimmed = text.trim_start_matches(|ch: char| {
                matches!(ch, 'f' | 'F' | 'r' | 'R' | 'u' | 'U' | 'b' | 'B')
            });
            for quote in ["\"\"\"", "'''", "\"", "'"] {
                if let Some(inner) = trimmed
                    .strip_prefix(quote)
                    .and_then(|rest| rest.strip_suffix(quote))
                {
                    return Some(inner.to_string());
                }
            }
            None
        }
        "template_string" => {
            let has_substitution = (0..node.named_child_count()).any(|index| {
                u32::try_from(index)
                    .ok()
                    .and_then(|idx| node.named_child(idx))
                    .is_some_and(|child| child.kind() == "template_substitution")
            });
            if has_substitution {
                return None;
            }
            text.strip_prefix('`')
                .and_then(|rest| rest.strip_suffix('`'))
                .map(str::to_string)
        }
        _ => None,
    }
}

fn find_descendant_by_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    if node.kind() == kind {
        return Some(node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(found) = find_descendant_by_kind(child, kind) {
            return Some(found);
        }
    }
    None
}

fn extract_callee_identifier(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "identifier" | "field_identifier" | "property_identifier" => {
            Some(node_text(node, source).trim().to_string())
        }
        "scoped_identifier" => node
            .child_by_field_name("name")
            .map(|child| node_text(child, source).trim().to_string()),
        "field_expression" | "member_expression" | "attribute" | "selector_expression" => {
            if let Some(field) = node
                .child_by_field_name("field")
                .or_else(|| node.child_by_field_name("property"))
                .or_else(|| node.child_by_field_name("attribute"))
            {
                return Some(node_text(field, source).trim().to_string());
            }
            u32::try_from(node.named_child_count().saturating_sub(1))
                .ok()
                .and_then(|idx| node.named_child(idx))
                .map(|child| node_text(child, source).trim().to_string())
        }
        _ => None,
    }
}

fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}
