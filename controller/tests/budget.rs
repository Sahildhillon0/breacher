//! Budgets (Stage 14): there are no defaults, and a configured one stops an unattended run
//! cleanly, between actions, with a message.

mod common;

use common::*;
use breacher_contracts::{ActionId, Budgets, Content, Event, Intent, Limit, Message, ProjectPolicy, RuleOrigin};

/// Ten steps that each run a command: more than the old built-in cap of eight.
fn acting() -> Vec<Vec<Intent>> {
    (0..10).map(|i| vec![act(&format!("a{i}"), exec("echo hi"))]).collect()
}

fn limit<T>(value: T) -> Option<Limit<T>> {
    Some(Limit { value, line: 2, origin: RuleOrigin::Project })
}

/// A run of ten acting steps with `budgets` in force.
fn with_budgets(budgets: Budgets, tokens: u64, cost: Option<u64>) -> Setup {
    Setup {
        steps: acting(),
        tokens,
        cost,
        configure: Box::new(move |config| config.policy = ProjectPolicy { budgets, ..ProjectPolicy::default() }),
        ..Setup::default()
    }
}

fn steps_taken(rig: &Rig) -> usize {
    rig.brain.contexts.lock().unwrap().len()
}

/// The "stopped: …" message the turn ended with, if any.
fn stopped(rig: &Rig) -> Option<String> {
    rig.sink.all().into_iter().find_map(|event| match event {
        Event::Message { message: Message { content: Content::Text { text }, .. }, .. }
            if text.starts_with("stopped:") =>
        {
            Some(text)
        }
        _ => None,
    })
}

/// Every action proposed got its result: nothing was left mid-action.
fn all_answered(rig: &Rig, actions: usize) -> bool {
    let events = rig.sink.all();
    (0..actions).all(|i| {
        events.iter().any(|event| {
            matches!(event, Event::ActionFinished { observation, .. } if observation.action_id == ActionId::new(format!("a{i}")))
        })
    })
}

#[tokio::test]
async fn no_configured_budget_means_no_step_cap() {
    let rig = Rig::start(Setup { steps: acting(), ..Setup::default() }).await;
    rig.turn("go", 1).await;
    // Ten acting steps and the closing one: the old built-in cap of 8 is gone.
    assert_eq!(steps_taken(&rig), 11);
    assert_eq!(rig.sandbox.execs().len(), 10);
    assert_eq!(stopped(&rig), None);
}

#[tokio::test]
async fn a_step_budget_stops_an_unattended_run_cleanly() {
    let rig = Rig::start(with_budgets(Budgets { steps_per_turn: limit(3), ..Budgets::default() }, 0, None)).await;
    rig.turn("go", 1).await;
    assert_eq!(steps_taken(&rig), 3);
    assert_eq!(rig.sandbox.execs().len(), 3);
    assert!(all_answered(&rig, 3), "every proposed action finished");
    let stopped = stopped(&rig).expect("it says it stopped");
    assert!(stopped.contains("step budget of 3"), "{stopped}");
    // The status bar is told what is left, down to nothing.
    assert!(rig.sink.all().iter().any(|event| matches!(event, Event::Budget { left } if left.steps == Some(0))));
}

#[tokio::test]
async fn a_token_budget_stops_the_session() {
    let budgets = Budgets { tokens_per_session: limit(25), ..Budgets::default() };
    let rig = Rig::start(with_budgets(budgets, 10, None)).await;
    rig.turn("go", 1).await;
    // 10, 20, then 30 is over 25: the third step ran, the fourth never started.
    assert_eq!(steps_taken(&rig), 3);
    assert!(all_answered(&rig, 3));
    let stopped = stopped(&rig).expect("it says it stopped");
    assert!(stopped.contains("session budget of 25 tokens"), "{stopped}");
    assert!(rig.sink.all().iter().any(|event| matches!(event, Event::Budget { left } if left.tokens == Some(0))));
}

#[tokio::test]
async fn resuming_never_resets_the_session_budgets() {
    let budgets = Budgets { tokens_per_session: limit(25), cost_per_session: limit(1_000), ..Budgets::default() };
    let first = Rig::start(with_budgets(budgets, 10, Some(10))).await;
    first.turn("go", 1).await;
    assert_eq!(steps_taken(&first), 3, "30 tokens spent");

    // Quit and resume the same session: it had already spent 30 of its 25 tokens.
    let id = first.store.record().info.id;
    let resumed =
        Rig::start(Setup { store: Some(first.store.clone()), resume: Some(id), ..with_budgets(budgets, 10, Some(10)) })
            .await;
    // Told before anything is sent, not only once a turn is refused.
    assert!(
        resumed.sink.all().iter().any(
            |event| matches!(event, Event::Budget { left } if left.tokens == Some(0) && left.cost_micro_usd == Some(970))
        ),
        "{:#?}",
        resumed.sink.all()
    );
    resumed.turn("go on", 1).await;
    assert_eq!(steps_taken(&resumed), 0, "no step: the budget was already used up");
    let stopped = stopped(&resumed).expect("it says it stopped");
    assert!(stopped.contains("session budget of 25 tokens"), "{stopped}");
    assert!(
        resumed
            .sink
            .all()
            .iter()
            .any(|event| matches!(event, Event::Budget { left } if left.cost_micro_usd == Some(970))),
        "the cost goes on from 30 too"
    );
}

#[tokio::test]
async fn a_cost_budget_stops_the_session() {
    let budgets = Budgets { cost_per_session: limit(25), ..Budgets::default() };
    let rig = Rig::start(with_budgets(budgets, 0, Some(10))).await;
    rig.turn("go", 1).await;
    assert_eq!(steps_taken(&rig), 3);
    let stopped = stopped(&rig).expect("it says it stopped");
    assert!(stopped.contains("session budget of $0.00 is used up"), "{stopped}");
}

#[tokio::test]
async fn a_cost_budget_cannot_stop_a_run_whose_cost_is_unknown() {
    // The provider says nothing about the cost: it is never counted as zero, but it can't be
    // shown to be over the limit either, so only a known cost stops the run.
    let budgets = Budgets { cost_per_session: limit(25), ..Budgets::default() };
    let rig = Rig::start(with_budgets(budgets, 0, None)).await;
    rig.turn("go", 1).await;
    assert_eq!(steps_taken(&rig), 11, "the whole run");
    assert!(rig.sink.all().iter().any(|event| matches!(event, Event::Budget { left } if left.cost_unknown)));
}

#[tokio::test]
async fn the_accounts_cost_budget_uses_the_stores_usage() {
    // Each step costs 10, recorded in the store; the account's budget is 25.
    let budgets = Budgets { cost_per_account: limit(25), ..Budgets::default() };
    let rig = Rig::start(with_budgets(budgets, 0, Some(10))).await;
    rig.turn("go", 1).await;
    assert_eq!(steps_taken(&rig), 3);
    let stopped = stopped(&rig).expect("it says it stopped");
    assert!(stopped.contains("account's budget of $0.00 is used up"), "{stopped}");
}

#[tokio::test]
async fn a_time_budget_already_gone_starts_no_step() {
    // Zero minutes is refused in a policy file, but the check is the same: past the time, the
    // turn stops before its first step.
    let budgets = Budgets { minutes_per_session: limit(0), ..Budgets::default() };
    let rig = Rig::start(with_budgets(budgets, 0, None)).await;
    rig.turn("go", 1).await;
    assert_eq!(steps_taken(&rig), 0);
    assert!(stopped(&rig).expect("it says it stopped").contains("session budget of 0 minutes"));
}
