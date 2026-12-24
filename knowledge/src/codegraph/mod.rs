//! CodeGraph (`codegraph serve --mcp`) as a knowledge source: a code index of the workspace that
//! answers "who calls this" and "what does this touch" in one call instead of a search for each.
//!
//! It is a source only when the workspace has been indexed (a `.codegraph/` folder, which the
//! user asks for) and the `codegraph` program is installed; otherwise it is missing, which is
//! not an error. Its tools only read, so a call needs no approval (D-132); the cost is that an
//! answer can quote any indexed file, including ones the project policy asks first for, which
//! unlike the repo map it cannot be told to leave out.

#[cfg(test)]
mod tests;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Outcome, Primer, SourceId, SourceInfo,
    SourceStatus, ToolSpec, WorkspaceInfo,
};
use tokio::sync::Mutex;

use crate::mcp::{Client, Link, McpError, REQUEST_TIMEOUT, Spawn, Stdio, Tree, Up};

/// The source's id.
const ID: &str = "codegraph";
const PROGRAM: &str = "codegraph";
/// The folder an index lives in, which is what says a workspace has one.
const INDEX_DIR: &str = ".codegraph";
/// The most of one answer that reaches the model.
const RESULT_CAP: usize = 32 * 1024;
/// How long building an index may take.
const INDEX_TIMEOUT: Duration = Duration::from_secs(600);
/// What the server and the indexer are given of this process's environment; nothing else.
const PASSED_ON: [&str; 10] =
    ["PATH", "HOME", "USERPROFILE", "SYSTEMROOT", "TMPDIR", "TEMP", "TMP", "LANG", "APPDATA", "LOCALAPPDATA"];

/// CodeGraph for one workspace.
pub struct CodeGraph {
    root: PathBuf,
    launch: Option<Spawn>,
    link: Mutex<Link>,
}

impl CodeGraph {
    /// CodeGraph for the workspace at `root`, using the `codegraph` found on `PATH`.
    #[must_use]
    pub fn discover(root: PathBuf) -> Self {
        let mut env: Vec<(String, String)> =
            PASSED_ON.iter().filter_map(|name| Some(((*name).to_string(), std::env::var(name).ok()?))).collect();
        env.push(("CODEGRAPH_TELEMETRY".into(), "0".into()));
        let launch = find_on_path(PROGRAM).map(|program| Spawn {
            program,
            args: vec!["serve".into(), "--mcp".into(), "--path".into(), root.display().to_string()],
            cwd: root.clone(),
            env,
        });
        Self::new(root, launch)
    }

    fn new(root: PathBuf, launch: Option<Spawn>) -> Self {
        Self { root, launch, link: Mutex::new(Link::default()) }
    }

    fn source() -> SourceId {
        SourceId::new(ID)
    }

    fn indexed(&self) -> bool {
        self.launch.is_some() && self.root.join(INDEX_DIR).is_dir()
    }

    async fn start(launch: &Spawn) -> Result<Up, String> {
        let stdio = Stdio::spawn(launch, REQUEST_TIMEOUT).map_err(|err| err.to_string())?;
        let client = Client::connect(stdio).await.map_err(|err| err.to_string())?;
        let tools = client.tools().await.map_err(|err| err.to_string())?;
        Ok(Up { client, tools })
    }

    /// The connection, started if it is not up; what stopped it from starting is remembered for
    /// the source's status.
    async fn up<'a>(&self, link: &'a mut Link) -> Result<&'a Up, KnowledgeError> {
        let Some(launch) = self.launch.as_ref().filter(|_| self.indexed()) else {
            return Err(KnowledgeError::SourceUnavailable(Self::source()));
        };
        if link.up.is_none() {
            match Self::start(launch).await {
                Ok(up) => link.started(up),
                Err(why) => {
                    link.did_not_start(why.clone());
                    return Err(KnowledgeError::Other(format!("CodeGraph did not start: {why}")));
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
impl Knowledge for CodeGraph {
    async fn sources(&self) -> Vec<SourceInfo> {
        let status = if !self.indexed() {
            SourceStatus::Missing
        } else {
            self.link.lock().await.failed.clone().map_or(SourceStatus::Ready, SourceStatus::Error)
        };
        vec![SourceInfo { id: Self::source(), name: "CodeGraph".into(), status }]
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
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        let mut link = self.link.lock().await;
        let up = self.up(&mut link).await?;
        if !up.tools.iter().any(|offered| offered.name == tool) {
            return Err(KnowledgeError::UnknownTool { source_id: source.clone(), tool: tool.into() });
        }
        match up.client.call(tool, args).await {
            Ok(result) if result.is_error => Err(KnowledgeError::Other(format!("CodeGraph: {}", capped(&result.text)))),
            Ok(result) => Ok(Observation::new(id, Outcome::Text { content: capped(&result.text) })),
            // An answer like any other: the server is still there.
            Err(err @ McpError::Rpc { .. }) => {
                Err(KnowledgeError::Other(format!("CodeGraph: {}", capped(&err.to_string()))))
            }
            Err(err) => {
                link.broke(err.to_string());
                Err(KnowledgeError::Other(format!("CodeGraph: {err}")))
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
        Err(KnowledgeError::Unsupported("CodeGraph is read-only".into()))
    }

    async fn index(&self, source: &SourceId, workspace: &WorkspaceInfo) -> Result<String, KnowledgeError> {
        Self::known(source)?;
        let Some(launch) = &self.launch else {
            return Err(KnowledgeError::Other("the `codegraph` program was not found on PATH".into()));
        };
        let (args, done) = index_command(&workspace.root);
        let indexer = Spawn {
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            cwd: workspace.root.clone(),
            ..launch.clone()
        };
        let could_not = |err: std::io::Error| KnowledgeError::Other(format!("could not run `codegraph`: {err}"));
        // At the limit, and when `index` itself is dropped, the indexer is ended and not only left.
        let ran = tokio::time::timeout(INDEX_TIMEOUT, Tree::spawn(&indexer).map_err(could_not)?.output())
            .await
            .map_err(|_| {
                KnowledgeError::Other(format!("`codegraph {}` took over {} s", args.join(" "), INDEX_TIMEOUT.as_secs()))
            })?
            .map_err(could_not)?;
        if !ran.status.success() {
            let said = String::from_utf8_lossy(&ran.stderr);
            return Err(KnowledgeError::Other(format!("`codegraph {}` failed: {}", args.join(" "), said.trim())));
        }
        *self.link.lock().await = Link::default();
        Ok(done.into())
    }
}

/// What indexes `root` and what to say it did: a first index is built, an existing one brought up
/// to date. `-y` keeps the indexer from asking anything: nothing is there to answer it.
fn index_command(root: &Path) -> (&'static [&'static str], &'static str) {
    if root.join(INDEX_DIR).is_dir() {
        (&["sync"], "brought the index up to date")
    } else {
        (&["init", "-y"], "built the index")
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

/// The first `name` on `PATH` that is a file, trying the extensions Windows runs. A full path is
/// looked at where it is.
pub(crate) fn find_on_path(name: &str) -> Option<PathBuf> {
    let extensions = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
    } else {
        String::new()
    };
    find_in(name, std::env::var_os("PATH").as_deref(), &extensions)
}

/// `name` in the folders of `path`, with each of `extensions` (as `PATHEXT` lists them) or, when
/// there are none to add, as it is.
fn find_in(name: &str, path: Option<&OsStr>, extensions: &str) -> Option<PathBuf> {
    let extensions: Vec<String> =
        extensions.split(';').filter(|extension| !extension.is_empty()).map(str::to_ascii_lowercase).collect();
    // A name that already has one is tried as it is first. Any other is not: npm puts a shell
    // script called `npx` beside `npx.cmd`, and Windows can't run it.
    let has_one = extensions.iter().any(|extension| name.to_ascii_lowercase().ends_with(extension.as_str()));
    let mut names: Vec<String> = extensions.iter().map(|extension| format!("{name}{extension}")).collect();
    if has_one || extensions.is_empty() {
        names.insert(0, name.to_string());
    }
    let folders: Vec<PathBuf> = if Path::new(name).is_absolute() {
        vec![PathBuf::new()]
    } else {
        path.map(|path| std::env::split_paths(path).collect()).unwrap_or_default()
    };
    folders.iter().flat_map(|folder| names.iter().map(|name| folder.join(name))).find(|candidate| candidate.is_file())
}
