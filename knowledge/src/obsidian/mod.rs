//! The Obsidian vault as a knowledge source: the user's notes, searched and read, and each
//! session written back as a note.
//!
//! A vault is a folder of Markdown, so Obsidian need not be running and no plugin is needed
//! (D-012). Discovery reads Obsidian's own registry and takes the open vault, else the most
//! recently used one; a path the user configured replaces it.
//!
//! Everything stays inside the vault: a path is refused if it is absolute, climbs out with `..`,
//! resolves through a link to somewhere else, or names Obsidian's own `.obsidian` folder (read
//! or written). Writes only add files, with a fresh name, written whole and linked into place;
//! nothing of the user's is ever deleted, renamed or overwritten.

#[cfg(test)]
mod tests;

use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Outcome, Primer, PrimerSection, SourceId,
    SourceInfo, SourceStatus, ToolSpec, WorkspaceInfo,
};

use crate::paths::{Platform, obsidian_vault};

/// The source's id: what the status bar shows.
const ID: &str = "vault";
const NAME: &str = "Obsidian vault";
/// The folder session notes go to, unless the user chose another.
const SESSION_FOLDER: &str = "Sessions";
/// The most of one answer that reaches the model.
const RESULT_CAP: usize = 32 * 1024;
/// The most of the primer that reaches the model.
const PRIMER_CAP: usize = 16 * 1024;
/// The most of one note that is read while searching or following links.
const NOTE_MAX: u64 = 1024 * 1024;
/// The most notes one look at the vault lists, so a huge vault can't stall a session.
const NOTES_MAX: usize = 5000;
/// The most files and folders of any kind it looks at to find them.
const ENTRIES_MAX: usize = 100_000;
/// How much of a note is read to find its frontmatter.
const HEAD_MAX: u64 = 16 * 1024;
/// How many notes a search returns unless it asks otherwise, and the most it may ask.
const SEARCH_DEFAULT: u64 = 10;
const SEARCH_MAX: u64 = 50;

/// The user's Obsidian vault.
#[derive(Clone)]
pub struct Obsidian {
    vault: Option<PathBuf>,
    sessions: String,
    /// Set when nobody waits for the answer any more, which ends a look through the vault.
    stop: Arc<AtomicBool>,
}

/// Sets the flag when it is dropped.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Obsidian {
    /// The vault Obsidian has open (else the one used last), if Obsidian and a vault are found.
    #[must_use]
    pub fn discover() -> Self {
        let vault = obsidian_vault(Platform::current(), &|name| std::env::var_os(name), &|path| {
            std::fs::read_to_string(path).ok()
        })
        .filter(|vault| vault.is_dir());
        Self::at(vault)
    }

    /// The vault at `vault`, which the user configured.
    #[must_use]
    pub fn in_vault(vault: PathBuf) -> Self {
        Self::at(Some(vault))
    }

    /// The vault found, for the knowledge panel to show.
    #[must_use]
    pub fn vault_path(&self) -> Option<&Path> {
        self.vault.as_deref()
    }

    /// The folder session notes are written to, relative to the vault's root.
    #[must_use]
    pub fn with_sessions(mut self, folder: impl Into<String>) -> Self {
        self.sessions = folder.into();
        self
    }

    fn at(vault: Option<PathBuf>) -> Self {
        Self { vault, sessions: SESSION_FOLDER.into(), stop: Arc::default() }
    }

    /// Runs `work` off the async threads, since a big vault on a slow disk takes a while to read.
    /// Dropping the future (an interrupt) ends it at the next note.
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self) -> Result<T, KnowledgeError> + Send + 'static,
    ) -> Result<T, KnowledgeError> {
        let vault = Self { stop: Arc::default(), ..self.clone() };
        let _stop = StopOnDrop(vault.stop.clone());
        tokio::task::spawn_blocking(move || work(&vault))
            .await
            .map_err(|err| KnowledgeError::Other(format!("reading the vault stopped: {err}")))?
    }

    /// An error once nobody waits for the answer.
    fn check_stop(&self) -> Result<(), KnowledgeError> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(KnowledgeError::Other("reading the vault was interrupted".into()));
        }
        Ok(())
    }

    fn source() -> SourceId {
        SourceId::new(ID)
    }

    fn ready(&self) -> bool {
        self.vault.is_some()
    }

    fn root(&self) -> Result<&Path, KnowledgeError> {
        self.vault.as_deref().ok_or_else(|| KnowledgeError::SourceUnavailable(Self::source()))
    }

    fn known(source: &SourceId) -> Result<(), KnowledgeError> {
        if source.as_str() == ID { Ok(()) } else { Err(KnowledgeError::SourceUnavailable(source.clone())) }
    }

    /// A note inside the vault, by a path relative to its root: no escape, no `.obsidian`.
    fn note(&self, relative: &str) -> Result<PathBuf, KnowledgeError> {
        let root = self.root()?;
        let asked = Path::new(relative);
        if asked.is_absolute() || relative.trim().is_empty() {
            return Err(KnowledgeError::Other(format!("`{relative}` is not a path inside the vault")));
        }
        if asked.components().any(|part| !matches!(part, Component::Normal(_))) {
            return Err(KnowledgeError::Other(format!("`{relative}` leaves the vault")));
        }
        if asked.components().any(|part| hidden(part.as_os_str())) {
            return Err(KnowledgeError::Other(format!("`{relative}` is in Obsidian's own folder")));
        }
        if !markdown(asked) {
            return Err(KnowledgeError::Other(format!("`{relative}` is not a Markdown note")));
        }
        let path = root.join(asked);
        let real = std::fs::canonicalize(&path)
            .map_err(|err| KnowledgeError::Other(format!("`{relative}` can't be reached: {err}")))?;
        let real_root = std::fs::canonicalize(root)
            .map_err(|err| KnowledgeError::Other(format!("the vault can't be reached: {err}")))?;
        if !real.starts_with(&real_root) {
            return Err(KnowledgeError::Other(format!("`{relative}` resolves outside the vault")));
        }
        if !real.is_file() {
            return Err(KnowledgeError::Other(format!("`{relative}` is not a file")));
        }
        Ok(real)
    }

    /// Markdown notes in the vault, in path order, without following links or looking in hidden
    /// folders (`.obsidian`, `.trash`). At most [`NOTES_MAX`] are listed out of [`ENTRIES_MAX`]
    /// files; the flag says whether there were more, so an answer can say it didn't see the whole
    /// vault.
    fn notes(&self) -> Result<(Vec<PathBuf>, bool), KnowledgeError> {
        self.notes_up_to(NOTES_MAX, ENTRIES_MAX)
    }

    fn notes_up_to(&self, most: usize, mut entries_left: usize) -> Result<(Vec<PathBuf>, bool), KnowledgeError> {
        let root = self.root()?;
        let mut notes = Vec::new();
        let mut folders = vec![root.to_path_buf()];
        let mut cut = false;
        'walk: while let Some(folder) = folders.pop() {
            self.check_stop()?;
            let entries = match std::fs::read_dir(&folder) {
                Ok(entries) => entries,
                Err(err) if folder == root => {
                    return Err(KnowledgeError::Other(format!("the vault can't be read: {err}")));
                }
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                if entries_left == 0 {
                    cut = true;
                    break 'walk;
                }
                entries_left -= 1;
                let name = entry.file_name();
                if name.to_string_lossy().starts_with('.') {
                    continue;
                }
                let Ok(kind) = entry.file_type() else { continue };
                let path = entry.path();
                if kind.is_dir() {
                    folders.push(path);
                } else if kind.is_file() && markdown(&path) {
                    notes.push(path);
                    if notes.len() >= most {
                        cut = true;
                        break 'walk;
                    }
                }
            }
        }
        notes.sort();
        Ok((notes, cut))
    }

    /// The project note for `workspace`: one named after it, else one whose frontmatter says
    /// `project: <name>`. An exact name wins, then the shortest path.
    fn project_note(&self, workspace: &WorkspaceInfo) -> Result<Option<PathBuf>, KnowledgeError> {
        let wanted = workspace.name.trim().to_lowercase();
        if wanted.is_empty() {
            return Ok(None);
        }
        let mut notes = self.notes()?.0;
        // The shortest path first, so the first match of a kind is the one that wins.
        notes.sort_by_cached_key(|note| (note.components().count(), note.clone()));
        // Names need no reading, and a note named after the project ends the search.
        if let Some(note) = notes.iter().find(|note| stem(note) == wanted) {
            return Ok(Some(note.clone()));
        }
        for note in &notes {
            self.check_stop()?;
            let text = read_head(note, HEAD_MAX).unwrap_or_default();
            let by_project = frontmatter(&text).is_some_and(|front| {
                front.lines().any(|line| {
                    let Some((key, value)) = line.split_once(':') else { return false };
                    key.trim().eq_ignore_ascii_case("project")
                        && value.trim().trim_matches(['"', '\'']).to_lowercase() == wanted
                })
            });
            if by_project {
                return Ok(Some(note.clone()));
            }
        }
        Ok(notes.into_iter().find(|note| stem(note).contains(&wanted)))
    }

    /// The project note as the primer's section, if there is one.
    fn project_section(&self, workspace: &WorkspaceInfo) -> Result<Option<PrimerSection>, KnowledgeError> {
        let Some(note) = self.project_note(workspace)? else { return Ok(None) };
        let root = self.root()?;
        let text = read_note(&note)
            .ok_or_else(|| KnowledgeError::Other(format!("the project note {} can't be read", shown(&note, root))))?;
        let title = format!("Project note: {}", shown(&note, root));
        Ok(Some(PrimerSection { source: Self::source(), title, body: capped(&text, PRIMER_CAP) }))
    }
}

#[async_trait]
impl Knowledge for Obsidian {
    async fn sources(&self) -> Vec<SourceInfo> {
        let status = if self.ready() { SourceStatus::Ready } else { SourceStatus::Missing };
        vec![SourceInfo { id: Self::source(), name: NAME.into(), status }]
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        if self.ready() { specs() } else { Vec::new() }
    }

    async fn primer(&self, workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        if !self.ready() {
            return Ok(Primer::default());
        }
        let workspace = workspace.clone();
        let section = self.blocking(move |vault| vault.project_section(&workspace)).await?;
        Ok(Primer { sections: section.into_iter().collect() })
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        if !self.ready() {
            return Err(KnowledgeError::SourceUnavailable(source.clone()));
        }
        let answer = match tool {
            "search" => self.blocking(move |vault| vault.search(&args)).await?,
            "read" => self.blocking(move |vault| vault.read(&args)).await?,
            "links" => self.blocking(move |vault| vault.links(&args)).await?,
            other => return Err(KnowledgeError::UnknownTool { source_id: source.clone(), tool: other.into() }),
        };
        Ok(Observation::new(id, Outcome::Text { content: capped(&answer, RESULT_CAP) }))
    }

    async fn record(
        &self,
        id: ActionId,
        source: &SourceId,
        entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        let root = self.root()?;
        if entry.body.trim().is_empty() && entry.title.trim().is_empty() {
            return Err(KnowledgeError::Other("the note is empty, so nothing was written".into()));
        }
        let asked = self.session_folder()?;
        std::fs::create_dir_all(&asked)
            .map_err(|err| KnowledgeError::Other(format!("the session folder can't be made: {err}")))?;
        // The folder may itself be a link out of the vault: check where it really is, not just
        // what it is called.
        let real_root = std::fs::canonicalize(root)
            .map_err(|err| KnowledgeError::Other(format!("the vault can't be reached: {err}")))?;
        let folder = std::fs::canonicalize(&asked)
            .map_err(|err| KnowledgeError::Other(format!("the session folder can't be reached: {err}")))?;
        if !folder.starts_with(&real_root) {
            return Err(KnowledgeError::Other(format!("`{}` resolves outside the vault", self.sessions)));
        }
        let title = if entry.title.trim().is_empty() { "Session".to_string() } else { entry.title.clone() };
        let text = session_note(&title, &entry);
        let note = add_note(&folder, &file_name(&title), &text)?;
        Ok(Observation::new(id, Outcome::Recorded { location: Some(shown(&note, &real_root)) }))
    }
}

impl Obsidian {
    /// The folder session notes go to, checked to stay inside the vault and out of `.obsidian`.
    fn session_folder(&self) -> Result<PathBuf, KnowledgeError> {
        let root = self.root()?;
        let folder = Path::new(&self.sessions);
        if folder.is_absolute()
            || folder.as_os_str().is_empty()
            || folder.components().any(|part| !matches!(part, Component::Normal(_)))
            || folder.components().any(|part| hidden(part.as_os_str()))
        {
            return Err(KnowledgeError::Other(format!("`{}` is not a folder inside the vault", self.sessions)));
        }
        Ok(root.join(folder))
    }

    fn search(&self, args: &serde_json::Value) -> Result<String, KnowledgeError> {
        let query = args.get("query").and_then(serde_json::Value::as_str).map(str::trim).unwrap_or("");
        if query.is_empty() {
            return Err(KnowledgeError::Other("`query` is missing: say what to look for".into()));
        }
        let limit = match args.get("limit") {
            None => SEARCH_DEFAULT,
            Some(value) => value
                .as_u64()
                .filter(|limit| (1..=SEARCH_MAX).contains(limit))
                .ok_or_else(|| KnowledgeError::Other(format!("`limit` must be 1 to {SEARCH_MAX}")))?,
        };
        let root = self.root()?;
        let wanted = query.to_lowercase();
        let (notes, cut) = self.notes()?;
        let mut hits: Vec<(u32, PathBuf, String)> = Vec::new();
        for note in notes {
            self.check_stop()?;
            let Some(text) = read_note(&note) else { continue };
            let stem = stem(&note);
            let lower = text.to_lowercase();
            let in_body = lower.matches(&wanted).count();
            let score = if stem == wanted {
                100
            } else if stem.contains(&wanted) {
                40
            } else if in_body > 0 {
                0
            } else {
                continue;
            };
            let score = score + u32::try_from(in_body.min(10)).unwrap_or(10);
            let snippet = snippet(&text, &wanted);
            hits.push((score, note, snippet));
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        if hits.is_empty() {
            return Ok(format!("No notes in the vault match `{query}`."));
        }
        let total = hits.len();
        let mut out = format!("{total} note(s) match `{query}` in {}:\n", root.display());
        for (_, note, snippet) in hits.into_iter().take(usize::try_from(limit).unwrap_or(usize::MAX)) {
            out.push_str(&format!("\n{}", shown(&note, root)));
            if !snippet.is_empty() {
                out.push_str(&format!("\n  {snippet}"));
            }
        }
        if cut {
            out.push_str(&format!("\n\n{}", not_all("searched")));
        }
        Ok(out)
    }

    fn read(&self, args: &serde_json::Value) -> Result<String, KnowledgeError> {
        let path = args.get("path").and_then(serde_json::Value::as_str).unwrap_or("");
        let note = self.note(path)?;
        let text = read_note(&note).ok_or_else(|| KnowledgeError::Other(format!("`{path}` can't be read")))?;
        Ok(format!("{} ({} bytes):\n\n{}", path.trim_start_matches(['/', '\\']), text.len(), text))
    }

    fn links(&self, args: &serde_json::Value) -> Result<String, KnowledgeError> {
        let path = args.get("path").and_then(serde_json::Value::as_str).unwrap_or("");
        let direction = args.get("direction").and_then(serde_json::Value::as_str).unwrap_or("both");
        if !matches!(direction, "both" | "out" | "in") {
            return Err(KnowledgeError::Other("`direction` is both, out or in".into()));
        }
        let note = self.note(path)?;
        let root = self.root()?;
        // `note` is resolved through links (and on Windows spelled `\\?\C:\…`), so its path in
        // the vault is relative to the vault's root resolved the same way.
        let real_root = std::fs::canonicalize(root)
            .map_err(|err| KnowledgeError::Other(format!("the vault can't be reached: {err}")))?;
        let asked = shown(&note, &real_root);
        let mut out = String::new();
        if direction != "in" {
            let text = read_note(&note).unwrap_or_default();
            let links = wikilinks(&text);
            out.push_str(&format!("Links out of `{asked}`:\n"));
            if links.is_empty() {
                out.push_str("- (none)\n");
            }
            for link in links {
                out.push_str(&format!("- [[{link}]]\n"));
            }
        }
        if direction != "out" {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("Notes linking to `{asked}`:\n"));
            let mut incoming = Vec::new();
            let (notes, cut) = self.notes()?;
            for other in notes {
                self.check_stop()?;
                let from = shown(&other, root);
                if from == asked {
                    continue;
                }
                let Some(text) = read_note(&other) else { continue };
                if wikilinks(&text).iter().any(|link| resolves(link, &from, &asked)) {
                    incoming.push(from);
                }
            }
            if incoming.is_empty() {
                out.push_str("- (none)\n");
            }
            for other in incoming {
                out.push_str(&format!("- {other}\n"));
            }
            if cut {
                out.push_str(&format!("\n{}\n", not_all("looked at")));
            }
        }
        Ok(out)
    }
}

/// The tools the vault offers: read-only ones. Writing is the session's own note, not a tool.
fn specs() -> Vec<ToolSpec> {
    let source = || Obsidian::source();
    vec![
        ToolSpec {
            source: source(),
            name: "search".into(),
            description:
                "Search the user's Obsidian vault by file name, frontmatter, tag or text. Returns the matching notes with a line of context."
                    .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "What to look for, in plain words." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": SEARCH_MAX, "description": "How many notes at most (default 10)." }
                },
                "required": ["query"]
            }),
            mutating: false,
        },
        ToolSpec {
            source: source(),
            name: "read".into(),
            description: "Read one note of the user's Obsidian vault, by the path `search` or `links` showed."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The note's path, relative to the vault." }
                },
                "required": ["path"]
            }),
            mutating: false,
        },
        ToolSpec {
            source: source(),
            name: "links".into(),
            description:
                "Follow a note's `[[wikilinks]]` and find its backlinks: what it points to and what points to it."
                    .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The note's path, relative to the vault." },
                    "direction": { "type": "string", "enum": ["both", "out", "in"], "description": "Which way to look (default both)." }
                },
                "required": ["path"]
            }),
            mutating: false,
        },
    ]
}

/// Whether a path part is one of Obsidian's own (hidden) folders or files.
fn hidden(part: &std::ffi::OsStr) -> bool {
    part.to_string_lossy().starts_with('.')
}

fn markdown(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("md"))
}

/// A note's text, up to what searching reads; `None` if it can't be read.
fn read_note(path: &Path) -> Option<String> {
    let size = std::fs::metadata(path).ok()?.len();
    if size > NOTE_MAX { read_head(path, NOTE_MAX) } else { std::fs::read_to_string(path).ok() }
}

/// The first `cap` bytes of a note.
fn read_head(path: &Path, cap: u64) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut kept = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, cap), &mut kept).ok()?;
    Some(String::from_utf8_lossy(&kept).into_owned())
}

/// A note's name without `.md`, in lower case.
fn stem(note: &Path) -> String {
    note.file_stem().map(|stem| stem.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// What an answer says when the vault was too big to see all of it.
fn not_all(done: &str) -> String {
    format!(
        "[the vault holds more than is read at once ({NOTES_MAX} notes, {ENTRIES_MAX} files); some notes were not {done}]"
    )
}

/// The frontmatter's text (between the `---` lines), if the note starts with one.
fn frontmatter(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("---")?;
    let rest = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n'))?;
    let end = rest.find("\n---")?;
    Some(&rest[..end])
}

/// A note's path as the model sees it: relative to the vault, with `/` on every OS.
fn shown(path: &Path, root: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative.components().map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// The line with the first match of `wanted` (already lower-case), trimmed to a readable length.
fn snippet(text: &str, wanted: &str) -> String {
    for line in text.lines() {
        if line.to_lowercase().contains(wanted) {
            let line = line.trim();
            let cut = (0..=160.min(line.len())).rev().find(|&at| line.is_char_boundary(at)).unwrap_or(0);
            return if cut < line.len() { format!("{}…", &line[..cut]) } else { line.to_string() };
        }
    }
    String::new()
}

/// The `[[targets]]` of a note, without an alias or a heading.
fn wikilinks(text: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("[[") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find("]]") else { break };
        let inner = &rest[..end];
        rest = &rest[end + 2..];
        let target = inner.split('|').next().unwrap_or(inner);
        let target = target.split('#').next().unwrap_or(target).trim();
        if !target.is_empty() {
            links.push(target.to_string());
        }
    }
    links
}

/// Whether `link`, written in the note `from`, points at the note `target` (both as [`shown`]):
/// by its name, or by as much of its path as the link gives.
fn resolves(link: &str, from: &str, target: &str) -> bool {
    let plain = |path: &str| {
        let path = path.trim().replace('\\', "/").to_lowercase();
        path.strip_suffix(".md").unwrap_or(&path).trim_matches('/').to_string()
    };
    let (link, target) = (plain(link), plain(target));
    if !link.starts_with("./") && !link.starts_with("../") {
        return target == link || target.strip_suffix(&link).is_some_and(|before| before.ends_with('/'));
    }
    // From the folder of the note it is written in.
    let from = plain(from);
    let mut path: Vec<&str> = from.split('/').collect();
    path.pop();
    for part in link.split('/') {
        match part {
            "." => {}
            ".." => {
                if path.pop().is_none() {
                    return false;
                }
            }
            part => path.push(part),
        }
    }
    path.join("/") == target
}

fn file_name(title: &str) -> String {
    let cleaned: String =
        title
            .chars()
            .map(|c| {
                if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                    ' '
                } else {
                    c
                }
            })
            .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned = cleaned.trim_matches(['.', ' ']);
    let short: String = cleaned.chars().take(80).collect();
    if short.is_empty() { "Session".into() } else { short }
}

fn session_note(title: &str, entry: &KnowledgeEntry) -> String {
    let mut out = String::from("---\nsource: breacher\n");
    out.push_str(&format!("title: \"{}\"\n", title.replace('"', "'").replace('\n', " ")));
    if !entry.tags.is_empty() {
        let tags: Vec<String> = entry.tags.iter().map(|tag| format!("\"{}\"", tag.replace('"', "'"))).collect();
        out.push_str(&format!("tags: [{}]\n", tags.join(", ")));
    }
    out.push_str("---\n\n");
    if !title.trim().is_empty() {
        out.push_str(&format!("# {}\n\n", title.trim()));
    }
    out.push_str(entry.body.trim_end());
    out.push('\n');
    out
}

/// Adds `text` as `name.md`, or `name 2.md`, `name 3.md`…, never replacing a note that exists.
/// The text is written whole to a temporary file and linked into place: a link fails if the name
/// was taken meanwhile, so two writers can't overwrite each other.
fn add_note(folder: &Path, name: &str, text: &str) -> Result<PathBuf, KnowledgeError> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let failed = |err: std::io::Error| KnowledgeError::Other(format!("the note can't be written: {err}"));
    let temporary = folder.join(format!(
        ".breacher-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    if let Err(err) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(failed(err));
    }
    let mut trouble = None;
    for number in 1..1000 {
        let path =
            if number == 1 { folder.join(format!("{name}.md")) } else { folder.join(format!("{name} {number}.md")) };
        match std::fs::hard_link(&temporary, &path) {
            Ok(()) => {
                let _ = std::fs::remove_file(&temporary);
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // A filesystem without hard links (vfat and exFAT say `PermissionDenied`, not
                // `Unsupported`): write the name directly, still never replacing one.
                match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(mut file) => {
                        let done = file.write_all(text.as_bytes()).and_then(|()| file.sync_all());
                        let _ = std::fs::remove_file(&temporary);
                        done.map_err(failed)?;
                        return Ok(path);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => {
                        trouble = Some(err);
                        break;
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_file(&temporary);
    Err(failed(
        trouble.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::AlreadyExists, "every name up to 1000 is taken")
        }),
    ))
}

/// `text` cut to `cap`, with a note when it was.
fn capped(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let cut = (0..=cap).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0);
    format!("{}\n[cut at {} KiB]", &text[..cut], cap / 1024)
}
