//! Which language server answers for a file, found from the file's type and the project's own
//! files, and what the harness may change about that.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A language Breacher knows a language server for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LspLanguage {
    /// `.rs`, in a project with a `Cargo.toml`: rust-analyzer.
    Rust,
    /// `.ts`, `.tsx`, `.js`, `.jsx` and their module forms, in a project with a `tsconfig.json`,
    /// `jsconfig.json` or `package.json`: typescript-language-server.
    TypeScript,
    /// `.py` and `.pyi`, in a project with a `pyproject.toml`, `setup.py` or `setup.cfg`:
    /// pyright, else pylsp.
    Python,
    /// `.go`, in a project with a `go.mod`: gopls.
    Go,
}

impl LspLanguage {
    /// Every language, in the order they are listed to the agent.
    pub const ALL: [LspLanguage; 4] = [Self::Rust, Self::TypeScript, Self::Python, Self::Go];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::TypeScript => "TypeScript and JavaScript",
            Self::Python => "Python",
            Self::Go => "Go",
        }
    }

    /// The language a file is in and the id the protocol calls it, from its extension.
    pub(crate) fn of_path(path: &str) -> Option<(Self, &'static str)> {
        let extension = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
        Some(match extension.as_str() {
            "rs" => (Self::Rust, "rust"),
            "ts" | "mts" | "cts" => (Self::TypeScript, "typescript"),
            "tsx" => (Self::TypeScript, "typescriptreact"),
            "js" | "mjs" | "cjs" => (Self::TypeScript, "javascript"),
            "jsx" => (Self::TypeScript, "javascriptreact"),
            "py" | "pyi" => (Self::Python, "python"),
            "go" => (Self::Go, "go"),
            _ => return None,
        })
    }

    /// The files at the workspace root that say there is a project of this language; any one
    /// will do.
    pub(crate) fn markers(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &["Cargo.toml"],
            Self::TypeScript => &["tsconfig.json", "jsconfig.json", "package.json"],
            Self::Python => &["pyproject.toml", "setup.py", "setup.cfg"],
            Self::Go => &["go.mod"],
        }
    }

    /// The servers tried, in order, until one is on the PATH; each is a program and its arguments.
    pub(crate) fn defaults(self) -> Vec<Vec<String>> {
        let command = |parts: &[&str]| parts.iter().map(|part| part.to_string()).collect();
        match self {
            Self::Rust => vec![command(&["rust-analyzer"])],
            Self::TypeScript => vec![command(&["typescript-language-server", "--stdio"])],
            Self::Python => vec![command(&["pyright-langserver", "--stdio"]), command(&["pylsp"])],
            Self::Go => vec![command(&["gopls"])],
        }
    }
}

/// What the harness tells a sandbox about language servers (it reads them from its config; the
/// sandbox reads no files of its own).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspConfig {
    /// A command (program, then arguments) that replaces the default servers of a language.
    pub commands: Vec<(LspLanguage, Vec<String>)>,
    /// How long a server may take to start and answer `initialize`.
    pub start_timeout: Duration,
    /// How long any one request may take.
    pub request_timeout: Duration,
    /// How long diagnostics may take to settle after a change, shared by the files of one action.
    pub settle_timeout: Duration,
    /// How many times a server that dies is started again, before it is left stopped until the
    /// sandbox is reset.
    pub max_restarts: u32,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            start_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(20),
            settle_timeout: Duration::from_secs(30),
            max_restarts: 2,
        }
    }
}

impl LspConfig {
    /// The servers to try for `language`: the configured command alone, or the defaults.
    pub(crate) fn candidates(&self, language: LspLanguage) -> Vec<Vec<String>> {
        match self.commands.iter().find(|(configured, _)| *configured == language) {
            Some((_, command)) => vec![command.clone()],
            None => language.defaults(),
        }
    }
}

/// Whether `program` can be run: a path to an executable file, or a name found in a directory of
/// the PATH as this process sees it (inside the sandbox, for the daemon).
pub(crate) fn on_path(program: &str) -> bool {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return is_executable(path);
    }
    let Some(directories) = std::env::var_os("PATH") else { return false };
    let suffixes: &[&str] = if cfg!(windows) { &["", ".exe", ".cmd", ".bat"] } else { &[""] };
    std::env::split_paths(&directories)
        .any(|directory| suffixes.iter().any(|suffix| is_executable(&directory.join(format!("{program}{suffix}")))))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_told_apart_by_extension() {
        assert_eq!(LspLanguage::of_path("src/lib.rs"), Some((LspLanguage::Rust, "rust")));
        assert_eq!(LspLanguage::of_path("a/B.TSX"), Some((LspLanguage::TypeScript, "typescriptreact")));
        assert_eq!(LspLanguage::of_path("x.mjs"), Some((LspLanguage::TypeScript, "javascript")));
        assert_eq!(LspLanguage::of_path("x.pyi"), Some((LspLanguage::Python, "python")));
        assert_eq!(LspLanguage::of_path("main.go"), Some((LspLanguage::Go, "go")));
        assert_eq!(LspLanguage::of_path("README.md"), None);
        assert_eq!(LspLanguage::of_path("Makefile"), None);
    }

    #[test]
    fn a_configured_command_replaces_the_defaults() {
        let config = LspConfig {
            commands: vec![(LspLanguage::Rust, vec!["my-ra".into(), "--flag".into()])],
            ..LspConfig::default()
        };
        assert_eq!(config.candidates(LspLanguage::Rust), vec![vec!["my-ra".to_string(), "--flag".to_string()]]);
        assert_eq!(config.candidates(LspLanguage::Go), vec![vec!["gopls".to_string()]]);
        assert_eq!(config.candidates(LspLanguage::Python).len(), 2, "pyright, then pylsp");
    }

    #[test]
    fn the_path_is_searched_and_a_missing_program_is_not_found() {
        assert!(on_path("sh") || cfg!(windows));
        assert!(!on_path("breacher-no-such-language-server"));
        assert!(!on_path("/nonexistent/dir/server"));
    }
}
