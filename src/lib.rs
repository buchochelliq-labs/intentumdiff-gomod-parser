//! go.mod parser plugin — full-parse mode on tree-sitter-gomod (issue #48). A go.mod is
//! a KEYED dependency manifest: review identity lives in module paths, so require/
//! replace/exclude specs are labeled by their module path and keep the version as a
//! semantic child — a version bump pairs as ONE MODIFICATION under a stable identity.

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    ts_convert::{convert_semantic, node_to_cst},
    tree::SemanticNodeBuilder,
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const LANGUAGE_ID: &str = "gomod";
const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

const DEFAULT_OLD: &str =
    "module example.com/app\n\ngo 1.22\n\nrequire (\n\tgithub.com/pkg/errors v0.9.1\n)\n";
const DEFAULT_NEW: &str =
    "module example.com/app\n\ngo 1.22\n\nrequire (\n\tgithub.com/pkg/errors v0.9.2\n)\n";

// Directives and specs carry review meaning; parens, keywords and comments are dropped.
const SEMANTIC_TYPES: &[&str] = &[
    "source_file",
    "module_directive",
    "go_directive",
    "toolchain_directive",
    "require_directive",
    "require_spec",
    "replace_directive",
    "replace_spec",
    "exclude_directive",
    "exclude_spec",
    "retract_directive",
    "retract_spec",
    "module_path",
    "go_version",
    "version",
    "file_path",
    "indirect",
];

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}

fn basename(path: &str) -> &str {
    path.rsplit(|ch| ch == '/' || ch == '\\')
        .next()
        .unwrap_or(path)
}

fn detect_language_impl(filename: &str, _content: &str) -> String {
    if basename(filename).eq_ignore_ascii_case("go.mod") {
        LANGUAGE_ID.to_string()
    } else {
        String::new()
    }
}

/// First non-empty LEAF text under `node` (CstNode only carries text on leaves).
fn leaf_text(node: &CstNode) -> Option<String> {
    if node.is_leaf() {
        let text = node.text_or_empty().trim();
        if !text.is_empty() {
            return Some(text.chars().take(120).collect());
        }
        return None;
    }
    node.children.iter().find_map(leaf_text)
}

/// First descendant of `key_type`, read via its leaves.
fn key_text(node: &CstNode, key_type: &str) -> Option<String> {
    fn find_key(node: &CstNode, key_type: &str) -> Option<String> {
        if node.node_type == key_type {
            if let Some(text) = leaf_text(node) {
                return Some(text);
            }
        }
        for child in &node.children {
            if let Some(text) = find_key(child, key_type) {
                return Some(text);
            }
        }
        None
    }
    find_key(node, key_type)
}

fn label_for(node: &CstNode) -> String {
    if node.is_leaf() {
        return node.text_or_empty().trim().chars().take(120).collect();
    }
    match node.node_type.as_str() {
        // Specs and the module directive are identified by their module path.
        "module_directive" | "require_spec" | "replace_spec" | "exclude_spec" => {
            key_text(node, "module_path").unwrap_or_else(|| node.node_type.clone())
        }
        "go_directive" => key_text(node, "go_version").unwrap_or_else(|| "go".to_string()),
        "retract_spec" => key_text(node, "version").unwrap_or_else(|| node.node_type.clone()),
        "module_path" | "version" | "go_version" | "file_path" => {
            leaf_text(node).unwrap_or_else(|| node.node_type.clone())
        }
        _ => node.node_type.clone(),
    }
}

/// cmd/go's test for the `// indirect` marker on a requirement's line (`isIndirect` in
/// golang.org/x/mod/modfile): the comment's words after `//` are exactly `indirect`, or
/// start with `indirect;` followed by more text.
fn is_indirect_marker(comment: &str) -> bool {
    let words: Vec<&str> = comment
        .strip_prefix("//")
        .unwrap_or(comment)
        .split_whitespace()
        .collect();
    (words.len() == 1 && words[0] == "indirect") || (words.len() > 1 && words[0] == "indirect;")
}

/// `// indirect` after a requirement is not an ordinary comment: cmd/go reads it as the
/// requirement's Indirect flag (`go mod edit -json`), and `go mod tidy` maintains it. A
/// comment child of `require_spec` sits on the spec's own line (it is the line's suffix
/// comment), so when it is the marker it becomes an `indirect` node, normalised so that
/// `// indirect` and `//indirect` are the same flag (gomod-parser#4). Other comments stay
/// non-semantic.
fn mark_indirect_requirements(node: &mut CstNode) {
    if node.node_type == "require_spec" {
        if let Some(comment) = node
            .children
            .iter_mut()
            .find(|child| child.node_type == "comment")
        {
            if is_indirect_marker(comment.text_or_empty()) {
                comment.node_type = "indirect".to_string();
                comment.text = Some("indirect".to_string());
                comment.children.clear();
            }
        }
        return;
    }
    for child in &mut node.children {
        mark_indirect_requirements(child);
    }
}

fn parse_source(source: &str) -> Result<CstNode, String> {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_gomod::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|_| "Failed to load gomod grammar".to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "tree-sitter failed to parse go.mod".to_string())?;
    let mut cst = node_to_cst(tree.root_node(), source.as_bytes());
    mark_indirect_requirements(&mut cst);
    Ok(cst)
}

fn process_impl(source: &str) -> String {
    let cst = match parse_source(source) {
        Ok(cst) => cst,
        Err(err) => return format!(r#"{{"error":"{}"}}"#, err),
    };
    let mut memo = std::collections::HashMap::new();
    let node = convert_semantic(&cst, "0", &mut memo, &is_semantic, &label_for).unwrap_or_else(|| {
        SemanticNodeBuilder::new("0", "source_file", LANGUAGE_ID, 0, 0, 0, 0, "0").build()
    });
    match serde_json::to_string(&node) {
        Ok(serialized) => serialized,
        Err(err) => format!(r#"{{"error":"Serialisation error: {}"}}"#, err),
    }
}

struct GomodParser;

impl Guest for GomodParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }

    fn grammar_id() -> String {
        LANGUAGE_ID.to_string()
    }

    fn detect_language(filename: String, content: String) -> String {
        detect_language_impl(&filename, &content)
    }

    fn preprocess_source(source: String) -> String {
        source
    }

    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: DEFAULT_OLD.to_string(),
            new: DEFAULT_NEW.to_string(),
        }
    }

    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }

    fn trivia_node_types() -> Vec<String> {
        vec![]
    }

    fn language_ids() -> Vec<String> {
        vec![LANGUAGE_ID.to_string()]
    }

    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }

    fn priority() -> i32 {
        5
    }
}

export!(GomodParser);

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        GomodParser::process(source.to_string(), "gomod".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        GomodParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("go.mod", "", "gomod"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "gomod",
        language_ids: ["gomod"],
        samples: [
            &GomodParser::example("gomod".to_string()).old,
            &GomodParser::example("gomod".to_string()).new,
        ],
        exported_grammar_id: GomodParser::grammar_id,
        exported_language_ids: GomodParser::language_ids,
    }
    use intentumdiff_plugin_sdk::tree::SemanticNode;

    fn labels_by_type(node: &SemanticNode, node_type: &str, out: &mut Vec<String>) {
        if node.node_type == node_type {
            out.push(node.label.clone());
        }
        for child in &node.children {
            labels_by_type(child, node_type, out);
        }
    }

    #[test]
    fn parser_mode_is_full_parse() {
        assert_eq!(GomodParser::get_parser_mode(), ParserMode::FullParse);
    }

    #[test]
    fn detects_only_go_mod_files() {
        assert_eq!(detect_language_impl("go.mod", ""), LANGUAGE_ID);
        assert_eq!(detect_language_impl("services/api/go.mod", ""), LANGUAGE_ID);
        assert_eq!(detect_language_impl("go.sum", ""), "");
        assert_eq!(detect_language_impl("main.go", ""), "");
    }

    #[test]
    fn specs_are_labeled_by_module_path_with_version_children() {
        let parsed = process_impl(DEFAULT_NEW);
        intentumdiff_plugin_sdk::testing::assert_valid_json(&parsed, LANGUAGE_ID);
        let root: SemanticNode = serde_json::from_str(&parsed).unwrap();
        let mut specs = Vec::new();
        labels_by_type(&root, "require_spec", &mut specs);
        assert_eq!(specs, vec!["github.com/pkg/errors".to_string()], "specs: {specs:?}");
        let mut versions = Vec::new();
        labels_by_type(&root, "version", &mut versions);
        assert!(versions.contains(&"v0.9.2".to_string()), "versions: {versions:?}");
        let mut modules = Vec::new();
        labels_by_type(&root, "module_directive", &mut modules);
        assert_eq!(modules, vec!["example.com/app".to_string()], "modules: {modules:?}");
    }

    fn require_specs(source: &str) -> Vec<(String, bool)> {
        fn walk(node: &SemanticNode, out: &mut Vec<(String, bool)>) {
            if node.node_type == "require_spec" {
                let indirect = node.children.iter().any(|c| c.node_type == "indirect");
                out.push((node.label.clone(), indirect));
            }
            for child in &node.children {
                walk(child, out);
            }
        }
        let root: SemanticNode = serde_json::from_str(&process_impl(source)).unwrap();
        let mut out = Vec::new();
        walk(&root, &mut out);
        out
    }

    #[test]
    fn indirect_marker_is_an_attribute_of_the_requirement() {
        // gomod-parser#4: `// indirect` was dropped with the other comments, so adding or
        // removing it diffed as style-only. cmd/go's rule: the words after `//` are exactly
        // `indirect`, or start with `indirect;`.
        let direct = "module example.com/m\n\ngo 1.21\n\nrequire a.b/c v1.0.0\n";
        let indirect = "module example.com/m\n\ngo 1.21\n\nrequire a.b/c v1.0.0 // indirect\n";
        assert_eq!(require_specs(direct), vec![("a.b/c".to_string(), false)]);
        assert_eq!(require_specs(indirect), vec![("a.b/c".to_string(), true)]);
        let old: SemanticNode = serde_json::from_str(&process_impl(direct)).unwrap();
        let new: SemanticNode = serde_json::from_str(&process_impl(indirect)).unwrap();
        assert_ne!(old.structural_hash, new.structural_hash);

        let block = "module m\nrequire (\n\ta.b/c v1.0.0 // indirect\n\tx.y/z v1.0.0 // indirect; why\n\tq.r/s v1.0.0 //indirect\n\tn.o/p v1.0.0 // indirect use\n\t// indirect\n\tt.u/v v1.0.0\n\tk.l/m v1.0.0 // pinned\n)\n";
        let flags: Vec<(String, bool)> = [
            ("a.b/c", true),
            ("x.y/z", true),
            ("q.r/s", true),
            ("n.o/p", false),
            ("t.u/v", false),
            ("k.l/m", false),
        ]
        .iter()
        .map(|(path, flag)| (path.to_string(), *flag))
        .collect();
        assert_eq!(require_specs(block), flags);

        // The marker's spelling is not part of the flag.
        let spaced: SemanticNode = serde_json::from_str(&process_impl(indirect)).unwrap();
        let tight: SemanticNode =
            serde_json::from_str(&process_impl(&indirect.replace("// indirect", "//indirect")))
                .unwrap();
        assert_eq!(spaced.structural_hash, tight.structural_hash);
    }

    #[test]
    fn version_bump_changes_the_root_hash() {
        let old: SemanticNode = serde_json::from_str(&process_impl(DEFAULT_OLD)).unwrap();
        let new: SemanticNode = serde_json::from_str(&process_impl(DEFAULT_NEW)).unwrap();
        assert_ne!(old.structural_hash, new.structural_hash);
    }
}
