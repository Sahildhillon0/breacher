//! Controller events and permission requests use the same queue so a request cannot
//! overtake its proposal, nor a prompt response its final tool update.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use breacher_contracts::{
    Action, ActionId, ActionRequest, ApprovalPort, ApprovedBy, Asking, Content, Decision, Event, EventSink, Message,
    Observation, Outcome, Plan, PlanOutcome, PlanVerdict, Role, SandboxAction, Verdict,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{session::Session, success};
use crate::audit::{fenced, result_words};
use crate::ports::AutoApprove;

pub(super) enum Notice {
    Event(Box<Event>),
    Permission(Subject, oneshot::Sender<bool>),
}

pub(super) enum Subject {
    Action(Value),
    Plan(Value),
}

pub(super) struct Ports {
    pub key: String,
    pub tx: mpsc::UnboundedSender<(String, Notice)>,
    pub auto: AutoApprove,
    /// Counts switches into LOCKED. An answer to a request asked before the latest switch
    /// is refused, as the TUI refuses open prompts when LOCKED begins (Stage 14).
    pub locks: Arc<AtomicU64>,
}

/// Why a request answered after the editor switched to LOCKED is refused.
pub(super) const LOCKED: &str = "LOCKED mode began while this was waiting for the editor";

impl EventSink for Ports {
    fn emit(&self, event: Event) {
        // ACP can't retract raw deltas. Only the complete Message has been scrubbed.
        if matches!(event, Event::TextDelta { .. }) {
            return;
        }
        let _ = self.tx.send((self.key.clone(), Notice::Event(Box::new(event))));
    }
}

impl Ports {
    /// `Err` when the editor switched to LOCKED while the request was open.
    async fn permission(&self, subject: Subject) -> Result<bool, ()> {
        let before = self.locks.load(Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        let allowed =
            self.tx.send((self.key.clone(), Notice::Permission(subject, tx))).is_ok() && matches!(rx.await, Ok(true));
        if self.locks.load(Ordering::SeqCst) != before { Err(()) } else { Ok(allowed) }
    }
}

#[async_trait]
impl ApprovalPort for Ports {
    async fn ask(&self, request: &ActionRequest, reason: &str, asking: Asking) -> Verdict {
        self.decide(request, reason, asking).await.verdict
    }

    async fn decide(&self, request: &ActionRequest, reason: &str, asking: Asking) -> Decision {
        if asking == Asking::ByMode && self.auto.is_on() {
            return Decision { verdict: Verdict::Allow, by: Some(ApprovedBy::Auto) };
        }
        let mut call = tool(request);
        call["content"] = json!([text(reason), text(&call["rawInput"].to_string())]);
        let verdict = match self.permission(Subject::Action(call)).await {
            Ok(true) => Verdict::Allow,
            Ok(false) => Verdict::Deny("Not approved by editor".into()),
            Err(()) => Verdict::Deny(LOCKED.into()),
        };
        Decision { verdict, by: Some(ApprovedBy::User) }
    }

    async fn ask_plan(&self, plan: &Plan) -> PlanVerdict {
        let call = json!({"title":format!("Approve entire plan: {}",plan.summary),
            "kind":"think","status":"pending","rawInput":plan,"content":[text(&json!(plan).to_string())]});
        if self.permission(Subject::Plan(call)).await == Ok(true) {
            PlanVerdict::Approved(plan.clone())
        } else {
            PlanVerdict::Rejected
        }
    }
}

fn text(s: &str) -> Value {
    json!({"type":"content","content":{"type":"text","text":s}})
}

fn describe(action: &Action) -> (&'static str, String) {
    match action {
        Action::Subagent { task } => ("other", format!("Worker: {task}")),
        Action::Sandbox { action } => match action {
            SandboxAction::Exec { command, .. } => ("execute", command.clone()),
            SandboxAction::WriteFile { path, .. } => ("edit", format!("Write {path}")),
            SandboxAction::Patch { path, .. } => ("edit", format!("Patch {path}")),
            SandboxAction::ReadFile { path } => ("read", format!("Read {path}")),
            SandboxAction::ListDir { path } => ("search", format!("List {path}")),
            _ => ("other", format!("{:?}", action.kind())),
        },
        Action::Knowledge { action } => (
            "other",
            match action {
                breacher_contracts::KnowledgeAction::Call { source, tool, .. } => format!("{source}.{tool}"),
                breacher_contracts::KnowledgeAction::Record { source, .. } => format!("Record in {source}"),
            },
        ),
        Action::Unavailable { tool, .. } => ("other", tool.clone()),
    }
}

fn tool(request: &ActionRequest) -> Value {
    let (kind, title) = describe(&request.action);
    json!({"toolCallId":request.id,"title":title,"kind":kind,"status":"pending","rawInput":request.action})
}

pub(super) struct View {
    root: PathBuf,
    actions: HashMap<ActionId, Action>,
    plan: Option<Plan>,
    plan_call: Option<String>,
}

impl View {
    pub fn new(root: PathBuf) -> Self {
        Self { root, actions: HashMap::new(), plan: None, plan_call: None }
    }

    // Use the controller's inputs and observations only. In particular, don't open
    // a model-supplied path on the host to recover the old contents of a file.
    fn content(&mut self, observation: &Observation) -> Vec<Value> {
        let mut parts = Vec::new();
        if let Some(Action::Sandbox { action }) = self.actions.remove(&observation.action_id) {
            match (action, &observation.outcome) {
                (SandboxAction::WriteFile { path, content }, Outcome::Written { .. }) => {
                    parts.push(json!({"type":"diff","path":self.root.join(path),"newText":content}));
                }
                (SandboxAction::Patch { path, edits, .. }, Outcome::Patched { diff, .. }) => {
                    for edit in edits {
                        parts.push(json!({"type":"diff","path":self.root.join(&path),"oldText":edit.search,"newText":edit.replace}));
                    }
                    parts.push(text(diff));
                }
                _ => {}
            }
        }
        if parts.is_empty() {
            // Editors show this as Markdown, and it is whatever a command or a file says.
            let words = result_words(observation);
            parts.push(text(&if words.trim().is_empty() { "(empty)".into() } else { fenced(&words) }));
        } else {
            parts.extend(observation.warnings.iter().map(|warning| text(&format!("Breacher: {warning}"))));
        }
        parts
    }

    fn entries(&self, active: Option<&str>, finished: bool) -> Value {
        let Some(plan) = &self.plan else { return json!([]) };
        let current = active.and_then(|id| plan.steps.iter().position(|s| s.id() == id));
        plan.steps
            .iter()
            .enumerate()
            .map(|(i, step)| {
                let status = if finished || current.is_some_and(|j| i < j) {
                    "completed"
                } else if current == Some(i) {
                    "in_progress"
                } else {
                    "pending"
                };
                json!({"content":describe(&step.action()).1,"priority":"medium","status":status})
            })
            .collect()
    }
}

impl Session {
    pub fn notice(
        &mut self,
        key: &str,
        notice: Notice,
        sequence: u64,
        send: &mut impl FnMut(Value) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut update = |body: Value| {
            send(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":key,"update":body}}))
        };
        let view = &mut self.view;
        let event = match notice {
            Notice::Event(e) => *e,
            Notice::Permission(subject, reply) => {
                if self.cancelled || reply.is_closed() {
                    return Ok(());
                }
                let id = json!(format!("permission-{sequence}"));
                let call = match subject {
                    Subject::Action(call) => call,
                    Subject::Plan(mut call) => {
                        let Some(plan) = &view.plan_call else { return Ok(()) };
                        call["toolCallId"] = json!(plan);
                        call
                    }
                };
                self.pending = Some((id.clone(), reply));
                return send(json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission",
                "params":{"sessionId":key,"toolCall":call,"options":[
                    {"optionId":"allow","name":"Allow once","kind":"allow_once"},
                    {"optionId":"deny","name":"Reject","kind":"reject_once"}
                ]}}));
            }
        };
        let message =
            |text: String| json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}});
        match event {
            Event::Message { message: m, .. } if m.role == Role::Agent => {
                if let Content::Text { text } = m.content {
                    update(message(text))?;
                }
                Ok(())
            }
            // Why the turn ends before its work does: a budget, or the provider. The other notes
            // of the system are for the model.
            Event::Message { message: Message { role: Role::System, content: Content::Text { text }, .. }, .. }
                if text.starts_with("stopped: ") =>
            {
                update(message(format!("\n\nBreacher {text}")))
            }
            Event::ActionProposed { request, .. } => {
                let mut call = tool(&request);
                call["sessionUpdate"] = json!("tool_call");
                view.actions.insert(request.id, request.action);
                update(call)
            }
            Event::ActionStarted { action_id, .. } => {
                update(json!({"sessionUpdate":"tool_call_update","toolCallId":action_id,"status":"in_progress"}))
            }
            Event::ActionFinished { observation, .. } => {
                let failed = match &observation.outcome {
                    Outcome::Denied { .. } | Outcome::Failed { .. } => true,
                    Outcome::Exec { exit_code, .. } => *exit_code != Some(0),
                    _ => false,
                };
                let content = view.content(&observation);
                update(json!({"sessionUpdate":"tool_call_update","toolCallId":observation.action_id,
                    "status":if failed {"failed"}else{"completed"},"content":content,"rawOutput":observation.outcome}))
            }
            Event::PlanProposed { plan, .. } => {
                let id = format!("plan-{sequence}");
                update(
                    json!({"sessionUpdate":"tool_call","toolCallId":id,"kind":"think","status":"pending","title":plan.summary}),
                )?;
                view.plan_call = Some(id);
                view.plan = Some(plan);
                update(json!({"sessionUpdate":"plan","entries":view.entries(None,false)}))
            }
            Event::PlanStepStarted { step, .. } => {
                update(json!({"sessionUpdate":"plan","entries":view.entries(Some(&step),false)}))
            }
            Event::PlanEnded { outcome, .. } => {
                if let Some(id) = view.plan_call.take() {
                    let done = outcome == PlanOutcome::Finished;
                    let entries = if done { view.entries(None, true) } else { json!([]) };
                    update(json!({"sessionUpdate":"plan","entries":entries}))?;
                    update(json!({"sessionUpdate":"tool_call_update","toolCallId":id,
                        "status":if done {"completed"}else{"failed"},"rawOutput":outcome}))?;
                    view.plan = None;
                }
                Ok(())
            }
            Event::Error { message: why, .. } => update(message(format!("Breacher: {why}"))),
            Event::TurnDone { .. } => {
                self.pending = None;
                if let Some(id) = self.prompt.take() {
                    send(success(&id, json!({"stopReason":if self.cancelled {"cancelled"}else{"end_turn"}})))?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}
