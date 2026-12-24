//! The languages the repo map reads: from a file's name to its grammar and tags query.

use tree_sitter::{Language, Query};

/// A language the repo map outlines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Lang {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
}

impl Lang {
    #[cfg(test)]
    pub(crate) const ALL: [Lang; 6] =
        [Self::Rust, Self::Python, Self::JavaScript, Self::TypeScript, Self::Tsx, Self::Go];

    /// The language of a workspace-relative path, from its extension.
    pub(crate) fn of_path(path: &str) -> Option<Self> {
        let name = path.rsplit('/').next()?;
        let (_, extension) = name.rsplit_once('.')?;
        Some(match extension.to_ascii_lowercase().as_str() {
            "rs" => Self::Rust,
            "py" | "pyi" => Self::Python,
            "js" | "mjs" | "cjs" | "jsx" => Self::JavaScript,
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "go" => Self::Go,
            _ => return None,
        })
    }

    fn language(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }

    fn tags(self) -> String {
        match self {
            Self::Rust => tree_sitter_rust::TAGS_QUERY.to_string(),
            Self::Python => tree_sitter_python::TAGS_QUERY.to_string(),
            Self::JavaScript => tree_sitter_javascript::TAGS_QUERY.to_string(),
            // The TypeScript query only adds what TypeScript has on top of JavaScript: its
            // functions and classes are the JavaScript query's.
            Self::TypeScript | Self::Tsx => {
                format!("{}\n{}", tree_sitter_javascript::TAGS_QUERY, tree_sitter_typescript::TAGS_QUERY)
            }
            Self::Go => tree_sitter_go::TAGS_QUERY.to_string(),
        }
    }

    /// The grammar for the parser.
    pub(crate) fn grammar(self) -> Language {
        self.language()
    }

    /// The grammar's tags query, which names what a file defines and what it refers to; `None`
    /// if the grammar and its query don't agree.
    pub(crate) fn query(self) -> Option<Query> {
        Query::new(&self.language(), &self.tags()).ok()
    }
}
