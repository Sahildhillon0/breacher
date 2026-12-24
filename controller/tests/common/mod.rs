//! Fakes shared by the plan-mode and checks tests (#2, #7): a scripted brain that keeps every
//! context, a sandbox with files, hashes, scripted commands, jobs and checkpoints, knowledge with
//! a reading and a writing tool, scripted approvals, and an event sink.

#![allow(dead_code)] // Each test binary uses a different part.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use breacher_contracts::{
    AccountRef, Action, ActionId, ActionRecord, ActionRequest, ApprovalPort, Asking, Brain, BrainError, BrainEvent,
    BrainInfo, BrainStream, CheckpointId, Context, Diagnostic, EntryState, Event, EventSink, EvidenceId, EvidenceItem,
    FileChange, Intent, JobId, Knowledge, KnowledgeAction, KnowledgeEntry, KnowledgeError, Message, NetworkAccess,
    NewEvidence, NewSession, Observation, Outcome, Plan, PlanStep, PlanVerdict, Position, Primer, PrimerSection,
    ProviderId, Range, Sandbox, SandboxAction, SandboxActionKind, SandboxCapabilities, SandboxError, SandboxEvent,
    SearchHit, SessionId, SessionInfo, SessionRecord, Severity, SourceId, SourceInfo, SourceStatus, Store, StoreError,
    Timestamp, ToolSpec, Usage, Verdict, WorkspaceDiff, WorkspaceInfo,
};
use breacher_controller::scrub::Scrubber;
use breacher_controller::{Command, Controller, ControllerConfig};
use futures::stream::BoxStream;
use tokio::sync::mpsc;
use tokio::time::{Duration, sleep};

// ---------------------------------------------------------------------------------------------
// Brain
// ---------------------------------------------------------------------------------------------

/// Replays one list of intents per step (then `Done`), with `tokens` of usage each (and `cost`
/// per step, if given), and keeps every context.
#[derive(Default)]
pub struct ScriptedBrain {
    pub steps: Mutex<VecDeque<Vec<Intent>>>,
    pub contexts: Mutex<Vec<Context>>,
    pub tokens: u64,
    pub cost: Option<u64>,
}

impl ScriptedBrain {
    pub fn last(&self) -> Context {
        self.contexts.lock().unwrap().last().cloned().expect("a context")
    }

    /// Every context, as JSON.
    pub fn seen(&self) -> String {
        serde_json::to_string(&*self.contexts.lock().unwrap()).unwrap()
    }
}

#[async_trait]
impl Brain for ScriptedBrain {
    fn describe(&self) -> BrainInfo {
        BrainInfo { provider: ProviderId::new("scripted"), model: "scripted-1".into(), context_window: None }
    }

    async fn think(&self, context: Context) -> Result<BrainStream, BrainError> {
        self.contexts.lock().unwrap().push(context);
        let intents =
            self.steps.lock().unwrap().pop_front().unwrap_or_else(|| vec![Intent::Done { summary: "done".into() }]);
        let mut events: Vec<Result<BrainEvent, BrainError>> =
            intents.into_iter().map(|intent| Ok(BrainEvent::Intent { intent })).collect();
        let usage = Usage { input_tokens: self.tokens, output_tokens: 0, cached_tokens: 0, cost_micro_usd: self.cost };
        events.push(Ok(BrainEvent::Usage { usage }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub fn act(id: &str, action: SandboxAction) -> Intent {
    Intent::Act { request: ActionRequest { id: ActionId::new(id), action: Action::Sandbox { action }, reason: None } }
}

pub fn knowledge(id: &str, tool: &str) -> Intent {
    Intent::Act {
        request: ActionRequest {
            id: ActionId::new(id),
            action: Action::Knowledge {
                action: KnowledgeAction::Call {
                    source: SourceId::new("notes"),
                    tool: tool.into(),
                    args: serde_json::json!({}),
                },
            },
            reason: None,
        },
    }
}

pub fn read(path: &str) -> SandboxAction {
    SandboxAction::ReadFile { path: path.into() }
}

pub fn write(path: &str, content: &str) -> SandboxAction {
    SandboxAction::WriteFile { path: path.into(), content: content.into() }
}

pub fn exec(command: &str) -> SandboxAction {
    SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: None, background: false }
}

pub fn patch_step(id: &str, path: &str, hash: &str) -> PlanStep {
    PlanStep::Patch {
        id: id.into(),
        path: path.into(),
        edits: vec![breacher_contracts::Edit { search: "old".into(), replace: "new".into() }],
        expected_hash: hash.into(),
        expect: None,
    }
}

pub fn exec_step(id: &str, command: &str, expect_failure: bool) -> PlanStep {
    PlanStep::Exec { id: id.into(), command: command.into(), cwd: None, timeout_ms: None, expect: None, expect_failure }
}

pub fn plan(steps: Vec<PlanStep>) -> Intent {
    Intent::Plan { plan: Plan { summary: "the plan".into(), steps } }
}

// ---------------------------------------------------------------------------------------------
// Sandbox
// ---------------------------------------------------------------------------------------------

/// The errors the fake language server finds: one per line holding `ERROR`.
fn errors_in(path: &str, text: &str) -> Vec<Diagnostic> {
    text.lines()
        .enumerate()
        .filter_map(|(line, content)| {
            let at = content.find("ERROR")?;
            let start = Position { line: line as u32 + 1, column: at as u32 + 1 };
            let end = Position { line: start.line, column: start.column + 5 };
            Some(Diagnostic {
                path: path.into(),
                range: Range { start, end },
                severity: Severity::Error,
                message: "mismatched types".into(),
                code: Some("E0308".into()),
            })
        })
        .collect()
}

/// Files with hashes (`h<version>`), scripted commands, background jobs ending after
/// `job_delay`, and checkpoints: each a workspace version, so a diff says whether anything
/// changed since.
pub struct FakeSandbox {
    /// Every action, in order.
    pub ran: Mutex<Vec<SandboxAction>>,
    /// Path → version; the hash is `h<version>`.
    files: Mutex<HashMap<String, u32>>,
    /// Command → exit codes to answer in turn (the last one repeats), and output.
    pub commands: Mutex<HashMap<String, (VecDeque<i32>, String)>>,
    /// Commands that block until the interrupt is sent (for interrupting a plan).
    pub slow: Mutex<Vec<String>>,
    /// Commands stopped at their time limit, with what they had printed (nothing: an error).
    pub late: Mutex<HashMap<String, String>>,
    /// Commands that wait until their gate is opened (`notify_one`), as a real command takes time.
    pub held: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    /// Workspace versions, by checkpoint.
    checkpoints: Mutex<Vec<u32>>,
    /// Runs language servers: `Diagnostics` reports an error for each line holding `ERROR`.
    lsp: bool,
    /// Diagnostics never answer (a server that hangs).
    hang_diagnostics: bool,
    /// The first `Diagnostics` never answers (a server still starting); the rest do.
    hang_first_diagnostics: std::sync::atomic::AtomicBool,
    /// What each written file holds, for the language server.
    texts: Mutex<HashMap<String, String>>,
    /// What a repo map answers; `None` offers no repo map.
    map: Option<String>,
    /// Files changed outside the agent's actions: the workspace version they came at, the path,
    /// and whether the file is new.
    touched: Mutex<Vec<(u32, String, bool)>>,
    version: Mutex<u32>,
    pub job_delay: Duration,
    tx: mpsc::UnboundedSender<SandboxEvent>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<SandboxEvent>>>,
}

impl FakeSandbox {
    pub fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            ran: Mutex::default(),
            files: Mutex::new(HashMap::from([("a.rs".to_string(), 1)])),
            commands: Mutex::default(),
            slow: Mutex::default(),
            late: Mutex::default(),
            held: Mutex::default(),
            checkpoints: Mutex::default(),
            lsp: false,
            hang_diagnostics: false,
            hang_first_diagnostics: std::sync::atomic::AtomicBool::new(false),
            texts: Mutex::default(),
            map: None,
            touched: Mutex::default(),
            version: Mutex::new(0),
            job_delay: Duration::ZERO,
            tx,
            rx: Mutex::new(Some(rx)),
        })
    }

    pub fn with_job_delay(delay: Duration) -> Arc<Self> {
        let sandbox = Self::new();
        let mut sandbox = Arc::try_unwrap(sandbox).ok().unwrap();
        sandbox.job_delay = delay;
        Arc::new(sandbox)
    }

    /// A sandbox whose language server reports an error for each line holding `ERROR`; with
    /// `hang`, it never answers.
    pub fn with_lsp(hang: bool) -> Arc<Self> {
        let mut sandbox = Arc::try_unwrap(Self::new()).ok().unwrap();
        sandbox.lsp = true;
        sandbox.hang_diagnostics = hang;
        Arc::new(sandbox)
    }

    /// A sandbox whose language server is still starting: its first `Diagnostics` never
    /// answers, the ones after it do.
    pub fn with_lsp_hanging_first() -> Arc<Self> {
        let sandbox = Self::with_lsp(false);
        sandbox.hang_first_diagnostics.store(true, std::sync::atomic::Ordering::SeqCst);
        sandbox
    }

    /// A sandbox that answers the repo map with `map`.
    pub fn with_repo_map(map: &str) -> Arc<Self> {
        let mut sandbox = Arc::try_unwrap(Self::new()).ok().unwrap();
        sandbox.map = Some(map.into());
        Arc::new(sandbox)
    }

    /// The workspace changes behind the agent's back (a branch switch, a generator): each path
    /// is changed, or created with `created`.
    pub fn touch(&self, paths: &[String], created: bool) {
        let mut version = self.version.lock().unwrap();
        *version += 1;
        let mut touched = self.touched.lock().unwrap();
        touched.extend(paths.iter().map(|path| (*version, path.clone(), created)));
    }

    /// What the file holds, before the agent touches it.
    pub fn set_text(&self, path: &str, text: &str) {
        self.texts.lock().unwrap().insert(path.into(), text.into());
    }

    /// `command` exits with each of `exits` in turn, printing `output`.
    pub fn script(&self, command: &str, exits: &[i32], output: &str) {
        self.commands.lock().unwrap().insert(command.into(), (exits.iter().copied().collect(), output.into()));
    }

    pub fn ran(&self) -> Vec<SandboxAction> {
        self.ran.lock().unwrap().clone()
    }

    /// The commands run, in order.
    pub fn execs(&self) -> Vec<String> {
        self.ran()
            .into_iter()
            .filter_map(|action| match action {
                SandboxAction::Exec { command, .. } => Some(command),
                _ => None,
            })
            .collect()
    }

    fn changed(&self, path: &str) {
        *self.files.lock().unwrap().entry(path.into()).or_insert(0) += 1;
        *self.version.lock().unwrap() += 1;
    }

    fn hash(&self, path: &str) -> Option<String> {
        self.files.lock().unwrap().get(path).map(|v| format!("h{v}"))
    }
}

#[async_trait]
impl Sandbox for FakeSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities {
            backend: "fake".into(),
            isolated: true,
            network: NetworkAccess::default(),
            jobs: true,
            terminal: false,
            checkpoints: true,
            lsp: self.lsp,
            services: false,
            toolkit: Vec::new(),
            actions: SandboxActionKind::ALL
                .into_iter()
                .filter(|kind| {
                    (self.lsp || !kind.is_lsp())
                        && (self.map.is_some() || *kind != SandboxActionKind::RepoMap)
                        && !kind.needs_proxy()
                })
                .collect(),
        }
    }

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        self.ran.lock().unwrap().push(action.clone());
        let outcome = match action {
            SandboxAction::Diagnostics { paths } if self.lsp => {
                if self.hang_diagnostics || self.hang_first_diagnostics.swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    std::future::pending::<()>().await;
                }
                let texts = self.texts.lock().unwrap();
                let diagnostics = paths
                    .iter()
                    .flat_map(|path| texts.get(path).map(|text| errors_in(path, text)).unwrap_or_default())
                    .collect();
                Outcome::Diagnostics { diagnostics, settled: true }
            }
            SandboxAction::Diagnostics { .. }
            | SandboxAction::Definition { .. }
            | SandboxAction::References { .. }
            | SandboxAction::Hover { .. } => return Err(SandboxError::Unsupported("language servers".into())),
            SandboxAction::Intercepted | SandboxAction::Replay { .. } => {
                return Err(SandboxError::Unsupported("intercepting proxy".into()));
            }
            SandboxAction::RepoMap { .. } => match &self.map {
                Some(map) => Outcome::Text { content: map.clone() },
                None => return Err(SandboxError::Unsupported("a repo map".into())),
            },
            SandboxAction::ReadFile { path } => match self.hash(&path) {
                Some(hash) => Outcome::File { content: "old code".into(), hash },
                None => Outcome::Failed { message: "no such file".into() },
            },
            SandboxAction::WriteFile { path, content } => {
                self.changed(&path);
                self.texts.lock().unwrap().insert(path, content.clone());
                Outcome::Written { bytes: content.len() as u64 }
            }
            SandboxAction::Patch { path, expected_hash, edits } => match self.hash(&path) {
                Some(hash) if hash == expected_hash => {
                    self.changed(&path);
                    if let Some(text) = self.texts.lock().unwrap().get_mut(&path) {
                        for edit in &edits {
                            *text = text.replacen(&edit.search, &edit.replace, 1);
                        }
                    }
                    Outcome::Patched { diff: format!("--- {path}\n-old\n+new"), hash: self.hash(&path).unwrap() }
                }
                Some(hash) => Outcome::Failed { message: format!("the file changed: its hash is now {hash}") },
                None => Outcome::Failed { message: "no such file".into() },
            },
            SandboxAction::Exec { command, background: true, .. } => {
                let job = JobId::new("j1");
                let (tx, delay, ended) = (self.tx.clone(), self.job_delay, job.clone());
                tokio::spawn(async move {
                    sleep(delay).await;
                    let _ = tx.send(SandboxEvent::JobFinished {
                        job: ended,
                        exit_code: Some(0),
                        duration_ms: 1,
                        truncated: false,
                        status: format!("job j1 exited with code 0 (`{command}`)"),
                    });
                });
                Outcome::Started { job }
            }
            SandboxAction::Exec { command, .. } => {
                if self.slow.lock().unwrap().contains(&command) {
                    // Until the controller drops this call (an interrupt).
                    std::future::pending::<()>().await;
                }
                let gate = self.held.lock().unwrap().get(&command).cloned();
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                match self.late.lock().unwrap().get(&command) {
                    Some(printed) if printed.is_empty() => return Err(SandboxError::Timeout),
                    Some(printed) => {
                        return Ok(Observation::timed_out(id, printed.clone(), String::new(), 600_000));
                    }
                    None => {}
                }
                // `touch <path>` changes a file, as a command can.
                if let Some(path) = command.strip_prefix("touch ") {
                    self.changed(path);
                }
                let mut commands = self.commands.lock().unwrap();
                let (exit, output) = match commands.get_mut(&command) {
                    Some((exits, output)) => {
                        let exit = if exits.len() > 1 { exits.pop_front().unwrap() } else { exits[0] };
                        (exit, output.clone())
                    }
                    None => (0, String::new()),
                };
                Outcome::Exec { exit_code: Some(exit), stdout: output, stderr: String::new() }
            }
            SandboxAction::ListDir { .. } => Outcome::Listing { entries: Vec::new() },
            SandboxAction::JobStatus { .. } | SandboxAction::JobOutput { .. } | SandboxAction::JobStop { .. } => {
                Outcome::Text { content: "job j1: done".into() }
            }
        };
        Ok(Observation::new(id, outcome))
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn checkpoint(&self) -> Result<CheckpointId, SandboxError> {
        let mut checkpoints = self.checkpoints.lock().unwrap();
        checkpoints.push(*self.version.lock().unwrap());
        Ok(CheckpointId::new(format!("c{}", checkpoints.len() - 1)))
    }

    async fn restore(&self, _: &CheckpointId) -> Result<WorkspaceDiff, SandboxError> {
        Ok(WorkspaceDiff::default())
    }

    async fn diff(&self, from: &CheckpointId, _to: Option<&CheckpointId>) -> Result<WorkspaceDiff, SandboxError> {
        let n: usize = from.as_str()[1..].parse().unwrap();
        let then = self.checkpoints.lock().unwrap()[n];
        if then == *self.version.lock().unwrap() {
            return Ok(WorkspaceDiff::default());
        }
        let state = EntryState::File { size: 1, mode: 0o644, hash: "x".into() };
        let change = |path: &str, created: bool| FileChange {
            path: path.into(),
            before: (!created).then(|| state.clone()),
            after: Some(state.clone()),
            diff: None,
        };
        let mut changes = vec![change("a.rs", false)];
        let touched = self.touched.lock().unwrap();
        changes.extend(touched.iter().filter(|(at, ..)| *at > then).map(|(_, path, created)| change(path, *created)));
        Ok(WorkspaceDiff { changes, not_covered: Vec::new() })
    }

    fn subscribe(&self) -> BoxStream<'static, SandboxEvent> {
        match self.rx.lock().unwrap().take() {
            Some(rx) => Box::pin(futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|e| (e, rx)) })),
            None => Box::pin(futures::stream::empty()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Store, knowledge
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct MemoryStore {
    pub sessions: Mutex<Vec<SessionRecord>>,
    pub usage: Mutex<Vec<(breacher_contracts::SessionId, breacher_contracts::UsageRecord)>>,
    pub evidence: Mutex<Vec<EvidenceItem>>,
}

impl MemoryStore {
    pub fn record(&self) -> SessionRecord {
        self.sessions.lock().unwrap()[0].clone()
    }

    /// The evidence recorded so far, in order.
    pub fn evidence(&self) -> Vec<EvidenceItem> {
        self.evidence.lock().unwrap().clone()
    }
}

#[async_trait]
impl Store for MemoryStore {
    async fn create_session(&self, new: NewSession) -> Result<SessionInfo, StoreError> {
        let mut sessions = self.sessions.lock().unwrap();
        let info = SessionInfo {
            id: SessionId::new(format!("s{}", sessions.len() + 1)),
            workspace: new.workspace,
            account: new.account,
            started_at: new.started_at,
            first_message: None,
            engagement: new.engagement,
        };
        sessions.push(SessionRecord { info: info.clone(), messages: Vec::new(), actions: Vec::new() });
        Ok(info)
    }

    async fn load_session(&self, id: &SessionId) -> Result<SessionRecord, StoreError> {
        let sessions = self.sessions.lock().unwrap();
        sessions.iter().find(|s| &s.info.id == id).cloned().ok_or_else(|| StoreError::NotFound(id.clone()))
    }

    async fn append_message(&self, id: &SessionId, message: Message) -> Result<(), StoreError> {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.iter_mut().find(|s| &s.info.id == id) {
            session.messages.push(message);
        }
        Ok(())
    }

    async fn append_action(&self, id: &SessionId, record: ActionRecord) -> Result<(), StoreError> {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.iter_mut().find(|s| &s.info.id == id) {
            session.actions.push(record);
        }
        Ok(())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, StoreError> {
        Ok(self.sessions.lock().unwrap().iter().map(|s| s.info.clone()).collect())
    }

    async fn search(&self, _query: &str) -> Result<Vec<SearchHit>, StoreError> {
        Ok(Vec::new())
    }

    async fn record_usage(
        &self,
        id: &breacher_contracts::SessionId,
        record: breacher_contracts::UsageRecord,
    ) -> Result<(), StoreError> {
        if !self.sessions.lock().unwrap().iter().any(|s| &s.info.id == id) {
            return Err(StoreError::NotFound(id.clone()));
        }
        self.usage.lock().unwrap().push((id.clone(), record));
        Ok(())
    }

    async fn usage_by_account(&self) -> Result<Vec<breacher_contracts::AccountUsage>, StoreError> {
        let mut rows: Vec<breacher_contracts::AccountUsage> = Vec::new();
        for (_, record) in self.usage.lock().unwrap().iter() {
            let i = match rows.iter().position(|r| r.account == record.account) {
                Some(i) => i,
                None => {
                    rows.push(breacher_contracts::AccountUsage::new(record.account.clone()));
                    rows.len() - 1
                }
            };
            rows[i].add(record.usage.as_ref());
        }
        Ok(rows)
    }

    async fn usage_of_session(
        &self,
        id: &breacher_contracts::SessionId,
    ) -> Result<Vec<breacher_contracts::AccountUsage>, StoreError> {
        let usage = self.usage.lock().unwrap();
        Ok(breacher_contracts::AccountUsage::per_account(
            usage.iter().filter(|(session, _)| session == id).map(|(_, record)| record),
        ))
    }

    async fn append_evidence(&self, new: NewEvidence) -> Result<EvidenceItem, StoreError> {
        let mut evidence = self.evidence.lock().unwrap();
        let item = EvidenceItem {
            id: EvidenceId::new(format!("e{}", evidence.len() + 1)),
            engagement: new.engagement,
            kind: new.kind,
            at: Timestamp(0),
        };
        evidence.push(item.clone());
        Ok(item)
    }

    async fn load_evidence(
        &self,
        engagement: &breacher_contracts::EngagementId,
    ) -> Result<Vec<EvidenceItem>, StoreError> {
        Ok(self.evidence.lock().unwrap().iter().filter(|e| &e.engagement == engagement).cloned().collect())
    }
}

/// `notes`: `search` reads, `write` changes things.
pub struct Notes {
    pub calls: Mutex<Vec<String>>,
    /// The arguments of each call, as the source got them.
    pub args: Mutex<Vec<serde_json::Value>>,
}

pub fn spec(name: &str, mutating: bool) -> ToolSpec {
    ToolSpec {
        source: SourceId::new("notes"),
        name: name.into(),
        description: name.into(),
        input_schema: serde_json::json!({ "type": "object" }),
        mutating,
    }
}

#[async_trait]
impl Knowledge for Notes {
    async fn sources(&self) -> Vec<SourceInfo> {
        vec![SourceInfo { id: SourceId::new("notes"), name: "Notes".into(), status: SourceStatus::Ready }]
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        vec![spec("search", false), spec("write", true)]
    }

    async fn primer(&self, _workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        Ok(Primer {
            sections: vec![PrimerSection {
                source: SourceId::new("notes"),
                title: "Recent notes".into(),
                body: "the note".into(),
            }],
        })
    }

    async fn call(
        &self,
        id: ActionId,
        _source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        self.calls.lock().unwrap().push(tool.into());
        self.args.lock().unwrap().push(args);
        Ok(Observation::new(id, Outcome::Text { content: "notes".into() }))
    }

    async fn record(&self, id: ActionId, _: &SourceId, _: KnowledgeEntry) -> Result<Observation, KnowledgeError> {
        Ok(Observation::new(id, Outcome::Recorded { location: None }))
    }
}

// ---------------------------------------------------------------------------------------------
// Approvals, events
// ---------------------------------------------------------------------------------------------

/// How the fake user answers one plan.
pub type Answer = Box<dyn Fn(&Plan) -> PlanVerdict + Send>;

/// Answers as Auto would (allow) unless asked with `Asking::Always`, which `always` answers;
/// answers plans from `plans` (approve as proposed when it runs out). Keeps what it was asked.
pub struct Approvals {
    pub asked: Mutex<Vec<(String, Asking)>>,
    pub plans: Mutex<VecDeque<Answer>>,
    pub plans_asked: Mutex<Vec<Plan>>,
    pub always: Verdict,
}

impl Default for Approvals {
    fn default() -> Self {
        Self {
            asked: Mutex::default(),
            plans: Mutex::default(),
            plans_asked: Mutex::default(),
            always: Verdict::Deny("the user said no".into()),
        }
    }
}

impl Approvals {
    pub fn then(&self, answer: impl Fn(&Plan) -> PlanVerdict + Send + 'static) {
        self.plans.lock().unwrap().push_back(Box::new(answer));
    }
}

#[async_trait]
impl ApprovalPort for Approvals {
    async fn ask(&self, _request: &ActionRequest, reason: &str, asking: Asking) -> Verdict {
        self.asked.lock().unwrap().push((reason.to_string(), asking));
        match asking {
            Asking::ByMode => Verdict::Allow,
            Asking::Always => self.always.clone(),
        }
    }

    async fn ask_plan(&self, plan: &Plan) -> PlanVerdict {
        self.plans_asked.lock().unwrap().push(plan.clone());
        match self.plans.lock().unwrap().pop_front() {
            Some(answer) => answer(plan),
            None => PlanVerdict::Approved(plan.clone()),
        }
    }
}

#[derive(Default)]
pub struct Sink {
    pub events: Mutex<Vec<Event>>,
}

impl EventSink for Sink {
    fn emit(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

impl Sink {
    pub fn all(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    pub fn count(&self, f: impl Fn(&Event) -> bool) -> usize {
        self.all().iter().filter(|e| f(e)).count()
    }

    pub async fn wait(&self, what: &str, f: impl Fn(&[Event]) -> bool) {
        for _ in 0..600 {
            if f(&self.all()) {
                return;
            }
            sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}: {:#?}", self.all());
    }

    pub async fn wait_turns(&self, n: usize) {
        self.wait(&format!("{n} turns"), |events| {
            events.iter().filter(|e| matches!(e, Event::TurnDone { .. })).count() >= n
        })
        .await;
    }

    /// Each observation, in order.
    pub fn finished(&self) -> Vec<Observation> {
        self.all()
            .into_iter()
            .filter_map(|e| match e {
                Event::ActionFinished { observation, .. } => Some(observation),
                _ => None,
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------------------------

pub struct Rig {
    pub brain: Arc<ScriptedBrain>,
    pub sandbox: Arc<FakeSandbox>,
    pub notes: Arc<Notes>,
    pub approvals: Arc<Approvals>,
    pub sink: Arc<Sink>,
    pub store: Arc<MemoryStore>,
    pub tx: mpsc::Sender<Command>,
}

pub struct Setup {
    pub steps: Vec<Vec<Intent>>,
    pub sandbox: Arc<FakeSandbox>,
    pub approvals: Approvals,
    pub tokens: u64,
    /// What the provider says each step cost, if anything.
    pub cost: Option<u64>,
    pub configure: Box<dyn FnOnce(&mut ControllerConfig)>,
    pub mode: Option<breacher_contracts::ApprovalMode>,
    /// The store to use (a fresh one when `None`), and a session in it to resume rather than
    /// start one.
    pub store: Option<Arc<MemoryStore>>,
    pub resume: Option<breacher_contracts::SessionId>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            steps: Vec::new(),
            sandbox: FakeSandbox::new(),
            approvals: Approvals::default(),
            tokens: 0,
            cost: None,
            configure: Box::new(|_| {}),
            mode: None,
            store: None,
            resume: None,
        }
    }
}

impl Rig {
    pub async fn start(setup: Setup) -> Self {
        let brain = Arc::new(ScriptedBrain {
            steps: Mutex::new(setup.steps.into()),
            contexts: Mutex::default(),
            tokens: setup.tokens,
            cost: setup.cost,
        });
        let notes = Arc::new(Notes { calls: Mutex::default(), args: Mutex::default() });
        let approvals = Arc::new(setup.approvals);
        let sink = Arc::new(Sink::default());
        let store = setup.store.unwrap_or_default();
        let mut config = ControllerConfig::new(
            WorkspaceInfo { name: "demo".into(), root: "/home/u/proj".into() },
            AccountRef::new("scripted", "default"),
            "Be brief.",
            Arc::new(Scrubber::with_key([5; 32])),
        );
        config.clock = || Timestamp(0);
        config.wake_delay = Duration::from_millis(10);
        (setup.configure)(&mut config);
        let mut controller = Controller::new(
            brain.clone(),
            setup.sandbox.clone(),
            store.clone(),
            notes.clone(),
            approvals.clone(),
            sink.clone(),
            config,
        );
        match &setup.resume {
            Some(id) => drop(controller.resume_session(id).await.unwrap()),
            None => drop(controller.start_session().await.unwrap()),
        }
        let (tx, rx) = mpsc::channel(16);
        if let Some(mode) = setup.mode {
            tx.send(Command::Mode(mode)).await.unwrap();
        }
        tokio::spawn(async move { controller.run(rx).await });
        Self { brain, sandbox: setup.sandbox, notes, approvals, sink, store, tx }
    }

    pub async fn say(&self, text: &str) {
        self.tx.send(Command::UserMessage(text.into())).await.unwrap();
    }

    /// Sends `text` and waits for the turns it starts (the user's, and fix turns after it) to
    /// come to `turns` in all.
    pub async fn turn(&self, text: &str, turns: usize) {
        self.say(text).await;
        self.sink.wait_turns(turns).await;
    }
}
