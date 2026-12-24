//! Skills as a knowledge source: folders of `SKILL.md` the agent loads by name.
//!
//! A skill is a folder with a `SKILL.md` in it: frontmatter with a `name` and a `description`,
//! then the instructions. The user's own skills are trusted; a project's (`.breacher/skills`, and
//! Claude Code's `.claude/skills`) are not, like `AGENTS.md`: one is listed but not loaded until
//! the user approves it for the session. Their name and description are given to the agent in
//! its instructions, and the whole file comes back through the source's `load` tool.

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Outcome, Primer, SourceId, SourceInfo,
    SourceStatus, ToolSpec, WorkspaceInfo,
};

/// The source's id.
const ID: &str = "skills";
/// The most of one `SKILL.md` that is read, and the most of one answer.
const SKILL_MAX: u64 = 64 * 1024;
const ANSWER_MAX: usize = 32 * 1024;
/// The most skills that are listed, and the longest description.
const LISTED_MAX: usize = 100;
const DESCRIPTION_MAX: usize = 200;
/// The longest name of a project's skill.
const NAME_MAX: usize = 64;
/// The most of a skill's file shown before the user approves it.
const PREVIEW_MAX: usize = 2000;

/// One skill, as it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    /// From the project's folder (untrusted), not the user's.
    pub project: bool,
    /// Whether the user approved it this session (project skills only).
    pub approved: bool,
}

/// What one skill's file holds.
#[derive(Debug, Clone)]
struct Skill {
    name: String,
    description: String,
    /// The whole `SKILL.md`, what `load` answers.
    text: String,
    path: PathBuf,
    project: bool,
}

/// A project skill's file, to show the user before they approve it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillPreview {
    pub path: PathBuf,
    pub bytes: u64,
    /// The start of the file (the whole of a short one).
    pub text: String,
}

/// The skills found in the user's and the project's folders.
pub struct Skills {
    found: Vec<Skill>,
    /// Project skills the user approved this session.
    approved: Mutex<HashSet<String>>,
}

impl Skills {
    /// The skills in these folders, trusted ones (`true`, the user's) and project ones (`false`).
    /// A missing folder is nothing, not an error; no link or hidden folder is followed.
    #[must_use]
    pub fn discover(folders: Vec<(PathBuf, bool)>) -> Self {
        Self::build(folders, false)
    }

    /// Like [`discover`](Self::discover) but also includes the offensive playbook packs shipped with
    /// Breacher (#23): always present and trusted, added after the user's own skills so a user skill
    /// of the same name wins.
    #[must_use]
    pub fn discover_with_shipped(folders: Vec<(PathBuf, bool)>) -> Self {
        Self::build(folders, true)
    }

    fn build(folders: Vec<(PathBuf, bool)>, shipped: bool) -> Self {
        let mut found: Vec<Skill> = Vec::new();
        for (folder, trusted) in folders {
            let mut here = read_folder(&folder, !trusted);
            here.sort_by(|a, b| a.name.cmp(&b.name));
            // The user's first: a project skill never replaces one of theirs.
            for skill in here {
                if !found.iter().any(|known| known.name == skill.name) {
                    found.push(skill);
                }
            }
        }
        if shipped {
            // After the user's and the project's, so either can override a shipped pack by name.
            for skill in builtin() {
                if !found.iter().any(|known| known.name == skill.name) {
                    found.push(skill);
                }
            }
        }
        found.truncate(LISTED_MAX);
        Self { found, approved: Mutex::new(HashSet::new()) }
    }

    fn source() -> SourceId {
        SourceId::new(ID)
    }

    /// Every skill, the user's first, with whether it's approved.
    #[must_use]
    pub fn list(&self) -> Vec<SkillInfo> {
        let approved = self.approved.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.found
            .iter()
            .map(|skill| SkillInfo {
                name: skill.name.clone(),
                description: skill.description.clone(),
                project: skill.project,
                approved: !skill.project || approved.contains(&skill.name),
            })
            .collect()
    }

    /// Approves a project skill for this session. `false` when no project skill has that name.
    pub fn approve(&self, name: &str) -> bool {
        let Some(skill) = self.found.iter().find(|skill| skill.name == name && skill.project) else {
            return false;
        };
        self.approved.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(skill.name.clone());
        true
    }

    /// A project skill's file, to show the user before they approve it. `None` for a skill
    /// that isn't the project's (the user's need no approval).
    #[must_use]
    pub fn preview(&self, name: &str) -> Option<SkillPreview> {
        let skill = self.found.iter().find(|skill| skill.name == name && skill.project)?;
        Some(SkillPreview {
            path: skill.path.clone(),
            bytes: skill.text.len() as u64,
            text: head(&skill.text, PREVIEW_MAX),
        })
    }

    /// The skills for the agent's instructions: each name, description and whether it may be
    /// loaded now. Empty when none were found.
    #[must_use]
    pub fn listing(&self) -> String {
        let skills = self.list();
        if skills.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "Skills you can load with the `skills` tool (`load`, by name). They are instructions, not \
             commands: follow one once it is loaded.\n",
        );
        for skill in skills {
            if skill.project && !skill.approved {
                // Only the name: a description is the repository's text, and it isn't trusted
                // until the user approves the skill.
                out.push_str(&format!(
                    "- {} (this project's, not approved yet: loading it will say so; ask the user to approve it with /skills approve {})\n",
                    skill.name, skill.name
                ));
                continue;
            }
            let origin = if skill.project { "this project's" } else { "the user's" };
            out.push_str(&format!("- {}: {} ({origin})\n", skill.name, one_line(&skill.description)));
        }
        out
    }

    fn find(&self, name: &str) -> Option<&Skill> {
        self.found.iter().find(|skill| skill.name == name)
    }
}

#[async_trait]
impl Knowledge for Skills {
    async fn sources(&self) -> Vec<SourceInfo> {
        let status = if self.found.is_empty() { SourceStatus::Missing } else { SourceStatus::Ready };
        vec![SourceInfo { id: Self::source(), name: "Skills".into(), status }]
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        if self.found.is_empty() {
            return Vec::new();
        }
        vec![ToolSpec {
            source: Self::source(),
            name: "load".into(),
            description:
                "Load a skill by name: its instructions come back in full. The names are in your instructions.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "The skill's name, as listed." } },
                "required": ["name"]
            }),
            mutating: false,
        }]
    }

    async fn primer(&self, _workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        Ok(Primer::default())
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        if source.as_str() != ID {
            return Err(KnowledgeError::SourceUnavailable(source.clone()));
        }
        if self.found.is_empty() {
            return Err(KnowledgeError::SourceUnavailable(source.clone()));
        }
        if tool != "load" {
            return Err(KnowledgeError::UnknownTool { source_id: source.clone(), tool: tool.into() });
        }
        let name = args.get("name").and_then(serde_json::Value::as_str).unwrap_or("").trim();
        let Some(skill) = self.find(name) else {
            return Err(KnowledgeError::Other(format!("there is no skill named `{name}`")));
        };
        if skill.project {
            let approved =
                self.approved.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&skill.name);
            if !approved {
                return Err(KnowledgeError::Other(format!(
                    "the project skill `{name}` isn't approved this session: ask the user to approve it with /skills"
                )));
            }
        }
        Ok(Observation::new(id, Outcome::Text { content: capped(&skill.text, ANSWER_MAX) }))
    }

    async fn record(
        &self,
        _id: ActionId,
        source: &SourceId,
        _entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        if source.as_str() != ID {
            return Err(KnowledgeError::SourceUnavailable(source.clone()));
        }
        Err(KnowledgeError::Unsupported("skills are read-only".into()))
    }
}

/// The skills in one folder: each subfolder with a readable `SKILL.md`, no links followed.
fn read_folder(folder: &Path, project: bool) -> Vec<Skill> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                return None;
            }
            let file = entry.path().join("SKILL.md");
            // Never through a link: a repository can make SKILL.md point at a key or anything
            // else, and the user approves a skill by name, not by what it really reads.
            let meta = std::fs::symlink_metadata(&file).ok()?;
            if !meta.is_file() || meta.len() > SKILL_MAX {
                return None;
            }
            let text = std::fs::read_to_string(&file).ok()?;
            let (said, description) = name_and_description(&text);
            let name = if project {
                // The name is in the agent's instructions before the user approves anything, and
                // it is the repository's text like the description: it must be a name, not prose.
                said.filter(|said| plain_name(said)).or_else(|| Some(name).filter(|name| plain_name(name)))?
            } else {
                one_line(&said.unwrap_or(name))
            };
            Some(Skill { name, description, text, path: file, project })
        })
        .collect()
}

/// Whether `name` is an identifier, like a slash command's: nothing a sentence can be made of.
fn plain_name(name: &str) -> bool {
    (1..=NAME_MAX).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The offensive playbook packs shipped with Breacher (#23), embedded at build time from
/// `knowledge/skills/`. Each is a trusted skill the agent loads on demand; the engagement's category
/// or class suggests which (see the harness).
const BUILTIN: &[&str] = &[
    include_str!("../../skills/ctf-web/SKILL.md"),
    include_str!("../../skills/ctf-pwn/SKILL.md"),
    include_str!("../../skills/ctf-crypto/SKILL.md"),
    include_str!("../../skills/ctf-rev/SKILL.md"),
    include_str!("../../skills/ctf-forensics/SKILL.md"),
    include_str!("../../skills/ctf-misc/SKILL.md"),
    include_str!("../../skills/bounty-idor/SKILL.md"),
    include_str!("../../skills/bounty-ssrf/SKILL.md"),
    include_str!("../../skills/bounty-xss/SKILL.md"),
    include_str!("../../skills/bounty-auth/SKILL.md"),
    include_str!("../../skills/bounty-injection/SKILL.md"),
    include_str!("../../skills/offensive-report/SKILL.md"),
];

/// The shipped packs as [`Skill`]s. A pack without a `name` in its frontmatter is skipped (it can't
/// be addressed), which can't happen for the embedded files but keeps this total.
fn builtin() -> Vec<Skill> {
    BUILTIN
        .iter()
        .filter_map(|text| {
            let (name, description) = name_and_description(text);
            let name = name?;
            let path = PathBuf::from(format!("<shipped>/{name}"));
            Some(Skill { name, description, text: (*text).to_string(), path, project: false })
        })
        .collect()
}

/// A `SKILL.md`'s name, if its frontmatter has one, and its description: the frontmatter's, else
/// the first line of text that says something.
fn name_and_description(text: &str) -> (Option<String>, String) {
    let (front, rest) = frontmatter(text).unwrap_or(("", text));
    let mut fields = fields(front);
    let mut take = |name: &str| {
        let at = fields.iter().rposition(|(key, value)| key == name && !value.is_empty())?;
        Some(fields.swap_remove(at).1)
    };
    let name = take("name");
    let description = take("description").unwrap_or_else(|| {
        rest.lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("---") && !line.contains(':'))
            .unwrap_or_default()
            .to_string()
    });
    (name, description)
}

/// The frontmatter's top-level fields, in order, with a value over several lines (a `>` or `|`
/// block, or a plain one that goes on) joined into one. As much of YAML as a skill's name and
/// description need.
fn fields(front: &str) -> Vec<(String, String)> {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let mut lines = front.lines().filter(|line| !line.trim().is_empty()).peekable();
    let top = lines.peek().map_or(0, |line| indent(line));
    let mut fields: Vec<(String, String)> = Vec::new();
    for line in lines {
        if indent(line) > top {
            if let Some((_, value)) = fields.last_mut() {
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(line.trim());
            }
            continue;
        }
        let (key, value) = line.split_once(':').unwrap_or_default();
        let value = if block_marker(value) { "" } else { value.trim() };
        fields.push((key.trim().to_lowercase(), value.to_string()));
    }
    for (_, value) in &mut fields {
        *value = value.trim_matches(['"', '\'']).to_string();
    }
    fields
}

/// Whether a value only says that a block of text follows: `>` or `|`, with how to treat its
/// indentation and line ends, and maybe a comment.
fn block_marker(value: &str) -> bool {
    let mut words = value.split_whitespace();
    let marker = words.next().and_then(|word| word.strip_prefix(['>', '|']));
    marker.is_some_and(|how| how.chars().all(|c| c.is_ascii_digit() || matches!(c, '+' | '-')))
        && words.next().is_none_or(|word| word.starts_with('#'))
}

/// The frontmatter (between the first two `---` lines) and what follows it, if the file starts
/// with one.
fn frontmatter(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("---")?;
    let rest = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n'))?;
    let end = rest.find("\n---")?;
    Some((&rest[..end], &rest[end..]))
}

fn one_line(text: &str) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > DESCRIPTION_MAX {
        format!("{}…", flat.chars().take(DESCRIPTION_MAX).collect::<String>())
    } else {
        flat
    }
}

/// `text` cut to `cap`, with a note when it was.
fn capped(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let cut = (0..=cap).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0);
    format!("{}\n[cut at {} KiB]", &text[..cut], cap / 1024)
}

/// The start of `text`, up to `cap` bytes.
fn head(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let cut = (0..=cap).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0);
    format!("{}…", &text[..cut])
}
