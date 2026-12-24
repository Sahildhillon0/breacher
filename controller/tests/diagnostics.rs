//! The language server's word on the agent's edits (#8): the errors an edit adds are told once as
//! a note, between steps and without a build; what the files reported before the agent's first
//! edit never is; the errors still there when the turn ends are a failure in the verify loop; a
//! server that doesn't answer never holds the turn up; and the queries are free in every mode.

mod common;

use common::*;
use breacher_contracts::{ApprovalMode, ChecksOutcome, Edit, Event, Outcome, Position, SandboxAction};
use tokio::time::Duration;

const CHECK: &str = "language server diagnostics";

fn fix(search: &str, replace: &str, hash: &str) -> SandboxAction {
    SandboxAction::Patch {
        path: "a.rs".into(),
        edits: vec![Edit { search: search.into(), replace: replace.into() }],
        expected_hash: hash.into(),
    }
}

fn outcomes(rig: &Rig) -> Vec<ChecksOutcome> {
    rig.sink
        .all()
        .into_iter()
        .filter_map(|event| match event {
            Event::ChecksEnded { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect()
}

async fn until_green(rig: &Rig) {
    rig.sink
        .wait("the checks to end green", |events| {
            events.iter().any(|event| matches!(event, Event::ChecksEnded { outcome: ChecksOutcome::Green, .. }))
        })
        .await;
}

async fn until_checks_end(rig: &Rig) {
    rig.sink
        .wait("the checks to end", |events| events.iter().any(|event| matches!(event, Event::ChecksEnded { .. })))
        .await;
}

fn context(rig: &Rig, n: usize) -> String {
    serde_json::to_string(&rig.brain.contexts.lock().unwrap()[n]).unwrap()
}

fn queried(rig: &Rig) -> usize {
    rig.sandbox.ran().iter().filter(|action| matches!(action, SandboxAction::Diagnostics { .. })).count()
}

#[tokio::test]
async fn the_agent_sees_a_new_error_after_an_edit_and_fixes_it_without_a_build() {
    let rig = Rig::start(Setup {
        sandbox: FakeSandbox::with_lsp(false),
        steps: vec![
            vec![act("w1", write("a.rs", "fn f() -> u32 { ERROR }\n"))],
            vec![act("p1", fix("ERROR", "1", "h2"))],
        ],
        ..Setup::default()
    })
    .await;
    rig.say("make f return a number").await;
    until_green(&rig).await;

    let told = context(&rig, 1);
    assert!(told.contains("reports new errors after your edit of `a.rs`"), "{told}");
    assert!(told.contains("a.rs:1:17: error[E0308]: mismatched types"), "{told}");
    assert!(rig.sandbox.execs().is_empty(), "no command ran: {:?}", rig.sandbox.execs());
    assert_eq!(
        context(&rig, 2).matches("reports new errors").count(),
        1,
        "the fix added none, so the agent is told nothing more"
    );
    let ran = rig.sink.all();
    assert!(
        ran.iter()
            .any(|event| matches!(event, Event::CheckRun { command, exit_code: Some(0), .. } if command == CHECK)),
        "the turn's end checked the files again, and they are clean: {ran:#?}"
    );
    assert_eq!(outcomes(&rig), [ChecksOutcome::Green]);
}

#[tokio::test]
async fn what_the_file_already_reported_is_never_told_and_a_new_error_left_behind_gets_a_fix_turn() {
    let sandbox = FakeSandbox::with_lsp(false);
    sandbox.set_text("a.rs", "ERROR before\n");
    let rig = Rig::start(Setup {
        sandbox,
        steps: vec![
            vec![act("w1", write("a.rs", "ERROR before\nERROR added\n"))],
            vec![],
            vec![act("p1", fix("ERROR added", "fine", "h2"))],
        ],
        ..Setup::default()
    })
    .await;
    rig.say("add a line").await;
    until_green(&rig).await;

    assert_eq!(
        outcomes(&rig),
        [ChecksOutcome::Fixing { failing: vec![CHECK.into()], left: 5 }, ChecksOutcome::Green],
        "an error the agent added and left is a failure for a fix turn, within the verify loop's budget"
    );
    let told = context(&rig, 1);
    assert!(told.contains("a.rs:2:1: error[E0308]"), "the new error is told: {told}");
    assert!(!told.contains("a.rs:1:1"), "the one that was there before is not: {told}");
    let fix_turn = context(&rig, 2);
    assert!(fix_turn.contains("these failed") && fix_turn.contains(CHECK), "{fix_turn}");
}

#[tokio::test]
async fn a_server_that_does_not_answer_never_holds_the_turn_up_and_is_said_so_once() {
    let rig = Rig::start(Setup {
        sandbox: FakeSandbox::with_lsp(true),
        steps: vec![vec![act("w1", write("a.rs", "x\n"))], vec![act("w2", write("a.rs", "y\n"))]],
        configure: Box::new(|config| config.diagnostics_wait = Duration::from_millis(50)),
        ..Setup::default()
    })
    .await;
    rig.turn("edit twice", 1).await;

    let last = context(&rig, 2);
    assert_eq!(last.matches("did not answer in time").count(), 1, "said once, not per edit: {last}");
    assert!(last.contains("carried on"), "{last}");
    assert!(outcomes(&rig).is_empty(), "no answer means nothing to fail on");
}

#[tokio::test]
async fn when_the_baseline_never_came_old_errors_do_not_start_fix_turns() {
    let sandbox = FakeSandbox::with_lsp_hanging_first();
    sandbox.set_text("a.rs", "ERROR before\n");
    let rig = Rig::start(Setup {
        sandbox,
        steps: vec![vec![act("w1", write("a.rs", "ERROR before\nfine\n"))]],
        configure: Box::new(|config| config.diagnostics_wait = Duration::from_millis(50)),
        ..Setup::default()
    })
    .await;
    rig.say("add a line").await;
    until_checks_end(&rig).await;

    assert_eq!(
        outcomes(&rig),
        [ChecksOutcome::Green],
        "an error the file may well have had before is not the agent's to fix"
    );
}

#[tokio::test]
async fn a_baseline_that_never_came_is_not_taken_after_an_edit() {
    let rig = Rig::start(Setup {
        sandbox: FakeSandbox::with_lsp_hanging_first(),
        steps: vec![
            vec![act("w1", write("a.rs", "ERROR added\n"))],
            vec![act("w2", write("a.rs", "fine\n"))],
            vec![act("w3", write("a.rs", "ERROR added\n"))],
        ],
        configure: Box::new(|config| config.diagnostics_wait = Duration::from_millis(50)),
        ..Setup::default()
    })
    .await;
    rig.say("add an error, fix it, add it again").await;
    until_checks_end(&rig).await;

    let told = "reports new errors after your edit of `a.rs`";
    assert_eq!(context(&rig, 1).matches(told).count(), 1, "told at the first edit");
    assert!(context(&rig, 1).contains("may have been there already"), "with the caveat");
    assert_eq!(context(&rig, 2).matches(told).count(), 1, "the clean edit adds nothing");
    assert_eq!(
        context(&rig, 3).matches(told).count(),
        2,
        "an error that came back is told again: a baseline taken after the first edit would hide it"
    );
}

#[tokio::test]
async fn the_queries_are_free_in_ask_and_while_planning() {
    for mode in [None, Some(ApprovalMode::Plan)] {
        let query = SandboxAction::Hover { path: "a.rs".into(), position: Position { line: 1, column: 1 } };
        let rig = Rig::start(Setup {
            sandbox: FakeSandbox::with_lsp(false),
            steps: vec![vec![
                act("d1", SandboxAction::Diagnostics { paths: vec!["a.rs".into()] }),
                act("h1", query.clone()),
            ]],
            mode,
            ..Setup::default()
        })
        .await;
        rig.turn("look", 1).await;
        assert_eq!(rig.sink.count(|event| matches!(event, Event::ApprovalNeeded { .. })), 0, "mode {mode:?}");
        let finished = rig.sink.finished();
        assert!(
            finished.iter().any(|observation| matches!(observation.outcome, Outcome::Diagnostics { .. })),
            "the diagnostics ran in mode {mode:?}: {finished:#?}"
        );
        assert!(rig.sandbox.ran().contains(&query), "the hover reached the sandbox in mode {mode:?}");
        assert!(
            !finished.iter().any(|observation| matches!(observation.outcome, Outcome::Denied { .. })),
            "nothing was refused in mode {mode:?}: {finished:#?}"
        );
    }
}

#[tokio::test]
async fn without_a_language_server_an_edit_asks_nothing_and_adds_nothing() {
    let rig = Rig::start(Setup { steps: vec![vec![act("w1", write("a.rs", "ERROR\n"))]], ..Setup::default() }).await;
    rig.turn("edit", 1).await;
    assert_eq!(queried(&rig), 0);
    assert_eq!(rig.sink.count(|event| matches!(event, Event::CheckRun { .. })), 0);
    assert!(!rig.brain.seen().contains("language server"));
}
