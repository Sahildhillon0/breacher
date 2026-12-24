//! Plan mode (#2, D-083, D-084): investigation only reads; a plan is checked before it is shown,
//! approved once (whole, or with steps removed and commands edited), and run through the
//! ordinary action path, so each step is recorded and answered; a stale hash, a failed command or
//! an interrupt stops it; anything after it asks, even in Auto.

mod common;

use common::*;
use breacher_contracts::{
    ApprovalMode, Asking, Content, Event, Outcome, PlanOutcome, PlanVerdict, ProjectPolicy, Role, Rule, RuleOrigin,
    RuleSource, SandboxAction, SandboxActionKind,
};
use breacher_controller::Command;

fn planning(steps: Vec<Vec<breacher_contracts::Intent>>) -> Setup {
    Setup { steps, mode: Some(ApprovalMode::Plan), ..Setup::default() }
}

fn rule(pattern: &str) -> Rule {
    Rule {
        pattern: pattern.into(),
        source: RuleSource { file: "AGENTS.md".into(), line: 3, origin: RuleOrigin::Project },
    }
}

fn ended(rig: &Rig) -> Vec<PlanOutcome> {
    rig.sink
        .all()
        .into_iter()
        .filter_map(|e| match e {
            Event::PlanEnded { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect()
}

/// A plan after a resume must not reuse the ids of one before it: providers refuse a request that
/// holds the same call id twice, and the session is stored, so every later one would fail too.
#[tokio::test]
async fn a_plan_after_a_resume_gets_ids_of_its_own() {
    let one_plan = || vec![vec![plan(vec![exec_step("s1", "cargo build", false)])]];
    let rig = Rig::start(planning(one_plan())).await;
    rig.turn("plan it", 1).await;
    let (store, id) = (rig.store.clone(), rig.store.record().info.id);
    for run in 2..=3 {
        let setup = Setup { store: Some(store.clone()), resume: Some(id.clone()), ..planning(one_plan()) };
        let rig = Rig::start(setup).await;
        rig.turn("another", 1).await;
        let ids: Vec<String> = rig
            .brain
            .last()
            .messages
            .iter()
            .filter_map(|m| match &m.content {
                Content::Action { request } => Some(request.id.to_string()),
                _ => None,
            })
            .collect();
        let expected: Vec<String> = (1..=run).map(|n| format!("plan{n}-s1")).collect();
        assert_eq!(ids, expected);
    }
}

#[tokio::test]
async fn investigation_reads_freely_and_refuses_everything_else() {
    let rig = Rig::start(planning(vec![vec![
        act("r1", read("a.rs")),
        act("w1", write("b.rs", "x")),
        act("x1", exec("ls")),
        knowledge("k1", "search"),
        knowledge("k2", "write"),
    ]]))
    .await;
    rig.turn("look around", 1).await;
    let first = rig.brain.contexts.lock().unwrap()[0].clone();
    assert!(first.planning);
    assert_eq!(
        first.sandbox_actions,
        [
            SandboxActionKind::ReadFile,
            SandboxActionKind::ListDir,
            SandboxActionKind::JobStatus,
            SandboxActionKind::JobOutput
        ],
        "only reading is offered"
    );
    assert_eq!(first.knowledge_tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["search"], "not `write`");
    // As a backstop, whatever the model calls anyway is refused before it runs.
    assert_eq!(rig.sandbox.ran(), [read("a.rs")]);
    assert_eq!(*rig.notes.calls.lock().unwrap(), ["search"], "a knowledge tool that writes is refused");
    let refused = rig
        .sink
        .finished()
        .iter()
        .filter(|o| matches!(&o.outcome, Outcome::Denied { reason } if reason.contains("propose_plan")))
        .count();
    assert_eq!(refused, 3);
    assert!(rig.approvals.asked.lock().unwrap().is_empty(), "nothing asked while investigating");
}

#[tokio::test]
async fn a_call_that_cant_run_is_refused_unasked_with_its_reason_and_the_turn_goes_on() {
    let unavailable = breacher_contracts::Intent::Act {
        request: breacher_contracts::ActionRequest {
            id: breacher_contracts::ActionId::new("u1"),
            action: breacher_contracts::Action::Unavailable {
                tool: "exec".into(),
                input: serde_json::json!({ "command": "git diff" }),
                why: "`exec` isn't offered while planning".into(),
            },
            reason: None,
        },
    };
    let rig = Rig::start(planning(vec![vec![unavailable], vec![act("r1", read("a.rs"))]])).await;
    rig.turn("look", 1).await;
    assert!(rig.approvals.asked.lock().unwrap().is_empty(), "never asked about");
    assert_eq!(rig.sandbox.ran(), [read("a.rs")], "never run, and the next step still ran");
    assert_eq!(rig.sink.count(|e| matches!(e, Event::Error { .. })), 0, "no error ends the turn");
    // The model sees its call, and the reason as the call's result.
    let last = rig.brain.last();
    let at = last
        .messages
        .iter()
        .position(|m| matches!(&m.content, Content::Action { request } if request.id.as_str() == "u1"))
        .expect("the call stays in the history");
    assert!(matches!(
        &last.messages[at + 1].content,
        Content::Observation { observation }
            if matches!(&observation.outcome, Outcome::Denied { reason } if reason.contains("isn't offered while planning"))
    ));
}

#[tokio::test]
async fn outside_plan_mode_a_call_that_cant_run_is_never_asked_about_either() {
    let unavailable = breacher_contracts::Intent::Act {
        request: breacher_contracts::ActionRequest {
            id: breacher_contracts::ActionId::new("u1"),
            action: breacher_contracts::Action::Unavailable {
                tool: "propose_plan".into(),
                input: serde_json::json!({}),
                why: "`propose_plan` is offered only in Plan mode".into(),
            },
            reason: None,
        },
    };
    let rig = Rig::start(Setup { steps: vec![vec![unavailable]], ..Setup::default() }).await;
    rig.turn("go", 1).await;
    assert!(rig.approvals.asked.lock().unwrap().is_empty(), "the user is never asked to allow it");
    assert!(
        rig.sink
            .finished()
            .iter()
            .any(|o| matches!(&o.outcome, Outcome::Denied { reason } if reason.contains("offered only in Plan mode")))
    );
    assert_eq!(rig.brain.contexts.lock().unwrap().len(), 2, "the model got its error and went on");
}

#[tokio::test]
async fn a_plan_approved_once_runs_with_no_prompts_and_its_results_reach_the_agent() {
    let rig = Rig::start(planning(vec![
        vec![act("r1", read("a.rs"))],
        vec![plan(vec![patch_step("s1", "a.rs", "h1"), exec_step("s2", "cargo test", false)])],
    ]))
    .await;
    rig.turn("fix it", 1).await;
    assert_eq!(rig.approvals.plans_asked.lock().unwrap().len(), 1, "approved once");
    assert!(rig.approvals.asked.lock().unwrap().is_empty(), "no prompt per step");
    let ran = rig.sandbox.ran();
    assert!(ran.iter().any(|a| matches!(a, SandboxAction::Patch { .. })));
    assert_eq!(rig.sandbox.execs(), ["cargo test"]);
    assert_eq!(ended(&rig), [PlanOutcome::Finished]);
    // The agent sees its plan, each step as its own call with its result, and that it ran.
    let last = rig.brain.last();
    let plan_at = last.messages.iter().position(|m| matches!(m.content, Content::Plan { .. })).expect("the plan");
    let after: Vec<_> = last.messages[plan_at..].iter().map(|m| (m.role, &m.content)).collect();
    assert!(matches!(after[1], (Role::Agent, Content::Action { request }) if request.id.as_str() == "plan1-s1"));
    assert!(
        matches!(after[2], (Role::Observation, Content::Observation { observation }) if matches!(observation.outcome, Outcome::Patched { .. }))
    );
    assert!(
        matches!(after[4], (Role::Observation, Content::Observation { observation }) if observation.action_id.as_str() == "plan1-s2")
    );
    assert!(rig.brain.seen().contains("Your plan ran"));
    // And the record holds each step, scrubbed like any action.
    assert_eq!(rig.store.record().actions.iter().filter(|a| a.request.id.as_str().starts_with("plan1-")).count(), 2);
}

#[tokio::test]
async fn removed_steps_and_an_edited_command_run_as_approved_and_the_agent_is_told() {
    let approvals = Approvals::default();
    approvals.then(|proposed| {
        let mut approved = proposed.clone();
        approved.steps.remove(0);
        if let breacher_contracts::PlanStep::Exec { command, .. } = &mut approved.steps[0] {
            *command = "cargo test --lib".into();
        }
        PlanVerdict::Approved(approved)
    });
    let rig = Rig::start(Setup {
        approvals,
        ..planning(vec![vec![plan(vec![exec_step("s1", "make clean", false), exec_step("s2", "cargo test", false)])]])
    })
    .await;
    rig.turn("go", 1).await;
    assert_eq!(rig.sandbox.execs(), ["cargo test --lib"]);
    let seen = rig.brain.seen();
    assert!(seen.contains("removed step(s) s1") && seen.contains("from `cargo test` to `cargo test --lib`"), "{seen}");
}

#[tokio::test]
async fn an_edited_command_is_gated_again_and_an_altered_plan_never_runs() {
    let approvals = Approvals::default();
    approvals.then(|proposed| {
        let mut approved = proposed.clone();
        if let breacher_contracts::PlanStep::Exec { command, .. } = &mut approved.steps[0] {
            *command = "git push --force".into();
        }
        PlanVerdict::Approved(approved)
    });
    approvals.then(|proposed| {
        let mut approved = proposed.clone();
        approved.steps.push(exec_step("s9", "rm -rf /", false));
        PlanVerdict::Approved(approved)
    });
    let mut policy = ProjectPolicy::default();
    policy.deny_commands.push(rule("git push"));
    let rig = Rig::start(Setup {
        approvals,
        configure: Box::new(move |config| config.policy = policy),
        ..planning(vec![
            vec![plan(vec![exec_step("s1", "cargo test", false)])],
            vec![plan(vec![exec_step("s1", "cargo test", false)])],
        ])
    })
    .await;
    rig.turn("go", 1).await;
    assert!(rig.sandbox.execs().is_empty(), "neither ran");
    let invalid: Vec<String> = ended(&rig)
        .into_iter()
        .filter_map(|o| match o {
            PlanOutcome::Invalid { reasons } => Some(reasons.join(" ")),
            _ => None,
        })
        .collect();
    assert!(invalid[0].contains("as approved is refused") && invalid[0].contains("`git push`"), "{invalid:?}");
    assert!(invalid[1].contains("`s9` wasn't in the proposed plan"), "{invalid:?}");
}

#[tokio::test]
async fn a_plan_that_cant_run_goes_back_to_the_agent_never_to_the_user() {
    let mut policy = ProjectPolicy::default();
    policy.protect.push(rule("migrations/**"));
    let rig = Rig::start(Setup {
        configure: Box::new(move |config| {
            config.policy = policy;
            config.max_steps = Some(3);
        }),
        ..planning(vec![
            // A protected path, a file changed since read, an unreadable one, a repeated id.
            vec![plan(vec![
                patch_step("s1", "migrations/001.sql", "h1"),
                patch_step("s2", "a.rs", "h0"),
                patch_step("s3", "gone.rs", "h1"),
                exec_step("s2", "ls", false),
            ])],
        ])
    })
    .await;
    rig.turn("go", 1).await;
    assert!(rig.approvals.plans_asked.lock().unwrap().is_empty(), "not shown");
    let PlanOutcome::Invalid { reasons } = &ended(&rig)[0] else { panic!("{:?}", ended(&rig)) };
    let all = reasons.join("\n");
    for why in
        ["at most 3", "used twice", "`migrations/**`", "has changed since you read it", "`gone.rs` can't be read"]
    {
        assert!(all.contains(why), "{why}: {all}");
    }
    assert!(rig.brain.seen().contains("Your plan wasn't shown to the user"));
}

#[tokio::test]
async fn a_stale_hash_or_a_failed_command_stops_the_run_and_the_agent_plans_again() {
    let sandbox = FakeSandbox::new();
    sandbox.script("cargo test", &[101], "1 failed");
    sandbox.script("false", &[1], "");
    let rig = Rig::start(Setup {
        sandbox: sandbox.clone(),
        ..planning(vec![
            // A command that changes a.rs runs first: the patch made on the old hash is stale.
            vec![plan(vec![
                exec_step("s1", "touch a.rs", false),
                patch_step("s2", "a.rs", "h1"),
                exec_step("s3", "ls", false),
            ])],
            // A failure that was expected doesn't stop it; one that wasn't does.
            vec![plan(vec![
                exec_step("t1", "false", true),
                exec_step("t2", "cargo test", false),
                exec_step("t3", "ls", false),
            ])],
        ])
    })
    .await;
    rig.turn("go", 1).await;
    let outcomes = ended(&rig);
    assert!(
        matches!(&outcomes[0], PlanOutcome::Stopped { step, why } if step == "s2" && why.contains("hash is now h2")),
        "{outcomes:?}"
    );
    assert!(
        matches!(&outcomes[1], PlanOutcome::Stopped { step, why } if step == "t2" && why.contains("exited with 101")),
        "{outcomes:?}"
    );
    assert_eq!(rig.sandbox.execs(), ["touch a.rs", "false", "cargo test"], "nothing after a stop");
    assert!(rig.brain.seen().contains("Your plan stopped at step s2"));
}

#[tokio::test]
async fn running_out_of_time_is_never_the_failure_a_step_expects() {
    // Whether it had printed anything or not.
    for printed in ["", "test a ... "] {
        let sandbox = FakeSandbox::new();
        sandbox.late.lock().unwrap().insert("cargo test".into(), printed.into());
        let steps = vec![vec![plan(vec![exec_step("s1", "cargo test", true), exec_step("s2", "ls", false)])]];
        let rig = Rig::start(Setup { sandbox, ..planning(steps) }).await;
        rig.turn("go", 1).await;
        let outcomes = ended(&rig);
        assert!(
            matches!(&outcomes[0], PlanOutcome::Stopped { step, why } if step == "s1" && why.contains("time limit")),
            "{outcomes:?}"
        );
    }
}

#[tokio::test]
async fn after_a_plan_anything_outside_it_asks_even_in_auto() {
    let rig = Rig::start(planning(vec![
        vec![plan(vec![exec_step("s1", "cargo test", false)])],
        vec![act("w1", write("extra.rs", "x")), act("r1", read("a.rs"))],
    ]))
    .await;
    rig.turn("go", 1).await;
    let asked = rig.approvals.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "the write asks; the read is still investigation: {asked:?}");
    assert_eq!(asked[0].1, Asking::Always);
    assert!(asked[0].0.contains("isn't part of the plan"), "{asked:?}");
}

#[tokio::test]
async fn an_interrupt_stops_the_plan_and_no_later_step_runs() {
    let sandbox = FakeSandbox::new();
    sandbox.slow.lock().unwrap().push("cargo build".into());
    let rig = Rig::start(Setup {
        sandbox: sandbox.clone(),
        ..planning(vec![vec![plan(vec![exec_step("s1", "cargo build", false), exec_step("s2", "cargo test", false)])]])
    })
    .await;
    rig.say("go").await;
    rig.sink.wait("the first step", |events| events.iter().any(|e| matches!(e, Event::PlanStepStarted { .. }))).await;
    rig.tx.send(Command::Interrupt).await.unwrap();
    rig.sink.wait_turns(1).await;
    assert_eq!(ended(&rig), [PlanOutcome::Interrupted]);
    assert_eq!(rig.sandbox.execs(), ["cargo build"], "s2 never ran");
    // The interrupted step still has its result, so the history stays whole.
    let record = rig.store.record();
    assert!(record.messages.iter().any(
        |m| matches!(&m.content, Content::Observation { observation } if observation.action_id.as_str() == "plan1-s1")
    ));
}

#[tokio::test]
async fn entering_locked_stops_a_running_plan_before_its_next_write() {
    let sandbox = FakeSandbox::new();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    sandbox.held.lock().unwrap().insert("cargo build".into(), gate.clone());
    let rig = Rig::start(Setup {
        sandbox: sandbox.clone(),
        ..planning(vec![vec![plan(vec![
            exec_step("s1", "cargo build", false),
            exec_step("s2", "rm -rf build", false),
            patch_step("s3", "a.rs", "h1"),
        ])]])
    })
    .await;
    rig.say("go").await;
    rig.sink.wait("the first step", |events| events.iter().any(|e| matches!(e, Event::PlanStepStarted { .. }))).await;
    // The user presses m into LOCKED while the first step runs.
    rig.tx.send(Command::Mode(ApprovalMode::Locked)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    gate.notify_one();
    rig.sink.wait_turns(1).await;
    assert_eq!(rig.sandbox.execs(), ["cargo build"], "nothing after it ran");
    assert!(!rig.sandbox.ran().iter().any(|a| matches!(a, SandboxAction::Patch { .. })), "nor the edit");
    assert!(
        matches!(&ended(&rig)[..], [PlanOutcome::Stopped { step, why }] if step == "s2" && why.contains("LOCKED")),
        "{:?}",
        ended(&rig)
    );
}

#[tokio::test]
async fn actions_beside_a_plan_get_results_and_dont_run() {
    let rig = Rig::start(planning(vec![vec![act("r1", read("a.rs")), plan(vec![exec_step("s1", "ls", false)])]])).await;
    rig.turn("go", 1).await;
    let first = &rig.sink.finished()[0];
    assert!(
        matches!(&first.outcome, Outcome::Denied { reason } if reason.contains("same step as a plan")),
        "{first:?}"
    );
    assert_eq!(rig.sandbox.ran(), [exec("ls")], "the read didn't run; the plan did");
}

#[tokio::test]
async fn outside_plan_mode_a_plan_is_ignored_and_never_shown() {
    let rig =
        Rig::start(Setup { steps: vec![vec![plan(vec![exec_step("s1", "ls", false)])]], ..Setup::default() }).await;
    rig.turn("go", 1).await;
    assert!(rig.approvals.plans_asked.lock().unwrap().is_empty());
    assert!(rig.sandbox.ran().is_empty());
    assert!(!rig.brain.contexts.lock().unwrap()[0].planning, "Ask mode offers no plan");
}

#[tokio::test]
async fn rejecting_ends_the_turn_and_feedback_plans_again() {
    let approvals = Approvals::default();
    approvals.then(|_| PlanVerdict::Feedback("only the tests".into()));
    approvals.then(|_| PlanVerdict::Rejected);
    let rig = Rig::start(Setup {
        approvals,
        ..planning(vec![
            vec![plan(vec![exec_step("s1", "make all", false)])],
            vec![plan(vec![exec_step("s1", "make test", false)])],
            vec![act("r1", read("a.rs"))],
        ])
    })
    .await;
    rig.turn("go", 1).await;
    assert_eq!(ended(&rig), [PlanOutcome::Feedback, PlanOutcome::Rejected]);
    assert!(rig.sandbox.ran().is_empty(), "nothing ran, and the turn ended at the rejection");
    let record = rig.store.record();
    assert!(record.messages.iter().any(
        |m| m.role == Role::User && matches!(&m.content, Content::Text { text } if text.contains("only the tests"))
    ));
}

#[tokio::test]
async fn a_job_ending_never_starts_a_planning_turn() {
    // Started in Ask, ending after the user switched to Plan.
    let rig = Rig::start(Setup {
        sandbox: FakeSandbox::with_job_delay(tokio::time::Duration::from_millis(150)),
        steps: vec![vec![act(
            "b1",
            SandboxAction::Exec { command: "cargo build".into(), cwd: None, timeout_ms: None, background: true },
        )]],
        ..Setup::default()
    })
    .await;
    rig.turn("build", 1).await;
    rig.tx.send(Command::Mode(ApprovalMode::Plan)).await.unwrap();
    rig.sink.wait("the job's end", |events| events.iter().any(|e| matches!(e, Event::JobFinished { .. }))).await;
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    assert_eq!(rig.sink.count(|e| matches!(e, Event::WakeUp { .. })), 0);
    let record = rig.store.record();
    assert!(record.messages.iter().any(
        |m| matches!(&m.content, Content::Text { text } if text.contains("in plan mode the user starts every turn"))
    ));
}

#[tokio::test]
async fn a_plan_the_brain_couldnt_read_goes_back_to_the_agent_who_tries_again() {
    // Seen live: a model leaving out a patch step's edits.
    let rig = Rig::start(planning(vec![
        vec![breacher_contracts::Intent::InvalidPlan { why: "step 1: `edits` must be an array, not missing".into() }],
        vec![plan(vec![exec_step("s1", "ls", false)])],
    ]))
    .await;
    rig.turn("go", 1).await;
    assert!(
        rig.brain.contexts.lock().unwrap()[1].messages.iter().any(
            |m| matches!(&m.content, Content::Text { text } if text.contains("Your plan couldn't be read: step 1"))
        )
    );
    assert_eq!(ended(&rig)[1], PlanOutcome::Finished, "the second try ran");
    assert_eq!(rig.sandbox.execs(), ["ls"]);
}
