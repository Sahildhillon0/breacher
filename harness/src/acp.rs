//! ACP v1. One owner of stdout and the pending JSON-RPC ids; controllers never wait
//! on the reader, including while the client is deciding a permission request.

mod events;
mod session;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::Arc;

use breacher_contracts::Brain;
use breacher_controller::Command;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::settings::Settings;
use events::Notice;
use session::Session;

pub(crate) async fn run(settings: Settings) -> Result<(), String> {
    let (tx, input) = mpsc::channel(32);
    std::thread::Builder::new()
        .name("acp-stdin".into())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                let failed = line.is_err();
                if tx.blocking_send(line).is_err() || failed {
                    break;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let fake = settings.fake.then(|| crate::wiring::scripted().0);
    serve(settings, fake, input, |frame| {
        let mut out = io::stdout().lock();
        writeln!(out, "{frame}")?;
        out.flush()
    })
    .await
    .map_err(|e| e.to_string())
}

struct Agent {
    settings: Arc<Settings>,
    fake: Option<Arc<dyn Brain>>,
    initialized: bool,
    sessions: HashMap<String, Session>,
    /// Sessions being started, apart from the loop: a sandbox can take long, and the other
    /// sessions' updates and the editor's Stop can't wait for it.
    starting: JoinSet<Started>,
    /// What each of those has said, until the editor knows the session.
    early: HashMap<String, Vec<Notice>>,
    /// The number of the last session asked for.
    asked: u64,
    /// The number of the last notice handled, for ids.
    sequence: u64,
    notices: mpsc::UnboundedSender<(String, Notice)>,
}

/// A start that is over, and the request it answers.
struct Started {
    id: Value,
    key: String,
    session: Result<Session, String>,
}

fn success(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

async fn serve(
    settings: Settings,
    fake: Option<Arc<dyn Brain>>,
    mut input: mpsc::Receiver<io::Result<String>>,
    mut send: impl FnMut(Value) -> io::Result<()>,
) -> io::Result<()> {
    let (notices, mut events) = mpsc::unbounded_channel();
    let mut agent = Agent::new(settings, fake, notices);
    let mut ended = agent.attend(&mut input, &mut events, &mut send).await;
    if ended.is_err() {
        agent.starting.abort_all();
    }
    loop {
        for session in agent.sessions.values() {
            let _ = session.commands.send(Command::Shutdown).await;
        }
        // A client that closed its input may still read the answer to a start.
        match agent.starting.join_next().await {
            Some(Ok(started)) => ended = ended.and(agent.started(started, &mut send)),
            Some(Err(why)) => ended = ended.and(Err(io::Error::other(why))),
            None => break,
        }
    }
    for result in futures::future::join_all(agent.sessions.into_values().map(Session::ended)).await {
        ended = ended.and(result.map_err(io::Error::other));
    }
    ended
}

impl Agent {
    fn new(settings: Settings, fake: Option<Arc<dyn Brain>>, notices: mpsc::UnboundedSender<(String, Notice)>) -> Self {
        Self {
            settings: Arc::new(settings),
            fake,
            initialized: false,
            sessions: HashMap::new(),
            starting: JoinSet::new(),
            early: HashMap::new(),
            asked: 0,
            sequence: 0,
            notices,
        }
    }

    /// Serves the editor until it closes its end.
    async fn attend(
        &mut self,
        input: &mut mpsc::Receiver<io::Result<String>>,
        events: &mut mpsc::UnboundedReceiver<(String, Notice)>,
        send: &mut impl FnMut(Value) -> io::Result<()>,
    ) -> io::Result<()> {
        loop {
            tokio::select! {
                Some((key, notice)) = events.recv() => {
                    if let Some(session) = self.sessions.get_mut(&key) {
                        self.sequence += 1;
                        session.notice(&key, notice, self.sequence, send)?;
                    } else if let Some(early) = self.early.get_mut(&key) {
                        early.push(notice);
                    }
                }
                Some(started) = self.starting.join_next() => {
                    self.started(started.map_err(io::Error::other)?, send)?;
                }
                line = input.recv() => {
                    let Some(line) = line else { return Ok(()) };
                    let reply = match serde_json::from_str(&line?) {
                        Ok(frame) => self.receive(frame).await,
                        Err(_) => Some(error(&Value::Null, -32700, "Parse error")),
                    };
                    if let Some(reply) = reply {
                        send(reply)?;
                    }
                }
            }
        }
    }

    /// Answers the request a start was for, then passes on what the session said meanwhile.
    fn started(&mut self, started: Started, send: &mut impl FnMut(Value) -> io::Result<()>) -> io::Result<()> {
        let Started { id, key, session } = started;
        let early = self.early.remove(&key).unwrap_or_default();
        let session = match session {
            Ok(session) => self.sessions.entry(key.clone()).or_insert(session),
            Err(why) => return send(error(&id, -32603, &why)),
        };
        send(success(&id, json!({"sessionId":key,"configOptions":session.options()})))?;
        for notice in early {
            self.sequence += 1;
            session.notice(&key, notice, self.sequence, send)?;
        }
        Ok(())
    }

    /// Handles one frame, returning the reply unless it comes later.
    async fn receive(&mut self, frame: Value) -> Option<Value> {
        let id = &frame["id"];
        let params = &frame["params"];
        if frame["jsonrpc"] != "2.0" {
            return Some(error(&Value::Null, -32600, "Invalid Request"));
        }
        let Some(method) = frame["method"].as_str() else {
            // Only a matching, unambiguous allow-once result can release an action.
            if let Some(session) =
                self.sessions.values_mut().find(|s| s.pending.as_ref().is_some_and(|(key, _)| key == id))
            {
                if let Some((_, reply)) = session.pending.take() {
                    let outcome = &frame["result"]["outcome"];
                    let allow = !session.cancelled
                        && frame.get("error").is_none()
                        && outcome["outcome"] == "selected"
                        && outcome["optionId"] == "allow";
                    let _ = reply.send(allow);
                }
            }
            return None;
        };
        let key = params["sessionId"].as_str().unwrap_or_default();
        if frame.get("id").is_none() {
            if method == "session/cancel" {
                if let Some(session) = self.sessions.get_mut(key).filter(|s| s.prompt.is_some()) {
                    session.cancelled = true;
                    let _ = session.commands.send(Command::Interrupt).await;
                }
            }
            return None;
        }
        if !id.is_string() && !id.is_number() {
            return Some(error(&Value::Null, -32600, "Invalid request id"));
        }
        if method == "initialize" {
            if params["protocolVersion"].as_u64().is_none() {
                return Some(error(id, -32602, "Missing protocolVersion"));
            }
            self.initialized = true;
            return Some(success(
                id,
                json!({
                    "protocolVersion":1,"agentCapabilities":{},"authMethods":[],
                    "agentInfo":{"name":"breacher","version":env!("CARGO_PKG_VERSION")}
                }),
            ));
        }
        if !self.initialized {
            return Some(error(id, -32002, "Initialize first"));
        }
        if method == "session/new" {
            let Some(root) =
                params["cwd"].as_str().map(std::path::PathBuf::from).filter(|p| p.is_absolute() && p.is_dir())
            else {
                return Some(error(id, -32602, "cwd must be an absolute directory"));
            };
            if params.get("mcpServers").is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty())) {
                return Some(error(id, -32602, "Editor MCP servers are not supported"));
            }
            self.asked += 1;
            let key = format!("breacher-{}", self.asked);
            self.early.insert(key.clone(), Vec::new());
            let (id, settings, fake, notices) =
                (id.clone(), self.settings.clone(), self.fake.clone(), self.notices.clone());
            self.starting.spawn(async move {
                let session = Session::new(&settings, fake, notices, &key, root).await;
                Started { id, key, session }
            });
            return None;
        }
        if !matches!(method, "session/prompt" | "session/set_config_option" | "session/set_mode") {
            return Some(error(id, -32601, "Method not found"));
        }
        let Some(session) = self.sessions.get_mut(key) else {
            return Some(error(id, -32602, "Unknown session"));
        };
        let changing_mode =
            method == "session/set_mode" || (method == "session/set_config_option" && params["configId"] == "mode");
        if session.prompt.is_some() && !changing_mode {
            return Some(error(id, -32600, "Turn already in progress"));
        }
        if method != "session/prompt" {
            return Some(match session.configure(method, params).await {
                Ok(result) => success(id, result),
                Err(why) => error(id, -32602, &why),
            });
        }
        let text = params["prompt"]
            .as_array()
            .and_then(|blocks| {
                blocks
                    .iter()
                    .map(|block| match block["type"].as_str()? {
                        "text" => block["text"].as_str(),
                        "resource_link" => block["uri"].as_str(),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .map(|parts| parts.join("\n"));
        let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
            return Some(error(id, -32602, "Expected text or resource links"));
        };
        if session.commands.send(Command::UserMessage(text.into())).await.is_err() {
            return Some(error(id, -32603, "Controller stopped"));
        }
        session.prompt = Some(id.clone());
        session.cancelled = false;
        None
    }
}
