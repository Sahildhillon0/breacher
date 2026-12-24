//! Per-source and per-tool policy (Stage 14): a source set to never be sent offers no tools,
//! sends no primer, and is refused with the rule; a denied tool is refused before any approval.

mod common;

use common::*;
use breacher_contracts::{Intent, Outcome, ProjectPolicy, Rule, RuleOrigin, RuleSource, SandboxAction, SourceId};
use breacher_controller::Command;

fn rule(pattern: &str) -> Rule {
    Rule {
        pattern: pattern.into(),
        source: RuleSource { file: "AGENTS.md".into(), line: 3, origin: RuleOrigin::Project },
    }
}

fn policy(never_send: &[&str], deny_tools: &[&str]) -> ProjectPolicy {
    ProjectPolicy {
        never_send: never_send.iter().map(|pattern| rule(pattern)).collect(),
        deny_tools: deny_tools.iter().map(|pattern| rule(pattern)).collect(),
        ..ProjectPolicy::default()
    }
}

#[tokio::test]
async fn a_source_that_is_never_sent_offers_no_tools_and_sends_no_primer() {
    let rig = Rig::start(Setup {
        steps: vec![vec![Intent::Done { summary: "done".into() }]],
        configure: Box::new(|config| config.policy = policy(&["notes"], &[])),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;
    let context = rig.brain.last();
    assert!(context.knowledge_tools.is_empty(), "{:?}", context.knowledge_tools);
    assert!(context.primer.sections.is_empty(), "its primer is not sent: {:?}", context.primer);
    // The controller's own instructions say the rule is in force.
    assert!(context.instructions.contains("never sent to you"), "{}", context.instructions);
}

#[tokio::test]
async fn a_source_silenced_during_the_session_takes_back_what_it_answered_and_its_instructions() {
    let rig = Rig::start(Setup {
        steps: vec![vec![knowledge("a1", "search")]],
        configure: Box::new(|config| {
            config.source_instructions = vec![(SourceId::new("notes"), "\nNotes you can load: tidy".into())];
        }),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;
    assert!(rig.brain.seen().contains("Notes you can load"));
    let answered = |context: &breacher_contracts::Context| {
        context.messages.iter().any(|message| match &message.content {
            breacher_contracts::Content::Observation { observation } => {
                observation.outcome == Outcome::Text { content: "notes".into() }
            }
            _ => false,
        })
    };
    assert!(answered(&rig.brain.last()));

    rig.tx.send(Command::Policy(Box::new(policy(&["notes"], &[])))).await.unwrap();
    rig.turn("go on", 2).await;
    let context = rig.brain.last();
    assert!(!answered(&context), "{:?}", context.messages);
    assert!(!context.instructions.contains("Notes you can load"), "{}", context.instructions);
    let results = context
        .messages
        .iter()
        .filter(|message| matches!(message.content, breacher_contracts::Content::Observation { .. }));
    assert_eq!(results.count(), 1, "the call keeps a result");

    // Only what is sent changes, so taking the rule back brings it all back.
    rig.tx.send(Command::Policy(Box::default())).await.unwrap();
    rig.turn("and now", 3).await;
    let context = rig.brain.last();
    assert!(answered(&context) && context.instructions.contains("Notes you can load"));
}

#[tokio::test]
async fn without_the_rule_the_same_source_is_offered_and_primed() {
    let rig =
        Rig::start(Setup { steps: vec![vec![Intent::Done { summary: "done".into() }]], ..Setup::default() }).await;
    rig.turn("go", 1).await;
    let context = rig.brain.last();
    assert_eq!(context.knowledge_tools.len(), 2);
    assert_eq!(context.primer.sections.len(), 1);
}

#[tokio::test]
async fn a_call_to_a_never_sent_source_is_refused_with_the_rule() {
    let rig = Rig::start(Setup {
        steps: vec![vec![knowledge("a1", "search")]],
        configure: Box::new(|config| config.policy = policy(&["not*"], &[])),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;
    let observation = rig.sink.finished()[0].clone();
    let Outcome::Denied { reason } = &observation.outcome else { panic!("{:?}", observation.outcome) };
    assert!(reason.contains("never be sent to the model"), "{reason}");
    assert!(reason.contains("`not*` (AGENTS.md:3)"), "the rule that did it: {reason}");
    assert!(rig.notes.calls.lock().unwrap().is_empty(), "it never reached the source");
}

#[tokio::test]
async fn a_denied_tool_is_refused_and_the_sources_other_tools_still_run() {
    let rig = Rig::start(Setup {
        steps: vec![vec![knowledge("a1", "write")], vec![knowledge("a2", "search")]],
        configure: Box::new(|config| config.policy = policy(&[], &["notes.write"])),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;
    assert_eq!(*rig.notes.calls.lock().unwrap(), vec!["search".to_string()]);
    let finished = rig.sink.finished();
    let Outcome::Denied { reason } = &finished[0].outcome else { panic!("{:?}", finished[0].outcome) };
    assert!(reason.contains("`notes.write`"), "{reason}");
    assert!(reason.contains("`notes.write` (AGENTS.md:3)"), "the rule that did it: {reason}");
    assert!(matches!(finished[1].outcome, Outcome::Text { .. }));
}

#[tokio::test]
async fn a_denied_tool_is_refused_even_in_auto() {
    let rig = Rig::start(Setup {
        steps: vec![vec![knowledge("a1", "write")]],
        mode: Some(breacher_contracts::ApprovalMode::Auto),
        configure: Box::new(|config| config.policy = policy(&[], &["*.*"])),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;
    assert!(rig.notes.calls.lock().unwrap().is_empty());
    assert!(matches!(rig.sink.finished()[0].outcome, Outcome::Denied { .. }));
}

#[tokio::test]
async fn a_sandbox_action_is_not_what_deny_tools_refuses() {
    // deny_tools is for knowledge tools; a command is the policy's `deny_commands`.
    let rig = Rig::start(Setup {
        steps: vec![vec![act(
            "a1",
            SandboxAction::Exec { command: "ls".into(), cwd: None, timeout_ms: None, background: false },
        )]],
        configure: Box::new(|config| config.policy = policy(&[], &["*.*"])),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;
    assert_eq!(rig.sandbox.execs(), vec!["ls".to_string()]);
}
