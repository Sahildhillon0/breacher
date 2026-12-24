//! Recognising CTF flags in tool output (Stage 21, #24): when the engagement has a flag pattern,
//! a match in an action's output is saved as evidence and surfaced to the user and the agent, and
//! the same flag value is never saved twice.

mod common;

use breacher_contracts::{Content, EngagementId, Event, EvidenceKind, FlagFormat, Role};
use common::*;

const PATTERN: &str = r"flag\{[^}]*\}";

fn engaged(pattern: &str) -> impl FnOnce(&mut breacher_controller::ControllerConfig) {
    let pattern = pattern.to_string();
    move |config| {
        config.engagement = Some(EngagementId::new("eng1"));
        config.flag_format = Some(FlagFormat { pattern });
    }
}

#[tokio::test]
async fn a_flag_in_command_output_is_saved_as_evidence_and_surfaced() {
    let sandbox = FakeSandbox::new();
    sandbox.script("get", &[0], "you solved it: flag{w1n}");
    let rig = Rig::start(Setup {
        steps: vec![vec![act("g1", exec("get"))]],
        sandbox: sandbox.clone(),
        configure: Box::new(engaged(PATTERN)),
        mode: Some(breacher_contracts::ApprovalMode::Auto),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;

    let evidence = rig.store.evidence();
    assert_eq!(evidence.len(), 1, "one flag recorded: {evidence:?}");
    assert!(
        matches!(&evidence[0].kind, EvidenceKind::Flag { value } if value == "flag{w1n}"),
        "the flag's value is kept: {:?}",
        evidence[0].kind
    );
    assert_eq!(evidence[0].engagement, EngagementId::new("eng1"));

    // The user and the agent are told, through the existing note mechanism (a system message).
    let told = rig.sink.all().iter().any(|event| {
        matches!(event, Event::Message { message: breacher_contracts::Message { role: Role::System, content: Content::Text { text }, .. }, .. } if text.contains("flag{w1n}"))
    });
    assert!(told, "a system note surfaces the flag: {:#?}", rig.sink.all());
}

#[tokio::test]
async fn the_same_flag_is_not_recorded_twice() {
    let sandbox = FakeSandbox::new();
    sandbox.script("get", &[0], "flag{dup}");
    let rig = Rig::start(Setup {
        // The same flag shows in two different steps' output.
        steps: vec![vec![act("g1", exec("get"))], vec![act("g2", exec("get"))]],
        sandbox: sandbox.clone(),
        configure: Box::new(engaged(PATTERN)),
        mode: Some(breacher_contracts::ApprovalMode::Auto),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;

    assert_eq!(rig.store.evidence().len(), 1, "the dedupe keeps one: {:?}", rig.store.evidence());
}

#[tokio::test]
async fn no_flag_format_records_nothing() {
    let sandbox = FakeSandbox::new();
    sandbox.script("get", &[0], "flag{ignored}");
    let rig = Rig::start(Setup {
        steps: vec![vec![act("g1", exec("get"))]],
        sandbox: sandbox.clone(),
        // An engagement, but no flag pattern: nothing is scanned.
        configure: Box::new(|config| config.engagement = Some(EngagementId::new("eng1"))),
        mode: Some(breacher_contracts::ApprovalMode::Auto),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;

    assert!(rig.store.evidence().is_empty(), "no pattern, no evidence");
}

#[tokio::test]
async fn a_malformed_pattern_is_reported_and_does_not_crash() {
    let sandbox = FakeSandbox::new();
    sandbox.script("get", &[0], "flag{x}");
    let rig = Rig::start(Setup {
        steps: vec![vec![act("g1", exec("get"))]],
        sandbox: sandbox.clone(),
        // An unbalanced group: regex compilation fails.
        configure: Box::new(engaged(r"flag\{(")),
        mode: Some(breacher_contracts::ApprovalMode::Auto),
        ..Setup::default()
    })
    .await;
    rig.turn("go", 1).await;

    assert!(rig.store.evidence().is_empty(), "a bad pattern recognises nothing");
    let reported = rig
        .sink
        .all()
        .iter()
        .any(|event| matches!(event, Event::Error { message, .. } if message.contains("flag pattern")));
    assert!(reported, "the bad pattern is reported once: {:#?}", rig.sink.all());
}
