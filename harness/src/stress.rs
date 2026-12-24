//! What a frame costs as a session grows, and how the screen takes hostile text and odd sizes.
//! By hand:
//!
//! ```text
//! cargo test --release -p breacher-harness --bins stress -- --ignored --nocapture --test-threads 1
//! ```

use std::time::{Duration, Instant};

use breacher_contracts::{Event, Message, Role, Timestamp, TurnId};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::app::App;

fn ms(name: &str, took: Duration) {
    println!("STRESS {name} = {:.3} ms", took.as_secs_f64() * 1e3);
}

fn say(app: &mut App, role: Role, text: &str) {
    app.apply(Event::Message { turn: TurnId::new("t"), message: Message::text(role, text, Timestamp(1)) });
}

fn long_session(messages: usize) -> App {
    let mut app = App::new(false);
    let paragraph =
        "Breacher reads the file, changes one line, and runs the checks again before it answers. ".repeat(12);
    for n in 0..messages {
        say(&mut app, if n % 2 == 0 { Role::User } else { Role::Agent }, &format!("{n} {paragraph}"));
    }
    app
}

/// The mean time of a frame of `app` at 120x40.
fn frame(app: &mut App) -> Duration {
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let mut frames = 0;
    let at = Instant::now();
    while frames < 5 || (at.elapsed() < Duration::from_millis(300) && frames < 200) {
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
        frames += 1;
    }
    at.elapsed() / frames
}

#[test]
#[ignore = "a stress run, by hand"]
fn frames_as_the_transcript_grows() {
    for messages in [10, 100, 1_000, 10_000] {
        ms(&format!("ui.frame_{messages}_messages"), frame(&mut long_session(messages)));
    }
}

/// An answer streamed in 4-character pieces with a frame for each, as a fast model does it.
#[test]
#[ignore = "a stress run, by hand"]
fn a_streamed_answer() {
    let mut app = long_session(200);
    let turn = TurnId::new("t");
    app.apply(Event::TurnStarted { turn: turn.clone() });
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let at = Instant::now();
    for _ in 0..2_000 {
        app.apply(Event::TextDelta { turn: turn.clone(), text: "word ".into() });
        terminal.draw(|frame| crate::ui::draw(frame, &mut app)).unwrap();
    }
    ms("ui.stream_2000_deltas_after_200_messages", at.elapsed());
}

/// Every terminal size from nothing up, with wide, combining, right-to-left and control
/// characters in the transcript and the input: no panic, whatever is shown.
#[test]
#[ignore = "a stress run, by hand"]
fn odd_sizes_and_hostile_text() {
    let mut app = App::new(false);
    for text in
        ["日本語のテキスト👩‍👩‍👧‍👦🏳️‍🌈", "e\u{301}\u{301}\u{301}", "\u{202e}abc", "\x1b[2J\x1b]0;x\x07\r\n\t", "", "\u{0}"]
    {
        say(&mut app, Role::Agent, &text.repeat(40));
        app.input.push_str(text);
    }
    app.apply(Event::TurnStarted { turn: TurnId::new("t") });
    let at = Instant::now();
    for width in 0..=60 {
        for height in 0..=30 {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| crate::ui::draw(frame, &mut app)).unwrap();
        }
    }
    ms("ui.1891_odd_sizes", at.elapsed());
}
