use std::fs;

use breacher_brain::Replay;
use breacher_contracts::{AccountRef, Limit, RuleOrigin};

use super::*;
use crate::settings::{Parsed, parse};

const KEY: &str = "fixture-only-gemini-credential-123456";

fn settings(flags: &[&str], keys: &[&str]) -> Settings {
    let args = ["run", "--ci", "--task", "hello", "--steps", "2"].into_iter().chain(flags.iter().copied());
    let Parsed::Run(settings) = parse(args.map(str::to_owned), &|name| match name {
        "BREACHER_MODEL" => Some("gemini-3.8-flash".into()),
        _ if keys.contains(&name) => Some(KEY.into()),
        _ => None,
    })
    .unwrap() else {
        panic!("expected a run");
    };
    settings
}

#[tokio::test]
async fn gemini_environment_run_completes_with_scrubbed_events_and_audit() {
    let dir = std::env::temp_dir().join(format!("breacher-gemini-ci-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let root = dir.join("repo");
    assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&root).status().unwrap().success());
    let mut settings = settings(&[], &["GEMINI_API_KEY"]);
    let run = settings.run.as_mut().unwrap();
    run.fake = true; // Only the workplace is fake. The model uses the real Gemini adapter with replay transport.
    run.output = dir.clone();
    run.events = Some(dir.join("events.jsonl"));
    let mut policy = ProjectPolicy::default();
    policy.budgets.steps_per_turn = Some(Limit { value: 2, line: 1, origin: RuleOrigin::User });
    let task = Task { text: format!("hello {KEY}"), workspace: wiring::workspace(&root), policy };
    let replay = Replay::new();
    replay.push_fixture("gemini/fixtures/text.sse");
    let hosted = crate::providers::replaying(&replay);
    let status = settings.run.as_ref().unwrap().session(&settings, task, &*hosted).await.unwrap();
    assert_eq!(status, ExitCode::SUCCESS);
    let events = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let audit = fs::read_to_string(dir.join("audit.jsonl")).unwrap();
    crate::audit::verify(&audit).unwrap();
    let rows: Vec<Event> = events.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(matches!(&rows[0], Event::SessionStarted { account, brain, .. }
        if *account == AccountRef::new("gemini", "env") && brain.model == "gemini-3.8-flash"));
    assert!(matches!(rows.last(), Some(Event::SessionEnded { .. })));
    assert!(audit.contains("Hello there.") && audit.contains("gemini-key"));
    let requests = replay.request_bodies();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].to_string().contains(KEY) && !events.contains(KEY) && !audit.contains(KEY));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_question_with_quotes_and_line_breaks_is_a_task_not_a_bad_file_name() {
    for text in ["Why does it fail?", "Fix \"foo\"", "a * b | c", "is x < y\nor y > x?"] {
        let args = ["--ci", "--fake", "--steps", "2", "--task", text].map(String::from);
        assert_eq!(policy::parse(args.into_iter()).unwrap().task_text().as_deref(), Ok(text));
    }
}

#[test]
fn only_what_ends_the_turn_decides_the_exit_code() {
    let error = |message: String| Event::Error { turn: None, message };
    let stop = Event::Message {
        turn: "t".into(),
        message: Message::text(Role::System, "stopped: output limit", breacher_contracts::Timestamp(1)),
    };
    let after = |events: &[Event]| events.iter().fold(ExitCode::SUCCESS, status_after);
    let no_map = error(format!("{NO_REPO_MAP}: it took too long"));
    let unsaved = error("could not save the message: disk full".into());
    assert_eq!(after(std::slice::from_ref(&no_map)), ExitCode::SUCCESS, "the turn went on");
    assert_eq!(after(&[no_map, stop.clone()]), ExitCode::from(3));
    assert_eq!(after(&[unsaved, stop]), ExitCode::FAILURE, "a stop doesn't hide it");
}

#[tokio::test]
async fn multiple_keys_require_an_explicit_matching_provider() {
    let hosted = crate::providers::replaying(&Replay::new());
    let scrubber = Scrubber::new().unwrap();
    let keys = ["ANTHROPIC_API_KEY", "GEMINI_API_KEY"];
    for flags in [&[][..], &["--provider", "groq"]] {
        let result = wiring::Models::for_ci(&settings(flags, &keys), &scrubber, &*hosted).await;
        assert!(matches!(result, Err(why) if why.contains("--provider")));
    }
    let selected = settings(&["--provider", "gemini"], &keys);
    let (_, account) = wiring::Models::for_ci(&selected, &scrubber, &*hosted).await.unwrap();
    assert_eq!(account, AccountRef::new("gemini", "env"));
}
