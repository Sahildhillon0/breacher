//! What one file defines and what it refers to, from its grammar's tags query.

use streaming_iterator::StreamingIterator;
use tree_sitter::{Parser, Query, QueryCursor};

use super::langs::Lang;

/// A name a file defines.
#[derive(Debug)]
pub(crate) struct Def {
    pub name: String,
    /// What it is, in a word or two (`fn`, `class`).
    pub kind: String,
    /// Where it is, counting lines from 1.
    pub line: usize,
}

/// A file's definitions, and the names it refers to.
#[derive(Debug)]
pub(crate) struct Outline {
    pub defs: Vec<Def>,
    pub refs: Vec<String>,
}

fn short(kind: &str) -> &str {
    match kind {
        "function" => "fn",
        "module" => "mod",
        "constant" => "const",
        other => other,
    }
}

/// The outline of `text`, a file in `lang`, or `None` if it can't be read as one.
pub(crate) fn outline(parser: &mut Parser, lang: Lang, query: &Query, text: &str) -> Option<Outline> {
    parser.set_language(&lang.grammar()).ok()?;
    let tree = parser.parse(text, None)?;
    let source = text.as_bytes();
    let labels = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), source);
    let mut outline = Outline { defs: Vec::new(), refs: Vec::new() };
    while let Some(found) = matches.next() {
        let mut name = None;
        let mut role = None;
        for capture in found.captures {
            let label = labels[capture.index as usize];
            if label == "name" {
                name = Some(capture.node);
            } else if let Some(kind) = label.strip_prefix("definition.") {
                role = Some((true, kind));
            } else if label.starts_with("reference.") {
                role = Some((false, ""));
            }
        }
        let (Some(name), Some((is_definition, kind))) = (name, role) else { continue };
        let Ok(word) = name.utf8_text(source) else { continue };
        if is_definition {
            outline.defs.push(Def {
                name: word.to_string(),
                kind: short(kind).to_string(),
                line: name.start_position().row + 1,
            });
        } else {
            outline.refs.push(word.to_string());
        }
    }
    Some(outline)
}
