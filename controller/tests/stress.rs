//! How the controller holds up in long sessions and with large output. By hand:
//!
//! ```text
//! cargo test --release -p breacher-controller --test stress -- --ignored --nocapture
//! ```

mod common;

use std::time::{Duration, Instant};

use breacher_contracts::Event;
use breacher_controller::scrub::Scrubber;
use common::*;

fn ms(name: &str, took: Duration) {
    println!("STRESS {name} = {:.3} ms", took.as_secs_f64() * 1e3);
}

/// Every output headed for the model is scrubbed first: source code, log lines, and one long
/// line without a space (a minified file).
#[test]
#[ignore = "a stress run, by hand"]
fn scrubbing_large_output() {
    let scrubber = Scrubber::with_key([5; 32]);
    let code = "    let value = compute(&input, 42).map_err(|err| format!(\"failed: {err}\"))?;\n";
    let log = "2026-12-21T18:04:27.899195Z INFO request id=7f3a9c1e2b4d5f60 path=/api/v1/items status=200 took=12ms\n";
    let hex = "a9f3c2e18b7d4056";
    for (name, unit) in [("code", code), ("log", log), ("one_line", hex)] {
        for kib in [64_usize, 1024] {
            let text: String = unit.repeat(kib * 1024 / unit.len());
            let at = Instant::now();
            std::hint::black_box(scrubber.scrub(&text));
            ms(&format!("scrub.{name}_{kib}KiB"), at.elapsed());
        }
    }
}

/// One turn of many steps, each a command with 4 KiB of output: what a step costs Breacher itself
/// as the conversation grows (the model and the sandbox are instant fakes).
#[tokio::test]
#[ignore = "a stress run, by hand"]
async fn a_turn_of_many_steps() {
    for steps in [50_usize, 200, 800] {
        let sandbox = FakeSandbox::new();
        sandbox.script("ls", &[0], &"src/main.rs is a file in the workspace\n".repeat(100));
        let script = (0..steps).map(|n| vec![act(&format!("x{n}"), exec("ls"))]).collect();
        let mode = Some(breacher_contracts::ApprovalMode::Auto);
        let rig = Rig::start(Setup { steps: script, sandbox, mode, ..Setup::default() }).await;
        let at = Instant::now();
        rig.say("go").await;
        while rig.sink.count(|e| matches!(e, Event::TurnDone { .. })) == 0 {
            assert!(at.elapsed() < Duration::from_secs(60), "{steps} steps took over a minute");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let took = at.elapsed();
        assert_eq!(rig.sandbox.execs().len(), steps);
        ms(&format!("controller.turn_{steps}_steps"), took);
        ms(&format!("controller.per_step_at_{steps}"), took / steps as u32);
    }
}
