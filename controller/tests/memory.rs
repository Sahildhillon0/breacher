//! Sources that keep Breacher's own data (agent memory, D-166): their writes don't ask, their
//! arguments are scrubbed before the source gets them, and LOCKED still refuses them.

mod common;

use breacher_contracts::{Action, ActionId, ActionRequest, ApprovalMode, Intent, KnowledgeAction, Outcome, SourceId};
use common::*;

const KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";

fn write_with_secret() -> Intent {
    Intent::Act {
        request: ActionRequest {
            id: ActionId::new("m1"),
            action: Action::Knowledge {
                action: KnowledgeAction::Call {
                    source: SourceId::new("notes"),
                    tool: "write".into(),
                    args: serde_json::json!({ "op": "create", "text": format!("the key is {KEY_ID}"), "reason": "keep it" }),
                },
            },
            reason: None,
        },
    }
}

fn own(config: &mut breacher_controller::ControllerConfig) {
    config.own_sources = vec![SourceId::new("notes")];
}

#[tokio::test]
async fn a_write_to_an_own_source_is_scrubbed_before_the_source_gets_it() {
    let rig = Rig::start(Setup {
        steps: vec![vec![write_with_secret()]],
        configure: Box::new(own),
        mode: Some(ApprovalMode::Auto),
        ..Setup::default()
    })
    .await;
    rig.turn("remember", 1).await;
    let args = rig.notes.args.lock().unwrap().clone();
    assert_eq!(args.len(), 1, "the write ran");
    let text = args[0]["text"].as_str().unwrap();
    assert!(!text.contains(KEY_ID), "the key never reaches the source: {text}");
    assert!(text.starts_with("the key is "), "the rest is kept: {text}");
}

#[tokio::test]
async fn a_write_to_an_own_source_does_not_ask_in_ask_mode() {
    let rig =
        Rig::start(Setup { steps: vec![vec![write_with_secret()]], configure: Box::new(own), ..Setup::default() })
            .await;
    rig.turn("remember", 1).await;
    assert!(rig.approvals.asked.lock().unwrap().is_empty(), "{:?}", rig.approvals.asked.lock().unwrap());
    assert_eq!(*rig.notes.calls.lock().unwrap(), ["write"]);
}

#[tokio::test]
async fn the_same_write_to_another_source_still_asks_and_is_sent_as_is() {
    let rig = Rig::start(Setup { steps: vec![vec![write_with_secret()]], ..Setup::default() }).await;
    rig.turn("remember", 1).await;
    let asked = rig.approvals.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "D-145 still asks for a source that isn't Breacher's own: {asked:?}");
}

#[tokio::test]
async fn locked_refuses_a_write_to_an_own_source() {
    let rig = Rig::start(Setup {
        steps: vec![vec![write_with_secret()]],
        configure: Box::new(own),
        mode: Some(ApprovalMode::Locked),
        ..Setup::default()
    })
    .await;
    rig.turn("remember", 1).await;
    assert!(rig.notes.calls.lock().unwrap().is_empty(), "it never reached the source");
    let finished = rig.sink.finished();
    let Outcome::Denied { reason } = &finished[0].outcome else { panic!("{:?}", finished[0].outcome) };
    assert!(reason.contains("LOCKED"), "{reason}");
}
