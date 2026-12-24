//! Tests for the agent loop in `breacher-controller`.
//!
//! The controller may depend only on `breacher-contracts`, so the fakes it is driven with live here.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use breacher_contracts::{
    AccountRef, Action, ActionId, ActionRecord, ActionRequest, ApprovalMode, ApprovalPort, ApprovedBy, Brain,
    BrainError, BrainEvent, BrainInfo, BrainStream, Content, Context, Decision, EngagementId, Event, EventSink, Intent,
    Knowledge, KnowledgeAction, KnowledgeEntry, KnowledgeError, Message, NetRequest, NetResult, NetworkAccess,
    NetworkPolicy, NewSession, Observation, Outcome, Primer, PrimerSection, ProviderId, Role, Sandbox, SandboxAction,
    SandboxActionKind, SandboxCapabilities, SandboxError, SearchHit, SessionId, SessionInfo, SessionRecord, SourceId,
    SourceInfo, SourceStatus, Store, StoreError, Timestamp, ToolSpec, TurnId, Usage, Verdict, WorkerError, WorkerLease,
    WorkerPlace, WorkerWork, Workers, WorkspaceInfo,
};
use breacher_controller::scrub::Scrubber;
use breacher_controller::{Command, Controller, ControllerConfig};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{Duration, sleep};

/// The step budget the loop tests give a turn, as `AGENTS.md`'s `[budgets]` would: the
/// controller has none of its own (Stage 14).
const MAX_STEPS: u32 = 8;

// ---------------------------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------------------------

/// One scripted think step: the events it yields, then optionally blocks forever.
struct Step {
    events: Vec<Result<BrainEvent, BrainError>>,
    hang: bool,
}

fn step(events: Vec<Result<BrainEvent, BrainError>>) -> Step {
    Step { events, hang: false }
}

fn intent(intent: Intent) -> Result<BrainEvent, BrainError> {
    Ok(BrainEvent::Intent { intent })
}

/// The agent calling one of `notes`' tools.
fn knowledge(id: &str, tool: &str) -> Intent {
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

/// Replays scripted steps and remembers every context it was given.
#[derive(Default)]
struct ScriptedBrain {
    steps: Mutex<VecDeque<Step>>,
    contexts: Mutex<Vec<Context>>,
    /// Who it says it is: `scripted-1` of `scripted` unless set.
    info: Option<BrainInfo>,
}

impl ScriptedBrain {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self { steps: Mutex::new(steps.into()), contexts: Mutex::default(), info: None })
    }

    /// A brain of another provider and model.
    fn other(provider: &str, model: &str, steps: Vec<Step>) -> Arc<Self> {
        let info = BrainInfo { provider: ProviderId::new(provider), model: model.into(), context_window: None };
        Arc::new(Self { steps: Mutex::new(steps.into()), contexts: Mutex::default(), info: Some(info) })
    }

    fn contexts(&self) -> Vec<Context> {
        self.contexts.lock().unwrap().clone()
    }
}

#[async_trait]
impl Brain for ScriptedBrain {
    fn describe(&self) -> BrainInfo {
        self.info.clone().unwrap_or_else(|| BrainInfo {
            provider: ProviderId::new("scripted"),
            model: "scripted-1".into(),
            context_window: None,
        })
    }

    async fn think(&self, context: Context) -> Result<BrainStream, BrainError> {
        self.contexts.lock().unwrap().push(context);
        let step =
            self.steps.lock().unwrap().pop_front().ok_or_else(|| BrainError::Other("script exhausted".into()))?;
        let events = futures::stream::iter(step.events);
        if step.hang {
            Ok(Box::pin(futures::StreamExt::chain(events, futures::stream::pending())))
        } else {
            Ok(Box::pin(events))
        }
    }
}

/// Echoes exec commands back as stdout.
struct EchoSandbox;

#[async_trait]
impl Sandbox for EchoSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities {
            backend: "fake".into(),
            isolated: false,
            network: NetworkAccess::default(),
            jobs: false,
            terminal: false,
            checkpoints: false,
            lsp: false,
            services: false,
            toolkit: Vec::new(),
            actions: SandboxActionKind::ALL
                .into_iter()
                .filter(|kind| !kind.is_lsp() && *kind != SandboxActionKind::RepoMap)
                .collect(),
        }
    }

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        match action {
            SandboxAction::Exec { command, .. } => {
                Ok(Observation::new(id, Outcome::Exec { exit_code: Some(0), stdout: command, stderr: String::new() }))
            }
            other => Err(SandboxError::Unsupported(format!("{:?}", other.kind()))),
        }
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }
}

/// Hands out one worker place per spawn over `sandbox`, and keeps how many it made; `fail`
/// stands for a place that can't be made (a full disk, a workspace that isn't a git repository).
struct WorkerPlaces {
    sandbox: Arc<dyn Sandbox>,
    made: Mutex<usize>,
    fail: bool,
}

impl WorkerPlaces {
    fn new(sandbox: Arc<dyn Sandbox>) -> Arc<Self> {
        Arc::new(Self { sandbox, made: Mutex::default(), fail: false })
    }

    fn failing() -> Arc<Self> {
        Arc::new(Self { sandbox: Arc::new(EchoSandbox), made: Mutex::default(), fail: true })
    }

    fn made(&self) -> usize {
        *self.made.lock().unwrap()
    }
}

impl std::fmt::Debug for WorkerPlaces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerPlaces").field("made", &self.made).field("fail", &self.fail).finish_non_exhaustive()
    }
}

#[async_trait]
impl Workers for WorkerPlaces {
    async fn worker(&self) -> Result<WorkerPlace, WorkerError> {
        *self.made.lock().unwrap() += 1;
        if self.fail {
            return Err(WorkerError("the disk is full".into()));
        }
        Ok(WorkerPlace {
            sandbox: self.sandbox.clone(),
            workspace: WorkspaceInfo { name: "worker".into(), root: std::env::temp_dir().join("breacher-worker-test") },
            lease: None,
        })
    }
}

/// Allows only crates.io, and every command makes one blocked request to example.com.
struct AllowlistSandbox;

fn blocked_request() -> NetRequest {
    NetRequest {
        time: Timestamp(0),
        job: None,
        host: "example.com".into(),
        port: 443,
        method: None,
        url: None,
        bytes_up: 0,
        bytes_down: 0,
        duration_ms: 0,
        result: NetResult::Blocked {
            reason: "host example.com isn't allowed in this session; ask the user to allow it".into(),
        },
    }
}

#[async_trait]
impl Sandbox for AllowlistSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        let crates = breacher_contracts::DomainRule::parse("crates.io").unwrap();
        SandboxCapabilities {
            network: NetworkAccess::Controlled(NetworkPolicy::Allow(vec![crates])),
            ..EchoSandbox.capabilities()
        }
    }

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        let mut observation = EchoSandbox.execute(id, action).await?;
        observation.network.push(blocked_request());
        Ok(observation)
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }
}

/// Never finishes an action.
struct HangingSandbox;

#[async_trait]
impl Sandbox for HangingSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        EchoSandbox.capabilities()
    }

    async fn execute(&self, _id: ActionId, _action: SandboxAction) -> Result<Observation, SandboxError> {
        std::future::pending().await
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }
}

/// Fails every action with an infrastructure error.
struct FailingSandbox;

const UNAVAILABLE: &str = "sandbox unavailable: it stopped";

fn unavailable() -> SandboxError {
    SandboxError::Unavailable("it stopped".into())
}

#[async_trait]
impl Sandbox for FailingSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        EchoSandbox.capabilities()
    }

    async fn execute(&self, _id: ActionId, _action: SandboxAction) -> Result<Observation, SandboxError> {
        Err(unavailable())
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Err(unavailable())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Err(unavailable())
    }
}

/// Every command runs past its time limit without printing anything.
struct SlowSandbox;

#[async_trait]
impl Sandbox for SlowSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities { jobs: true, ..EchoSandbox.capabilities() }
    }

    async fn execute(&self, _id: ActionId, _action: SandboxAction) -> Result<Observation, SandboxError> {
        Err(SandboxError::Timeout)
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }
}

/// An in-memory store.
#[derive(Default)]
struct MemoryStore {
    sessions: Mutex<Vec<SessionRecord>>,
    usage: Mutex<Vec<(breacher_contracts::SessionId, breacher_contracts::UsageRecord)>>,
    /// Makes `append_action` slow, like a real database.
    action_delay: Option<Duration>,
}

impl MemoryStore {
    fn slow_actions(delay: Duration) -> Arc<Self> {
        Arc::new(Self { action_delay: Some(delay), ..Self::default() })
    }

    fn record(&self, id: &str) -> SessionRecord {
        self.sessions.lock().unwrap().iter().find(|s| s.info.id.as_str() == id).cloned().expect("session")
    }

    fn with<T>(&self, id: &SessionId, f: impl FnOnce(&mut SessionRecord) -> T) -> Result<T, StoreError> {
        let mut sessions = self.sessions.lock().unwrap();
        let session = sessions.iter_mut().find(|s| &s.info.id == id).ok_or_else(|| StoreError::NotFound(id.clone()))?;
        Ok(f(session))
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
        self.with(id, |s| s.clone())
    }

    async fn append_message(&self, id: &SessionId, message: Message) -> Result<(), StoreError> {
        self.with(id, |s| {
            if let (None, Role::User, Content::Text { text }) = (&s.info.first_message, message.role, &message.content)
            {
                s.info.first_message = Some(text.clone());
            }
            s.messages.push(message)
        })
    }

    async fn append_action(&self, id: &SessionId, record: ActionRecord) -> Result<(), StoreError> {
        if let Some(delay) = self.action_delay {
            sleep(delay).await;
        }
        self.with(id, |s| s.actions.push(record))
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, StoreError> {
        Ok(self.sessions.lock().unwrap().iter().rev().map(|s| s.info.clone()).collect())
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
}

/// `notes` is ready with a `search` tool, `vault` is missing.
struct FakeKnowledge;

#[async_trait]
impl Knowledge for FakeKnowledge {
    async fn sources(&self) -> Vec<SourceInfo> {
        vec![
            SourceInfo { id: SourceId::new("notes"), name: "Notes".into(), status: SourceStatus::Ready },
            SourceInfo { id: SourceId::new("vault"), name: "Vault".into(), status: SourceStatus::Missing },
        ]
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            source: SourceId::new("notes"),
            name: "search".into(),
            description: "Search notes.".into(),
            input_schema: serde_json::json!({ "type": "object" }),
            mutating: false,
        }]
    }

    async fn primer(&self, _workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        Ok(Primer {
            sections: vec![PrimerSection {
                source: SourceId::new("notes"),
                title: "Recent memory".into(),
                body: "primer body".into(),
            }],
        })
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        _args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        if source.as_str() != "notes" {
            return Err(KnowledgeError::SourceUnavailable(source.clone()));
        }
        Ok(Observation::new(id, Outcome::Text { content: format!("{tool} result") }))
    }

    async fn record(
        &self,
        id: ActionId,
        _source: &SourceId,
        _entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        Ok(Observation::new(id, Outcome::Recorded { location: None }))
    }

    async fn index(&self, source: &SourceId, _workspace: &WorkspaceInfo) -> Result<String, KnowledgeError> {
        match source.as_str() {
            "notes" => Ok("3 files indexed".into()),
            "vault" => Err(KnowledgeError::Unsupported("vault keeps no index".into())),
            _ => Err(KnowledgeError::SourceUnavailable(source.clone())),
        }
    }
}

/// `notes` with a `write` tool that may change things, for the approval rule (D-145).
struct ChangingKnowledge;

#[async_trait]
impl Knowledge for ChangingKnowledge {
    async fn sources(&self) -> Vec<SourceInfo> {
        FakeKnowledge.sources().await
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        let mut tools = FakeKnowledge.tools().await;
        tools.push(ToolSpec {
            source: SourceId::new("notes"),
            name: "write".into(),
            description: "Write a note.".into(),
            input_schema: serde_json::json!({ "type": "object" }),
            mutating: true,
        });
        tools
    }

    async fn primer(&self, workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        FakeKnowledge.primer(workspace).await
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        FakeKnowledge.call(id, source, tool, args).await
    }

    async fn record(
        &self,
        id: ActionId,
        source: &SourceId,
        entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        FakeKnowledge.record(id, source, entry).await
    }
}

/// Answers from a queue of verdicts (allowing once it runs dry), or never answers.
#[derive(Default)]
struct ScriptedApprovals {
    decisions: Mutex<VecDeque<Verdict>>,
    hang: bool,
    asked: Mutex<Vec<String>>,
    /// When set, each answer waits for a [`ScriptedApprovals::release`].
    gate: Option<tokio::sync::Semaphore>,
    /// Who it says answered, if it says.
    by: Option<ApprovedBy>,
}

impl ScriptedApprovals {
    fn answering(decisions: Vec<Verdict>) -> Arc<Self> {
        Arc::new(Self { decisions: Mutex::new(decisions.into()), ..Self::default() })
    }

    fn allowing() -> Arc<Self> {
        Self::answering(Vec::new())
    }

    fn hanging() -> Arc<Self> {
        Arc::new(Self { hang: true, ..Self::default() })
    }

    fn holding() -> Arc<Self> {
        Arc::new(Self { gate: Some(tokio::sync::Semaphore::new(0)), ..Self::default() })
    }

    /// Lets one held prompt be answered with `verdict`.
    fn release(&self, verdict: Verdict) {
        self.decisions.lock().unwrap().push_back(verdict);
        if let Some(gate) = &self.gate {
            gate.add_permits(1);
        }
    }

    /// Waits until `n` prompts have been asked.
    async fn wait_asked(&self, n: usize) {
        while self.asked.lock().unwrap().len() < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[async_trait]
impl ApprovalPort for ScriptedApprovals {
    async fn ask(&self, _request: &ActionRequest, reason: &str, _asking: breacher_contracts::Asking) -> Verdict {
        self.asked.lock().unwrap().push(reason.to_string());
        if self.hang {
            Notify::new().notified().await;
        }
        if let Some(gate) = &self.gate {
            if let Ok(permit) = gate.acquire().await {
                permit.forget();
            }
        }
        self.decisions.lock().unwrap().pop_front().unwrap_or(Verdict::Allow)
    }

    async fn decide(&self, request: &ActionRequest, reason: &str, asking: breacher_contracts::Asking) -> Decision {
        Decision { verdict: self.ask(request, reason, asking).await, by: self.by.clone() }
    }

    async fn ask_plan(&self, plan: &breacher_contracts::Plan) -> breacher_contracts::PlanVerdict {
        self.asked.lock().unwrap().push("plan".to_string());
        breacher_contracts::PlanVerdict::Approved(plan.clone())
    }
}

/// Collects every event.
#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<Event>>,
}

impl EventSink for RecordingSink {
    fn emit(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

impl RecordingSink {
    fn all(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    fn count(&self, predicate: impl Fn(&Event) -> bool) -> usize {
        self.events.lock().unwrap().iter().filter(|e| predicate(e)).count()
    }

    /// Waits until `predicate` matches `n` events.
    async fn wait(&self, n: usize, predicate: impl Fn(&Event) -> bool) {
        for _ in 0..400 {
            if self.count(&predicate) >= n {
                return;
            }
            sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for events; got {:#?}", self.all());
    }
}

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

fn turn_done(event: &Event) -> bool {
    matches!(event, Event::TurnDone { .. })
}

struct Rig {
    brain: Arc<ScriptedBrain>,
    approvals: Arc<ScriptedApprovals>,
    store: Arc<MemoryStore>,
    sink: Arc<RecordingSink>,
    tx: mpsc::Sender<Command>,
    task: JoinHandle<()>,
}

impl Rig {
    async fn start(
        brain: Arc<ScriptedBrain>,
        approvals: Arc<ScriptedApprovals>,
        sandbox: Arc<dyn Sandbox>,
        max_steps: u32,
    ) -> Self {
        Self::start_with_store(brain, approvals, sandbox, max_steps, Arc::new(MemoryStore::default())).await
    }

    async fn start_with_store(
        brain: Arc<ScriptedBrain>,
        approvals: Arc<ScriptedApprovals>,
        sandbox: Arc<dyn Sandbox>,
        max_steps: u32,
        store: Arc<MemoryStore>,
    ) -> Self {
        Self::launch(brain, approvals, sandbox, max_steps, store, None).await
    }

    /// Resumes the stored session `id` with the scripted account.
    async fn resume(
        brain: Arc<ScriptedBrain>,
        approvals: Arc<ScriptedApprovals>,
        store: Arc<MemoryStore>,
        id: &str,
    ) -> Self {
        Self::launch(brain, approvals, Arc::new(EchoSandbox), MAX_STEPS, store, Some(SessionId::new(id))).await
    }

    async fn launch(
        brain: Arc<ScriptedBrain>,
        approvals: Arc<ScriptedApprovals>,
        sandbox: Arc<dyn Sandbox>,
        max_steps: u32,
        store: Arc<MemoryStore>,
        resume: Option<SessionId>,
    ) -> Self {
        Self::launch_with(brain, approvals, sandbox, max_steps, store, resume, Arc::new(FakeKnowledge), None).await
    }

    /// A rig whose knowledge is `knowledge`, not the default fake.
    async fn start_with_knowledge(
        brain: Arc<ScriptedBrain>,
        approvals: Arc<ScriptedApprovals>,
        knowledge: Arc<dyn Knowledge>,
    ) -> Self {
        Self::launch_with(
            brain,
            approvals,
            Arc::new(EchoSandbox),
            MAX_STEPS,
            Arc::new(MemoryStore::default()),
            None,
            knowledge,
            None,
        )
        .await
    }

    /// A rig that can give subagents places.
    async fn start_with_workers(
        brain: Arc<ScriptedBrain>,
        approvals: Arc<ScriptedApprovals>,
        sandbox: Arc<dyn Sandbox>,
        workers: Arc<dyn Workers>,
    ) -> Self {
        Self::start_with_workers_knowing(brain, approvals, sandbox, workers, Arc::new(FakeKnowledge)).await
    }

    /// The same, whose knowledge is `knowledge`.
    async fn start_with_workers_knowing(
        brain: Arc<ScriptedBrain>,
        approvals: Arc<ScriptedApprovals>,
        sandbox: Arc<dyn Sandbox>,
        workers: Arc<dyn Workers>,
        knowledge: Arc<dyn Knowledge>,
    ) -> Self {
        let store = Arc::new(MemoryStore::default());
        Self::launch_with(brain, approvals, sandbox, MAX_STEPS, store, None, knowledge, Some(workers)).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn launch_with(
        brain: Arc<ScriptedBrain>,
        approvals: Arc<ScriptedApprovals>,
        sandbox: Arc<dyn Sandbox>,
        max_steps: u32,
        store: Arc<MemoryStore>,
        resume: Option<SessionId>,
        knowledge: Arc<dyn Knowledge>,
        workers: Option<Arc<dyn Workers>>,
    ) -> Self {
        let sink = Arc::new(RecordingSink::default());
        let mut config = ControllerConfig::new(
            WorkspaceInfo { name: "demo".into(), root: std::env::temp_dir().join("breacher-controller-test") },
            AccountRef::new("scripted", "default"),
            "Reply briefly.",
            Arc::new(Scrubber::with_key([7; 32])),
        );
        config.max_steps = Some(max_steps);
        config.workers = workers;
        config.clock = || Timestamp(0);
        let mut controller =
            Controller::new(brain.clone(), sandbox, store.clone(), knowledge, approvals.clone(), sink.clone(), config);
        let info = match &resume {
            None => controller.start_session().await.expect("start session"),
            Some(id) => controller.resume_session(id).await.expect("resume session"),
        };
        assert_eq!(info.id.as_str(), resume.as_ref().map_or("s1", SessionId::as_str));
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(async move { controller.run(rx).await });
        Self { brain, approvals, store, sink, tx, task }
    }

    async fn say(&self, text: &str) {
        self.tx.send(Command::UserMessage(text.into())).await.expect("send message");
    }

    /// Sends one message and returns the events of that turn (from `TurnStarted` to `TurnDone`).
    async fn turn(&self, text: &str) -> Vec<Event> {
        let done = self.sink.count(turn_done);
        self.say(text).await;
        self.sink.wait(done + 1, turn_done).await;
        let events = self.sink.all();
        let start = events.iter().rposition(|e| matches!(e, Event::TurnStarted { .. })).expect("turn started");
        events[start..].to_vec()
    }
}

fn t0() -> TurnId {
    TurnId::new("turn-0")
}

fn exec_request(id: &str, command: &str) -> ActionRequest {
    ActionRequest {
        id: ActionId::new(id),
        action: Action::Sandbox {
            action: SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: None, background: false },
        },
        reason: Some("run it".into()),
    }
}

fn search_request(id: &str) -> ActionRequest {
    ActionRequest {
        id: ActionId::new(id),
        action: Action::Knowledge {
            action: KnowledgeAction::Call {
                source: SourceId::new("notes"),
                tool: "search".into(),
                args: serde_json::json!({ "query": "hello" }),
            },
        },
        reason: Some("look it up".into()),
    }
}

fn record_request(id: &str) -> ActionRequest {
    ActionRequest {
        id: ActionId::new(id),
        action: Action::Knowledge {
            action: KnowledgeAction::Record {
                source: SourceId::new("notes"),
                entry: KnowledgeEntry { title: "a note".into(), body: "worth keeping".into(), tags: Vec::new() },
            },
        },
        reason: Some("keep it".into()),
    }
}

fn spawn_request(id: &str, task: &str) -> ActionRequest {
    ActionRequest {
        id: ActionId::new(id),
        action: Action::Subagent { task: task.into() },
        reason: Some("split the work".into()),
    }
}

/// The observations of one turn's `ActionFinished` events, in order.
fn finished(events: &[Event]) -> Vec<Observation> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::ActionFinished { observation, .. } => Some(observation.clone()),
            _ => None,
        })
        .collect()
}

fn exec_observation(id: &str, stdout: &str) -> Observation {
    Observation::new(
        ActionId::new(id),
        Outcome::Exec { exit_code: Some(0), stdout: stdout.into(), stderr: String::new() },
    )
}

fn text(role: Role, text: &str) -> Message {
    Message::text(role, text, Timestamp(0))
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn session_start_reports_brain_sandbox_and_sources() {
    let rig = Rig::start(ScriptedBrain::new(Vec::new()), ScriptedApprovals::allowing(), Arc::new(EchoSandbox), 8).await;
    assert_eq!(
        rig.sink.all(),
        vec![
            Event::SessionStarted {
                session: SessionId::new("s1"),
                account: AccountRef::new("scripted", "default"),
                brain: BrainInfo {
                    provider: ProviderId::new("scripted"),
                    model: "scripted-1".into(),
                    context_window: None
                },
            },
            Event::SandboxStatus { capabilities: EchoSandbox.capabilities() },
            Event::SourceStatus {
                source: SourceInfo { id: SourceId::new("notes"), name: "Notes".into(), status: SourceStatus::Ready }
            },
            Event::SourceStatus {
                source: SourceInfo { id: SourceId::new("vault"), name: "Vault".into(), status: SourceStatus::Missing }
            },
        ]
    );
}

#[tokio::test]
async fn happy_path_asks_runs_and_finishes() {
    let brain = ScriptedBrain::new(vec![
        step(vec![
            intent(Intent::Act { request: exec_request("act-1", "echo hi") }),
            Ok(BrainEvent::Usage { usage: Usage::default() }),
        ]),
        step(vec![
            Ok(BrainEvent::ReasoningDelta { text: "weighing it".into() }),
            Ok(BrainEvent::TextDelta { text: "The command finished.".into() }),
            intent(Intent::Say { text: "The command finished.".into() }),
            intent(Intent::Done { summary: "ran the command".into() }),
            Ok(BrainEvent::Usage { usage: Usage::default() }),
        ]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("hello").await;

    assert_eq!(
        events,
        vec![
            Event::TurnStarted { turn: t0() },
            Event::Message { turn: t0(), message: text(Role::User, "hello") },
            Event::ActionProposed { turn: t0(), request: exec_request("act-1", "echo hi") },
            Event::Usage { account: AccountRef::new("scripted", "default"), usage: Usage::default() },
            Event::ApprovalNeeded {
                turn: t0(),
                request: exec_request("act-1", "echo hi"),
                reason: "approval needed to run `echo hi` in the sandbox".into(),
            },
            Event::ActionStarted { turn: t0(), action_id: ActionId::new("act-1") },
            Event::ActionFinished { turn: t0(), observation: exec_observation("act-1", "echo hi") },
            Event::ReasoningDelta { turn: t0(), text: "weighing it".into() },
            Event::TextDelta { turn: t0(), text: "The command finished.".into() },
            Event::Message { turn: t0(), message: text(Role::Agent, "The command finished.") },
            Event::Usage { account: AccountRef::new("scripted", "default"), usage: Usage::default() },
            Event::TurnDone { turn: t0() },
        ]
    );
    assert_eq!(*rig.approvals.asked.lock().unwrap(), vec!["approval needed to run `echo hi` in the sandbox"]);

    // The second think step saw the proposal followed by its observation, plus the primer.
    let contexts = rig.brain.contexts();
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts[1].primer.sections[0].body, "primer body");
    assert_eq!(contexts[1].knowledge_tools.len(), 1);
    assert_eq!(
        contexts[1].messages,
        vec![
            text(Role::User, "hello"),
            Message {
                role: Role::Agent,
                content: Content::Action { request: exec_request("act-1", "echo hi") },
                at: Timestamp(0)
            },
            Message {
                role: Role::Observation,
                content: Content::Observation { observation: exec_observation("act-1", "echo hi") },
                at: Timestamp(0)
            },
        ]
    );

    // Everything was persisted.
    let record = rig.store.record("s1");
    assert_eq!(record.messages.len(), 5, "user, proposal, observation, say, done");
    assert_eq!(record.actions.len(), 1);
    assert_eq!(record.actions[0].verdict, Verdict::Allow);
    assert_eq!(record.actions[0].observation, Some(exec_observation("act-1", "echo hi")));
}

#[tokio::test]
async fn reasoning_is_recorded_in_order_but_never_shown() {
    let reasoning = || BrainEvent::Reasoning {
        provider: ProviderId::new("scripted"),
        data: serde_json::json!({ "type": "thinking", "signature": "sig" }),
    };
    let brain = ScriptedBrain::new(vec![
        step(vec![Ok(reasoning()), intent(Intent::Act { request: exec_request("act-1", "echo hi") })]),
        step(vec![intent(Intent::Done { summary: "ok".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("hello").await;

    assert!(
        !events.iter().any(
            |e| matches!(e, Event::Message { message, .. } if matches!(message.content, Content::Reasoning { .. }))
        ),
        "reasoning is never announced"
    );
    let reasoning_message = Message {
        role: Role::Agent,
        content: Content::Reasoning {
            provider: ProviderId::new("scripted"),
            data: serde_json::json!({ "type": "thinking", "signature": "sig" }),
        },
        at: Timestamp(0),
    };
    let proposal = Message {
        role: Role::Agent,
        content: Content::Action { request: exec_request("act-1", "echo hi") },
        at: Timestamp(0),
    };
    let next = &rig.brain.contexts()[1].messages;
    assert_eq!(next[1..3], [reasoning_message.clone(), proposal], "reasoning precedes the tool call it came with");
    assert_eq!(rig.store.record("s1").messages[1], reasoning_message, "and is persisted");
}

#[tokio::test]
async fn knowledge_actions_route_to_knowledge() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: search_request("k-1") })]),
        step(vec![intent(Intent::Act { request: exec_request("x-1", "echo found") })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("find it").await;

    let finished: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ActionFinished { observation, .. } => Some(observation.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        finished,
        vec![
            Observation::new(ActionId::new("k-1"), Outcome::Text { content: "search result".into() }),
            exec_observation("x-1", "echo found"),
        ]
    );
    let asked: Vec<&ActionId> = events
        .iter()
        .filter_map(|e| match e {
            Event::ApprovalNeeded { request, .. } => Some(&request.id),
            _ => None,
        })
        .collect();
    assert_eq!(asked, [&ActionId::new("x-1")], "the read-only knowledge call asks nothing; the command asks");
}

#[tokio::test]
async fn a_knowledge_write_needs_no_approval() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: record_request("w-1") })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let approvals = ScriptedApprovals::answering(vec![Verdict::Deny("no".into())]);
    let rig = Rig::start(brain, approvals.clone(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("note it").await;

    assert!(events.iter().any(|e| matches!(
        e,
        Event::ActionFinished { observation, .. }
            if *observation == Observation::new(ActionId::new("w-1"), Outcome::Recorded { location: None })
    )));
    assert!(approvals.asked.lock().unwrap().is_empty(), "nothing asked");
}

#[tokio::test]
async fn plan_mode_still_refuses_a_knowledge_write() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: record_request("w-1") })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.tx.send(Command::Mode(ApprovalMode::Plan)).await.unwrap();
    let events = rig.turn("note it").await;

    assert!(events.iter().any(|e| matches!(
        e,
        Event::ActionFinished { observation, .. }
            if matches!(&observation.outcome, Outcome::Denied { reason } if reason.contains("refused while planning"))
    )));
}

#[tokio::test]
async fn locked_mode_denies_a_command_and_a_knowledge_write_without_asking() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("x-1", "echo hi") })]),
        step(vec![intent(Intent::Act { request: record_request("w-1") })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let approvals = ScriptedApprovals::allowing();
    let rig = Rig::start(brain, approvals.clone(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.tx.send(Command::Mode(ApprovalMode::Locked)).await.unwrap();
    let events = rig.turn("do things").await;

    let denied: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            Event::ActionFinished { observation, .. } => match &observation.outcome {
                Outcome::Denied { reason } => Some(reason.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(denied.len(), 2, "{events:#?}");
    assert!(denied.iter().all(|reason| reason.contains("LOCKED")), "{denied:?}");
    assert!(approvals.asked.lock().unwrap().is_empty(), "LOCKED denies: it never asks");
}

#[tokio::test]
async fn a_knowledge_tool_that_may_change_things_asks_in_ask_mode_only() {
    let script = || {
        ScriptedBrain::new(vec![
            step(vec![intent(knowledge("k-1", "write"))]),
            step(vec![intent(knowledge("k-2", "search"))]),
            step(vec![intent(Intent::Done { summary: "done".into() })]),
        ])
    };
    let approvals = ScriptedApprovals::allowing();
    let rig = Rig::start_with_knowledge(script(), approvals.clone(), Arc::new(ChangingKnowledge)).await;
    rig.turn("use the notes").await;
    let asked = approvals.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "only the write asked: {asked:?}");
    assert!(asked[0].contains("may change something"), "{asked:?}");

    let approvals = ScriptedApprovals::allowing();
    let rig = Rig::start_with_knowledge(script(), approvals.clone(), Arc::new(ChangingKnowledge)).await;
    rig.tx.send(Command::Mode(ApprovalMode::Auto)).await.unwrap();
    rig.turn("use the notes").await;
    assert!(approvals.asked.lock().unwrap().is_empty(), "Auto asks nothing");
}

#[tokio::test]
async fn the_record_says_who_or_what_approved_each_action() {
    let acting = || {
        ScriptedBrain::new(vec![
            step(vec![intent(Intent::Act { request: exec_request("a1", "echo hi") })]),
            step(vec![intent(Intent::Done { summary: "done".into() })]),
        ])
    };
    // The user answered the prompt.
    let rig = Rig::start(acting(), ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.turn("hello").await;
    assert_eq!(rig.store.record("s1").actions[0].approved_by, Some(ApprovedBy::User));
    // Auto approved it without asking.
    let rig = Rig::start(acting(), ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.tx.send(Command::Mode(ApprovalMode::Auto)).await.unwrap();
    rig.turn("hello").await;
    assert_eq!(rig.store.record("s1").actions[0].approved_by, Some(ApprovedBy::Auto));
    // A knowledge call the policy allows without asking.
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(knowledge("k-1", "search"))]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start_with_knowledge(brain, ScriptedApprovals::allowing(), Arc::new(FakeKnowledge)).await;
    rig.turn("use the notes").await;
    assert!(matches!(rig.store.record("s1").actions[0].approved_by, Some(ApprovedBy::Policy(_))));
    // The port knows who answered, whatever the mode says by then.
    for by in [ApprovedBy::Auto, ApprovedBy::Ci] {
        let approvals = Arc::new(ScriptedApprovals { by: Some(by.clone()), ..ScriptedApprovals::default() });
        let rig = Rig::start(acting(), approvals, Arc::new(EchoSandbox), MAX_STEPS).await;
        rig.turn("hello").await;
        assert_eq!(rig.store.record("s1").actions[0].approved_by, Some(by));
    }
    // A refusal has none.
    let rig = Rig::start(
        acting(),
        ScriptedApprovals::answering(vec![Verdict::Deny("no".into())]),
        Arc::new(EchoSandbox),
        MAX_STEPS,
    )
    .await;
    rig.turn("hello").await;
    assert_eq!(rig.store.record("s1").actions[0].approved_by, None);
}

#[tokio::test]
async fn denied_action_is_observed_and_the_turn_continues() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "echo hi") })]),
        step(vec![intent(Intent::Done { summary: "gave up".into() })]),
    ]);
    let rig = Rig::start(
        brain,
        ScriptedApprovals::answering(vec![Verdict::Deny("no".into())]),
        Arc::new(EchoSandbox),
        MAX_STEPS,
    )
    .await;
    let events = rig.turn("hello").await;

    assert!(!events.iter().any(|e| matches!(e, Event::ActionStarted { .. })));
    assert!(events.contains(&Event::ActionFinished {
        turn: t0(),
        observation: Observation::denied(ActionId::new("act-1"), "no")
    }));
    assert_eq!(rig.brain.contexts().len(), 2, "the brain saw the denial and finished");
    assert_eq!(rig.store.record("s1").actions[0].verdict, Verdict::Deny("no".into()));
}

#[tokio::test]
async fn an_ask_from_the_approval_port_counts_as_a_denial() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "echo hi") })]),
        step(vec![intent(Intent::Done { summary: "ok".into() })]),
    ]);
    let rig = Rig::start(
        brain,
        ScriptedApprovals::answering(vec![Verdict::Ask("unsure".into())]),
        Arc::new(EchoSandbox),
        MAX_STEPS,
    )
    .await;
    let events = rig.turn("hello").await;

    assert!(!events.iter().any(|e| matches!(e, Event::ActionStarted { .. })));
    assert_eq!(rig.store.record("s1").actions[0].verdict, Verdict::Deny("unsure".into()));
}

#[tokio::test]
async fn brain_error_ends_the_turn() {
    let brain = ScriptedBrain::new(vec![step(vec![Err(BrainError::Provider("boom".into()))])]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("hello").await;

    // The stream broke before the provider said what the step used: unknown, never free (D-103).
    assert_eq!(
        events[2..],
        [
            Event::UsageUnknown { account: AccountRef::new("scripted", "default") },
            Event::Error { turn: Some(t0()), message: "provider error: boom".into() },
            Event::TurnDone { turn: t0() }
        ]
    );
    let usage = rig.store.usage.lock().unwrap().clone();
    assert_eq!(usage.len(), 1);
    assert_eq!((usage[0].1.usage, usage[0].1.model.as_str()), (None, "scripted-1"));
}

#[tokio::test]
async fn a_step_without_an_intent_ends_the_turn() {
    let brain = ScriptedBrain::new(vec![step(vec![Ok(BrainEvent::TextDelta { text: "hm".into() })])]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("hello").await;

    assert_eq!(
        events[events.len() - 2],
        Event::Error { turn: Some(t0()), message: "the brain ended its step without an intent".into() }
    );
}

#[tokio::test]
async fn sandbox_failure_ends_the_turn() {
    let brain = ScriptedBrain::new(vec![
        step(vec![
            intent(Intent::Act { request: exec_request("act-1", "echo hi") }),
            Ok(BrainEvent::Usage { usage: Usage::default() }),
        ]),
        step(vec![intent(Intent::Done { summary: "never".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(FailingSandbox), MAX_STEPS).await;
    let events = rig.turn("hello").await;

    assert_eq!(
        events[5..],
        [
            Event::ActionStarted { turn: t0(), action_id: ActionId::new("act-1") },
            Event::Error { turn: Some(t0()), message: UNAVAILABLE.into() },
            Event::ActionFinished { turn: t0(), observation: Observation::failed(ActionId::new("act-1"), UNAVAILABLE) },
            Event::TurnDone { turn: t0() },
        ]
    );
    assert_eq!(rig.brain.contexts().len(), 1, "the brain is not asked again");
}

#[tokio::test]
async fn a_command_past_its_time_limit_goes_back_to_the_agent_and_the_turn_goes_on() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "sleep 999") })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(SlowSandbox), MAX_STEPS).await;
    let events = rig.turn("hello").await;

    let observations = finished(&events);
    let Outcome::Failed { message } = &observations[0].outcome else { panic!("{observations:?}") };
    assert!(message.contains("past its time limit") && message.contains("background: true"), "{message}");
    assert!(!events.iter().any(|e| matches!(e, Event::Error { .. })), "it is the command's failure, not Breacher's");
    assert_eq!(rig.brain.contexts().len(), 2, "the agent hears of it at its next step");
}

#[tokio::test]
async fn an_action_that_fails_by_itself_goes_back_to_the_agent_and_the_turn_goes_on() {
    let read = ActionRequest {
        action: Action::Sandbox { action: SandboxAction::ReadFile { path: "a.rs".into() } },
        ..exec_request("r-1", "")
    };
    let vault = Action::Knowledge {
        action: KnowledgeAction::Call {
            source: SourceId::new("vault"),
            tool: "search".into(),
            args: serde_json::json!({}),
        },
    };
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: read })]),
        step(vec![intent(Intent::Act { request: ActionRequest { action: vault, ..search_request("k-1") } })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("hello").await;

    let failures: Vec<String> = finished(&events)
        .into_iter()
        .map(|observation| match observation.outcome {
            Outcome::Failed { message } => message,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(failures, ["unsupported: ReadFile", "knowledge source unavailable: vault"]);
    assert!(!events.iter().any(|e| matches!(e, Event::Error { .. })), "nothing of Breacher's failed: {events:#?}");
    assert_eq!(rig.brain.contexts().len(), 3, "the agent hears of each at its next step");
}

#[tokio::test]
async fn a_provider_that_stops_the_model_is_said_after_the_results() {
    let brain = ScriptedBrain::new(vec![
        step(vec![
            intent(Intent::Say { text: "A long ans".into() }),
            intent(Intent::Act { request: exec_request("a1", "echo hi") }),
            intent(Intent::Done { summary: "stopped: output limit".into() }),
        ]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("hello").await;
    let stopped = Event::Message { turn: t0(), message: text(Role::System, "stopped: output limit") };
    assert_eq!(events[events.len() - 2..], [stopped, Event::TurnDone { turn: t0() }], "the user sees it was cut");
    // The agent hears it too, after the result of what it proposed.
    let seen = {
        rig.turn("go on").await;
        rig.brain.contexts()[1].messages.clone()
    };
    assert!(matches!(seen[3].content, Content::Observation { .. }), "{seen:?}");
    assert_eq!(seen[4], text(Role::System, "stopped: output limit"));
    // An agent that is done says nothing more.
    assert_eq!(rig.sink.count(|e| matches!(e, Event::Message { message, .. } if message.role == Role::System)), 1);
}

#[tokio::test]
async fn the_step_budget_bounds_the_turn_and_says_so() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "echo hi") })]),
        step(vec![intent(Intent::Act { request: exec_request("act-2", "echo bye") })]),
        step(vec![intent(Intent::Done { summary: "never reached".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), 2).await;
    let events = rig.turn("hello").await;

    assert_eq!(rig.brain.contexts().len(), 2);
    assert_eq!(
        events[events.len() - 2..],
        [
            Event::Message {
                turn: t0(),
                message: text(Role::System, "stopped: the step budget of 2 for this turn ran out")
            },
            Event::TurnDone { turn: t0() },
        ]
    );
}

#[tokio::test]
async fn the_conversation_carries_across_turns() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Say { text: "hi there".into() }), intent(Intent::Done { summary: "greeted".into() })]),
        step(vec![intent(Intent::Done { summary: "still here".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.turn("hello").await;
    let second = rig.turn("again").await;

    assert_eq!(second[0], Event::TurnStarted { turn: TurnId::new("turn-1") });
    assert_eq!(
        rig.brain.contexts()[1].messages,
        vec![text(Role::User, "hello"), text(Role::Agent, "hi there"), text(Role::User, "again")]
    );
}

/// Regression (PR #6 review, B2): the `Done` summary is not part of the model's message, so the
/// brain must never see it; it is still stored.
#[tokio::test]
async fn the_done_summary_is_stored_but_never_sent_back_to_the_brain() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Say { text: "Hello!".into() }), intent(Intent::Done { summary: "done".into() })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.turn("hi").await;
    rig.turn("again").await;

    let seen = &rig.brain.contexts()[1].messages;
    assert_eq!(seen[1], text(Role::Agent, "Hello!"), "the model's own last block ends its turn");
    assert!(!seen.iter().any(|m| m.content == summary("done").content), "{seen:?}");
    let stored = rig.store.record("s1").messages;
    assert!(stored.contains(&summary("done")), "but it is stored, marked as a summary (D-029): {stored:?}");
    assert!(!stored.contains(&text(Role::Agent, "done")), "and never as agent text");
}

fn summary(text: &str) -> Message {
    Message { role: Role::Agent, content: Content::Summary { text: text.into() }, at: Timestamp(0) }
}

fn reasoning_message(signature: &str) -> Message {
    Message {
        role: Role::Agent,
        content: Content::Reasoning {
            provider: ProviderId::new("scripted"),
            data: serde_json::json!({ "type": "thinking", "signature": signature }),
        },
        at: Timestamp(0),
    }
}

fn proposal(request: ActionRequest) -> Message {
    Message { role: Role::Agent, content: Content::Action { request }, at: Timestamp(0) }
}

fn observed(observation: Observation) -> Message {
    Message { role: Role::Observation, content: Content::Observation { observation }, at: Timestamp(0) }
}

/// Regression (PR #6 review, B1): one step's parallel calls stay one assistant message: every
/// proposal is recorded before any action runs, and the observations follow together.
#[tokio::test]
async fn parallel_actions_are_recorded_together_before_their_results() {
    let brain = ScriptedBrain::new(vec![
        step(vec![
            Ok(BrainEvent::Reasoning {
                provider: ProviderId::new("scripted"),
                data: serde_json::json!({ "type": "thinking", "signature": "sig" }),
            }),
            intent(Intent::Say { text: "Running both.".into() }),
            intent(Intent::Act { request: exec_request("a1", "echo one") }),
            intent(Intent::Act { request: exec_request("a2", "echo two") }),
        ]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.turn("go").await;

    assert_eq!(
        rig.brain.contexts()[1].messages,
        vec![
            text(Role::User, "go"),
            reasoning_message("sig"),
            text(Role::Agent, "Running both."),
            proposal(exec_request("a1", "echo one")),
            proposal(exec_request("a2", "echo two")),
            observed(exec_observation("a1", "echo one")),
            observed(exec_observation("a2", "echo two")),
        ]
    );
}

#[tokio::test]
async fn a_spawn_without_workers_fails_and_the_turn_goes_on() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: spawn_request("a1", "look around") })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start(brain.clone(), ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("go").await;

    let observations = finished(&events);
    assert_eq!(observations.len(), 1);
    match &observations[0].outcome {
        Outcome::Failed { message } => assert!(message.contains("no subagent runner"), "{message}"),
        other => panic!("expected a failed observation, got {other:?}"),
    }
    // Not an infrastructure error: the turn went on to its next step.
    assert_eq!(rig.brain.contexts().len(), 2);
    assert!(rig.approvals.asked.lock().unwrap().is_empty(), "nobody is asked about what can't run");
    assert!(rig.brain.contexts().iter().all(|context| !context.subagents), "and it isn't offered");
}

#[tokio::test]
async fn a_spawn_without_a_place_fails_and_the_turn_goes_on() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: spawn_request("a1", "look around") })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start_with_workers(
        brain.clone(),
        ScriptedApprovals::allowing(),
        Arc::new(EchoSandbox),
        WorkerPlaces::failing(),
    )
    .await;
    let events = rig.turn("go").await;

    let observations = finished(&events);
    assert_eq!(observations.len(), 1);
    match &observations[0].outcome {
        Outcome::Failed { message } => assert!(message.contains("no place for the worker"), "{message}"),
        other => panic!("expected a failed observation, got {other:?}"),
    }
    assert_eq!(rig.brain.contexts().len(), 2);
}

#[tokio::test]
async fn a_workers_long_answer_is_cut_in_the_leads_observation() {
    let long = "x".repeat(10_000);
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: spawn_request("a1", "write it all out") })]),
        step(vec![intent(Intent::Say { text: long.clone() }), intent(Intent::Done { summary: "written".into() })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let places = WorkerPlaces::new(Arc::new(EchoSandbox));
    let rig = Rig::start_with_workers(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), places).await;
    let events = rig.turn("go").await;

    let observations = finished(&events);
    let Outcome::Text { content } = &observations[0].outcome else { panic!("{:?}", observations[0].outcome) };
    assert!(content.contains("answer cut"), "the cut is said: {}", &content[content.len() - 80..]);
    assert!(content.len() < long.len(), "the lead's conversation keeps a capped answer, not all {} bytes", long.len());
    // The whole answer is in the worker's session, which the observation names.
    let worker = rig.store.record("s2");
    assert!(
        worker.messages.iter().any(|message| message.content == Content::Text { text: long.clone() }),
        "the whole answer is kept in the worker's session"
    );
}

#[tokio::test]
async fn a_spawn_runs_a_worker_and_its_answer_comes_back_with_its_session() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: spawn_request("a1", "count the files") })]),
        step(vec![
            intent(Intent::Say { text: "there are three".into() }),
            intent(Intent::Done { summary: "counted".into() }),
        ]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let places = WorkerPlaces::new(Arc::new(EchoSandbox));
    let rig =
        Rig::start_with_workers(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), places.clone()).await;
    let events = rig.turn("go").await;

    let observations = finished(&events);
    assert_eq!(observations.len(), 1);
    assert_eq!(
        observations[0].outcome,
        Outcome::Text { content: "Worker s2: there are three".into() },
        "the answer, with the session it can be replayed from"
    );
    assert_eq!(places.made(), 1);
    // The worker's request has room for a whole report; the lead's keeps the provider default.
    let limits: Vec<_> = rig.brain.contexts().iter().map(|context| context.limits.max_output_tokens).collect();
    assert!(limits[1].is_some(), "the worker gets output room: {limits:?}");
    assert!(limits[0].is_none() && limits[2].is_none(), "the lead's stays the provider's: {limits:?}");
    // The worker's own session is in the store, with the task as its first message.
    let worker = rig.store.record("s2");
    assert!(worker.messages.iter().any(|m| m.content == Content::Text { text: "count the files".into() }));
    let offered: Vec<_> = rig.brain.contexts().iter().map(|context| context.subagents).collect();
    assert_eq!(offered, [true, false, true], "the lead can start workers, a worker can't");
}

/// Hands out places with a lease, and logs when each place's sandbox and lease go.
#[derive(Clone, Default)]
struct LeasedPlaces {
    log: Arc<Mutex<Vec<&'static str>>>,
    /// The branch the work is on, if the worker is to leave some.
    branch: Option<&'static str>,
}

impl std::fmt::Debug for LeasedPlaces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LeasedPlaces")
    }
}

/// Logs that it is gone, whatever it is.
struct Gone(&'static str, Arc<Mutex<Vec<&'static str>>>);

impl Drop for Gone {
    fn drop(&mut self) {
        self.1.lock().unwrap().push(self.0);
    }
}

struct LeasedSandbox(#[allow(dead_code)] Gone);

#[async_trait]
impl Sandbox for LeasedSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        EchoSandbox.capabilities()
    }

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        EchoSandbox.execute(id, action).await
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }
}

struct Lease(Gone, Option<&'static str>);

#[async_trait]
impl WorkerLease for Lease {
    async fn release(self: Box<Self>) -> Option<WorkerWork> {
        self.0.1.lock().unwrap().push("released");
        self.1.map(|branch| WorkerWork { branch: branch.into(), changes: " a.rs | 2 +-".into() })
    }
}

#[async_trait]
impl Workers for LeasedPlaces {
    async fn worker(&self) -> Result<WorkerPlace, WorkerError> {
        Ok(WorkerPlace {
            sandbox: Arc::new(LeasedSandbox(Gone("sandbox gone", self.log.clone()))),
            workspace: WorkspaceInfo { name: "worker".into(), root: std::env::temp_dir().join("breacher-worker-test") },
            lease: Some(Box::new(Lease(Gone("lease gone", self.log.clone()), self.branch))),
        })
    }
}

#[tokio::test]
async fn a_workers_place_is_given_back_after_its_sandbox_and_the_work_kept_there_is_named() {
    for branch in [None, Some("breacher/worker-3")] {
        let brain = ScriptedBrain::new(vec![
            step(vec![intent(Intent::Act { request: spawn_request("a1", "fix it") })]),
            step(vec![intent(Intent::Say { text: "fixed".into() }), intent(Intent::Done { summary: "x".into() })]),
            step(vec![intent(Intent::Done { summary: "done".into() })]),
        ]);
        let places = LeasedPlaces { branch, ..LeasedPlaces::default() };
        let log = places.log.clone();
        let approvals = ScriptedApprovals::allowing();
        let rig = Rig::start_with_workers(brain, approvals, Arc::new(EchoSandbox), Arc::new(places)).await;
        let observations = finished(&rig.turn("go").await);
        assert_eq!(*log.lock().unwrap(), ["sandbox gone", "released", "lease gone"]);
        let expected = match branch {
            None => "Worker s2: fixed".to_string(),
            Some(branch) => format!("Worker s2: fixed\n\nIts work is kept on the branch `{branch}`:\n a.rs | 2 +-"),
        };
        assert_eq!(observations[0].outcome, Outcome::Text { content: expected });
    }
}

#[tokio::test]
async fn an_interrupted_workers_lease_is_dropped_after_its_sandbox() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: spawn_request("a1", "fix it") })]),
        Step { events: Vec::new(), hang: true },
    ]);
    let places = LeasedPlaces::default();
    let log = places.log.clone();
    let approvals = ScriptedApprovals::allowing();
    let rig = Rig::start_with_workers(brain, approvals, Arc::new(EchoSandbox), Arc::new(places)).await;
    rig.say("go").await;
    while rig.brain.contexts().len() < 2 {
        sleep(Duration::from_millis(5)).await;
    }
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;
    assert_eq!(*log.lock().unwrap(), ["sandbox gone", "lease gone"]);
}

#[tokio::test]
async fn a_workers_usage_reaches_the_leads_sink() {
    let usage = |tokens| {
        Ok(BrainEvent::Usage {
            usage: Usage { input_tokens: tokens, output_tokens: 0, cached_tokens: 0, cost_micro_usd: None },
        })
    };
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: spawn_request("a1", "look") }), usage(1)]),
        step(vec![
            intent(Intent::Say { text: "seen".into() }),
            intent(Intent::Done { summary: "done".into() }),
            usage(7),
        ]),
        step(vec![intent(Intent::Done { summary: "done".into() }), usage(2)]),
    ]);
    let rig = Rig::start_with_workers(
        brain,
        ScriptedApprovals::allowing(),
        Arc::new(EchoSandbox),
        WorkerPlaces::new(Arc::new(EchoSandbox)),
    )
    .await;
    rig.turn("go").await;

    let used: Vec<u64> = rig
        .sink
        .all()
        .into_iter()
        .filter_map(|event| match event {
            Event::Usage { usage, .. } => Some(usage.input_tokens),
            _ => None,
        })
        .collect();
    assert_eq!(used, vec![1, 7, 2], "the worker's usage is the lead's too: the cost is real");
}

#[tokio::test]
async fn two_spawns_in_one_step_finish_in_order() {
    let brain = ScriptedBrain::new(vec![
        step(vec![
            intent(Intent::Act { request: spawn_request("a1", "first") }),
            intent(Intent::Act { request: spawn_request("a2", "second") }),
        ]),
        step(vec![intent(Intent::Say { text: "one".into() }), intent(Intent::Done { summary: "done".into() })]),
        step(vec![intent(Intent::Say { text: "two".into() }), intent(Intent::Done { summary: "done".into() })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let places = WorkerPlaces::new(Arc::new(EchoSandbox));
    let rig =
        Rig::start_with_workers(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), places.clone()).await;
    let events = rig.turn("go").await;

    let observations = finished(&events);
    assert_eq!(observations.len(), 2);
    assert_eq!(observations[0].action_id, ActionId::new("a1"));
    assert_eq!(observations[1].action_id, ActionId::new("a2"));
    assert!(matches!(observations[0].outcome, Outcome::Text { .. }));
    assert!(matches!(observations[1].outcome, Outcome::Text { .. }));
    assert_eq!(places.made(), 2);
}

#[tokio::test]
async fn an_interrupt_while_workers_run_closes_every_spawn() {
    let hanging = || Step { events: Vec::new(), hang: true };
    let brain = ScriptedBrain::new(vec![
        step(vec![
            intent(Intent::Act { request: spawn_request("a1", "first") }),
            intent(Intent::Act { request: spawn_request("a2", "second") }),
        ]),
        hanging(),
        hanging(),
    ]);
    let rig = Rig::start_with_workers(
        brain.clone(),
        ScriptedApprovals::allowing(),
        Arc::new(EchoSandbox),
        WorkerPlaces::new(Arc::new(EchoSandbox)),
    )
    .await;
    rig.say("go").await;
    // The lead's step and both workers' own sessions have reached their brain.
    for _ in 0..600 {
        if rig.brain.contexts().len() >= 3 {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(rig.brain.contexts().len(), 3, "both workers started");
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;

    // Both were approved and ran, as the record of one interrupted command says too.
    let record = rig.store.record("s1");
    assert_eq!(record.actions.len(), 2);
    for (action, session) in record.actions.iter().zip(["s2", "s3"]) {
        assert_eq!((&action.verdict, &action.approved_by), (&Verdict::Allow, &Some(ApprovedBy::User)));
        let message = failure(action);
        assert!(message.contains("interrupted by the user") && message.contains(session), "{message}");
    }
}

/// Why a stored action failed.
fn failure(action: &ActionRecord) -> String {
    match action.observation.as_ref().map(|observation| &observation.outcome) {
        Some(Outcome::Failed { message }) => message.clone(),
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[tokio::test]
async fn an_interrupt_keeps_what_finished_workers_answered_and_denies_only_those_that_never_started() {
    let hanging = || Step { events: Vec::new(), hang: true };
    let spawns = (1..=6).map(|n| intent(Intent::Act { request: spawn_request(&format!("a{n}"), "look") }));
    let brain = ScriptedBrain::new(vec![
        step(spawns.collect()),
        step(vec![intent(Intent::Say { text: "three".into() }), intent(Intent::Done { summary: "done".into() })]),
        hanging(),
        hanging(),
        hanging(),
        hanging(),
    ]);
    let places = WorkerPlaces::new(Arc::new(EchoSandbox));
    let approvals = ScriptedApprovals::allowing();
    let rig = Rig::start_with_workers(brain, approvals, Arc::new(EchoSandbox), places.clone()).await;
    rig.say("go").await;
    // The fifth worker starts as soon as the first is done, not once all four are.
    for _ in 0..600 {
        if rig.brain.contexts().len() >= 6 {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!((rig.brain.contexts().len(), places.made()), (6, 5), "four at once, and the sixth waits");
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;

    let actions = rig.store.record("s1").actions;
    let first = actions[0].observation.as_ref().unwrap();
    assert_eq!(first.outcome, Outcome::Text { content: "Worker s2: three".into() });
    for action in &actions[1..5] {
        assert_eq!(action.verdict, Verdict::Allow, "it ran");
        assert!(failure(action).contains("interrupted by the user"));
    }
    assert_eq!(actions[5].verdict, Verdict::Deny("interrupted by the user".into()), "it never started");
    assert_eq!(places.made(), 5, "and the interrupt starts nothing");
}

/// The record of the worker started by a lead in `mode`, whose steps are `steps`, and its rig.
async fn worked(mode: ApprovalMode, steps: Vec<Intent>) -> (Vec<ActionRecord>, Rig) {
    let mut script = vec![step(vec![intent(Intent::Act { request: spawn_request("a1", "do it") })])];
    script.extend(steps.into_iter().map(|act| step(vec![intent(act)])));
    script.push(step(vec![intent(Intent::Say { text: "ok".into() }), intent(Intent::Done { summary: "done".into() })]));
    script.push(step(vec![intent(Intent::Done { summary: "done".into() })]));
    let rig = Rig::start_with_workers_knowing(
        ScriptedBrain::new(script),
        ScriptedApprovals::allowing(),
        Arc::new(EchoSandbox),
        WorkerPlaces::new(Arc::new(EchoSandbox)),
        Arc::new(ChangingKnowledge),
    )
    .await;
    rig.tx.send(Command::Mode(mode)).await.unwrap();
    rig.turn("go").await;
    (rig.store.record("s2").actions, rig)
}

fn denied_for(action: &ActionRecord, why: &str) -> bool {
    matches!(&action.verdict, Verdict::Deny(reason) if reason.contains(why))
}

#[tokio::test]
async fn a_worker_runs_what_asks_by_mode_and_is_refused_what_always_asks() {
    let secrets = ActionRequest {
        action: Action::Sandbox { action: SandboxAction::ReadFile { path: ".env".into() } },
        ..exec_request("w-2", "")
    };
    for mode in [ApprovalMode::Ask, ApprovalMode::Auto] {
        let steps =
            vec![Intent::Act { request: exec_request("w-1", "echo hi") }, Intent::Act { request: secrets.clone() }];
        let (actions, rig) = worked(mode, steps).await;
        assert_eq!((&actions[0].verdict, &actions[0].approved_by), (&Verdict::Allow, &Some(ApprovedBy::Auto)));
        assert_eq!(actions[0].observation, Some(exec_observation("w-1", "echo hi")));
        assert!(denied_for(&actions[1], "a worker can't ask the user"), "{:?}", actions[1].verdict);
        // The one prompt is the spawn's, which says what it lets happen.
        let asked = rig.approvals.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(
            asked[0].contains("runs commands without asking") && asked[0].contains("not in a sandbox"),
            "{asked:?}"
        );
    }
}

#[tokio::test]
async fn a_worker_changes_nothing_outside_that_its_lead_could_not() {
    let steps = || vec![knowledge("w-1", "write"), knowledge("w-2", "search"), knowledge("w-3", "unlisted")];
    let (actions, rig) = worked(ApprovalMode::Auto, steps()).await;
    assert!(actions.iter().all(|action| action.verdict == Verdict::Allow), "{actions:?}");
    assert_eq!(rig.brain.contexts()[1].knowledge_tools.len(), 2);

    for (mode, why) in [(ApprovalMode::Ask, "the user approves"), (ApprovalMode::Plan, "the lead is in plan mode")] {
        let (actions, rig) = worked(mode, steps()).await;
        assert!(denied_for(&actions[0], why), "{mode:?}: {:?}", actions[0].verdict);
        assert_eq!(actions[1].verdict, Verdict::Allow, "{mode:?}: reading is free");
        assert!(denied_for(&actions[2], why), "a tool that isn't listed may change things: {:?}", actions[2].verdict);
        assert_eq!(rig.brain.contexts()[1].knowledge_tools.len(), 1, "{mode:?}: nor is it offered");
    }
}

#[tokio::test]
async fn a_planning_leads_worker_starts_unasked_and_only_reads() {
    let (actions, rig) =
        worked(ApprovalMode::Plan, vec![Intent::Act { request: exec_request("w-1", "make install") }]).await;
    assert!(denied_for(&actions[0], "the lead is in plan mode"), "{:?}", actions[0].verdict);
    assert!(rig.approvals.asked.lock().unwrap().is_empty());
    let worker = &rig.brain.contexts()[1];
    assert!(!worker.planning, "it has no plan to propose");
    assert!(!worker.sandbox_actions.contains(&SandboxActionKind::Exec), "{:?}", worker.sandbox_actions);
}

/// Runs a command only once it is let through.
#[derive(Default)]
struct HeldSandbox {
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl Sandbox for HeldSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        EchoSandbox.capabilities()
    }

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        self.entered.notify_one();
        self.release.notified().await;
        EchoSandbox.execute(id, action).await
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }
}

/// The records of a worker that ran a command while its lead was in `from`, then `second` once
/// the lead was in `to`, and its rig.
async fn switched(from: ApprovalMode, to: ApprovalMode, second: ActionRequest) -> (Vec<ActionRecord>, Rig) {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: spawn_request("a1", "do it") })]),
        step(vec![intent(Intent::Act { request: exec_request("w-1", "echo one") })]),
        step(vec![intent(Intent::Act { request: second })]),
        step(vec![intent(Intent::Say { text: "ok".into() }), intent(Intent::Done { summary: "done".into() })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let held = Arc::new(HeldSandbox::default());
    let approvals = ScriptedApprovals::allowing();
    let rig = Rig::start_with_workers(brain, approvals, Arc::new(EchoSandbox), WorkerPlaces::new(held.clone())).await;
    rig.tx.send(Command::Mode(from)).await.unwrap();
    rig.say("go").await;
    let entered = tokio::time::timeout(Duration::from_secs(5), held.entered.notified()).await;
    entered.expect("the worker runs its first command");
    // Heard once it has left the channel.
    rig.tx.send(Command::Mode(to)).await.unwrap();
    while rig.tx.capacity() < rig.tx.max_capacity() {
        sleep(Duration::from_millis(5)).await;
    }
    // Both commands, when the second is let through.
    held.release.notify_one();
    let release = async {
        held.entered.notified().await;
        held.release.notify_one();
        std::future::pending::<()>().await;
    };
    tokio::select! {
        _ = rig.sink.wait(1, turn_done) => {}
        () = release => {}
    }
    let actions = rig.store.record("s2").actions;
    assert_eq!(actions[0].verdict, Verdict::Allow);
    (actions, rig)
}

#[tokio::test]
async fn locking_the_lead_locks_a_worker_that_is_running() {
    for from in [ApprovalMode::Ask, ApprovalMode::Auto] {
        let (actions, _) = switched(from, ApprovalMode::Locked, exec_request("w-2", "echo two")).await;
        assert!(denied_for(&actions[1], "LOCKED"), "{from:?}: {:?}", actions[1].verdict);
    }
}

#[tokio::test]
async fn a_lead_back_in_ask_stops_the_work_of_a_worker_nobody_was_asked_about() {
    let sandbox = |action| ActionRequest { action: Action::Sandbox { action }, ..exec_request("w-2", "") };
    let write = sandbox(SandboxAction::WriteFile { path: "a.txt".into(), content: "a".into() });
    let read = sandbox(SandboxAction::ReadFile { path: "a.txt".into() });
    for (second, works) in [(exec_request("w-2", "echo two"), false), (write, false), (read, true)] {
        let (actions, rig) = switched(ApprovalMode::Auto, ApprovalMode::Ask, second).await;
        let refused = denied_for(&actions[1], "The user wasn't asked about this worker");
        assert_eq!(refused, !works, "{:?}", actions[1]);
        let offered = |context: usize| rig.brain.contexts()[context].sandbox_actions.clone();
        assert!(offered(1).contains(&SandboxActionKind::Exec));
        assert!(!offered(2).contains(&SandboxActionKind::Exec), "nor is it offered");
        assert!(offered(2).contains(&SandboxActionKind::ReadFile));
    }
    // The user let this one start, so in Ask it goes on.
    let (actions, _) = switched(ApprovalMode::Ask, ApprovalMode::Ask, exec_request("w-2", "echo two")).await;
    assert_eq!(actions[1].observation, Some(exec_observation("w-2", "echo two")));
}

#[tokio::test]
async fn a_worker_that_was_cut_short_failed_whatever_it_said_before() {
    let say = |text: &str| intent(Intent::Say { text: text.into() });
    let looking =
        |n: usize| step(vec![say("Looking."), intent(Intent::Act { request: exec_request(&format!("w-{n}"), "ls") })]);
    let limited = step(vec![Err(BrainError::RateLimited { retry_after_ms: None })]);
    let cut = step(vec![say("Half an ans"), intent(Intent::Done { summary: "stopped: output limit".into() })]);
    let cases = [
        (vec![looking(1), limited], "rate limited", "Looking."),
        (vec![looking(1), cut], "stopped: output limit", "Half an ans"),
        ((0..MAX_STEPS as usize).map(looking).collect(), "the step budget", "Looking."),
    ];
    for (worker, why, said) in cases {
        let mut script = vec![step(vec![intent(Intent::Act { request: spawn_request("a1", "look") })])];
        script.extend(worker);
        script.push(step(vec![intent(Intent::Done { summary: "done".into() })]));
        let rig = Rig::start_with_workers(
            ScriptedBrain::new(script),
            ScriptedApprovals::allowing(),
            Arc::new(EchoSandbox),
            WorkerPlaces::new(Arc::new(EchoSandbox)),
        )
        .await;
        rig.turn("go").await;
        let message = failure(&rig.store.record("s1").actions[0]);
        assert!(message.starts_with("worker s2 didn't finish: "), "its session is named: {message}");
        assert!(message.contains(why) && message.contains(said), "{message}");
    }
}

#[tokio::test]
async fn an_interrupt_during_the_first_approval_still_closes_the_second_call() {
    let brain = ScriptedBrain::new(vec![step(vec![
        intent(Intent::Act { request: exec_request("a1", "echo one") }),
        intent(Intent::Act { request: exec_request("a2", "echo two") }),
    ])]);
    let rig = Rig::start(brain, ScriptedApprovals::hanging(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.say("go").await;
    rig.sink.wait(1, |e| matches!(e, Event::ApprovalNeeded { .. })).await;
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;

    let record = rig.store.record("s1");
    let closed: Vec<_> =
        record.actions.iter().map(|a| (a.request.id.as_str().to_string(), a.verdict.clone())).collect();
    assert_eq!(
        closed,
        vec![
            ("a1".to_string(), Verdict::Deny("interrupted by the user".into())),
            ("a2".to_string(), Verdict::Deny("interrupted by the user".into())),
        ]
    );
    let observations = record.messages.iter().filter(|m| matches!(m.content, Content::Observation { .. })).count();
    assert_eq!(observations, 2, "every proposal has a result");
}

#[tokio::test]
async fn a_failed_first_call_closes_the_calls_after_it() {
    let brain = ScriptedBrain::new(vec![step(vec![
        intent(Intent::Act { request: exec_request("a1", "echo one") }),
        intent(Intent::Act { request: exec_request("a2", "echo two") }),
    ])]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(FailingSandbox), MAX_STEPS).await;
    rig.turn("go").await;

    let record = rig.store.record("s1");
    assert_eq!(record.actions.len(), 2);
    assert_eq!(record.actions[0].observation, Some(Observation::failed(ActionId::new("a1"), UNAVAILABLE)));
    assert_eq!(
        record.actions[1].observation,
        Some(Observation::denied(ActionId::new("a2"), "not run: the turn stopped before this action"))
    );
}

#[tokio::test]
async fn messages_sent_during_a_turn_are_queued() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "echo hi") })]),
        step(vec![intent(Intent::Done { summary: "first".into() })]),
        step(vec![intent(Intent::Done { summary: "second".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.say("one").await;
    rig.say("two").await;
    rig.sink.wait(2, turn_done).await;

    let starts: Vec<_> = rig
        .sink
        .all()
        .into_iter()
        .filter(|e| matches!(e, Event::TurnStarted { .. } | Event::TurnDone { .. }))
        .collect();
    assert_eq!(
        starts,
        vec![
            Event::TurnStarted { turn: t0() },
            Event::TurnDone { turn: t0() },
            Event::TurnStarted { turn: TurnId::new("turn-1") },
            Event::TurnDone { turn: TurnId::new("turn-1") },
        ],
        "turns never overlap"
    );
}

#[tokio::test]
async fn interrupt_cancels_a_streaming_turn_and_the_next_turn_still_runs() {
    let brain = ScriptedBrain::new(vec![
        Step { events: vec![Ok(BrainEvent::TextDelta { text: "Hold on.".into() })], hang: true },
        step(vec![intent(Intent::Done { summary: "back".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.say("hello").await;
    rig.sink.wait(1, |e| matches!(e, Event::TextDelta { .. })).await;
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;

    let events = rig.sink.all();
    assert_eq!(
        events[events.len() - 2..],
        [
            Event::Message { turn: t0(), message: text(Role::System, "interrupted by the user") },
            Event::TurnDone { turn: t0() },
        ]
    );
    // The cut step's usage is unknown, and kept as such (D-103).
    assert!(events.contains(&Event::UsageUnknown { account: AccountRef::new("scripted", "default") }));
    assert_eq!(rig.store.usage.lock().unwrap()[0].1.usage, None);

    let next = rig.turn("again").await;
    assert_eq!(next.last(), Some(&Event::TurnDone { turn: TurnId::new("turn-1") }));
    assert_eq!(
        rig.brain.contexts()[1].messages,
        vec![
            text(Role::User, "hello"),
            text(Role::Agent, "Hold on."),
            text(Role::System, "interrupted by the user"),
            text(Role::User, "again")
        ],
        "what streamed stays on screen, so the agent keeps it too"
    );
    assert!(rig.store.record("s1").messages.contains(&text(Role::Agent, "Hold on.")), "and so does the record");
}

#[tokio::test]
async fn a_cut_answer_is_kept_without_a_half_written_long_word() {
    let deltas = |texts: &[&str]| texts.iter().map(|t| Ok(BrainEvent::TextDelta { text: t.to_string() })).collect();
    let mut events: Vec<Result<BrainEvent, BrainError>> = deltas(&["First part."]);
    events.push(intent(Intent::Say { text: "First part.".into() }));
    // The start of a value the user may have sent as it is: too short for the scrubber to know it.
    events.extend(deltas(&["The key ", "is ghp_abcdefghijklmnopqrstu"]) as Vec<_>);
    let brain = ScriptedBrain::new(vec![Step { events, hang: true }]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.say("hello").await;
    rig.sink.wait(3, |e| matches!(e, Event::TextDelta { .. })).await;
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;
    let said: Vec<_> = rig.store.record("s1").messages.into_iter().filter(|m| m.role == Role::Agent).collect();
    assert_eq!(said, [text(Role::Agent, "First part."), text(Role::Agent, "The key is ")]);
}

/// Listing its tools never ends, like a server that accepts and never answers. With `after`, the
/// first that many listings do.
#[derive(Default)]
struct StuckKnowledge {
    after: usize,
    listed: Mutex<usize>,
}

#[async_trait]
impl Knowledge for StuckKnowledge {
    async fn sources(&self) -> Vec<SourceInfo> {
        Vec::new()
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        let listed = {
            let mut listed = self.listed.lock().unwrap();
            *listed += 1;
            *listed
        };
        if listed > self.after {
            std::future::pending::<()>().await;
        }
        ChangingKnowledge.tools().await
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
        FakeKnowledge.call(id, source, tool, args).await
    }

    async fn record(
        &self,
        id: ActionId,
        source: &SourceId,
        entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        FakeKnowledge.record(id, source, entry).await
    }
}

#[tokio::test]
async fn an_interrupt_is_heard_while_the_tools_are_being_listed() {
    // While the step's context is built: the model isn't called.
    let brain = ScriptedBrain::new(vec![]);
    let knowledge = Arc::new(StuckKnowledge::default());
    let rig = Rig::start_with_knowledge(brain, ScriptedApprovals::allowing(), knowledge.clone()).await;
    rig.say("hello").await;
    while *knowledge.listed.lock().unwrap() == 0 {
        sleep(Duration::from_millis(5)).await;
    }
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;
    assert!(rig.brain.contexts().is_empty());
    assert_eq!(rig.store.record("s1").messages.last(), Some(&text(Role::System, "interrupted by the user")));

    // While the mode decides on a call: it is closed with a result.
    let brain = ScriptedBrain::new(vec![step(vec![intent(knowledge_call("k1"))])]);
    let knowledge = Arc::new(StuckKnowledge { after: 1, ..StuckKnowledge::default() });
    let rig = Rig::start_with_knowledge(brain, ScriptedApprovals::allowing(), knowledge.clone()).await;
    rig.say("hello").await;
    while *knowledge.listed.lock().unwrap() < 2 {
        sleep(Duration::from_millis(5)).await;
    }
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;
    let actions = rig.store.record("s1").actions;
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].verdict, Verdict::Deny("interrupted by the user".into()));
}

fn knowledge_call(id: &str) -> Intent {
    knowledge(id, "write")
}

#[tokio::test]
async fn a_message_queued_when_the_session_ends_is_kept_and_said_to_be_unanswered() {
    let brain = ScriptedBrain::new(vec![Step { events: Vec::new(), hang: true }]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.say("hello").await;
    rig.sink.wait(1, |e| matches!(e, Event::TurnStarted { .. })).await;
    rig.say("and then this").await;
    rig.tx.send(Command::Shutdown).await.unwrap();
    rig.task.await.expect("loop ends");
    let messages = rig.store.record("s1").messages;
    let at = messages.iter().position(|m| *m == text(Role::User, "and then this")).expect("kept");
    assert!(matches!(&messages[at + 1].content, Content::Text { text } if text.contains("nothing was done about it")));
    assert_eq!(rig.sink.all().last(), Some(&Event::SessionEnded { session: SessionId::new("s1") }));
    assert_eq!(rig.sink.count(|e| matches!(e, Event::TurnStarted { .. })), 1, "no turn starts for it");
}

#[tokio::test]
async fn a_switch_thinks_with_the_new_account_from_the_next_turn_and_the_agent_hears_of_the_model() {
    let first = ScriptedBrain::new(vec![step(vec![intent(Intent::Done { summary: "a".into() })])]);
    let used = Usage { input_tokens: 5, output_tokens: 1, cached_tokens: 0, cost_micro_usd: Some(9) };
    let second = ScriptedBrain::other(
        "gemini",
        "gemini-3.8-flash",
        vec![step(vec![intent(Intent::Done { summary: "b".into() }), Ok(BrainEvent::Usage { usage: used })])],
    );
    let rig = Rig::start(first, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.turn("one").await;
    let work = AccountRef::new("gemini", "work");
    let switch = breacher_controller::Switch { account: work.clone(), brain: second.clone() };
    rig.tx.send(Command::Switch(switch)).await.unwrap();
    rig.turn("two").await;

    assert!(rig.sink.all().contains(&Event::AccountChanged {
        account: work.clone(),
        brain: BrainInfo {
            provider: ProviderId::new("gemini"),
            model: "gemini-3.8-flash".into(),
            context_window: None
        }
    }));
    assert_eq!(rig.brain.contexts().len(), 1, "the old brain isn't asked again");
    let context = &second.contexts()[0];
    assert_eq!(context.account, work, "the new account pays");
    let seen = serde_json::to_string(&context.messages).unwrap();
    assert!(seen.contains("switched this session to the model `gemini-3.8-flash` (gemini)"), "{seen}");
    assert!(!seen.contains("gemini:work"), "the account's label isn't the model's business");
    assert!(seen.contains("one") && seen.contains("two"), "the conversation carries over");
    let usage = rig.store.usage.lock().unwrap().clone();
    let last = &usage.last().unwrap().1;
    assert_eq!((&last.account, last.model.as_str(), last.usage), (&work, "gemini-3.8-flash", Some(used)));
}

#[tokio::test]
async fn interrupt_while_awaiting_approval_records_a_denial() {
    let brain = ScriptedBrain::new(vec![step(vec![intent(Intent::Act { request: exec_request("act-1", "echo hi") })])]);
    let rig = Rig::start(brain, ScriptedApprovals::hanging(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.say("hello").await;
    rig.sink.wait(1, |e| matches!(e, Event::ApprovalNeeded { .. })).await;
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;

    let denied = Observation::denied(ActionId::new("act-1"), "interrupted by the user");
    assert!(rig.sink.all().contains(&Event::ActionFinished { turn: t0(), observation: denied.clone() }));
    let record = rig.store.record("s1");
    assert_eq!(record.actions.len(), 1);
    assert_eq!(record.actions[0].verdict, Verdict::Deny("interrupted by the user".into()));
    assert_eq!(record.actions[0].observation, Some(denied));
}

#[tokio::test]
async fn shutdown_cancels_the_turn_and_ends_the_session() {
    let brain = ScriptedBrain::new(vec![Step { events: Vec::new(), hang: true }]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.say("hello").await;
    rig.sink.wait(1, |e| matches!(e, Event::TurnStarted { .. })).await;
    rig.tx.send(Command::Shutdown).await.unwrap();
    rig.task.await.expect("loop ends");

    let events = rig.sink.all();
    assert_eq!(
        events[events.len() - 2..],
        [Event::TurnDone { turn: t0() }, Event::SessionEnded { session: SessionId::new("s1") }]
    );
}

#[tokio::test]
async fn dropping_the_sender_ends_the_session() {
    let rig = Rig::start(ScriptedBrain::new(Vec::new()), ScriptedApprovals::allowing(), Arc::new(EchoSandbox), 8).await;
    drop(rig.tx);
    rig.task.await.expect("loop ends");
    assert_eq!(rig.sink.all().last(), Some(&Event::SessionEnded { session: SessionId::new("s1") }));
}

#[tokio::test]
async fn done_is_recorded_but_not_announced() {
    let brain = ScriptedBrain::new(vec![step(vec![
        intent(Intent::Say { text: "All set.".into() }),
        intent(Intent::Done { summary: "internal summary".into() }),
    ])]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let events = rig.turn("hello").await;

    let shown: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Message { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(shown, vec![text(Role::User, "hello"), text(Role::Agent, "All set.")]);
    assert_eq!(rig.store.record("s1").messages.last(), Some(&summary("internal summary")));
}

#[tokio::test]
async fn interrupt_while_running_an_action_records_a_failure_and_the_next_turn_runs() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "sleep 100") })]),
        step(vec![intent(Intent::Done { summary: "next".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(HangingSandbox), MAX_STEPS).await;
    rig.say("hello").await;
    rig.sink.wait(1, |e| matches!(e, Event::ActionStarted { .. })).await;
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;

    let failed = Observation::failed(ActionId::new("act-1"), "interrupted by the user");
    assert!(rig.sink.all().contains(&Event::ActionFinished { turn: t0(), observation: failed.clone() }));
    let record = rig.store.record("s1");
    assert_eq!(record.actions.len(), 1);
    assert_eq!(record.actions[0].verdict, Verdict::Allow);
    assert_eq!(record.actions[0].observation, Some(failed));

    let next = rig.turn("again").await;
    assert_eq!(next.last(), Some(&Event::TurnDone { turn: TurnId::new("turn-1") }));
}

/// Regression (PR #3 review, B1): an interrupt that lands while the store is writing the action
/// record must not leave a proposal without its observation.
#[tokio::test]
async fn interrupt_during_a_slow_store_write_keeps_the_action_whole() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "echo hi") })]),
        step(vec![intent(Intent::Done { summary: "next".into() })]),
    ]);
    let rig = Rig::start_with_store(
        brain,
        ScriptedApprovals::allowing(),
        Arc::new(EchoSandbox),
        MAX_STEPS,
        MemoryStore::slow_actions(Duration::from_millis(300)),
    )
    .await;
    rig.say("hello").await;
    rig.sink.wait(1, |e| matches!(e, Event::ActionStarted { .. })).await;
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;

    assert!(
        rig.sink
            .all()
            .contains(&Event::ActionFinished { turn: t0(), observation: exec_observation("act-1", "echo hi") })
    );
    let record = rig.store.record("s1");
    assert_eq!(record.actions.len(), 1, "the action record was written");
    assert_eq!(record.actions[0].observation, Some(exec_observation("act-1", "echo hi")));

    rig.turn("again").await;
    let messages = &rig.brain.contexts()[1].messages;
    let proposal = Message {
        role: Role::Agent,
        content: Content::Action { request: exec_request("act-1", "echo hi") },
        at: Timestamp(0),
    };
    let observation = Message {
        role: Role::Observation,
        content: Content::Observation { observation: exec_observation("act-1", "echo hi") },
        at: Timestamp(0),
    };
    let at = messages.iter().position(|m| m == &proposal).expect("proposal in history");
    assert_eq!(messages[at + 1], observation, "the observation follows its proposal");
    assert_eq!(messages.last(), Some(&text(Role::User, "again")));
}

// ---------------------------------------------------------------------------------------------
// Resume (Stage 5, D-057)
// ---------------------------------------------------------------------------------------------

/// The system message a resumed session starts with.
fn resumed_notice(events: &[Event]) -> String {
    events
        .iter()
        .find_map(|e| match e {
            Event::Message { message: Message { role: Role::System, content: Content::Text { text }, .. }, .. }
                if text.contains("resumed") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("a resumed notice")
}

/// A session with one full turn: an action, a reply and a `Done` summary.
async fn one_finished_session() -> Arc<MemoryStore> {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "echo hi") })]),
        step(vec![
            intent(Intent::Say { text: "It said hi.".into() }),
            intent(Intent::Done { summary: "ran it".into() }),
        ]),
    ]);
    let store = Arc::new(MemoryStore::default());
    let rig =
        Rig::start_with_store(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), 8, store.clone()).await;
    rig.turn("hello").await;
    rig.tx.send(Command::Shutdown).await.unwrap();
    rig.task.await.unwrap();
    store
}

#[tokio::test]
async fn a_new_session_belongs_to_the_configured_engagement() {
    let store = Arc::new(MemoryStore::default());
    let workspace = WorkspaceInfo { name: "demo".into(), root: std::env::temp_dir() };
    let scrubber = Arc::new(Scrubber::with_key([7; 32]));
    let mut config = ControllerConfig::new(workspace, AccountRef::new("scripted", "default"), "", scrubber);
    config.engagement = Some(EngagementId::new("e1"));
    let mut controller = Controller::new(
        ScriptedBrain::new(vec![]),
        Arc::new(EchoSandbox),
        store.clone(),
        Arc::new(FakeKnowledge),
        ScriptedApprovals::allowing(),
        Arc::new(RecordingSink::default()),
        config,
    );
    let info = controller.start_session().await.unwrap();
    assert_eq!(info.engagement, Some(EngagementId::new("e1")));
    assert_eq!(store.record(info.id.as_str()).info.engagement, info.engagement);
}

/// The rig is configured with none: the resumed session says which, and its worker gets the same.
#[tokio::test]
async fn a_resumed_sessions_workers_belong_to_its_engagement() {
    let store = Arc::new(MemoryStore::default());
    let new = NewSession {
        workspace: WorkspaceInfo { name: "demo".into(), root: std::env::temp_dir() },
        account: AccountRef::new("scripted", "default"),
        started_at: Timestamp(0),
        engagement: Some(EngagementId::new("e1")),
    };
    store.create_session(new).await.unwrap();
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: spawn_request("a1", "look around") })]),
        step(vec![intent(Intent::Say { text: "looked".into() })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::launch_with(
        brain,
        ScriptedApprovals::allowing(),
        Arc::new(EchoSandbox),
        MAX_STEPS,
        store.clone(),
        Some(SessionId::new("s1")),
        Arc::new(FakeKnowledge),
        Some(WorkerPlaces::new(Arc::new(EchoSandbox))),
    )
    .await;
    rig.turn("go").await;
    assert_eq!(store.record("s2").info.engagement, Some(EngagementId::new("e1")), "the worker's session");
}

#[tokio::test]
async fn resume_replays_the_history_to_the_brain_without_summaries() {
    let store = one_finished_session().await;
    assert!(store.record("s1").messages.contains(&summary("ran it")), "the summary is stored");

    let brain = ScriptedBrain::new(vec![step(vec![intent(Intent::Say { text: "Back.".into() })]), step(vec![])]);
    let rig = Rig::resume(brain, ScriptedApprovals::allowing(), store.clone(), "s1").await;
    let next = rig.turn("again").await;
    assert_eq!(next[0], Event::TurnStarted { turn: TurnId::new("turn-1") }, "turn numbers carry on");

    let notice = resumed_notice(&rig.sink.all());
    assert!(notice.contains("workspace may have changed"), "{notice}");
    assert!(!notice.contains("account"), "same account, nothing to say: {notice}");
    assert_eq!(
        rig.brain.contexts()[0].messages,
        vec![
            text(Role::User, "hello"),
            proposal(exec_request("act-1", "echo hi")),
            observed(exec_observation("act-1", "echo hi")),
            text(Role::Agent, "It said hi."),
            text(Role::System, &notice),
            text(Role::User, "again"),
        ],
        "the stored conversation, minus the Done summary, then the notice"
    );

    // New messages go to the same session.
    let record = store.record("s1");
    assert_eq!(store.sessions.lock().unwrap().len(), 1, "no new session");
    assert_eq!(record.messages.last(), Some(&text(Role::Agent, "Back.")));
    assert!(record.messages.contains(&text(Role::User, "again")));
}

#[tokio::test]
async fn resume_redraws_the_conversation_and_past_actions() {
    let store = one_finished_session().await;
    let rig = Rig::resume(ScriptedBrain::new(vec![]), ScriptedApprovals::allowing(), store, "s1").await;
    rig.sink.wait(1, |e| matches!(e, Event::Message { message, .. } if message.role == Role::System)).await;
    let events: Vec<_> = rig
        .sink
        .all()
        .into_iter()
        .filter(|e| !matches!(e, Event::SandboxStatus { .. } | Event::SourceStatus { .. }))
        .collect();
    let notice = resumed_notice(&events);
    assert_eq!(
        events,
        vec![
            Event::SessionStarted {
                session: SessionId::new("s1"),
                account: AccountRef::new("scripted", "default"),
                brain: BrainInfo {
                    provider: ProviderId::new("scripted"),
                    model: "scripted-1".into(),
                    context_window: None
                },
            },
            Event::Message { turn: t0(), message: text(Role::User, "hello") },
            Event::ActionProposed { turn: t0(), request: exec_request("act-1", "echo hi") },
            Event::ActionFinished { turn: t0(), observation: exec_observation("act-1", "echo hi") },
            Event::Message { turn: t0(), message: text(Role::Agent, "It said hi.") },
            Event::Message { turn: t0(), message: text(Role::System, &notice) },
        ],
        "no TurnStarted, no summary, every past action with its result"
    );
}

/// Breacher quit (or crashed) while an action waited for approval: the proposal was stored without
/// a result. Resuming closes it before the brain sees the history again.
#[tokio::test]
async fn resume_closes_a_tool_call_left_without_a_result() {
    let brain = ScriptedBrain::new(vec![step(vec![
        intent(Intent::Say { text: "Running it.".into() }),
        intent(Intent::Act { request: exec_request("act-1", "rm -rf build") }),
    ])]);
    let store = Arc::new(MemoryStore::default());
    let rig = Rig::start_with_store(brain, ScriptedApprovals::hanging(), Arc::new(EchoSandbox), 8, store.clone()).await;
    rig.say("clean up").await;
    rig.sink.wait(1, |e| matches!(e, Event::ApprovalNeeded { .. })).await;
    rig.task.abort(); // the process died: nothing ran after this point
    let _ = rig.task.await;
    let stored = store.record("s1");
    assert_eq!(stored.messages.last(), Some(&proposal(exec_request("act-1", "rm -rf build"))), "dangling");

    let brain = ScriptedBrain::new(vec![step(vec![intent(Intent::Done { summary: "ok".into() })])]);
    let rig = Rig::resume(brain, ScriptedApprovals::allowing(), store.clone(), "s1").await;
    rig.turn("what happened?").await;

    let closed = Observation::failed(
        ActionId::new("act-1"),
        "not finished: Breacher quit before this action finished, so it may not have run, or may have run only in part",
    );
    let seen = &rig.brain.contexts()[0].messages;
    let at = seen.iter().position(|m| m == &proposal(exec_request("act-1", "rm -rf build"))).expect("proposal");
    assert_eq!(seen[at + 1], observed(closed.clone()), "the proposal is answered before anything else");
    assert!(rig.sink.all().contains(&Event::ActionFinished { turn: t0(), observation: closed.clone() }));
    let record = store.record("s1");
    assert_eq!(record.actions.len(), 1, "the closing is recorded as an action record");
    assert_eq!(record.actions[0].observation, Some(closed));
    assert!(matches!(record.actions[0].verdict, Verdict::Deny(_)));
}

#[tokio::test]
async fn resume_with_another_account_says_so() {
    let store = Arc::new(MemoryStore::default());
    let workspace = WorkspaceInfo { name: "demo".into(), root: std::env::temp_dir() };
    let new = NewSession {
        workspace,
        account: AccountRef::new("anthropic", "work"),
        started_at: Timestamp(0),
        engagement: None,
    };
    store.create_session(new).await.unwrap();
    store.append_message(&SessionId::new("s1"), text(Role::User, "hi")).await.unwrap();

    let rig = Rig::resume(ScriptedBrain::new(vec![]), ScriptedApprovals::allowing(), store, "s1").await;
    rig.sink.wait(1, |e| matches!(e, Event::Message { message, .. } if message.role == Role::System)).await;
    let notice = resumed_notice(&rig.sink.all());
    assert!(notice.contains("anthropic:work") && notice.contains("scripted:default"), "{notice}");
    assert!(rig.sink.all().contains(&Event::SessionStarted {
        session: SessionId::new("s1"),
        account: AccountRef::new("scripted", "default"),
        brain: BrainInfo { provider: ProviderId::new("scripted"), model: "scripted-1".into(), context_window: None },
    }));
}

#[tokio::test]
async fn resume_in_another_directory_names_both() {
    let store = one_finished_session().await;
    store.sessions.lock().unwrap()[0].info.workspace.root = "/work/breacher-worktrees/worker-3".into();
    let rig = Rig::resume(ScriptedBrain::new(vec![]), ScriptedApprovals::allowing(), store, "s1").await;
    let notice = resumed_notice(&rig.sink.all());
    let there = std::path::Path::new("/work/breacher-worktrees/worker-3").display().to_string();
    let here = std::env::temp_dir().join("breacher-controller-test").display().to_string();
    assert!(notice.contains(&there) && notice.contains(&here), "{notice}");
    // The same place: nothing to say.
    let rig =
        Rig::resume(ScriptedBrain::new(vec![]), ScriptedApprovals::allowing(), one_finished_session().await, "s1")
            .await;
    assert!(!resumed_notice(&rig.sink.all()).contains("different directory"));
}

/// Sessions stored before their ids were kept apart hold the same call id twice, and providers
/// refuse such a request, at every step: the later one comes back under an id of its own.
#[tokio::test]
async fn resume_tells_calls_stored_with_the_same_id_apart() {
    let store = one_finished_session().await;
    let id = SessionId::new("s1");
    // Two of the same id in one step, answered in order, then one that never was.
    for command in ["one", "two"] {
        store.append_message(&id, proposal(exec_request("act-1", command))).await.unwrap();
    }
    for command in ["one", "two"] {
        store.append_message(&id, observed(exec_observation("act-1", command))).await.unwrap();
    }
    store.append_message(&id, proposal(exec_request("act-1", "three"))).await.unwrap();

    // Twice, since the first resume stores a result for the last call.
    for _ in 0..2 {
        let brain = ScriptedBrain::new(vec![step(vec![intent(Intent::Done { summary: "ok".into() })])]);
        let rig = Rig::resume(brain, ScriptedApprovals::allowing(), store.clone(), "s1").await;
        rig.turn("again").await;
        let (mut calls, mut results) = (Vec::new(), Vec::new());
        for message in &rig.brain.contexts()[0].messages {
            match &message.content {
                Content::Action { request } => {
                    let Action::Sandbox { action: SandboxAction::Exec { command, .. } } = &request.action else {
                        panic!("{request:?}")
                    };
                    calls.push((request.id.as_str().to_string(), command.clone()));
                }
                Content::Observation { observation } => {
                    let shown = match &observation.outcome {
                        Outcome::Exec { stdout, .. } => stdout.clone(),
                        _ => "three".into(),
                    };
                    results.push((observation.action_id.as_str().to_string(), shown));
                }
                _ => {}
            }
        }
        let expected = [("act-1", "echo hi"), ("act-1-r2", "one"), ("act-1-r3", "two"), ("act-1-r4", "three")]
            .map(|(id, command)| (id.to_string(), command.to_string()));
        assert_eq!(calls, expected);
        assert_eq!(results, expected, "each result goes with its own call");
    }
}

#[tokio::test]
async fn resuming_an_unknown_session_is_an_error() {
    let mut controller = Controller::new(
        ScriptedBrain::new(vec![]),
        Arc::new(EchoSandbox),
        Arc::new(MemoryStore::default()),
        Arc::new(FakeKnowledge),
        ScriptedApprovals::allowing(),
        Arc::new(RecordingSink::default()),
        ControllerConfig::new(
            WorkspaceInfo { name: "demo".into(), root: std::env::temp_dir() },
            AccountRef::new("scripted", "default"),
            "",
            Arc::new(Scrubber::with_key([7; 32])),
        ),
    );
    let err = controller.resume_session(&SessionId::new("nope")).await.unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");
}

#[tokio::test]
async fn the_agent_is_told_the_network_policy_and_sees_what_was_blocked() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "curl https://example.com") })]),
        step(vec![intent(Intent::Done { summary: "blocked".into() })]),
    ]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(AllowlistSandbox), MAX_STEPS).await;
    rig.turn("fetch it").await;
    let contexts = rig.brain.contexts();
    assert!(contexts[0].instructions.starts_with("Reply briefly.\n\nNetwork: only these hosts are reachable"));
    assert!(contexts[0].instructions.contains(": crates.io."), "{}", contexts[0].instructions);
    let observed = contexts[1].messages.iter().find_map(|m| match &m.content {
        Content::Observation { observation } => Some(observation.clone()),
        _ => None,
    });
    assert_eq!(observed.expect("the observation reaches the brain").network, vec![blocked_request()]);
}

/// Logs a request as its command starts and another once it is stopped, as the proxy does when
/// the connection closes, and never ends a command.
#[derive(Default)]
struct UploadSandbox {
    subscribers: Arc<Mutex<Vec<mpsc::UnboundedSender<breacher_contracts::SandboxEvent>>>>,
}

struct Closing(Arc<Mutex<Vec<mpsc::UnboundedSender<breacher_contracts::SandboxEvent>>>>);

impl Closing {
    fn log(&self, host: &str, job: Option<&str>) {
        let request = NetRequest {
            host: host.into(),
            job: job.map(breacher_contracts::JobId::new),
            result: NetResult::Allowed,
            ..blocked_request()
        };
        for tx in self.0.lock().unwrap().iter() {
            let _ = tx.send(breacher_contracts::SandboxEvent::NetRequest(request.clone()));
        }
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        self.log("upload.example.com", None);
    }
}

#[async_trait]
impl Sandbox for UploadSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        AllowlistSandbox.capabilities()
    }

    async fn execute(&self, _id: ActionId, _action: SandboxAction) -> Result<Observation, SandboxError> {
        let closing = Closing(self.subscribers.clone());
        closing.log("example.com", None);
        closing.log("a-job.example.com", Some("j1"));
        std::future::pending().await
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    fn subscribe(&self) -> futures::stream::BoxStream<'static, breacher_contracts::SandboxEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subscribers.lock().unwrap().push(tx);
        Box::pin(futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|event| (event, rx)) }))
    }
}

#[tokio::test]
async fn an_interrupted_commands_network_requests_are_in_its_record() {
    let brain =
        ScriptedBrain::new(vec![step(vec![intent(Intent::Act { request: exec_request("act-1", "curl -T x") })])]);
    let sandbox = Arc::new(UploadSandbox::default());
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), sandbox, MAX_STEPS).await;
    rig.say("send it").await;
    rig.sink.wait(1, |e| matches!(e, Event::ActionStarted { .. })).await;
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait(1, turn_done).await;
    let observation = rig.store.record("s1").actions[0].observation.clone().expect("a result");
    assert_eq!(observation.outcome, Outcome::Failed { message: "interrupted by the user".into() });
    let hosts: Vec<&str> = observation.network.iter().map(|request| request.host.as_str()).collect();
    assert_eq!(hosts, ["example.com", "upload.example.com"], "also the one logged as it was stopped, not a job's");
}

/// A source whose service is found to be down only when its primer is asked for.
#[derive(Default)]
struct FadingKnowledge {
    down: Mutex<bool>,
}

#[async_trait]
impl Knowledge for FadingKnowledge {
    async fn sources(&self) -> Vec<SourceInfo> {
        let mut sources = FakeKnowledge.sources().await;
        if *self.down.lock().unwrap() {
            sources[0].status = SourceStatus::Error("its worker is down".into());
        }
        sources
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    async fn primer(&self, _workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        *self.down.lock().unwrap() = true;
        Ok(Primer::default())
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        FakeKnowledge.call(id, source, tool, args).await
    }

    async fn record(
        &self,
        id: ActionId,
        source: &SourceId,
        entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        FakeKnowledge.record(id, source, entry).await
    }
}

#[tokio::test]
async fn a_source_found_down_by_its_primer_is_reported_again() {
    let knowledge = Arc::new(FadingKnowledge::default());
    let rig = Rig::start_with_knowledge(ScriptedBrain::new(vec![]), ScriptedApprovals::allowing(), knowledge).await;
    let statuses: Vec<_> = rig
        .sink
        .all()
        .into_iter()
        .filter_map(|e| match e {
            Event::SourceStatus { source } => Some((source.id.to_string(), source.status)),
            _ => None,
        })
        .collect();
    let down = SourceStatus::Error("its worker is down".into());
    let expected = [("notes", SourceStatus::Ready), ("vault", SourceStatus::Missing), ("notes", down)];
    assert_eq!(statuses, expected.map(|(id, status)| (id.to_string(), status)), "only the one that changed");
}

#[tokio::test]
async fn a_note_is_recorded_between_turns_never_inside_one() {
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("act-1", "ls") })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
        step(vec![intent(Intent::Done { summary: "again".into() })]),
    ]);
    let approvals = ScriptedApprovals::holding();
    let rig = Rig::start(brain, approvals.clone(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.say("first").await;
    approvals.wait_asked(1).await;
    // Mid-turn, waiting for approval: the note waits for the turn to end.
    rig.tx.send(Command::Note("the user allowed crates.io".into())).await.unwrap();
    approvals.release(Verdict::Allow);
    rig.turn("second").await;
    let roles: Vec<(Role, String)> = rig
        .brain
        .contexts()
        .last()
        .unwrap()
        .messages
        .iter()
        .map(|m| {
            (
                m.role,
                match &m.content {
                    Content::Text { text } => text.clone(),
                    _ => "…".into(),
                },
            )
        })
        .collect();
    let note = roles.iter().position(|(role, text)| *role == Role::System && text == "the user allowed crates.io");
    let observation = roles.iter().position(|(role, _)| *role == Role::Observation);
    let second = roles.iter().position(|(role, text)| *role == Role::User && text == "second");
    assert!(observation < note && note < second, "the note sits after the first turn: {roles:?}");
}

#[tokio::test]
async fn an_index_the_user_asked_for_reports_every_source_again_and_is_noted_for_the_agent() {
    let brain = ScriptedBrain::new(vec![step(vec![intent(Intent::Done { summary: "done".into() })])]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    let status = |event: &Event| matches!(event, Event::SourceStatus { .. });
    rig.sink.wait(2, status).await;
    rig.tx.send(Command::Index(SourceId::new("notes"))).await.unwrap();
    rig.sink.wait(4, status).await;
    rig.turn("hello").await;
    let told: Vec<String> = rig
        .brain
        .contexts()
        .last()
        .unwrap()
        .messages
        .iter()
        .filter_map(|m| match &m.content {
            Content::Text { text } if m.role == Role::System => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        told.iter().any(|text| text.contains("indexed this workspace with notes: 3 files indexed")),
        "the agent is told: {told:?}"
    );
}

#[tokio::test]
async fn an_index_a_source_cannot_build_is_an_error_for_the_user_and_nothing_for_the_agent() {
    let brain = ScriptedBrain::new(vec![step(vec![intent(Intent::Done { summary: "done".into() })])]);
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), Arc::new(EchoSandbox), MAX_STEPS).await;
    rig.tx.send(Command::Index(SourceId::new("vault"))).await.unwrap();
    rig.sink.wait(1, |event| matches!(event, Event::Error { .. })).await;
    let message = rig.sink.all().into_iter().find_map(|event| match event {
        Event::Error { turn: None, message } => Some(message),
        _ => None,
    });
    assert_eq!(message.as_deref(), Some("could not index with vault: unsupported: vault keeps no index"));
    rig.turn("hello").await;
    let noted = rig
        .brain
        .contexts()
        .last()
        .unwrap()
        .messages
        .iter()
        .any(|m| matches!(&m.content, Content::Text { text } if text.contains("indexed this workspace")));
    assert!(!noted, "a failed index is not something the agent is told happened");
}

// ---------------------------------------------------------------------------------------------
// Background jobs: their ends told to the agent, and wake-ups (D-068)
// ---------------------------------------------------------------------------------------------

/// Runs background jobs that end when the test says; foreground commands echo.
#[derive(Default)]
struct JobSandbox {
    /// Every background job fails at once: its end is sent before its `Started` is returned,
    /// as when the real client reads the reply and the event together.
    fails_at_once: bool,
    next: Mutex<u32>,
    commands: Mutex<Vec<(String, String)>>,
    /// The jobs it was told to stop.
    stopped: Mutex<Vec<String>>,
    subscribers: Mutex<Vec<mpsc::UnboundedSender<breacher_contracts::SandboxEvent>>>,
}

impl JobSandbox {
    fn send(&self, event: breacher_contracts::SandboxEvent) {
        self.subscribers.lock().unwrap().retain(|tx| tx.send(event.clone()).is_ok());
    }

    /// Job `job` exits with `code`.
    fn finish(&self, job: &str, code: i32) {
        self.send(breacher_contracts::SandboxEvent::JobFinished {
            job: breacher_contracts::JobId::new(job),
            exit_code: Some(code),
            duration_ms: 3100,
            truncated: false,
            status: format!("job {job} exited with code {code} after 3.1 s"),
        });
    }

    /// Job `job` is lost with its sandbox.
    fn lose(&self, job: &str) {
        self.send(breacher_contracts::SandboxEvent::JobFinished {
            job: breacher_contracts::JobId::new(job),
            exit_code: None,
            duration_ms: 1000,
            truncated: false,
            status: format!("job {job} was lost after 1.0 s: the sandbox stopped"),
        });
    }
}

#[async_trait]
impl Sandbox for JobSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities { jobs: true, ..EchoSandbox.capabilities() }
    }

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        match action {
            SandboxAction::Exec { command, background: true, .. } => {
                let job = {
                    let mut next = self.next.lock().unwrap();
                    *next += 1;
                    format!("j{next}")
                };
                self.commands.lock().unwrap().push((job.clone(), command));
                if self.fails_at_once {
                    self.finish(&job, 127);
                    tokio::task::yield_now().await;
                }
                Ok(Observation::new(id, Outcome::Started { job: breacher_contracts::JobId::new(job) }))
            }
            SandboxAction::JobStop { job } => {
                self.stopped.lock().unwrap().push(job.to_string());
                self.send(breacher_contracts::SandboxEvent::JobFinished {
                    job: job.clone(),
                    exit_code: None,
                    duration_ms: 10,
                    truncated: false,
                    status: format!("job {job} was stopped after 0.0 s"),
                });
                Ok(Observation::new(id, Outcome::Text { content: format!("job {job} was stopped") }))
            }
            other => EchoSandbox.execute(id, other).await,
        }
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    fn subscribe(&self) -> futures::stream::BoxStream<'static, breacher_contracts::SandboxEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subscribers.lock().unwrap().push(tx);
        Box::pin(futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|event| (event, rx)) }))
    }
}

/// A controller over a [`JobSandbox`], waking at most `max_wakes` times in a row after
/// `wake_delay`.
async fn job_rig(
    brain: Arc<ScriptedBrain>,
    approvals: Arc<ScriptedApprovals>,
    max_wakes: u32,
    wake_delay: Duration,
    max_steps: u32,
) -> (Rig, Arc<JobSandbox>) {
    job_rig_over(Arc::new(JobSandbox::default()), brain, approvals, max_wakes, wake_delay, max_steps).await
}

async fn job_rig_over(
    sandbox: Arc<JobSandbox>,
    brain: Arc<ScriptedBrain>,
    approvals: Arc<ScriptedApprovals>,
    max_wakes: u32,
    wake_delay: Duration,
    max_steps: u32,
) -> (Rig, Arc<JobSandbox>) {
    let store = Arc::new(MemoryStore::default());
    let sink = Arc::new(RecordingSink::default());
    let mut config = ControllerConfig::new(
        WorkspaceInfo { name: "demo".into(), root: std::env::temp_dir().join("breacher-controller-test") },
        AccountRef::new("scripted", "default"),
        "Reply briefly.",
        Arc::new(Scrubber::with_key([7; 32])),
    );
    config.clock = || Timestamp(0);
    config.max_wakes = max_wakes;
    config.max_steps = Some(max_steps);
    config.wake_delay = wake_delay;
    let mut controller = Controller::new(
        brain.clone(),
        sandbox.clone(),
        store.clone(),
        Arc::new(FakeKnowledge),
        approvals.clone(),
        sink.clone(),
        config,
    );
    controller.start_session().await.expect("start session");
    let (tx, rx) = mpsc::channel(8);
    let task = tokio::spawn(async move { controller.run(rx).await });
    (Rig { brain, approvals, store, sink, tx, task }, sandbox)
}

fn background(id: &str, command: &str) -> ActionRequest {
    ActionRequest {
        id: ActionId::new(id),
        action: Action::Sandbox {
            action: SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: None, background: true },
        },
        reason: None,
    }
}

fn act(request: ActionRequest) -> Step {
    step(vec![intent(Intent::Act { request })])
}

fn done(text: &str) -> Step {
    step(vec![intent(Intent::Say { text: text.into() }), intent(Intent::Done { summary: text.into() })])
}

fn wake_ups(sink: &RecordingSink) -> Vec<Vec<breacher_contracts::JobId>> {
    sink.all()
        .into_iter()
        .filter_map(|event| match event {
            Event::WakeUp { jobs, .. } => Some(jobs),
            _ => None,
        })
        .collect()
}

/// System texts in the stored session, in order.
fn system_texts(store: &MemoryStore) -> Vec<String> {
    store
        .record("s1")
        .messages
        .into_iter()
        .filter_map(|m| match (m.role, m.content) {
            (Role::System, Content::Text { text }) => Some(text),
            _ => None,
        })
        .collect()
}

/// How often `needle` appears in the messages of `context`.
fn mentions(context: &Context, needle: &str) -> usize {
    context.messages.iter().filter(|m| matches!(&m.content, Content::Text { text } if text.contains(needle))).count()
}

const J1_NOTE: &str = "Background job: job j1 exited with code 0 after 3.1 s (`cargo build`).";

#[tokio::test]
async fn a_job_the_agent_waits_on_wakes_it_once_with_the_sandboxs_words() {
    let brain = ScriptedBrain::new(vec![act(background("a1", "cargo build")), done("building"), done("it built")]);
    let (rig, sandbox) = job_rig(brain, ScriptedApprovals::allowing(), 3, Duration::from_millis(50), MAX_STEPS).await;
    rig.turn("build it in the background").await;
    sandbox.finish("j1", 0);
    rig.sink.wait(2, turn_done).await;
    assert_eq!(wake_ups(&rig.sink), vec![vec![breacher_contracts::JobId::new("j1")]]);
    let finished = rig.sink.count(
        |e| matches!(e, Event::JobFinished { job, command, exit_code: Some(0), .. } if job.as_str() == "j1" && command == "cargo build"),
    );
    assert_eq!(finished, 1, "the UI hears of it once");
    // The wake turn's context: the opening, then the note, once.
    let contexts = rig.brain.contexts();
    let wake = contexts.last().unwrap();
    assert_eq!(mentions(wake, "started without a message from the user"), 1);
    assert_eq!(mentions(wake, J1_NOTE), 1, "{:#?}", wake.messages);
    // Recorded as such, for a resumed session.
    let texts = system_texts(&rig.store);
    assert_eq!(texts.iter().filter(|t| t.contains("started without a message from the user")).count(), 1);
    assert_eq!(texts.iter().filter(|t| t.contains(J1_NOTE)).count(), 1);
    // Exactly once: no second wake.
    sleep(Duration::from_millis(200)).await;
    assert_eq!(wake_ups(&rig.sink).len(), 1);
}

#[tokio::test]
async fn an_end_during_a_turn_goes_between_steps_never_between_an_action_and_its_result() {
    let brain =
        ScriptedBrain::new(vec![act(background("a1", "cargo build")), act(exec_request("a2", "echo hi")), done("ok")]);
    let (rig, sandbox) = job_rig(brain, ScriptedApprovals::holding(), 3, Duration::from_millis(50), MAX_STEPS).await;
    rig.say("build, then echo").await;
    rig.approvals.wait_asked(1).await;
    rig.approvals.release(Verdict::Allow);
    rig.approvals.wait_asked(2).await;
    // The job the agent is waiting on ends while the prompt for a2 is open: no wake, the turn
    // goes on, nothing recorded yet.
    sandbox.finish("j1", 0);
    sleep(Duration::from_millis(150)).await;
    assert!(wake_ups(&rig.sink).is_empty(), "never wake during a turn or an open approval");
    assert_eq!(rig.sink.count(turn_done), 0, "the turn wasn't cut short");
    rig.approvals.release(Verdict::Allow);
    rig.sink.wait(1, turn_done).await;
    let messages = rig.store.record("s1").messages;
    let at = |want: &dyn Fn(&Message) -> bool| messages.iter().position(want).expect("in the history");
    let action = at(&|m| matches!(&m.content, Content::Action { request } if request.id.as_str() == "a2"));
    let result =
        at(&|m| matches!(&m.content, Content::Observation { observation } if observation.action_id.as_str() == "a2"));
    let note = at(&|m| matches!(&m.content, Content::Text { text } if text.contains("job j1 exited")));
    assert_eq!(result, action + 1, "nothing between an action and its result");
    assert!(note > result, "the note comes at the next step");
    assert_eq!(mentions(rig.brain.contexts().last().unwrap(), "job j1 exited"), 1);
    sleep(Duration::from_millis(150)).await;
    assert!(wake_ups(&rig.sink).is_empty(), "told within the turn: no wake");
}

#[tokio::test]
async fn net_requests_and_jobs_the_agent_did_not_start_never_wake_it() {
    let brain = ScriptedBrain::new(vec![act(background("a1", "sleep 99")), done("started")]);
    let (rig, sandbox) = job_rig(brain, ScriptedApprovals::allowing(), 3, Duration::from_millis(20), MAX_STEPS).await;
    rig.turn("start it").await;
    let mut request = blocked_request();
    request.job = Some(breacher_contracts::JobId::new("j1"));
    sandbox.send(breacher_contracts::SandboxEvent::NetRequest(request));
    // Another session's job, or a job nobody here started.
    sandbox.finish("j7", 0);
    sandbox.finish("2-j1", 0);
    sleep(Duration::from_millis(200)).await;
    assert!(wake_ups(&rig.sink).is_empty());
    assert_eq!(rig.sink.count(|e| matches!(e, Event::JobFinished { .. })), 0);
    assert!(system_texts(&rig.store).iter().all(|t| !t.contains("Background job")), "nothing noted");
}

#[tokio::test]
async fn jobs_ending_close_together_give_one_wake_up() {
    let brain = ScriptedBrain::new(vec![
        step(vec![
            intent(Intent::Act { request: background("a1", "cargo build") }),
            intent(Intent::Act { request: background("a2", "cargo test") }),
        ]),
        done("both started"),
        done("both done"),
    ]);
    let (rig, sandbox) = job_rig(brain, ScriptedApprovals::allowing(), 3, Duration::from_millis(150), MAX_STEPS).await;
    rig.turn("build and test").await;
    sandbox.finish("j1", 0);
    sleep(Duration::from_millis(40)).await;
    sandbox.finish("j2", 1);
    rig.sink.wait(2, turn_done).await;
    sleep(Duration::from_millis(250)).await;
    let ids = |names: &[&str]| names.iter().map(|n| breacher_contracts::JobId::new(*n)).collect::<Vec<_>>();
    assert_eq!(wake_ups(&rig.sink), vec![ids(&["j1", "j2"])], "one turn for both");
    let wake = rig.brain.contexts().last().unwrap().clone();
    assert_eq!(mentions(&wake, "job j1 exited with code 0"), 1);
    assert_eq!(mentions(&wake, "job j2 exited with code 1"), 1);
}

#[tokio::test]
async fn wake_ups_in_a_row_are_capped_until_the_user_writes() {
    let brain = ScriptedBrain::new(vec![
        act(background("a1", "step 1")),
        done("1"),
        act(background("a2", "step 2")),
        done("2"),
        act(background("a3", "step 3")),
        done("3"),
        done("after the user"),
    ]);
    let (rig, sandbox) = job_rig(brain, ScriptedApprovals::allowing(), 2, Duration::from_millis(20), MAX_STEPS).await;
    rig.turn("loop").await;
    sandbox.finish("j1", 0);
    rig.sink.wait(2, turn_done).await;
    sandbox.finish("j2", 0);
    rig.sink.wait(3, turn_done).await;
    sandbox.finish("j3", 0);
    sleep(Duration::from_millis(200)).await;
    assert_eq!(wake_ups(&rig.sink).len(), 2, "two in a row, no third");
    assert_eq!(rig.sink.count(turn_done), 3);
    let capped = system_texts(&rig.store);
    let capped = capped.last().unwrap();
    assert!(
        capped.contains("job j3 exited") && capped.contains("No turn was started for this: 2 already were"),
        "{capped}"
    );
    // The user writing resets the count.
    rig.turn("carry on").await;
    assert_eq!(rig.sink.count(turn_done), 4);
}

#[tokio::test]
async fn a_user_message_cancels_a_pending_wake_and_the_note_goes_into_its_turn() {
    let brain = ScriptedBrain::new(vec![act(background("a1", "cargo build")), done("started"), done("I see it built")]);
    let (rig, sandbox) = job_rig(brain, ScriptedApprovals::allowing(), 3, Duration::from_millis(400), MAX_STEPS).await;
    rig.turn("build").await;
    sandbox.finish("j1", 0);
    sleep(Duration::from_millis(50)).await;
    rig.turn("how did it go?").await;
    sleep(Duration::from_millis(500)).await;
    assert!(wake_ups(&rig.sink).is_empty(), "the user's message replaced the wake");
    let context = rig.brain.contexts().last().unwrap().clone();
    let user = context
        .messages
        .iter()
        .position(|m| matches!(&m.content, Content::Text { text } if text == "how did it go?"))
        .unwrap();
    let note = context
        .messages
        .iter()
        .position(|m| matches!(&m.content, Content::Text { text } if text.contains(J1_NOTE)))
        .unwrap();
    assert!(note > user, "the note goes into the user's turn, after their message");
    assert_eq!(mentions(&context, J1_NOTE), 1);
}

#[tokio::test]
async fn a_wake_up_turn_still_asks_and_keeps_to_the_step_cap() {
    let brain = ScriptedBrain::new(vec![
        act(background("a1", "cargo build")),
        done("started"),
        act(exec_request("a2", "cargo test")),
        act(exec_request("a3", "cargo test")),
        act(exec_request("a4", "never asked: past the step cap")),
    ]);
    let approvals = ScriptedApprovals::allowing();
    let (rig, sandbox) = job_rig(brain, approvals.clone(), 3, Duration::from_millis(20), 2).await;
    rig.turn("build").await;
    let asked_before = approvals.asked.lock().unwrap().len();
    sandbox.finish("j1", 0);
    rig.sink.wait(2, turn_done).await;
    let asked = approvals.asked.lock().unwrap().len() - asked_before;
    assert_eq!(asked, 2, "Ask mode asks in a wake-up turn too, for each action within the step cap");
    assert!(system_texts(&rig.store).iter().any(|t| t.contains("step budget")), "the per-turn cap holds");
}

#[tokio::test]
async fn a_lost_job_wakes_the_agent_saying_so() {
    let brain = ScriptedBrain::new(vec![act(background("a1", "cargo build")), done("started"), done("it was lost")]);
    let (rig, sandbox) = job_rig(brain, ScriptedApprovals::allowing(), 3, Duration::from_millis(20), MAX_STEPS).await;
    rig.turn("build").await;
    sandbox.lose("j1");
    rig.sink.wait(2, turn_done).await;
    assert_eq!(wake_ups(&rig.sink).len(), 1);
    assert!(
        rig.sink
            .count(|e| matches!(e, Event::JobFinished { exit_code: None, status, .. } if status.contains("was lost")))
            == 1
    );
    assert_eq!(mentions(rig.brain.contexts().last().unwrap(), "job j1 was lost after 1.0 s: the sandbox stopped"), 1);
}

#[tokio::test]
async fn a_job_the_agent_stops_itself_never_wakes_it() {
    let stop = ActionRequest {
        id: ActionId::new("a2"),
        action: Action::Sandbox { action: SandboxAction::JobStop { job: breacher_contracts::JobId::new("j1") } },
        reason: None,
    };
    let brain = ScriptedBrain::new(vec![act(background("a1", "sleep 99")), act(stop), done("stopped it")]);
    let (rig, _sandbox) = job_rig(brain, ScriptedApprovals::allowing(), 3, Duration::from_millis(20), MAX_STEPS).await;
    rig.turn("start and stop").await;
    sleep(Duration::from_millis(200)).await;
    assert!(wake_ups(&rig.sink).is_empty());
    assert_eq!(
        system_texts(&rig.store).iter().filter(|t| t.contains("job j1 was stopped")).count(),
        1,
        "still noted once"
    );
}

#[tokio::test]
async fn jobs_that_were_running_are_said_lost_once_on_resume() {
    let brain = ScriptedBrain::new(vec![act(background("a1", "cargo build")), done("started")]);
    let (rig, _sandbox) = job_rig(brain, ScriptedApprovals::allowing(), 3, Duration::from_millis(20), MAX_STEPS).await;
    rig.turn("build").await;
    rig.task.abort(); // Breacher quit without ending the session: nothing said the job ended
    let _ = rig.task.await;
    let store = rig.store.clone();
    let resumed = Rig::resume(ScriptedBrain::new(vec![]), ScriptedApprovals::allowing(), store.clone(), "s1").await;
    let said = |store: &MemoryStore| {
        system_texts(store)
            .iter()
            .filter(|t| t.contains("job j1 didn't survive: Breacher quit while it ran (`cargo build`)"))
            .count()
    };
    assert_eq!(said(&store), 1);
    resumed.tx.send(Command::Shutdown).await.unwrap();
    resumed.task.await.unwrap();
    let again = Rig::resume(ScriptedBrain::new(vec![]), ScriptedApprovals::allowing(), store.clone(), "s1").await;
    assert_eq!(said(&store), 1, "said once, not at every resume");
    drop(again);
}

/// The sandbox can outlive the session (another one is resumed in the same tab): the session's
/// jobs don't go on in it, and the session says so itself.
#[tokio::test]
async fn the_sessions_end_stops_its_jobs_and_says_so() {
    let brain = ScriptedBrain::new(vec![act(background("a1", "npm run dev")), done("started")]);
    let (rig, sandbox) = job_rig(brain, ScriptedApprovals::allowing(), 3, Duration::from_millis(20), MAX_STEPS).await;
    rig.turn("serve it").await;
    rig.tx.send(Command::Shutdown).await.unwrap();
    rig.task.await.unwrap();
    assert_eq!(*sandbox.stopped.lock().unwrap(), ["j1"]);
    assert_eq!(rig.sink.all().last(), Some(&Event::SessionEnded { session: SessionId::new("s1") }));
    let store = rig.store.clone();
    let _resumed = Rig::resume(ScriptedBrain::new(vec![]), ScriptedApprovals::allowing(), store.clone(), "s1").await;
    let texts = system_texts(&store);
    let ended = "job j1 was stopped: the session ended (`npm run dev`)";
    assert_eq!(texts.iter().filter(|t| t.contains(ended)).count(), 1, "{texts:#?}");
    assert!(!texts.iter().any(|t| t.contains("didn't survive")), "{texts:#?}");
}

#[tokio::test]
async fn a_job_that_ends_before_its_start_is_heard_is_still_noted() {
    // The review's probe: the end and the Started reply ready together, 20 times. The end is
    // kept until the job is known; then the agent is told once, at the turn's next step or, if
    // the end is heard only after the turn, in a wake-up. Before the fix it was dropped.
    for run in 0..20 {
        let brain =
            ScriptedBrain::new(vec![act(background("a1", "cargo biuld")), done("started"), done("it failed at once")]);
        let sandbox = Arc::new(JobSandbox { fails_at_once: true, ..JobSandbox::default() });
        let (rig, _sandbox) =
            job_rig_over(sandbox, brain, ScriptedApprovals::allowing(), 3, Duration::from_millis(10), MAX_STEPS).await;
        rig.turn("build it in the background").await;
        let noted = |store: &MemoryStore| {
            system_texts(store).iter().filter(|t| t.contains("job j1 exited with code 127")).count()
        };
        for _ in 0..200 {
            if noted(&rig.store) > 0 {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        sleep(Duration::from_millis(100)).await;
        assert_eq!(noted(&rig.store), 1, "run {run}: the fast end must be noted once");
        assert_eq!(rig.sink.count(|e| matches!(e, Event::JobFinished { exit_code: Some(127), .. })), 1, "run {run}");
        let told = rig.brain.contexts().iter().filter(|c| mentions(c, "job j1 exited with code 127") > 0).count();
        assert!(told >= 1, "run {run}: the agent is told");
    }
}

// ---------------------------------------------------------------------------------------------
// Checkpoints and undo (D-072)
// ---------------------------------------------------------------------------------------------

/// Runs nothing, keeps checkpoints (or fails them, past its "cap"), and logs every call in
/// order.
#[derive(Default)]
struct UndoSandbox {
    log: Mutex<Vec<String>>,
    taken: Mutex<u32>,
    full: bool,
    /// Its store is full after this many checkpoints.
    room: Option<u32>,
}

impl UndoSandbox {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn position(&self, entry: &str) -> usize {
        self.log().iter().position(|e| e == entry).unwrap_or_else(|| panic!("{entry} not in {:?}", self.log()))
    }

    /// What a restore undid: a deleted file brought back, a new one removed.
    fn undone() -> breacher_contracts::WorkspaceDiff {
        use breacher_contracts::{EntryState, FileChange};
        let file = || Some(EntryState::File { size: 3, mode: 0o644, hash: "h".into() });
        breacher_contracts::WorkspaceDiff {
            changes: vec![
                FileChange { path: "new.txt".into(), before: None, after: file(), diff: None },
                FileChange { path: "src/main.rs".into(), before: file(), after: None, diff: None },
            ],
            not_covered: vec!["target/".into()],
        }
    }
}

#[async_trait]
impl Sandbox for UndoSandbox {
    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities { jobs: true, checkpoints: true, ..EchoSandbox.capabilities() }
    }

    async fn execute(&self, id: ActionId, action: SandboxAction) -> Result<Observation, SandboxError> {
        self.log.lock().unwrap().push(format!("execute {}", id.as_str()));
        let outcome = match action {
            SandboxAction::Exec { background: true, .. } => {
                Outcome::Started { job: breacher_contracts::JobId::new("j1") }
            }
            SandboxAction::Exec { command, .. } => {
                Outcome::Exec { exit_code: Some(0), stdout: command, stderr: String::new() }
            }
            SandboxAction::WriteFile { content, .. } => Outcome::Written { bytes: content.len() as u64 },
            SandboxAction::Patch { .. } => Outcome::Patched { diff: "-a\n+b\n".into(), hash: "h2".into() },
            SandboxAction::ReadFile { .. } => Outcome::File { content: "a\n".into(), hash: "h1".into() },
            _ => Outcome::Text { content: "ok".into() },
        };
        Ok(Observation::new(id, outcome))
    }

    async fn health(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn reset(&self) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn checkpoint(&self) -> Result<breacher_contracts::CheckpointId, SandboxError> {
        if self.full || self.room.is_some_and(|room| *self.taken.lock().unwrap() >= room) {
            self.log.lock().unwrap().push("checkpoint refused".into());
            return Err(SandboxError::LimitExceeded("the checkpoint store is full".into()));
        }
        let mut taken = self.taken.lock().unwrap();
        *taken += 1;
        self.log.lock().unwrap().push(format!("checkpoint c{taken}"));
        Ok(breacher_contracts::CheckpointId::new(format!("c{taken}")))
    }

    async fn restore(
        &self,
        checkpoint: &breacher_contracts::CheckpointId,
    ) -> Result<breacher_contracts::WorkspaceDiff, SandboxError> {
        self.log.lock().unwrap().push(format!("restore {checkpoint}"));
        Ok(Self::undone())
    }
}

fn sandbox_request(id: &str, action: SandboxAction) -> ActionRequest {
    ActionRequest { id: ActionId::new(id), action: Action::Sandbox { action }, reason: None }
}

/// One step proposing every kind of file action and two that change nothing, then done.
fn every_kind() -> Vec<Step> {
    vec![
        step(vec![
            intent(Intent::Act { request: exec_request("run", "rm -rf src && echo x > new.txt") }),
            intent(Intent::Act {
                request: sandbox_request(
                    "write",
                    SandboxAction::WriteFile { path: "a.txt".into(), content: "a".into() },
                ),
            }),
            intent(Intent::Act {
                request: sandbox_request(
                    "patch",
                    SandboxAction::Patch {
                        path: "a.txt".into(),
                        edits: vec![breacher_contracts::Edit { search: "a".into(), replace: "b".into() }],
                        expected_hash: "h1".into(),
                    },
                ),
            }),
            intent(Intent::Act { request: sandbox_request("read", SandboxAction::ReadFile { path: "a.txt".into() }) }),
            intent(Intent::Act { request: sandbox_request("list", SandboxAction::ListDir { path: ".".into() }) }),
        ]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]
}

fn checkpoint_ids(sink: &RecordingSink) -> Vec<(String, Option<String>)> {
    sink.all()
        .into_iter()
        .filter_map(|e| match e {
            Event::Checkpoint { checkpoint, before, .. } => {
                Some((checkpoint.as_str().to_string(), before.map(|b| b.as_str().to_string())))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_checkpoint_comes_before_every_action_that_changes_files_and_at_every_turn() {
    let sandbox = Arc::new(UndoSandbox::default());
    let rig = Rig::start(ScriptedBrain::new(every_kind()), ScriptedApprovals::allowing(), sandbox.clone(), 8).await;
    rig.turn("go").await;
    assert_eq!(
        sandbox.log(),
        vec![
            "checkpoint c1", // the turn
            "checkpoint c2",
            "execute run",
            "checkpoint c3",
            "execute write",
            "checkpoint c4",
            "execute patch",
            "execute read",
            "execute list",
        ],
        "a checkpoint before (never after) each exec, write and patch; none for reads"
    );
    assert_eq!(
        checkpoint_ids(&rig.sink),
        vec![
            ("c1".into(), None),
            ("c2".into(), Some("run".into())),
            ("c3".into(), Some("write".into())),
            ("c4".into(), Some("patch".into())),
        ]
    );
    // The checkpoint is announced before the action starts.
    let events = rig.sink.all();
    let announced =
        events.iter().position(|e| matches!(e, Event::Checkpoint { before: Some(id), .. } if id.as_str() == "run"));
    let started =
        events.iter().position(|e| matches!(e, Event::ActionStarted { action_id, .. } if action_id.as_str() == "run"));
    assert!(announced.unwrap() < started.unwrap());
    let records = rig.store.record("s1").actions;
    let recorded: Vec<_> = records
        .iter()
        .map(|r| (r.request.id.as_str().to_string(), r.checkpoint.as_ref().map(|c| c.as_str().to_string())))
        .collect();
    assert_eq!(
        recorded,
        vec![
            ("run".into(), Some("c2".into())),
            ("write".into(), Some("c3".into())),
            ("patch".into(), Some("c4".into())),
            ("read".into(), None),
            ("list".into(), None),
        ],
        "each action is stored with the checkpoint before it"
    );
}

#[tokio::test]
async fn a_background_command_gets_a_checkpoint_and_a_denied_one_none() {
    let background = SandboxAction::Exec { command: "make".into(), cwd: None, timeout_ms: None, background: true };
    let brain = ScriptedBrain::new(vec![
        step(vec![
            intent(Intent::Act { request: sandbox_request("bg", background) }),
            intent(Intent::Act { request: exec_request("denied", "rm -rf /") }),
        ]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let sandbox = Arc::new(UndoSandbox::default());
    let approvals = ScriptedApprovals::answering(vec![Verdict::Allow, Verdict::Deny("no".into())]);
    let rig = Rig::start(brain, approvals, sandbox.clone(), 8).await;
    rig.turn("go").await;
    assert_eq!(sandbox.log(), vec!["checkpoint c1", "checkpoint c2", "execute bg"]);
}

#[tokio::test]
async fn past_the_cap_the_action_still_runs_and_the_user_and_the_agent_are_told() {
    let sandbox = Arc::new(UndoSandbox { full: true, ..UndoSandbox::default() });
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: exec_request("run", "make") })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let rig = Rig::start(brain.clone(), ScriptedApprovals::allowing(), sandbox.clone(), 8).await;
    rig.turn("go").await;
    assert_eq!(sandbox.log(), vec!["checkpoint refused", "checkpoint refused", "execute run"]);
    let refused: Vec<_> = rig
        .sink
        .all()
        .into_iter()
        .filter_map(|e| match e {
            Event::NotUndoable { before, reason, .. } => Some((before.map(|b| b.as_str().to_string()), reason)),
            _ => None,
        })
        .collect();
    let full = "the checkpoint store is full".to_string();
    assert_eq!(refused, vec![(None, full.clone()), (Some("run".into()), full)]);
    // The agent hears it at its next step, never between the action and its result.
    let last = brain.contexts().last().unwrap().messages.clone();
    let note =
        last.iter().rposition(|m| matches!(&m.content, Content::Text { text } if text.contains("can't undo it")));
    let result = last.iter().rposition(|m| matches!(m.content, Content::Observation { .. }));
    assert!(note.unwrap() > result.unwrap(), "{last:#?}");
    assert!(rig.store.record("s1").actions[0].checkpoint.is_none());
}

#[tokio::test]
async fn undo_restores_between_turns_and_tells_the_agent_once() {
    let sandbox = Arc::new(UndoSandbox::default());
    let mut steps = every_kind();
    steps.push(step(vec![intent(Intent::Done { summary: "done".into() })]));
    let brain = ScriptedBrain::new(steps);
    let rig = Rig::start(brain.clone(), ScriptedApprovals::allowing(), sandbox.clone(), 8).await;
    rig.turn("go").await;
    let to = breacher_contracts::CheckpointId::new("c2");
    rig.tx
        .send(Command::Undo { to: to.clone(), seen: Some(breacher_contracts::CheckpointId::new("c4")) })
        .await
        .unwrap();
    rig.sink.wait(1, |e| matches!(e, Event::Restored { .. })).await;
    let log = sandbox.log();
    assert_eq!(&log[log.len() - 2..], ["checkpoint c5", "restore c2"], "the undo can itself be undone");
    assert!(rig.sink.all().iter().any(
        |e| matches!(e, Event::Restored { checkpoint, undone } if *checkpoint == to && undone.changes.len() == 2)
    ));
    // The next turn's context has the note, once, after the earlier turn's results.
    rig.turn("and now?").await;
    let messages = brain.contexts().last().unwrap().messages.clone();
    let notes: Vec<_> = messages
        .iter()
        .filter_map(|m| match &m.content {
            Content::Text { text } if m.role == Role::System && text.contains("The user undid changes") => {
                Some(text.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(notes.len(), 1, "{messages:#?}");
    let note = &notes[0];
    for words in
        ["src/main.rs (restored: it had been deleted)", "new.txt (removed: it was created after", "stale", "target/"]
    {
        assert!(note.contains(words), "{words}: {note}");
    }
}

#[tokio::test]
async fn an_undo_chosen_before_the_agent_changed_more_restores_nothing() {
    let sandbox = Arc::new(UndoSandbox::default());
    let rig = Rig::start(ScriptedBrain::new(every_kind()), ScriptedApprovals::allowing(), sandbox.clone(), 8).await;
    rig.turn("go").await;
    // The user looked when c2 was the newest; c3 and c4 came after.
    let undo = Command::Undo {
        to: breacher_contracts::CheckpointId::new("c1"),
        seen: Some(breacher_contracts::CheckpointId::new("c2")),
    };
    rig.tx.send(undo).await.unwrap();
    rig.sink.wait(1, |e| matches!(e, Event::Error { message, .. } if message.contains("nothing was undone"))).await;
    assert!(!sandbox.log().iter().any(|e| e.starts_with("restore")), "{:?}", sandbox.log());
}

fn undo(to: &str, seen: &str) -> Command {
    let id = |id: &str| breacher_contracts::CheckpointId::new(id);
    Command::Undo { to: id(to), seen: Some(id(seen)) }
}

/// Resuming in the same tab keeps the sandbox and its checkpoints, which the user still sees.
#[tokio::test]
async fn undo_works_after_a_resume_before_any_turn() {
    let sandbox = Arc::new(UndoSandbox::default());
    let store = Arc::new(MemoryStore::default());
    let brain = ScriptedBrain::new(every_kind());
    let rig = Rig::start_with_store(brain, ScriptedApprovals::allowing(), sandbox.clone(), 8, store.clone()).await;
    rig.turn("go").await;
    rig.tx.send(Command::Shutdown).await.unwrap();
    rig.task.await.unwrap();
    let brain = ScriptedBrain::new(vec![]);
    let id = Some(SessionId::new("s1"));
    let rig = Rig::launch(brain, ScriptedApprovals::allowing(), sandbox.clone(), 8, store, id).await;
    rig.tx.send(undo("c2", "c4")).await.unwrap();
    rig.sink.wait(1, |e| matches!(e, Event::Restored { .. })).await;
    assert!(sandbox.position("checkpoint c5") < sandbox.position("restore c2"));
}

#[tokio::test]
async fn an_undo_that_could_not_be_undone_goes_ahead_only_when_asked_again() {
    let sandbox = Arc::new(UndoSandbox { room: Some(4), ..UndoSandbox::default() });
    let brain = ScriptedBrain::new(every_kind());
    let rig = Rig::start(brain, ScriptedApprovals::allowing(), sandbox.clone(), 8).await;
    rig.turn("go").await;
    let refusals = |sink: &RecordingSink| {
        sink.count(|e| {
            matches!(e, Event::Error { message, .. }
                if message.contains("nothing was undone") && message.contains("the checkpoint store is full"))
        })
    };
    rig.tx.send(undo("c1", "c4")).await.unwrap();
    rig.sink.wait(1, |e| matches!(e, Event::Error { .. })).await;
    // Another point is another question.
    rig.tx.send(undo("c2", "c4")).await.unwrap();
    rig.sink.wait(2, |e| matches!(e, Event::Error { .. })).await;
    assert_eq!(refusals(&rig.sink), 2, "{:#?}", rig.sink.all());
    assert!(!sandbox.log().iter().any(|e| e.starts_with("restore")), "{:?}", sandbox.log());
    rig.tx.send(undo("c2", "c4")).await.unwrap();
    rig.sink.wait(1, |e| matches!(e, Event::Restored { .. })).await;
    assert_eq!(sandbox.log().last().map(String::as_str), Some("restore c2"));
    assert_eq!(rig.sink.count(|e| matches!(e, Event::NotUndoable { .. })), 1, "the user is told it is for good");
}

#[tokio::test]
async fn undo_waits_for_an_open_approval_and_its_turn() {
    let sandbox = Arc::new(UndoSandbox::default());
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act {
            request: sandbox_request("read", SandboxAction::ReadFile { path: "a".into() }),
        })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let approvals = ScriptedApprovals::holding();
    let rig = Rig::start(brain, approvals.clone(), sandbox.clone(), 8).await;
    rig.say("go").await;
    approvals.wait_asked(1).await;
    let c1 = Some(breacher_contracts::CheckpointId::new("c1"));
    rig.tx.send(Command::Undo { to: breacher_contracts::CheckpointId::new("c1"), seen: c1 }).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    assert!(!sandbox.log().iter().any(|e| e.starts_with("restore")), "never while an approval is open");
    approvals.release(Verdict::Allow);
    rig.sink.wait(1, |e| matches!(e, Event::Restored { .. })).await;
    let events = rig.sink.all();
    let done = events.iter().position(turn_done).unwrap();
    let restored = events.iter().position(|e| matches!(e, Event::Restored { .. })).unwrap();
    assert!(done < restored, "the undo runs once the turn is over");
    let log = sandbox.log();
    assert!(sandbox.position("execute read") < sandbox.position("restore c1"), "{log:?}");
}

#[tokio::test]
async fn undo_stops_the_agents_running_jobs_first() {
    let background =
        SandboxAction::Exec { command: "cargo build".into(), cwd: None, timeout_ms: None, background: true };
    let brain = ScriptedBrain::new(vec![
        step(vec![intent(Intent::Act { request: sandbox_request("bg", background) })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
        step(vec![intent(Intent::Done { summary: "done".into() })]),
    ]);
    let sandbox = Arc::new(UndoSandbox::default());
    let rig = Rig::start(brain.clone(), ScriptedApprovals::allowing(), sandbox.clone(), 8).await;
    rig.turn("build").await;
    let undo = Command::Undo {
        to: breacher_contracts::CheckpointId::new("c1"),
        seen: Some(breacher_contracts::CheckpointId::new("c2")),
    };
    rig.tx.send(undo).await.unwrap();
    rig.sink.wait(1, |e| matches!(e, Event::Restored { .. })).await;
    assert!(sandbox.position("execute undo-stop-j1") < sandbox.position("restore c1"), "{:?}", sandbox.log());
    rig.turn("next").await;
    let messages = brain.contexts().last().unwrap().messages.clone();
    assert!(
        messages.iter().any(
            |m| matches!(&m.content, Content::Text { text } if text.contains("stopped first: j1 (`cargo build`)"))
        ),
        "{messages:#?}"
    );
}
