//! User-added MCP servers as knowledge sources: each server the user configured is one source,
//! offering what it lists.
//!
//! The harness reads the servers from `config.toml` and resolves their credentials through
//! `accounts`; this module only runs them, over stdio on the host or over streamable HTTP, and
//! turns their tools into the contract's. Its tools are treated as mutating (a mutating one asks
//! in Ask mode, D-145) unless the user marked the server read-only (D-143). Nothing here reads
//! config.

#[cfg(test)]
mod tests;

use std::path::PathBuf;

use async_trait::async_trait;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, OpenService, Outcome, Primer, Sandbox, Secret,
    ServiceEvent, ServiceSpec, SourceId, SourceInfo, SourceStatus, ToolSpec, WorkspaceInfo,
};
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::codegraph::find_on_path;
use crate::mcp::{Client, Http, Link, McpError, REQUEST_TIMEOUT, Spawn, Stdio, Up};

/// The most of one answer that reaches the model.
const RESULT_CAP: usize = 32 * 1024;
/// What a server is given of this process's environment, besides its credentials.
const PASSED_ON: [&str; 12] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "APPDATA",
    "LOCALAPPDATA",
    "SHELL",
    "COMSPEC",
];

/// How a server is reached.
#[derive(Clone)]
pub enum Transport {
    /// A program on this machine, spoken to over its stdin and stdout.
    Stdio {
        /// The program, found on `PATH`.
        command: String,
        args: Vec<String>,
        /// Credentials from `accounts`, passed as environment variables.
        env: Vec<(String, Secret)>,
    },
    /// An HTTP endpoint.
    Http {
        url: String,
        /// The account's key, sent as a bearer token.
        key: Option<Secret>,
    },
    /// A program the sandbox runs for us, in the same place as the agent's commands
    /// (D-147). Its environment is the sandbox's own scrubbed one plus these credentials;
    /// nothing of this process's environment crosses into the sandbox.
    Sandbox {
        /// The sandbox that runs it.
        sandbox: std::sync::Arc<dyn Sandbox>,
        /// The program, found on the sandbox's `PATH` (or as given when it is a path).
        command: String,
        args: Vec<String>,
        /// Credentials from `accounts`, passed as environment variables.
        env: Vec<(String, Secret)>,
    },
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdio { command, args, env } => {
                f.debug_struct("Stdio").field("command", command).field("args", args).field("env", &names(env)).finish()
            }
            Self::Http { url, key } => f.debug_struct("Http").field("url", url).field("key", &key.is_some()).finish(),
            Self::Sandbox { command, args, env, .. } => f
                .debug_struct("Sandbox")
                .field("command", command)
                .field("args", args)
                .field("env", &names(env))
                .finish(),
        }
    }
}

impl PartialEq for Transport {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Stdio { command: a, args: args_a, env: env_a },
                Self::Stdio { command: b, args: args_b, env: env_b },
            ) => a == b && args_a == args_b && env_a == env_b,
            (Self::Http { url: a, key: key_a }, Self::Http { url: b, key: key_b }) => a == b && key_a == key_b,
            (
                Self::Sandbox { sandbox: sand_a, command: a, args: args_a, env: env_a },
                Self::Sandbox { sandbox: sand_b, command: b, args: args_b, env: env_b },
            ) => std::sync::Arc::ptr_eq(sand_a, sand_b) && a == b && args_a == args_b && env_a == env_b,
            _ => false,
        }
    }
}

impl Eq for Transport {}

fn names(env: &[(String, Secret)]) -> Vec<&str> {
    env.iter().map(|(name, _)| name.as_str()).collect()
}

/// One user-added server, as the harness configured it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// The source's id, and the name the user gave it.
    pub name: String,
    pub transport: Transport,
    /// Its tools change nothing (the user said so); by default they may, and the gate treats
    /// them as mutating.
    pub read_only: bool,
}

/// One server and its connection, started when first needed.
struct Server {
    config: ServerConfig,
    /// The program, for a stdio server found on `PATH`.
    program: Option<PathBuf>,
    link: Mutex<Link>,
}

/// The user's MCP servers.
pub struct UserMcp {
    servers: Vec<Server>,
    /// What a stdio server runs in.
    cwd: PathBuf,
}

impl UserMcp {
    /// The servers, reached from `cwd` when they run on the host.
    #[must_use]
    pub fn new(servers: Vec<ServerConfig>, cwd: PathBuf) -> Self {
        let servers = servers
            .into_iter()
            .map(|config| {
                let program = match &config.transport {
                    Transport::Stdio { command, .. } => find_on_path(command),
                    Transport::Http { .. } | Transport::Sandbox { .. } => None,
                };
                Server { config, program, link: Mutex::new(Link::default()) }
            })
            .collect();
        Self { servers, cwd }
    }

    fn server(&self, source: &SourceId) -> Result<&Server, KnowledgeError> {
        self.servers
            .iter()
            .find(|server| server.config.name == source.as_str())
            .ok_or_else(|| KnowledgeError::SourceUnavailable(source.clone()))
    }

    async fn start(&self, server: &Server) -> Result<Up, String> {
        let client = match &server.config.transport {
            Transport::Stdio { args, env, .. } => {
                let program = server.program.clone().ok_or_else(|| "the program was not found on PATH".to_string())?;
                let mut passed: Vec<(String, String)> = PASSED_ON
                    .iter()
                    .filter_map(|name| Some(((*name).to_string(), std::env::var(name).ok()?)))
                    .collect();
                passed.extend(env.iter().map(|(name, secret)| (name.clone(), secret.expose().to_string())));
                let spawn = Spawn { program, args: args.clone(), cwd: self.cwd.clone(), env: passed };
                let stdio = Stdio::spawn(&spawn, REQUEST_TIMEOUT).map_err(|err| err.to_string())?;
                Client::connect(stdio).await.map_err(|err| err.to_string())?
            }
            Transport::Sandbox { sandbox, command, args, env } => {
                let spec = ServiceSpec {
                    program: command.clone(),
                    args: args.clone(),
                    env: env.iter().map(|(name, secret)| (name.clone(), secret.expose().to_string())).collect(),
                };
                let open = sandbox.start_service(spec).await.map_err(|err| err.to_string())?;
                Client::connect(over_service(open)).await.map_err(|err| err.to_string())?
            }
            Transport::Http { url, key } => {
                // A key never goes over plain http to another machine (where the server runs is
                // the user's choice, but a secret in the clear isn't).
                let url = match key {
                    Some(_) => {
                        crate::mcp::checked_base(url).map_err(|why| format!("the server URL is refused: {why}"))?
                    }
                    None => url.clone(),
                };
                let http = Http::new(&url, key.as_ref().map(|key| key.expose().to_string()), REQUEST_TIMEOUT);
                Client::connect(http).await.map_err(|err| err.to_string())?
            }
        };
        let tools = client.tools().await.map_err(|err| err.to_string())?;
        Ok(Up { client, tools })
    }

    /// The connection, started if it is not up; what stopped it is remembered for the status.
    async fn up<'a>(&self, server: &'a Server, link: &'a mut Link) -> Result<&'a Up, KnowledgeError> {
        if link.up.is_none() {
            match self.start(server).await {
                Ok(up) => link.started(up),
                Err(why) => {
                    link.did_not_start(why.clone());
                    return Err(KnowledgeError::Other(format!("{}: {why}", server.config.name)));
                }
            }
        }
        link.up.as_ref().ok_or_else(|| KnowledgeError::SourceUnavailable(SourceId::new(&server.config.name)))
    }
}

/// The status of one server: its program (for stdio), then its last failure.
fn status(server: &Server, link: &Link) -> SourceStatus {
    if let (Transport::Stdio { command, .. }, None) = (&server.config.transport, &server.program) {
        return SourceStatus::Error(format!("`{command}` is not on PATH"));
    }
    match &link.failed {
        Some(why) => SourceStatus::Error(why.clone()),
        None => SourceStatus::Ready,
    }
}

#[async_trait]
impl Knowledge for UserMcp {
    async fn sources(&self) -> Vec<SourceInfo> {
        let mut all = Vec::new();
        for server in &self.servers {
            let status = status(server, &*server.link.lock().await);
            all.push(SourceInfo { id: SourceId::new(&server.config.name), name: server.config.name.clone(), status });
        }
        all
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        let mut all = Vec::new();
        for server in &self.servers {
            let mut link = server.link.lock().await;
            if link.cooling() {
                continue;
            }
            let Ok(up) = self.up(server, &mut link).await else { continue };
            all.extend(up.tools.iter().map(|tool| ToolSpec {
                source: SourceId::new(&server.config.name),
                name: tool.name.clone(),
                description: tool.description.clone(),
                input_schema: tool.input_schema.clone(),
                mutating: !server.config.read_only,
            }));
        }
        all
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
        let server = self.server(source)?;
        let mut link = server.link.lock().await;
        let up = self.up(server, &mut link).await?;
        if !up.tools.iter().any(|offered| offered.name == tool) {
            return Err(KnowledgeError::UnknownTool { source_id: source.clone(), tool: tool.into() });
        }
        match up.client.call(tool, args).await {
            Ok(result) if result.is_error => {
                Err(KnowledgeError::Other(format!("{}: {}", server.config.name, capped(&result.text))))
            }
            Ok(result) => Ok(Observation::new(id, Outcome::Text { content: capped(&result.text) })),
            // An answer like any other: the server is still there, with whatever it has open.
            Err(err @ McpError::Rpc { .. }) => {
                Err(KnowledgeError::Other(format!("{}: {}", server.config.name, capped(&err.to_string()))))
            }
            Err(err) => {
                link.broke(err.to_string());
                Err(KnowledgeError::Other(format!("{}: {err}", server.config.name)))
            }
        }
    }

    async fn record(
        &self,
        _id: ActionId,
        source: &SourceId,
        _entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        self.server(source)?;
        Err(KnowledgeError::Unsupported("an MCP server takes no records".into()))
    }
}

/// A sandboxed service as an MCP stdio transport: two pumps over a duplex stream, one each
/// way, so the client's line reading and the sandbox's credit window bound everything in
/// between. When the service ends, its closed reason (with its stderr's tail) is what a
/// failed request says.
fn over_service(open: OpenService) -> Stdio {
    use std::sync::Mutex as StdMutex;
    let OpenService { service, mut events } = open;
    let said = std::sync::Arc::new(StdMutex::new(String::new()));
    let (client_side, service_side) = tokio::io::duplex(64 * 1024);
    let (mut service_read, mut service_write) = tokio::io::split(service_side);
    let (client_read, client_write) = tokio::io::split(client_side);
    let said_out = std::sync::Arc::clone(&said);
    tokio::spawn(async move {
        while let Some(event) = events.next().await {
            match event {
                ServiceEvent::Output(data) => {
                    if service_write.write_all(&data).await.is_err() {
                        break;
                    }
                }
                ServiceEvent::Closed { reason } => {
                    if let Ok(mut said) = said_out.lock() {
                        *said = reason;
                    }
                    break;
                }
            }
        }
        // Ends the reader's stream (the split halves share the stream, so dropping this one
        // isn't enough): a request in flight fails at once with the closed reason, instead of
        // waiting for its timeout.
        let _ = service_write.shutdown().await;
    });
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match service_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if service.write(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    Stdio::over_with_reason(client_read, client_write, REQUEST_TIMEOUT, said)
}

/// `text` cut to what may reach the model, with a note when it was.
fn capped(text: &str) -> String {
    if text.len() <= RESULT_CAP {
        return text.to_string();
    }
    let cut = (0..=RESULT_CAP).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0);
    format!("{}\n[answer cut at {} KiB]", &text[..cut], RESULT_CAP / 1024)
}
