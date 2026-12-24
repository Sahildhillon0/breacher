//! claude-mem as a knowledge source: the long-term memory shared with Claude Code, read for
//! the session's primer and searched with its three tools, and written back to at the end.
//!
//! It is reached through claude-mem's own worker service on this machine, whose address comes
//! from its settings file (or the environment). The API is pinned to the documented worker
//! endpoints (`/api/search`, `/api/timeline`, `/api/observations/batch`, `/api/context/recent`,
//! `/api/memory/save`); the tests hold a stand-in worker to exactly those.

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Outcome, Primer, PrimerSection, SourceId,
    SourceInfo, SourceStatus, ToolSpec, WorkspaceInfo,
};
use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::mcp::RETRY_AFTER;
use crate::paths::{Env, Platform, claude_mem_data};

/// The source's id: what the status bar shows.
const ID: &str = "mem";
const NAME: &str = "claude-mem";
/// The worker's port when nothing says otherwise. claude-mem's per-user default is
/// `37700 + uid % 100`; Breacher can't read the user id on every OS, so it starts at the base, and
/// `settings.json` (written once claude-mem has run) carries the real one.
const DEFAULT_PORT: u16 = 37700;
/// The most of one answer that reaches the model.
const RESULT_CAP: usize = 32 * 1024;
/// The most of the primer that reaches the model.
const PRIMER_CAP: usize = 16 * 1024;
/// How long one request to the worker may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the tool list waits to see whether a worker that failed is back.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// The project's recent context: the primer, and how a worker that failed is tried again.
const RECENT: &str = "/api/context/recent";
/// How much of the worker's error body is kept.
const BODY_KEPT: usize = 200;

/// claude-mem for one workspace.
pub struct ClaudeMem {
    data: Option<PathBuf>,
    base: Option<String>,
    client: Option<reqwest::Client>,
    project: Option<String>,
    cwd: Option<PathBuf>,
    /// What is wrong with its settings: that lasts for the session.
    problem: Option<String>,
    /// What the worker failed with last: that may pass.
    failed: Mutex<Option<Failure>>,
}

/// Why the worker could not be used, and when the tool list may try it again (as D-145 has it
/// for the user's MCP servers).
struct Failure {
    why: String,
    retry_at: Instant,
}

impl ClaudeMem {
    /// claude-mem where it lives, reached at the address its settings name.
    #[must_use]
    pub fn discover() -> Self {
        Self::from_env(Platform::current(), &|name| std::env::var_os(name))
    }

    /// claude-mem at `data`, the folder the user configured (`[knowledge.mem]`, D-148):
    /// reached at the address its settings name, and missing when there is no such folder.
    #[must_use]
    pub fn in_dir(data: PathBuf) -> Self {
        if data.is_dir() { Self::found(data, &|name| std::env::var_os(name)) } else { Self::missing() }
    }

    /// The data folder found, for the knowledge panel to show.
    #[must_use]
    pub fn data_dir(&self) -> Option<&Path> {
        self.data.as_deref()
    }

    /// The notes saved as `project` (default: the worker's active checkout).
    #[must_use]
    pub fn with_project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// The checkout the worker resolves the project from, and checks exclusions against.
    #[must_use]
    pub fn with_cwd(mut self, cwd: PathBuf) -> Self {
        self.cwd = Some(cwd);
        self
    }

    #[cfg(test)]
    fn at(data: PathBuf, base: String) -> Self {
        Self::reached(data, Ok(base))
    }

    fn missing() -> Self {
        Self { data: None, base: None, client: None, project: None, cwd: None, problem: None, failed: Mutex::new(None) }
    }

    fn from_env(os: Platform, env: Env<'_>) -> Self {
        let Some(data) = claude_mem_data(os, env).filter(|dir| dir.is_dir()) else {
            return Self::missing();
        };
        Self::found(data, env)
    }

    fn found(data: PathBuf, env: Env<'_>) -> Self {
        let base = worker_base(&data, env);
        Self::reached(data, base)
    }

    /// claude-mem at `data`, its worker at `base` (or why there is no address).
    fn reached(data: PathBuf, base: Result<String, String>) -> Self {
        let found = Self { data: Some(data), ..Self::missing() };
        let worker = base.and_then(|base| {
            let client = crate::mcp::http_client(&base).build().map_err(|err| err.to_string())?;
            Ok((base, client))
        });
        match worker {
            Ok((base, client)) => Self { base: Some(base), client: Some(client), ..found },
            Err(why) => Self { problem: Some(why), ..found },
        }
    }

    fn source() -> SourceId {
        SourceId::new(ID)
    }

    fn status(&self) -> SourceStatus {
        match (&self.data, &self.problem, self.failure()) {
            (None, ..) => SourceStatus::Missing,
            (Some(_), Some(why), _) => SourceStatus::Error(why.clone()),
            (Some(_), None, Some(why)) => SourceStatus::Error(why),
            (Some(_), None, None) => SourceStatus::Ready,
        }
    }

    fn failure(&self) -> Option<String> {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|failure| failure.why.clone())
    }

    fn failed_with(&self, why: String) {
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Failure { why, retry_at: Instant::now() + RETRY_AFTER });
    }

    fn worked(&self) {
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Tries a worker that failed again once the wait is over: with no tools offered, nothing else
    /// would find out that it is back.
    async fn try_again(&self) {
        {
            let mut failed = self.failed.lock().unwrap_or_else(PoisonError::into_inner);
            match failed.as_mut() {
                Some(failure) if failure.retry_at <= Instant::now() => failure.retry_at = Instant::now() + RETRY_AFTER,
                _ => return,
            }
        }
        let mut query = vec![("limit".to_string(), "1".to_string())];
        query.extend(self.project.iter().map(|project| ("project".to_string(), project.clone())));
        // How it went is in the status either way.
        let _ = tokio::time::timeout(PROBE_TIMEOUT, self.get(RECENT, &query)).await;
    }

    fn known(source: &SourceId) -> Result<(), KnowledgeError> {
        if source.as_str() == ID { Ok(()) } else { Err(KnowledgeError::SourceUnavailable(source.clone())) }
    }

    fn base(&self) -> Result<&str, KnowledgeError> {
        if self.data.is_none() {
            return Err(KnowledgeError::SourceUnavailable(Self::source()));
        }
        if let Some(why) = &self.problem {
            return Err(KnowledgeError::Other(format!("claude-mem: {why}")));
        }
        self.base.as_deref().ok_or_else(|| KnowledgeError::Other("claude-mem: no worker address".into()))
    }

    /// One request to the worker, its JSON answer, and the failure remembered for the status.
    /// An answer that refuses what the model asked for (4xx) is no failure of the worker's.
    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
    ) -> Result<Value, KnowledgeError> {
        let base = self.base()?.to_string();
        let client = self.client.as_ref().ok_or_else(|| KnowledgeError::SourceUnavailable(Self::source()))?;
        let mut url = reqwest::Url::parse(&format!("{base}{path}"))
            .map_err(|err| KnowledgeError::Other(format!("claude-mem: `{base}{path}` is not a URL: {err}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in query {
                pairs.append_pair(name, value);
            }
        }
        let mut request = client.request(method, url).timeout(REQUEST_TIMEOUT);
        if let Some(body) = body {
            request = request.header(reqwest::header::CONTENT_TYPE, "application/json").body(body.to_string());
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => {
                let text = response
                    .text()
                    .await
                    .map_err(|err| KnowledgeError::Other(format!("claude-mem: {}", err.without_url())))?;
                self.worked();
                if text.trim().is_empty() {
                    Ok(Value::Null)
                } else {
                    Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
                }
            }
            Ok(response) => {
                let refused = response.status().is_client_error();
                let status = response.status().as_u16();
                let body = response.text().await.unwrap_or_default();
                let kept: String = body.trim().chars().take(BODY_KEPT).collect();
                let why = format!("the worker answered HTTP {status}: {kept}");
                // The recent context is Breacher's own question: a worker that refuses it isn't one
                // that can be used.
                if !refused || path == RECENT {
                    self.failed_with(why.clone());
                }
                Err(KnowledgeError::Other(format!("claude-mem: {why}")))
            }
            Err(err) => {
                let why = format!("the worker at {base} can't be reached: {}", err.without_url());
                self.failed_with(why.clone());
                Err(KnowledgeError::Other(format!("claude-mem: {why}")))
            }
        }
    }

    async fn get(&self, path: &str, query: &[(String, String)]) -> Result<Value, KnowledgeError> {
        self.request(Method::GET, path, query, None).await
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, KnowledgeError> {
        self.request(Method::POST, path, &[], Some(body)).await
    }
}

#[async_trait]
impl Knowledge for ClaudeMem {
    async fn sources(&self) -> Vec<SourceInfo> {
        vec![SourceInfo { id: Self::source(), name: NAME.into(), status: self.status() }]
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        self.try_again().await;
        if self.status() == SourceStatus::Ready { specs() } else { Vec::new() }
    }

    async fn primer(&self, workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        if self.data.is_none() {
            return Ok(Primer::default());
        }
        let project = self.project.clone().unwrap_or_else(|| workspace.name.clone());
        let query = [("project".to_string(), project.clone()), ("limit".to_string(), "3".to_string())];
        let answer = self.get(RECENT, &query).await?;
        let body = recent_text(&project, &answer);
        if body.trim().is_empty() {
            return Ok(Primer::default());
        }
        Ok(Primer {
            sections: vec![PrimerSection {
                source: Self::source(),
                title: format!("Recent memory for {project}"),
                body: capped_to(&body, PRIMER_CAP),
            }],
        })
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: Value,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        let answer = match tool {
            "search" => {
                let query = search_query(&args).map_err(|why| KnowledgeError::Other(format!("claude-mem: {why}")))?;
                self.get("/api/search", &query).await?
            }
            "timeline" => {
                let query = timeline_query(&args).map_err(|why| KnowledgeError::Other(format!("claude-mem: {why}")))?;
                let query = match query {
                    Query::Anchor(anchor) => anchor,
                    Query::Search { query, mut rest } => {
                        // `format=json`, not the table `index` gives: the anchor's id is read
                        // from `observations[].id`, which only the JSON answer has.
                        let mut find = vec![
                            ("query".into(), query),
                            ("type".into(), "observations".into()),
                            ("format".into(), "json".into()),
                            ("limit".into(), "1".into()),
                        ];
                        find.extend(rest.iter().cloned());
                        let found = self.get("/api/search", &find).await?;
                        let Some(anchor) = first_id(&found) else {
                            return Err(KnowledgeError::Other(
                                "claude-mem: no memory matches that query, so there is no timeline to show".into(),
                            ));
                        };
                        rest.insert(0, ("anchor".into(), anchor));
                        rest
                    }
                };
                self.get("/api/timeline", &query).await?
            }
            "get_observations" => {
                let body =
                    observations_body(&args).map_err(|why| KnowledgeError::Other(format!("claude-mem: {why}")))?;
                self.post("/api/observations/batch", body).await?
            }
            other => return Err(KnowledgeError::UnknownTool { source_id: source.clone(), tool: other.into() }),
        };
        Ok(Observation::new(id, Outcome::Text { content: capped_to(&readable(&answer), RESULT_CAP) }))
    }

    async fn record(
        &self,
        id: ActionId,
        source: &SourceId,
        entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        if self.data.is_none() {
            return Err(KnowledgeError::SourceUnavailable(Self::source()));
        }
        if entry.body.trim().is_empty() {
            return Err(KnowledgeError::Other("claude-mem: the note is empty, so nothing was saved".into()));
        }
        let mut body = Map::new();
        body.insert("text".into(), json!(entry.body));
        if !entry.title.trim().is_empty() {
            body.insert("title".into(), json!(one_line(&entry.title)));
        }
        if let Some(project) = &self.project {
            body.insert("project".into(), json!(project));
        }
        if let Some(cwd) = &self.cwd {
            body.insert("cwd".into(), json!(cwd.to_string_lossy()));
        }
        if !entry.tags.is_empty() {
            body.insert("metadata".into(), json!({ "source": "breacher", "tags": entry.tags }));
        }
        let answer = self.post("/api/memory/save", Value::Object(body)).await?;
        let saved = answer.get("id").and_then(Value::as_i64);
        let location = saved.map_or_else(|| "claude-mem".to_string(), |number| format!("claude-mem #{number}"));
        Ok(Observation::new(id, Outcome::Recorded { location: Some(location) }))
    }
}

/// The tools claude-mem's search API offers.
fn specs() -> Vec<ToolSpec> {
    let source = || ClaudeMem::source();
    vec![
        ToolSpec {
            source: source(),
            name: "search".into(),
            description:
                "Search the user's long-term memory (shared with Claude Code) for past work. Returns an index with ids; read ids with `get_observations`, or their context with `timeline`."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "What to look for, in plain words." },
                    "type": { "type": "string", "enum": ["observations", "sessions", "prompts"], "description": "Which records (default all)." },
                    "obs_type": { "type": "string", "description": "Observation types, comma-separated: discovery, decision, bugfix, feature, refactor." },
                    "project": { "type": "string", "description": "Only this project's memory." },
                    "dateStart": { "type": "string", "description": "Only records from this date on (YYYY-MM-DD)." },
                    "dateEnd": { "type": "string", "description": "Only records up to this date (YYYY-MM-DD)." },
                    "orderBy": { "type": "string", "enum": ["relevance", "date_desc", "date_asc"], "description": "Sort order (default relevance)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "How many (default 20)." }
                }
            }),
            mutating: false,
        },
        ToolSpec {
            source: source(),
            name: "timeline".into(),
            description:
                "Show what happened around a memory, before and after it: the context for an id found by `search`, or for a query."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "anchor": { "type": "string", "description": "The id to center on (from search)." },
                    "query": { "type": "string", "description": "Find the anchor by this query instead." },
                    "depth_before": { "type": "integer", "minimum": 0, "maximum": 50, "description": "How many records before (default 3)." },
                    "depth_after": { "type": "integer", "minimum": 0, "maximum": 50, "description": "How many records after (default 3)." },
                    "project": { "type": "string", "description": "Only this project's memory." }
                }
            }),
            mutating: false,
        },
        ToolSpec {
            source: source(),
            name: "get_observations".into(),
            description: "Fetch the full details of memories by id, after `search` or `timeline` has picked them out."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "ids": { "type": "array", "items": { "type": "integer" }, "description": "The observation ids to fetch." },
                    "orderBy": { "type": "string", "enum": ["date_desc", "date_asc"], "description": "Sort order." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "How many at most." },
                    "project": { "type": "string", "description": "Only this project's memory." }
                },
                "required": ["ids"]
            }),
            mutating: false,
        },
    ]
}

/// Where the worker is: its URL from the environment, else host and port from the environment,
/// its settings file, or the default.
fn worker_base(data: &Path, env: Env<'_>) -> Result<String, String> {
    let text = |name: &str| {
        env(name)
            .and_then(|value| value.into_string().ok())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    if let Some(url) = text("CLAUDE_MEM_WORKER_URL") {
        return crate::mcp::checked_base(&url);
    }
    let settings = settings(&data.join("settings.json"))?;
    let host = text("CLAUDE_MEM_WORKER_HOST")
        .or_else(|| setting(&settings, "CLAUDE_MEM_WORKER_HOST"))
        .unwrap_or_else(|| "127.0.0.1".into());
    let port = text("CLAUDE_MEM_WORKER_PORT")
        .or_else(|| setting(&settings, "CLAUDE_MEM_WORKER_PORT"))
        .unwrap_or_else(|| DEFAULT_PORT.to_string());
    crate::mcp::checked_base(&format!("http://{}:{port}", bracket_host(host.trim())))
}

/// claude-mem's settings, or an empty object when it has none yet.
fn settings(path: &Path) -> Result<Value, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Object(Map::new())),
        Err(err) => return Err(format!("its settings at {} can't be read: {err}", path.display())),
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|err| format!("its settings at {} aren't understood: {err}", path.display()))?;
    if !value.is_object() {
        return Err(format!("its settings at {} aren't an object", path.display()));
    }
    Ok(value)
}

fn setting(settings: &Value, name: &str) -> Option<String> {
    match settings.get(name)? {
        Value::String(text) => Some(text.trim().to_string()).filter(|text| !text.is_empty()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// A host, bracketed when it is IPv6, for putting a port after it in a URL.
fn bracket_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() }
}

fn search_query(args: &Value) -> Result<Vec<(String, String)>, String> {
    let mut query = Vec::new();
    if let Some(text) = args.get("query").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()) {
        query.push(("query".into(), text.to_string()));
    }
    for name in ["obs_type", "project", "dateStart", "dateEnd"] {
        if let Some(value) = args.get(name).and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty()) {
            query.push((name.into(), value.to_string()));
        }
    }
    if let Some(kind) = args.get("type").and_then(Value::as_str) {
        if !matches!(kind, "observations" | "sessions" | "prompts") {
            return Err("`type` is observations, sessions or prompts".into());
        }
        query.push(("type".into(), kind.into()));
    }
    if let Some(order) = args.get("orderBy").and_then(Value::as_str) {
        if !matches!(order, "relevance" | "date_desc" | "date_asc") {
            return Err("`orderBy` is relevance, date_desc or date_asc".into());
        }
        query.push(("orderBy".into(), order.into()));
    }
    if args.get("limit").is_some() {
        let limit = count(args, "limit", 1, 100)?;
        query.push(("limit".into(), limit.to_string()));
    }
    Ok(query)
}

enum Query {
    /// The timeline request, anchor first.
    Anchor(Vec<(String, String)>),
    /// A query to find an anchor by, and the rest of the timeline request.
    Search { query: String, rest: Vec<(String, String)> },
}

fn timeline_query(args: &Value) -> Result<Query, String> {
    let mut query = Vec::new();
    for name in ["depth_before", "depth_after"] {
        if args.get(name).is_some() {
            let depth = count(args, name, 0, 50)?;
            query.push((name.into(), depth.to_string()));
        }
    }
    if let Some(project) = args.get("project").and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty())
    {
        query.push(("project".into(), project.to_string()));
    }
    let anchor = match args.get("anchor") {
        Some(Value::String(text)) => Some(text.trim().to_string()),
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(_) => return Err("`anchor` must be an id".into()),
        None => None,
    }
    .filter(|text| !text.is_empty());
    let text = args.get("query").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
    match (anchor, text) {
        (Some(anchor), _) => {
            query.insert(0, ("anchor".into(), anchor));
            Ok(Query::Anchor(query))
        }
        (None, Some(text)) => Ok(Query::Search { query: text.to_string(), rest: query }),
        (None, None) => Err("give `anchor` or `query`".into()),
    }
}

fn observations_body(args: &Value) -> Result<Value, String> {
    let ids = args.get("ids").and_then(Value::as_array).ok_or("`ids` is missing")?;
    if ids.is_empty() {
        return Err("`ids` is empty".into());
    }
    if ids.len() > 100 {
        return Err("at most 100 ids at a time".into());
    }
    let mut clean = Vec::new();
    for id in ids {
        clean.push(id.as_i64().ok_or("every id must be a whole number")?);
    }
    let mut body = Map::new();
    body.insert("ids".into(), json!(clean));
    if let Some(order) = args.get("orderBy").and_then(Value::as_str) {
        if !matches!(order, "date_desc" | "date_asc") {
            return Err("`orderBy` is date_desc or date_asc".into());
        }
        body.insert("orderBy".into(), json!(order));
    }
    if args.get("limit").is_some() {
        body.insert("limit".into(), json!(count(args, "limit", 1, 100)?));
    }
    if let Some(project) = args.get("project").and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty())
    {
        body.insert("project".into(), json!(project));
    }
    Ok(Value::Object(body))
}

fn count(args: &Value, name: &str, low: u64, high: u64) -> Result<u64, String> {
    let number = args.get(name).and_then(Value::as_u64).ok_or_else(|| format!("`{name}` must be a whole number"))?;
    if !(low..=high).contains(&number) {
        return Err(format!("`{name}` must be {low} to {high}"));
    }
    Ok(number)
}

/// The first id in a search answer, whichever kind of record it is.
fn first_id(answer: &Value) -> Option<String> {
    for kind in ["observations", "sessions", "prompts"] {
        let Some(row) = answer.get(kind).and_then(Value::as_array).and_then(|rows| rows.first()) else {
            continue;
        };
        let Some(id) = row.get("id") else { continue };
        if let Some(number) = id.as_i64() {
            return Some(number.to_string());
        }
        if let Some(text) = id.as_str() {
            return Some(text.to_string());
        }
    }
    None
}

/// The text of an MCP-shaped answer (the `text` parts of its `content`), which is what the
/// worker's table and context routes send. `None` when it isn't one.
fn mcp_text(answer: &Value) -> Option<String> {
    let parts = answer.get("content")?.as_array()?;
    let text: Vec<&str> = parts
        .iter()
        .filter_map(|part| {
            let kind = part.get("type").and_then(Value::as_str)?;
            (kind == "text").then(|| part.get("text").and_then(Value::as_str)).flatten()
        })
        .collect();
    if text.is_empty() { None } else { Some(text.join("\n")) }
}

/// An answer as the model should read it: the text the worker meant, else the JSON.
fn readable(answer: &Value) -> String {
    mcp_text(answer).unwrap_or_else(|| pretty(answer))
}

/// The recent context as readable text: the worker's own text, else the object form.
fn recent_text(project: &str, answer: &Value) -> String {
    if let Some(text) = mcp_text(answer) {
        return text;
    }
    let rows = |kind: &str| answer.get(kind).and_then(Value::as_array).cloned().unwrap_or_default();
    let (summaries, observations) = (rows("summaries"), rows("observations"));
    if summaries.is_empty() && observations.is_empty() {
        return String::new();
    }
    let mut out = format!("Recent claude-mem context for `{project}`:\n");
    for (kind, row) in
        std::iter::repeat("Summary").zip(&summaries).chain(std::iter::repeat("Observation").zip(&observations))
    {
        let title = ["title", "summary_text", "request"]
            .iter()
            .find_map(|name| row.get(name).and_then(Value::as_str))
            .unwrap_or("(untitled)");
        out.push_str(&format!("\n{kind}: {title}\n"));
        if let Some(text) =
            ["summary", "narrative", "completed"].iter().find_map(|name| row.get(name).and_then(Value::as_str))
        {
            out.push_str(text.trim());
            out.push('\n');
        }
    }
    out
}

fn pretty(answer: &Value) -> String {
    serde_json::to_string_pretty(answer).unwrap_or_else(|_| answer.to_string())
}

fn one_line(text: &str) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    flat.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` cut to `cap`, with a note when it was.
fn capped_to(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let cut = (0..=cap).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0);
    format!("{}\n[cut at {} KiB]", &text[..cut], cap / 1024)
}
