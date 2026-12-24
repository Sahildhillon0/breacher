//! The four language-server actions, answered for one workspace.
//!
//! Servers start on first need, one per language, and stay until [`Lsp::stop`]. A server that
//! dies is started again at most [`LspConfig::max_restarts`] times; after that the language is
//! left stopped, and says so, until the sandbox is reset. A server that isn't installed, a
//! project without the file it needs and a file no server handles are answers
//! ([`Outcome::NoLanguageServer`]), never errors, and are looked at again on the next call.
//!
//! A server believes the text it was given over the file on disk, so before each question every
//! document it has open is brought up to date with the disk: a command, an undo or the user's
//! editor may have changed any of them.
//!
//! What goes back is cut to caps at token boundaries ([`crate::cut`]): the agent's context is
//! no place for ten thousand hints.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use breacher_contracts::{Diagnostic, Location, Outcome, Position, Range, SandboxAction, Severity};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;

use super::client::{Client, Timeouts};
use super::servers::{LspConfig, LspLanguage};
use super::{text, uri};
use crate::cut;

/// The most diagnostics, and the most locations, one answer carries.
const MAX_ITEMS: usize = 100;
/// The most documents kept open in one server; the ones not asked about for longest are closed.
const MAX_OPEN: usize = 64;
/// The most bytes of one diagnostic's message.
const MAX_MESSAGE: usize = 2_000;
/// The most bytes of a hover.
const MAX_HOVER: usize = 16 * 1024;
/// How long a server must be silent for its diagnostics to count as settled.
const QUIET: std::time::Duration = std::time::Duration::from_millis(400);
/// How long after a change what was published before it, or nothing, is taken as the answer.
const STALE: std::time::Duration = std::time::Duration::from_secs(1);
/// How long an empty answer waits for a server that has loaded and is at work again: it may be
/// taking in a change, but it is mostly a check, which can last minutes and changes no answer.
const RECHECK: std::time::Duration = std::time::Duration::from_secs(2);

/// The pipes of a started server.
pub(crate) struct Transport {
    /// The server's stdout.
    pub reader: Box<dyn AsyncRead + Send + Unpin>,
    /// The server's stdin.
    pub writer: Box<dyn AsyncWrite + Send + Unpin>,
    /// Dropping it ends the server and everything it started.
    pub guard: Box<dyn Send + Sync>,
}

/// How a backend starts a server where its files are.
#[async_trait]
pub(crate) trait Spawn: Send + Sync {
    /// Whether the program can be run there.
    fn installed(&self, program: &str) -> bool;
    /// Starts `command` (a program and its arguments) in the workspace.
    async fn spawn(&self, command: &[String]) -> Result<Transport, String>;
}

/// How a backend reads files, confined to the workspace.
#[async_trait]
pub(crate) trait Files: Send + Sync {
    /// The text of the file at a workspace-relative path, or why it can't be read.
    async fn read(&self, path: &str) -> Result<String, String>;
}

struct Running {
    client: Arc<Client>,
    _guard: Box<dyn Send + Sync>,
}

#[derive(Default)]
struct Slot {
    running: Option<Running>,
    starts: u32,
    gave_up: Option<String>,
}

/// An open document, ready to be asked about.
struct Opened {
    client: Arc<Client>,
    uri: String,
    text: String,
    version: i64,
}

/// The language-server actions of one workspace.
pub(crate) struct Lsp {
    root: PathBuf,
    real_root: PathBuf,
    config: LspConfig,
    spawner: Box<dyn Spawn>,
    servers: Mutex<HashMap<LspLanguage, Slot>>,
}

impl std::fmt::Debug for Lsp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lsp").field("root", &self.root).finish_non_exhaustive()
    }
}

fn failed(message: impl Into<String>) -> Outcome {
    Outcome::Failed { message: message.into() }
}

fn unavailable(why: impl Into<String>) -> Outcome {
    Outcome::NoLanguageServer { why: why.into() }
}

fn show(path: &str) -> String {
    let parts: Vec<String> = Path::new(path)
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

fn cut_text(text: &str, cap: usize) -> (String, bool) {
    if text.len() <= cap {
        return (text.to_string(), false);
    }
    let keep = cut::end(&text.as_bytes()[..cap]);
    (String::from_utf8_lossy(&text.as_bytes()[..keep]).into_owned(), true)
}

impl Lsp {
    /// The actions for the workspace at `root`, with servers started by `spawner`.
    pub(crate) fn new(root: PathBuf, config: LspConfig, spawner: Box<dyn Spawn>) -> Self {
        let real_root = uri::plain(&std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone()));
        let root = uri::plain(&root);
        Self { root, real_root, config, spawner, servers: Mutex::new(HashMap::new()) }
    }

    /// Ends every server and forgets that any died.
    pub(crate) async fn stop(&self) {
        self.servers.lock().await.clear();
    }

    /// Answers one of the language-server actions; the flag says output was cut to a cap.
    pub(crate) async fn run(&self, action: &SandboxAction, files: &dyn Files) -> (Outcome, bool) {
        let answered = match action {
            SandboxAction::Diagnostics { paths } => self.diagnostics(paths, files).await,
            SandboxAction::Definition { path, position } => {
                self.locations(path, *position, "textDocument/definition", None, files).await
            }
            SandboxAction::References { path, position, include_declaration } => {
                self.locations(path, *position, "textDocument/references", Some(*include_declaration), files).await
            }
            SandboxAction::Hover { path, position } => self.hover(path, *position, files).await,
            _ => Err(failed("that is not a language-server action")),
        };
        answered.unwrap_or_else(|outcome| (outcome, false))
    }

    fn timeouts(&self) -> Timeouts {
        Timeouts { start: self.config.start_timeout, request: self.config.request_timeout, quiet: QUIET, stale: STALE }
    }

    async fn client_for(&self, language: LspLanguage) -> Result<Arc<Client>, Outcome> {
        let mut servers = self.servers.lock().await;
        let slot = servers.entry(language).or_default();
        if let Some(running) = &slot.running {
            if running.client.is_alive() {
                return Ok(Arc::clone(&running.client));
            }
            slot.running = None;
        }
        if let Some(why) = &slot.gave_up {
            return Err(unavailable(why.clone()));
        }
        if slot.starts > self.config.max_restarts {
            let why = format!(
                "the {} language server stopped {} times and is not started again until the sandbox is reset",
                language.name(),
                slot.starts
            );
            slot.gave_up = Some(why.clone());
            return Err(unavailable(why));
        }
        if !language.markers().iter().any(|marker| self.root.join(marker).exists()) {
            return Err(unavailable(format!(
                "the workspace has no {} at its root, so there is no {} project for a language server to load",
                language.markers().join(" or "),
                language.name()
            )));
        }
        let candidates = self.config.candidates(language);
        let (mut started, mut refused) = (None, None);
        for command in &candidates {
            let Some(name) = command.first().filter(|name| self.spawner.installed(name)) else { continue };
            match self.spawner.spawn(command).await {
                Ok(transport) => {
                    started = Some((name, transport));
                    break;
                }
                // The next one may do.
                Err(why) => {
                    refused.get_or_insert_with(|| format!("{name} could not be started: {why}"));
                }
            }
        }
        let Some((name, transport)) = started else {
            if let Some(why) = refused {
                return Err(unavailable(why));
            }
            let tried: Vec<&str> =
                candidates.iter().filter_map(|command| command.first().map(String::as_str)).collect();
            return Err(unavailable(format!(
                "no {} language server is installed here (looked for {})",
                language.name(),
                tried.join(", ")
            )));
        };
        // Counted once it runs: a server that never started didn't stop.
        slot.starts += 1;
        let root_uri = uri::from_path(&self.root);
        let client = Client::start(transport.reader, transport.writer, &root_uri, self.timeouts())
            .await
            .map_err(|why| unavailable(format!("{name} did not start: {why}")))?;
        let client = Arc::new(client);
        slot.running = Some(Running { client: Arc::clone(&client), _guard: transport.guard });
        Ok(client)
    }

    /// Gives the file to its server, and brings the server's other documents up to date unless its
    /// language is in `fresh` (they were, earlier in the same action).
    async fn open(&self, path: &str, files: &dyn Files, fresh: &mut HashSet<LspLanguage>) -> Result<Opened, Outcome> {
        // A file that can't be read starts no server.
        files.read(path).await.map_err(failed)?;
        let Some((language, id)) = LspLanguage::of_path(path) else {
            let handled: Vec<&str> = LspLanguage::ALL.iter().map(|language| language.name()).collect();
            return Err(unavailable(format!(
                "no language server handles `{path}`; there are servers for {}",
                handled.join(", ")
            )));
        };
        let client = self.client_for(language).await?;
        let not_taken = |why| failed(format!("the {} language server did not take `{path}`: {why}", language.name()));
        let syncing = client.syncing.lock().await;
        if fresh.insert(language) {
            refresh(&client, files).await.map_err(not_taken)?;
        }
        // Read again: starting the server, or waiting for another query, may have taken a while.
        let text = files.read(path).await.map_err(failed)?;
        let path = show(path);
        let uri = uri::from_path(&self.root.join(&path));
        let version = client.sync(&uri, &path, id, &text).map_err(not_taken)?;
        drop(syncing);
        Ok(Opened { client, uri, text, version })
    }

    /// Asks the server, and once more if it answered with nothing while it was still loading (its
    /// first answer then says nothing about the project) or, for a moment only, at work.
    async fn ask(
        &self,
        client: &Client,
        method: &str,
        params: Value,
        is_empty: impl Fn(&Value) -> bool,
    ) -> Result<Value, Outcome> {
        let asked = Instant::now();
        let result = client.request(method, params.clone()).await.map_err(failed)?;
        let loading = client.is_loading();
        if !is_empty(&result) || !(loading || client.is_working()) {
            return Ok(result);
        }
        let settle = self.config.settle_timeout;
        let deadline = if loading { asked + settle } else { Instant::now() + settle.min(RECHECK) };
        if client.idle(deadline).await || !client.is_alive() {
            return client.request(method, params).await.map_err(failed);
        }
        // It has loaded, so its answer stands.
        if !loading {
            return Ok(result);
        }
        Err(failed(
            "the language server is still loading the project, so it found nothing yet: that doesn't mean there is \
             nothing; ask again later",
        ))
    }

    async fn diagnostics(&self, paths: &[String], files: &dyn Files) -> Result<(Outcome, bool), Outcome> {
        if paths.is_empty() {
            return Err(failed("Diagnostics needs at least one path"));
        }
        let deadline = Instant::now() + self.config.settle_timeout;
        let mut opened = Vec::new();
        let mut fresh = HashSet::new();
        for path in paths {
            opened.push((show(path), self.open(path, files, &mut fresh).await?));
        }
        let mut diagnostics = Vec::new();
        let mut settled = true;
        for (path, document) in &opened {
            let (items, done) = document.client.diagnostics(&document.uri, document.version, deadline).await;
            settled &= done;
            let lines = text::lines(&document.text);
            diagnostics.extend(items.iter().filter_map(|item| diagnostic(path, &lines, item)));
        }
        diagnostics.sort_by(|a, b| {
            (&a.path, a.range.start.line, a.range.start.column).cmp(&(
                &b.path,
                b.range.start.line,
                b.range.start.column,
            ))
        });
        diagnostics.dedup();
        let mut truncated = diagnostics.len() > MAX_ITEMS;
        diagnostics.truncate(MAX_ITEMS);
        for item in &mut diagnostics {
            let (message, cut) = cut_text(&item.message, MAX_MESSAGE);
            item.message = message;
            truncated |= cut;
        }
        Ok((Outcome::Diagnostics { diagnostics, settled }, truncated))
    }

    async fn locations(
        &self,
        path: &str,
        position: Position,
        method: &str,
        include_declaration: Option<bool>,
        files: &dyn Files,
    ) -> Result<(Outcome, bool), Outcome> {
        let (document, at) = self.query_position(path, position, files).await?;
        let mut params =
            json!({"textDocument": {"uri": document.uri}, "position": {"line": at.line, "character": at.character}});
        if let Some(include) = include_declaration {
            params["context"] = json!({"includeDeclaration": include});
        }
        let result =
            self.ask(&document.client, method, params, |result| location_items(result).next().is_none()).await?;
        // References found while the project is still loading are only some of them.
        let mut truncated =
            include_declaration.is_some() && document.client.is_loading() && document.client.is_working();
        let mut found: BTreeMap<String, Vec<Utf16Range>> = BTreeMap::new();
        for (target, range) in location_items(&result) {
            if let (Some(relative), Some(range)) = (self.relative(target), utf16_range(range)) {
                found.entry(relative).or_default().push(range);
            }
        }
        // In the order they are answered, so what is past the cap is neither read nor converted.
        let own = show(path);
        let mut locations: Vec<Location> = Vec::new();
        'files: for (relative, mut ranges) in found {
            let text = if relative == own { Ok(document.text.clone()) } else { files.read(&relative).await };
            let Ok(text) = text else {
                truncated = true;
                continue;
            };
            let lines = text::lines(&text);
            ranges.sort_unstable();
            for range in ranges {
                let place = Location { path: relative.clone(), range: range_of(&lines, range) };
                if locations.last() == Some(&place) {
                    continue;
                }
                if locations.len() == MAX_ITEMS {
                    truncated = true;
                    break 'files;
                }
                locations.push(place);
            }
        }
        Ok((Outcome::Locations { locations }, truncated))
    }

    async fn hover(&self, path: &str, position: Position, files: &dyn Files) -> Result<(Outcome, bool), Outcome> {
        let (document, at) = self.query_position(path, position, files).await?;
        let params =
            json!({"textDocument": {"uri": document.uri}, "position": {"line": at.line, "character": at.character}});
        let said = |result: &Value| result.get("contents").map(hover_text).unwrap_or_default();
        let result =
            self.ask(&document.client, "textDocument/hover", params, |result| said(result).trim().is_empty()).await?;
        let said = said(&result);
        if said.trim().is_empty() {
            return Ok((Outcome::Hover { text: None }, false));
        }
        let (said, truncated) = cut_text(said.trim(), MAX_HOVER);
        Ok((Outcome::Hover { text: Some(said) }, truncated))
    }

    async fn query_position(
        &self,
        path: &str,
        position: Position,
        files: &dyn Files,
    ) -> Result<(Opened, text::Utf16Position), Outcome> {
        if position.line == 0 || position.column == 0 {
            return Err(failed("lines and columns count from 1"));
        }
        let document = self.open(path, files, &mut HashSet::new()).await?;
        let at = text::to_lsp(&document.text, position).map_err(failed)?;
        Ok((document, at))
    }

    fn relative(&self, target: &str) -> Option<String> {
        let path = uri::to_path(target)?;
        let inside = path.strip_prefix(&self.root).or_else(|_| path.strip_prefix(&self.real_root)).ok()?;
        Some(show(&inside.to_string_lossy()))
    }
}

/// Brings the documents open in `client` up to date with the files, and closes the ones that are
/// gone, can't be read any more, or haven't been asked about for longest when there are too many.
async fn refresh(client: &Client, files: &dyn Files) -> Result<(), String> {
    for (at, (uri, path)) in client.documents().into_iter().enumerate() {
        let text = if at < MAX_OPEN { files.read(&path).await.ok() } else { None };
        client.refresh(&uri, text.as_deref())?;
    }
    Ok(())
}

/// A range as the server gives it: line and character of its start, then of its end.
type Utf16Range = [u32; 4];

fn utf16_range(range: &Value) -> Option<Utf16Range> {
    let number = |at: &str| u32::try_from(range.pointer(at)?.as_u64()?).ok();
    Some([number("/start/line")?, number("/start/character")?, number("/end/line")?, number("/end/character")?])
}

fn range_of(lines: &[&str], [line, character, end_line, end_character]: Utf16Range) -> Range {
    Range { start: text::from_lsp(lines, line, character), end: text::from_lsp(lines, end_line, end_character) }
}

fn diagnostic(path: &str, lines: &[&str], item: &Value) -> Option<Diagnostic> {
    let severity = match item.get("severity").and_then(Value::as_u64) {
        Some(2) => Severity::Warning,
        Some(3) => Severity::Info,
        Some(4) => Severity::Hint,
        _ => Severity::Error,
    };
    let code = match item.get("code") {
        Some(Value::String(code)) => Some(code.clone()),
        Some(Value::Number(code)) => Some(code.to_string()),
        _ => None,
    };
    Some(Diagnostic {
        path: path.to_string(),
        range: range_of(lines, utf16_range(item.get("range")?)?),
        severity,
        message: item.get("message")?.as_str()?.to_string(),
        code,
    })
}

/// The places in a `definition` or `references` answer: a location, a list of them, or links.
fn location_items(result: &Value) -> impl Iterator<Item = (&str, &Value)> {
    let items = match result {
        Value::Array(items) => items.as_slice(),
        Value::Object(_) => std::slice::from_ref(result),
        _ => &[],
    };
    items.iter().filter_map(|item| {
        let uri = item.get("targetUri").or_else(|| item.get("uri"))?.as_str()?;
        let range = item.get("targetSelectionRange").or_else(|| item.get("range"))?;
        Some((uri, range))
    })
}

/// A hover's contents as plain text: a string, a markup or marked string, or a list of them.
fn hover_text(contents: &Value) -> String {
    match contents {
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            items.iter().map(hover_text).filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n\n")
        }
        Value::Object(object) => object.get("value").and_then(Value::as_str).unwrap_or_default().to_string(),
        _ => String::new(),
    }
}
