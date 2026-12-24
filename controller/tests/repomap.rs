//! The repo map the agent starts from (#8): it is in the first request of a session, a small
//! change leaves it alone, a large one (many files, or a file added or removed) gives the agent a
//! fresh one as a message at the end, so the start of the conversation, which the provider caches,
//! never changes; and what the project asks about before reading never goes into it.

mod common;

use common::*;
use breacher_contracts::{Rule, RuleOrigin, RuleSource, SandboxAction};

const MAP: &str = "src/core.rs:\n  1: fn core\n";
const FIRST: &str = "Repo map of the workspace";
const REFRESH: &str = "this one replaces it";

fn paths(n: usize, tag: &str) -> Vec<String> {
    (0..n).map(|i| format!("{tag}/f{i}.rs")).collect()
}

fn seen(rig: &Rig) -> String {
    serde_json::to_string(&rig.brain.last().messages).unwrap()
}

fn asked(rig: &Rig) -> Vec<SandboxAction> {
    rig.sandbox.ran().into_iter().filter(|action| matches!(action, SandboxAction::RepoMap { .. })).collect()
}

async fn started() -> Rig {
    let rig = Rig::start(Setup { sandbox: FakeSandbox::with_repo_map(MAP), ..Setup::default() }).await;
    rig.turn("hello", 1).await;
    rig
}

#[tokio::test]
async fn the_first_request_of_a_session_carries_the_repo_map() {
    let rig = started().await;
    let first = serde_json::to_string(&rig.brain.contexts.lock().unwrap()[0].messages).unwrap();
    assert!(first.contains(FIRST) && first.contains("src/core.rs"), "{first}");
    assert_eq!(asked(&rig).len(), 1);
}

#[tokio::test]
async fn a_small_change_leaves_the_map_alone() {
    let rig = started().await;
    rig.sandbox.touch(&paths(3, "src"), false);
    rig.turn("again", 2).await;
    assert_eq!(seen(&rig).matches(MAP.lines().next().unwrap()).count(), 1, "{}", seen(&rig));
    assert_eq!(asked(&rig).len(), 1);
}

#[tokio::test]
async fn many_files_changed_give_a_fresh_map_at_the_end_of_the_conversation() {
    let rig = started().await;
    rig.sandbox.touch(&paths(12, "src"), false);
    rig.turn("again", 2).await;
    let told = seen(&rig);
    assert!(told.contains(REFRESH), "{told}");
    assert!(told.find(FIRST).unwrap() < told.find(REFRESH).unwrap(), "{told}");
    assert_eq!(asked(&rig).len(), 2);
}

#[tokio::test]
async fn changes_add_up_across_turns() {
    let rig = started().await;
    rig.sandbox.touch(&paths(6, "one"), false);
    rig.turn("second", 2).await;
    assert!(!seen(&rig).contains(REFRESH));
    rig.sandbox.touch(&paths(6, "two"), false);
    rig.turn("third", 3).await;
    assert!(seen(&rig).contains(REFRESH));
}

#[tokio::test]
async fn a_file_added_or_removed_is_a_large_change() {
    let rig = started().await;
    rig.sandbox.touch(&["src/new.rs".into()], true);
    rig.turn("again", 2).await;
    assert!(seen(&rig).contains(REFRESH));
}

#[tokio::test]
async fn what_the_project_asks_about_before_reading_is_left_out_of_every_map() {
    let rig = Rig::start(Setup {
        sandbox: FakeSandbox::with_repo_map(MAP),
        steps: vec![vec![act("m1", SandboxAction::RepoMap { budget: 300, exclude: Vec::new() })]],
        configure: Box::new(|config| {
            config.policy.ask_read.push(Rule {
                pattern: "secrets/**".into(),
                source: RuleSource { file: "AGENTS.md".into(), line: 3, origin: RuleOrigin::Project },
            });
        }),
        ..Setup::default()
    })
    .await;
    rig.turn("hello", 1).await;
    let maps = asked(&rig);
    assert_eq!(maps.len(), 2, "the session's own map, and the agent's: {maps:?}");
    for map in maps {
        let SandboxAction::RepoMap { exclude, .. } = map else { unreachable!() };
        assert!(exclude.contains(&"secrets/**".to_string()), "the project's rule: {exclude:?}");
        assert!(exclude.contains(&"**/secrets.*".to_string()), "files that usually hold secrets: {exclude:?}");
    }
}

#[tokio::test]
async fn a_sandbox_without_a_repo_map_is_never_asked_for_one() {
    let rig = Rig::start(Setup::default()).await;
    rig.turn("hello", 1).await;
    assert!(asked(&rig).is_empty());
    assert!(!seen(&rig).contains(FIRST));
}
