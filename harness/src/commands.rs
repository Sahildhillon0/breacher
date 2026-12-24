//! Slash commands the user and the project add: Markdown prompt templates.
//!
//! A file `<folder>/foo.md` is `/foo`, and `$ARGUMENTS` in it becomes whatever the user types
//! after the name. The user's folder is read before the project's, so a project file never
//! replaces one of theirs. Project commands are untrusted input (like `AGENTS.md`): the TUI
//! shows one and asks before its first use in a session.

use std::path::{Path, PathBuf};

/// The most of one template that is read; a longer file is left out.
const TEMPLATE_MAX: u64 = 64 * 1024;

/// A built-in command and what it does, for the suggestion popup and `/help`.
pub(crate) struct Builtin {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
}

/// The built-in commands, in the order they are suggested. `/agents` comes with its stage.
pub(crate) const BUILTINS: [Builtin; 24] = [
    Builtin { name: "ask", description: "Ask before every action." },
    Builtin { name: "plan", description: "Only read, then propose one plan to approve." },
    Builtin { name: "auto", description: "Run actions without asking (the default)." },
    Builtin { name: "connect", description: "Accounts: connect a provider, or switch, rename or remove one." },
    Builtin { name: "model", description: "Choose the model this session thinks with." },
    Builtin {
        name: "engage",
        description: "Engagements: set up a CTF challenge or a bug-bounty target, or go on with one.",
    },
    Builtin { name: "net", description: "Network settings: off, allow hosts, or open." },
    Builtin { name: "scope", description: "The engagement's scope, read-only." },
    Builtin {
        name: "targets",
        description: "The engagement's tubes, SOCKS proxy and captured web requests, read-only.",
    },
    Builtin {
        name: "tools",
        description: "Offensive tools: which are installed vs missing, and install the missing ones.",
    },
    Builtin {
        name: "evidence",
        description: "The engagement's evidence set (flags, pocs, notes, findings), read-only.",
    },
    Builtin { name: "submit", description: "Show the recognised flag to submit, and POST it if a submit URL is set." },
    Builtin { name: "poc", description: "Capture the latest intercepted web request(s) as a re-runnable PoC." },
    Builtin { name: "note", description: "Add a note to the engagement's evidence, for the writeup (/note <text>)." },
    Builtin {
        name: "report",
        description: "Build the engagement's CTF writeup or bounty report (Markdown) from its evidence.",
    },
    Builtin { name: "mcp", description: "MCP servers: their status, where each runs, and on/off." },
    Builtin {
        name: "recommend",
        description: "Recommended offensive-security MCP servers: review and enable them (writes config.toml).",
    },
    Builtin { name: "terminal", description: "Open or leave the terminal pane." },
    Builtin { name: "undo", description: "Go back to an earlier checkpoint." },
    Builtin { name: "replay", description: "Replay a stored session, read-only." },
    Builtin { name: "export", description: "Export this session's audit (JSONL, Markdown, HTML)." },
    Builtin { name: "index", description: "Index this workspace with CodeGraph." },
    Builtin { name: "skills", description: "List skills; approve a project's with /skills approve <name>." },
    Builtin { name: "help", description: "List the commands." },
];

/// Where a command came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// The user's own folder.
    User,
    /// The project's `.breacher/commands`: untrusted, approved before its first use.
    Project,
}

/// One command: `/name` stands for its template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Template {
    pub(crate) name: String,
    pub(crate) text: String,
    pub(crate) origin: Origin,
    pub(crate) path: PathBuf,
}

impl Template {
    /// What it does, for the popup: its first line that says something, cut short.
    pub(crate) fn summary(&self) -> String {
        let line = self.text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
        if line.chars().count() > 80 {
            format!("{}…", line.chars().take(80).collect::<String>())
        } else {
            line.to_string()
        }
    }

    /// The prompt it stands for: `$ARGUMENTS` becomes `arguments`, or, when the template has
    /// no placeholder, the arguments are added after it.
    pub(crate) fn expand(&self, arguments: &str) -> String {
        if self.text.contains("$ARGUMENTS") {
            self.text.replace("$ARGUMENTS", arguments)
        } else if arguments.trim().is_empty() {
            self.text.clone()
        } else {
            format!("{}\n\n{}", self.text.trim_end(), arguments.trim())
        }
    }
}

/// The commands found for a workspace, the user's first, each name once.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Commands {
    found: Vec<Template>,
}

impl Commands {
    /// Reads `*.md` from the user's folder and the project's. A file whose name isn't a plain
    /// command name, that can't be read, or that is too long is left out; no link is followed.
    pub(crate) fn read(user: Option<&Path>, project: Option<&Path>) -> Self {
        let mut found: Vec<Template> = Vec::new();
        for (folder, origin) in [(user, Origin::User), (project, Origin::Project)] {
            let Some(folder) = folder else { continue };
            let Ok(entries) = std::fs::read_dir(folder) else { continue };
            let mut here: Vec<Template> = entries.flatten().filter_map(|entry| read_one(&entry, origin)).collect();
            here.sort_by(|a, b| a.name.cmp(&b.name));
            // The user's first: a project file never replaces one of theirs.
            for command in here {
                if !found.iter().any(|known| known.name == command.name) {
                    found.push(command);
                }
            }
        }
        Self { found }
    }

    /// The command with this name (without its slash), whatever its case.
    pub(crate) fn find(&self, name: &str) -> Option<&Template> {
        let name = name.to_lowercase();
        self.found.iter().find(|command| command.name == name)
    }

    /// Every command, the user's first.
    pub(crate) fn all(&self) -> &[Template] {
        &self.found
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.found.is_empty()
    }
}

/// One `*.md` file as a command, if it is one.
fn read_one(entry: &std::fs::DirEntry, origin: Origin) -> Option<Template> {
    let path = entry.path();
    // Links are not followed, and only plain files are commands.
    if !entry.file_type().ok()?.is_file() {
        return None;
    }
    if path.extension()?.to_string_lossy().to_lowercase() != "md" {
        return None;
    }
    let name = path.file_stem()?.to_string_lossy().to_lowercase();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    if entry.metadata().ok()?.len() > TEMPLATE_MAX {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    if text.len() as u64 > TEMPLATE_MAX {
        return None;
    }
    Some(Template { name, text, origin, path })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// A throwaway folder, removed when the test ends.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "breacher-commands-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn files_become_commands_and_expand_their_arguments() {
        let user = Folder::new();
        let project = Folder::new();
        user.write("Review.md", "Review: $ARGUMENTS\nBe strict.");
        project.write("ship.md", "Ship it.");
        let commands = Commands::read(Some(&user.0), Some(&project.0));
        let names: Vec<&str> = commands.all().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["review", "ship"], "the user's first, by name");
        let review = commands.find("REVIEW").expect("found whatever its case");
        assert_eq!(review.origin, Origin::User);
        assert_eq!(review.expand("src/lib.rs"), "Review: src/lib.rs\nBe strict.");
        let ship = commands.find("ship").unwrap();
        assert_eq!(ship.origin, Origin::Project);
        assert_eq!(ship.expand("now"), "Ship it.\n\nnow", "no placeholder: added after it");
        assert_eq!(ship.expand("  "), "Ship it.");
    }

    #[test]
    fn the_users_command_wins_over_the_projects() {
        let user = Folder::new();
        let project = Folder::new();
        user.write("same.md", "the user's");
        project.write("same.md", "the project's");
        let commands = Commands::read(Some(&user.0), Some(&project.0));
        assert_eq!(commands.all().len(), 1);
        assert_eq!(commands.find("same").unwrap().text, "the user's");
    }

    #[test]
    fn what_isnt_a_readable_plain_markdown_file_is_left_out() {
        let folder = Folder::new();
        folder.write("good.md", "fine");
        folder.write("bad name.md", "spaces aren't a command name");
        folder.write("notes.txt", "not markdown");
        folder.write(".hidden.md", "hidden");
        folder.write("sub/inner.md", "a folder isn't read");
        folder.write("big.md", &"x".repeat(usize::try_from(TEMPLATE_MAX).unwrap() + 1));
        let commands = Commands::read(Some(&folder.0), None);
        let names: Vec<&str> = commands.all().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["good"]);
    }

    #[test]
    fn the_mode_said_to_be_the_default_is_the_one_sessions_start_in() {
        let default: Vec<&str> =
            BUILTINS.iter().filter(|b| b.description.contains("(the default)")).map(|b| b.name).collect();
        assert_eq!(default, ["auto"]);
        assert_eq!(crate::config::Config::default().default_mode, breacher_contracts::ApprovalMode::Auto);
    }

    #[test]
    fn no_folder_is_no_command() {
        assert!(Commands::read(None, None).is_empty());
        assert!(Commands::read(Some(Path::new("/no/such/folder")), None).is_empty());
    }
}
