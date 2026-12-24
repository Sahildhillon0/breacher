//! Context7 (its remote MCP server) as a knowledge source: current documentation for a library,
//! asked for by name and topic.
//!
//! Only a library's name, its Context7 id, a topic and a language ever leave the machine (D-135):
//! a call whose arguments say anything else is refused here, before it is sent, so code, vault or
//! memory text cannot ride along in a query. The key is optional and comes from `accounts`; the
//! service answers without one, at a lower rate.

#[cfg(test)]
mod tests;

use async_trait::async_trait;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Outcome, Primer, Secret, SourceId, SourceInfo,
    SourceStatus, ToolSpec, WorkspaceInfo,
};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::mcp::{Client, Http, Link, McpError, REQUEST_TIMEOUT, Up};

/// The source's id.
const ID: &str = "context7";
/// The service's MCP endpoint.
const URL: &str = "https://mcp.context7.com/mcp";
/// The most of one answer that reaches the model.
const RESULT_CAP: usize = 32 * 1024;
/// The longest a library name, a library id or a topic may be.
const NAME_MAX: usize = 100;
const TOPIC_MAX: usize = 200;
const LANGUAGE_MAX: usize = 30;

const RESOLVE: &str = "resolve-library-id";
const QUERY: &str = "query-docs";

/// Context7, at the service or at a stand-in for it.
pub struct Context7 {
    url: String,
    key: Option<Secret>,
    link: Mutex<Link>,
}

impl Context7 {
    /// Context7 at its service, with the account's key if there is one.
    #[must_use]
    pub fn remote(key: Option<Secret>) -> Self {
        Self::at(URL, key)
    }

    fn at(url: &str, key: Option<Secret>) -> Self {
        Self { url: url.to_string(), key, link: Mutex::new(Link::default()) }
    }

    fn source() -> SourceId {
        SourceId::new(ID)
    }

    async fn start(&self) -> Result<Up, McpError> {
        let http = Http::new(&self.url, self.key.as_ref().map(|key| key.expose().to_string()), REQUEST_TIMEOUT);
        let client = Client::connect(http).await?;
        let tools =
            client.tools().await?.into_iter().filter(|tool| tool.name == RESOLVE || tool.name == QUERY).collect();
        Ok(Up { client, tools })
    }

    /// The connection, made if it is not up; why it could not be is kept for the source's status.
    async fn up<'a>(&self, link: &'a mut Link) -> Result<&'a Up, KnowledgeError> {
        if link.up.is_none() {
            match self.start().await {
                Ok(up) => link.started(up),
                Err(err) => {
                    let why = explain(&err);
                    link.did_not_start(why.clone());
                    return Err(KnowledgeError::Other(why));
                }
            }
        }
        link.up.as_ref().ok_or_else(|| KnowledgeError::SourceUnavailable(Self::source()))
    }

    fn known(source: &SourceId) -> Result<(), KnowledgeError> {
        if source.as_str() == ID { Ok(()) } else { Err(KnowledgeError::SourceUnavailable(source.clone())) }
    }
}

#[async_trait]
impl Knowledge for Context7 {
    async fn sources(&self) -> Vec<SourceInfo> {
        let status = self.link.lock().await.failed.clone().map_or(SourceStatus::Ready, SourceStatus::Error);
        vec![SourceInfo { id: Self::source(), name: "Context7".into(), status }]
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        let mut link = self.link.lock().await;
        if link.cooling() {
            return Vec::new();
        }
        match self.up(&mut link).await {
            Ok(up) => up
                .tools
                .iter()
                .map(|tool| ToolSpec {
                    source: Self::source(),
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                    mutating: false,
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    async fn primer(&self, _workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        Ok(Primer { sections: Vec::new() })
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: Value,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        // Checked before anything is connected to or sent.
        let args = checked(tool, &args).map_err(|why| KnowledgeError::Other(format!("Context7: {why}")))?;
        let mut link = self.link.lock().await;
        let up = self.up(&mut link).await?;
        if !up.tools.iter().any(|offered| offered.name == tool) {
            return Err(KnowledgeError::UnknownTool { source_id: source.clone(), tool: tool.into() });
        }
        match up.client.call(tool, args).await {
            Ok(result) if result.is_error => Err(KnowledgeError::Other(format!("Context7: {}", capped(&result.text)))),
            Ok(result) => Ok(Observation::new(id, Outcome::Text { content: capped(&result.text) })),
            // An answer like any other: the connection is as good as before.
            Err(err @ McpError::Rpc { .. }) => Err(KnowledgeError::Other(capped(&explain(&err)))),
            Err(err) => {
                let why = explain(&err);
                // The connection is made again for the next call.
                link.broke(why.clone());
                Err(KnowledgeError::Other(why))
            }
        }
    }

    async fn record(
        &self,
        _id: ActionId,
        source: &SourceId,
        _entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        Err(KnowledgeError::Unsupported("Context7 is read-only".into()))
    }

    async fn index(&self, source: &SourceId, _workspace: &WorkspaceInfo) -> Result<String, KnowledgeError> {
        Self::known(source)?;
        Err(KnowledgeError::Unsupported("Context7 has nothing to index".into()))
    }
}

/// The arguments to send for `tool`, rebuilt from the few fields it takes, or why they may not be
/// sent. Nothing but a name, an id, a topic and a language passes: an unknown field is refused
/// rather than dropped, so the model learns it, and each value is one short plain line.
fn checked(tool: &str, args: &Value) -> Result<Value, String> {
    let given = args.as_object().ok_or("the arguments must be an object")?;
    let (needed, optional): (&[&str], &[&str]) = match tool {
        RESOLVE => (&["libraryName", "query"], &[]),
        QUERY => (&["libraryId", "query"], &["language"]),
        other => return Err(format!("there is no tool `{other}` that may be called")),
    };
    if let Some(extra) =
        given.keys().find(|name| !needed.contains(&name.as_str()) && !optional.contains(&name.as_str()))
    {
        return Err(format!("`{extra}` is not sent: only a library's name, its id and a topic go to Context7"));
    }
    let mut sent = Map::new();
    for name in needed.iter().chain(optional) {
        let Some(value) = given.get(*name) else {
            if needed.contains(name) {
                return Err(format!("`{name}` is missing"));
            }
            continue;
        };
        let text = value.as_str().ok_or_else(|| format!("`{name}` must be text"))?.trim();
        let max = match *name {
            "query" => TOPIC_MAX,
            "language" => LANGUAGE_MAX,
            _ => NAME_MAX,
        };
        if text.is_empty() || text.chars().count() > max {
            return Err(format!("`{name}` must be 1 to {max} characters"));
        }
        if text.chars().any(|c| c.is_control() || c == '`') {
            return Err(format!("`{name}` must be one plain line, with no code in it"));
        }
        if *name == "libraryId" && !library_id(text) {
            return Err("`libraryId` must look like `/owner/repo`, as `resolve-library-id` gives it".into());
        }
        sent.insert((*name).to_string(), json!(text));
    }
    Ok(Value::Object(sent))
}

/// `/owner/repo`, optionally followed by a version: letters, digits and `. _ -`.
fn library_id(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('/') else { return false };
    let parts: Vec<&str> = rest.split('/').collect();
    (2..=3).contains(&parts.len())
        && parts.iter().all(|part| {
            !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
}

/// What went wrong, in the user's terms. Never carries the key: nothing here is given it.
fn explain(err: &McpError) -> String {
    match err {
        McpError::Http { status: 401 | 403, .. } => {
            "Context7 turned down the API key: check the key saved for the `context7` account".into()
        }
        McpError::Http { status: 429, .. } => {
            "Context7's rate limit was reached: add an API key to the `context7` account, or wait".into()
        }
        other => format!("Context7: {other}"),
    }
}

/// `text` cut to what may reach the model, with a note when it was.
fn capped(text: &str) -> String {
    if text.len() <= RESULT_CAP {
        return text.to_string();
    }
    let cut = (0..=RESULT_CAP).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0);
    format!("{}\n[answer cut at {} KiB]", &text[..cut], RESULT_CAP / 1024)
}
