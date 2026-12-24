//! Fakes for the brain contract.

use async_trait::async_trait;
use serde_json::json;

use breacher_contracts::{
    Action, ActionId, ActionRequest, Brain, BrainError, BrainEvent, BrainInfo, BrainStream, Context, Intent,
    KnowledgeAction, Outcome, Role, SandboxAction, SandboxActionKind, SourceId, Usage,
};

/// A deterministic, stateless brain fake.
///
/// It decides from the last message in the [`Context`]: a user message triggers a scripted
/// knowledge lookup, the resulting knowledge observation triggers a scripted sandbox exec, the
/// sandbox result closes the turn, and a denial short-circuits with a skip. While planning (plan
/// mode, #2), the knowledge observation is followed by a one-step plan running that exec
/// instead, which the user approves.
pub struct ScriptedBrain;

impl ScriptedBrain {
    /// The scripted intent sequence for one think step, derived only from the context.
    fn next_intents(&self, context: &Context) -> Vec<Intent> {
        let Some(last) = context.messages.last() else {
            return vec![Intent::Say { text: "I am listening.".into() }];
        };
        if last.role == Role::User {
            let text = match &last.content {
                breacher_contracts::Content::Text { text } => text.clone(),
                _ => "the user".into(),
            };
            // Only what is offered (the brain contract): without the notes search, go straight
            // to the command, or the plan, or just answer.
            let offered = context.knowledge_tools.iter().any(|t| t.source.as_str() == "notes" && t.name == "search");
            if !offered {
                return Self::after_lookup(context, "I can't look anything up here.");
            }
            return vec![Intent::Act {
                request: ActionRequest {
                    id: ActionId::new(format!("act-{}-{}", context.session, context.messages.len())),
                    action: Action::Knowledge {
                        action: KnowledgeAction::Call {
                            source: SourceId::new("notes"),
                            tool: "search".into(),
                            args: json!({ "query": text }),
                        },
                    },
                    reason: Some("search notes".into()),
                },
            }];
        }
        if last.role == Role::Observation {
            let breacher_contracts::Content::Observation { observation } = &last.content else {
                return vec![Intent::Done { summary: "end".into() }];
            };
            // Branch on the action this observation answers, not on how it failed: a failed
            // action must end the turn instead of sending the agent down the same script again.
            let request = context
                .messages
                .iter()
                .rev()
                .find_map(|m| match &m.content {
                    breacher_contracts::Content::Action { request } => Some(request.clone()),
                    _ => None,
                })
                .filter(|r| r.id == observation.action_id);
            if let Some(request) = &request {
                if let Outcome::Denied { reason } = &observation.outcome {
                    return vec![
                        Intent::Say { text: format!("okay, skipping that: {reason}") },
                        Intent::Done { summary: "denied".into() },
                    ];
                }
                if let Action::Sandbox { action: SandboxAction::Exec { command, .. } } = &request.action {
                    return Self::after_exec(&observation.outcome, command);
                }
                // The knowledge lookup answered; run the scripted sandbox exec, or plan it.
                return Self::after_lookup(context, "I looked into that.");
            }
            // The observation does not answer a known action; close the turn.
            return vec![Intent::Done { summary: "no matching action".into() }];
        }
        vec![Intent::Done { summary: "nothing to do".into() }]
    }

    /// Closes the turn after a scripted sandbox exec, whether it succeeded or failed.
    fn after_exec(outcome: &Outcome, command: &str) -> Vec<Intent> {
        if matches!(outcome, Outcome::Exec { .. }) {
            vec![
                Intent::Say { text: "The command finished.".into() },
                Intent::Done { summary: "sandbox exec done".into() },
            ]
        } else {
            vec![
                Intent::Say { text: format!("The command failed: {command}") },
                Intent::Done { summary: "sandbox exec failed".into() },
            ]
        }
    }

    /// After the lookup (or without one): plan the command while planning, run it when `exec`
    /// is offered, else just say so.
    fn after_lookup(context: &Context, said: &str) -> Vec<Intent> {
        if context.planning {
            return vec![
                Intent::Say { text: format!("{said} Here is the plan.") },
                Intent::Plan { plan: Self::plan() },
            ];
        }
        if context.sandbox_actions.contains(&SandboxActionKind::Exec) {
            return vec![Intent::Say { text: said.into() }, Intent::Act { request: Self::exec_request(context) }];
        }
        vec![Intent::Say { text: said.into() }, Intent::Done { summary: "nothing to run".into() }]
    }

    /// The plan the fake brain proposes while planning: the scripted exec, as one step.
    fn plan() -> breacher_contracts::Plan {
        breacher_contracts::Plan {
            summary: "Run the command in the sandbox.".into(),
            steps: vec![breacher_contracts::PlanStep::Exec {
                id: "s1".into(),
                command: "echo hello from the sandbox".into(),
                cwd: None,
                timeout_ms: Some(5_000),
                expect: Some("it prints a greeting".into()),
                expect_failure: false,
            }],
        }
    }

    /// The scripted sandbox exec the fake brain proposes after a knowledge lookup.
    fn exec_request(context: &Context) -> ActionRequest {
        ActionRequest {
            id: ActionId::new(format!("act-{}-{}", context.session, context.messages.len())),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "echo hello from the sandbox".into(),
                    cwd: None,
                    timeout_ms: Some(5_000),
                    background: false,
                },
            },
            reason: Some("run the command".into()),
        }
    }
}

#[async_trait]
impl Brain for ScriptedBrain {
    fn describe(&self) -> BrainInfo {
        BrainInfo { provider: "scripted".into(), model: "scripted-1".into(), context_window: None }
    }

    async fn think(&self, context: Context) -> Result<BrainStream, BrainError> {
        let intents = self.next_intents(&context);
        let mut events: Vec<Result<BrainEvent, BrainError>> = Vec::new();
        for intent in intents {
            let intent_for_event = intent.clone();
            if let Intent::Say { text } = &intent {
                events.push(Ok(BrainEvent::TextDelta { text: text.clone() }));
            }
            events.push(Ok(BrainEvent::Intent { intent: intent_for_event }));
        }
        events.push(Ok(BrainEvent::Usage { usage: Usage::default() }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use breacher_contracts::AccountRef;
    use breacher_contracts::conformance::brain::run;
    use breacher_contracts::{
        Action, ActionId, ActionRequest, Brain, BrainEvent, Content, Context, Intent, KnowledgeAction, Message,
        Observation, Outcome, Role, SandboxAction, SessionId, SourceId, Timestamp,
    };

    use super::ScriptedBrain;

    const T: Timestamp = Timestamp(1_000);

    fn context(messages: Vec<Message>) -> Context {
        Context {
            session: SessionId::new("s1"),
            account: AccountRef::new("scripted", "default"),
            model: None,
            instructions: "Reply with one short sentence.".into(),
            primer: Default::default(),
            messages,
            sandbox_actions: breacher_contracts::SandboxActionKind::ALL.to_vec(),
            knowledge_tools: vec![breacher_contracts::ToolSpec {
                source: SourceId::new("notes"),
                name: "search".into(),
                description: "Search notes.".into(),
                input_schema: serde_json::json!({ "type": "object" }),
                mutating: false,
            }],
            planning: false,
            subagents: true,
            limits: Default::default(),
        }
    }

    #[test]
    fn while_planning_it_proposes_a_plan_instead_of_running_the_command() {
        let lookup = ActionRequest {
            id: ActionId::new("act-s1-1"),
            action: Action::Knowledge {
                action: KnowledgeAction::Call {
                    source: SourceId::new("notes"),
                    tool: "search".into(),
                    args: serde_json::json!({ "query": "x" }),
                },
            },
            reason: None,
        };
        let mut planning = context(vec![
            user("x"),
            Message { role: Role::Agent, content: Content::Action { request: lookup }, at: T },
            Message {
                role: Role::Observation,
                content: Content::Observation {
                    observation: Observation::new(ActionId::new("act-s1-1"), Outcome::Text { content: "notes".into() }),
                },
                at: T,
            },
        ]);
        planning.planning = true;
        let intents = ScriptedBrain.next_intents(&planning);
        assert!(matches!(intents.last(), Some(Intent::Plan { plan }) if plan.steps.len() == 1), "{intents:?}");
        // Offered nothing: it only answers.
        let mut bare = context(vec![user("x")]);
        bare.sandbox_actions.clear();
        bare.knowledge_tools.clear();
        assert!(matches!(ScriptedBrain.next_intents(&bare).last(), Some(Intent::Done { .. })));
    }

    fn user(text: &str) -> Message {
        Message::text(Role::User, text, T)
    }

    fn agent_action(request: ActionRequest) -> Message {
        Message { role: Role::Agent, content: Content::Action { request }, at: T }
    }

    fn observation(action_id: ActionId, outcome: Outcome) -> Message {
        Message {
            role: Role::Observation,
            content: Content::Observation { observation: Observation::new(action_id, outcome) },
            at: T,
        }
    }

    async fn plan(context: Context) -> Vec<Intent> {
        let mut stream = ScriptedBrain.think(context).await.expect("think");
        let mut intents = Vec::new();
        while let Some(event) = stream.next().await {
            if let BrainEvent::Intent { intent } = event.expect("brain event") {
                intents.push(intent);
            }
        }
        intents
    }

    #[tokio::test]
    async fn scripted_brain_conforms() {
        let brain = ScriptedBrain;
        run(&brain, AccountRef::new("scripted", "default")).await;
    }

    #[tokio::test]
    async fn empty_context_lets_it_speak() {
        let intents = plan(context(Vec::new())).await;
        assert_eq!(intents, vec![Intent::Say { text: "I am listening.".into() }]);
    }

    #[tokio::test]
    async fn user_message_plans_the_knowledge_lookup() {
        let intents = plan(context(vec![user("list the project")])).await;
        assert_eq!(
            intents,
            vec![Intent::Act {
                request: ActionRequest {
                    id: ActionId::new("act-s1-1"),
                    action: Action::Knowledge {
                        action: KnowledgeAction::Call {
                            source: SourceId::new("notes"),
                            tool: "search".into(),
                            args: serde_json::json!({ "query": "list the project" }),
                        },
                    },
                    reason: Some("search notes".into()),
                },
            }]
        );
    }

    #[tokio::test]
    async fn knowledge_result_plans_the_sandbox_exec() {
        let intents = plan(context(vec![
            user("list the project"),
            agent_action(ActionRequest {
                id: ActionId::new("act-s1-1"),
                action: Action::Knowledge {
                    action: KnowledgeAction::Call {
                        source: SourceId::new("notes"),
                        tool: "search".into(),
                        args: serde_json::json!({ "query": "list the project" }),
                    },
                },
                reason: Some("search notes".into()),
            }),
            observation(ActionId::new("act-s1-1"), Outcome::Text { content: "the notes are quiet".into() }),
        ]))
        .await;
        assert_eq!(
            intents,
            vec![
                Intent::Say { text: "I looked into that.".into() },
                Intent::Act {
                    request: ActionRequest {
                        id: ActionId::new("act-s1-3"),
                        action: Action::Sandbox {
                            action: SandboxAction::Exec {
                                command: "echo hello from the sandbox".into(),
                                cwd: None,
                                timeout_ms: Some(5_000),
                                background: false
                            },
                        },
                        reason: Some("run the command".into()),
                    },
                },
            ]
        );
    }

    #[tokio::test]
    async fn exec_result_closes_the_turn() {
        let intents = plan(context(vec![
            user("list the project"),
            agent_action(ActionRequest {
                id: ActionId::new("act-s1-1"),
                action: Action::Knowledge {
                    action: KnowledgeAction::Call {
                        source: SourceId::new("notes"),
                        tool: "search".into(),
                        args: serde_json::json!({ "query": "list the project" }),
                    },
                },
                reason: Some("search notes".into()),
            }),
            observation(ActionId::new("act-s1-1"), Outcome::Text { content: "the notes are quiet".into() }),
            agent_action(ActionRequest {
                id: ActionId::new("act-s1-3"),
                action: Action::Sandbox {
                    action: SandboxAction::Exec {
                        command: "echo hello from the sandbox".into(),
                        cwd: None,
                        timeout_ms: Some(5_000),
                        background: false,
                    },
                },
                reason: Some("run the command".into()),
            }),
            observation(
                ActionId::new("act-s1-3"),
                Outcome::Exec {
                    exit_code: Some(0),
                    stdout: "echo hello from the sandbox".into(),
                    stderr: String::new(),
                },
            ),
        ]))
        .await;
        assert_eq!(
            intents,
            vec![
                Intent::Say { text: "The command finished.".into() },
                Intent::Done { summary: "sandbox exec done".into() },
            ]
        );
    }

    #[tokio::test]
    async fn failed_exec_closes_the_turn() {
        let intents = plan(context(vec![
            user("list the project"),
            agent_action(ActionRequest {
                id: ActionId::new("act-s1-1"),
                action: Action::Knowledge {
                    action: KnowledgeAction::Call {
                        source: SourceId::new("notes"),
                        tool: "search".into(),
                        args: serde_json::json!({ "query": "list the project" }),
                    },
                },
                reason: Some("search notes".into()),
            }),
            observation(ActionId::new("act-s1-1"), Outcome::Text { content: "the notes are quiet".into() }),
            agent_action(ActionRequest {
                id: ActionId::new("act-s1-3"),
                action: Action::Sandbox {
                    action: SandboxAction::Exec {
                        command: "echo hello from the sandbox".into(),
                        cwd: None,
                        timeout_ms: Some(5_000),
                        background: false,
                    },
                },
                reason: Some("run the command".into()),
            }),
            observation(ActionId::new("act-s1-3"), Outcome::Failed { message: "the command failed".into() }),
        ]))
        .await;
        assert_eq!(
            intents,
            vec![
                Intent::Say { text: "The command failed: echo hello from the sandbox".into() },
                Intent::Done { summary: "sandbox exec failed".into() },
            ]
        );
    }

    #[tokio::test]
    async fn denied_knowledge_action_is_skipped() {
        let intents = plan(context(vec![
            user("list the project"),
            agent_action(ActionRequest {
                id: ActionId::new("act-s1-1"),
                action: Action::Knowledge {
                    action: KnowledgeAction::Call {
                        source: SourceId::new("notes"),
                        tool: "search".into(),
                        args: serde_json::json!({ "query": "list the project" }),
                    },
                },
                reason: Some("search notes".into()),
            }),
            observation(ActionId::new("act-s1-1"), Outcome::Denied { reason: "no notes".into() }),
        ]))
        .await;
        assert_eq!(
            intents,
            vec![
                Intent::Say { text: "okay, skipping that: no notes".into() },
                Intent::Done { summary: "denied".into() },
            ]
        );
    }

    #[tokio::test]
    async fn denied_sandbox_action_is_skipped() {
        let intents = plan(context(vec![
            user("list the project"),
            agent_action(ActionRequest {
                id: ActionId::new("act-s1-1"),
                action: Action::Knowledge {
                    action: KnowledgeAction::Call {
                        source: SourceId::new("notes"),
                        tool: "search".into(),
                        args: serde_json::json!({ "query": "list the project" }),
                    },
                },
                reason: Some("search notes".into()),
            }),
            observation(ActionId::new("act-s1-1"), Outcome::Text { content: "the notes are quiet".into() }),
            agent_action(ActionRequest {
                id: ActionId::new("act-s1-3"),
                action: Action::Sandbox {
                    action: SandboxAction::Exec {
                        command: "echo hello from the sandbox".into(),
                        cwd: None,
                        timeout_ms: Some(5_000),
                        background: false,
                    },
                },
                reason: Some("run the command".into()),
            }),
            observation(ActionId::new("act-s1-3"), Outcome::Denied { reason: "not worth it".into() }),
        ]))
        .await;
        assert_eq!(
            intents,
            vec![
                Intent::Say { text: "okay, skipping that: not worth it".into() },
                Intent::Done { summary: "denied".into() },
            ]
        );
    }

    #[tokio::test]
    async fn unknown_action_is_ignored() {
        let intents = plan(context(vec![
            user("list the project"),
            agent_action(ActionRequest {
                id: ActionId::new("act-s1-99"),
                action: Action::Knowledge {
                    action: KnowledgeAction::Call {
                        source: SourceId::new("notes"),
                        tool: "search".into(),
                        args: serde_json::json!({ "query": "list the project" }),
                    },
                },
                reason: Some("search notes".into()),
            }),
            observation(ActionId::new("act-s1-404"), Outcome::Text { content: "the notes are quiet".into() }),
        ]))
        .await;
        assert_eq!(intents, vec![Intent::Done { summary: "no matching action".into() }]);
    }
}
