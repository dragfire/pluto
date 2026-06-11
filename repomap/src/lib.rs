use ignore::WalkBuilder;
use std::fs;
use std::path::PathBuf;
use tree_sitter::{Language, Parser, Query, QueryCursor, StreamingIterator, Tree};
use tree_sitter_rust;

pub trait AstParser {
    fn language(&self) -> Language;

    fn elision_query(&self) -> &'static str;

    fn parse_code(&self, code: &str) -> Option<Tree> {
        let mut parser = Parser::new();

        if parser.set_language(&self.language()).is_err() {
            return None;
        }

        parser.parse(code, None)
    }

    fn elide_code(&self, code: &str, tree: &Tree) -> String {
        let language = self.language();
        let query_source = self.elision_query();

        let query = Query::new(&language, query_source).expect("Invalid Query");
        let body_capture_index = query
            .capture_index_for_name("func_body")
            .expect("Query must contain a @func_body capture");

        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(&query, tree.root_node(), code.as_bytes());

        let mut elided_code = String::with_capacity(code.len());
        let mut last_byte_index = 0;

        while let Some(m) = matches.next() {
            for capture in m.captures {
                if capture.index == body_capture_index {
                    let start_byte = capture.node.start_byte();
                    let end_byte = capture.node.end_byte();

                    if start_byte >= last_byte_index {
                        elided_code.push_str(&code[last_byte_index..start_byte]);
                        elided_code.push_str("{ /* elided */ }");
                        last_byte_index = end_byte;
                    }
                }
            }
        }

        if last_byte_index < code.len() {
            elided_code.push_str(&code[last_byte_index..]);
        }

        elided_code
    }
}

pub struct RustParser;

impl AstParser for RustParser {
    fn language(&self) -> Language {
        tree_sitter_rust::LANGUAGE.into()
    }

    fn elision_query(&self) -> &'static str {
        "(function_item name: (identifier) @func_name body: (block) @func_body) @complete_function"
    }
}

pub struct RepoMap {
    pub workspace_root: PathBuf,
}

impl RepoMap {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: root.into(),
        }
    }

    pub fn scan_workspace(&self) -> Vec<PathBuf> {
        let walker = WalkBuilder::new(&self.workspace_root).build();

        walker
            .into_iter()
            .filter_map(|result| result.ok())
            .filter(|entry| entry.file_type().map(|ft| ft.is_file()).unwrap_or(false))
            .map(|entry| entry.path().to_path_buf())
            .collect()
    }

    pub fn read_file(&self, relative_path: &str) -> Result<String, std::io::Error> {
        let full_path = self.workspace_root.join(relative_path);
        fs::read_to_string(full_path)
    }

    pub fn get_parser(&self, extension: &str) -> Option<Box<dyn AstParser>> {
        match extension {
            "rs" => Some(Box::new(RustParser)),
            _ => None,
        }
    }

    pub fn assemble(&self) -> String {
        let valid_files = self.scan_workspace();
        let mut final_context = String::new();

        for file in valid_files {
            // WalkBuilder already returns paths containing the workspace_root,
            // so we can read the file directly without double-joining it!
            if let Ok(content) = fs::read_to_string(&file) {
                let extension = file.extension().and_then(|ext| ext.to_str()).unwrap_or("");

                final_context.push_str(&format!("\n\n--- File: {:?} ---\n", file.display()));

                if let Some(parser) = self.get_parser(extension) {
                    if let Some(tree) = parser.parse_code(&content) {
                        let skeleton = parser.elide_code(&content, &tree);
                        final_context.push_str(&skeleton);
                        continue;
                    }
                }

                // Fallback for files without a parser
                final_context.push_str(&content);
            }
        }

        final_context
    }
}
