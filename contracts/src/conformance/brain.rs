//! Conformance suite for [`Brain`].

use futures::StreamExt;

use super::T0;
use crate::{AccountRef, Brain, BrainEvent, Context, Intent, Limits, Message, Primer, Role, SessionId};

/// Runs one think step on `brain` with `account` and checks the stream contract: at least one
/// intent; no action that wasn't offered (none are, here); no plan unless the context is
/// planning (it isn't).
/// Real providers cost money: run this against them only in opt-in tests.
pub async fn run(brain: &dyn Brain, account: AccountRef) {
    let info = brain.describe();
    assert!(!info.provider.as_str().is_empty() && !info.model.is_empty(), "describe() must name provider and model");

    let context = Context {
        session: SessionId::new("conformance"),
        account,
        model: None,
        instructions: "Reply with one short sentence.".into(),
        primer: Primer::default(),
        messages: vec![Message::text(Role::User, "Say hello.", T0)],
        sandbox_actions: vec![],
        knowledge_tools: vec![],
        planning: false,
        subagents: false,
        limits: Limits { max_output_tokens: Some(64) },
    };
    let mut stream = brain.think(context).await.expect("think");
    let mut intents = 0;
    while let Some(event) = stream.next().await {
        if let BrainEvent::Intent { intent } = event.expect("stream item") {
            intents += 1;
            match intent {
                // No tools were offered: nothing may be acted on.
                Intent::Act { request } => panic!("an Act intent for an action that wasn't offered: {request:?}"),
                Intent::Plan { .. } | Intent::InvalidPlan { .. } => {
                    panic!("a Plan intent while the context isn't planning")
                }
                Intent::Say { .. } | Intent::Done { .. } => {}
            }
        }
    }
    assert!(intents > 0, "a think stream must yield at least one intent");
}
