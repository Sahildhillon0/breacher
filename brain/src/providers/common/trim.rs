//! Keeping a request inside the context window, without a network call.
//!
//! The estimate is deliberately pessimistic: one token per three bytes of the JSON that is sent
//! (real tokenisers average closer to four). Reasoning another provider made is never sent, so it
//! counts for nothing.
//!
//! What goes, in order (the ladder OpenCode's compaction uses for a transcript that doesn't fit):
//! 1. the oldest exchanges' tool outputs are clipped to their start and end - the bulk of a
//!    context is what tools printed, while the task and the shape of the work stay;
//! 2. whole exchanges (a user message and everything up to the next one) are dropped oldest
//!    first, so a `tool_use` is never separated from its `tool_result`;
//! 3. if the newest exchange alone is too large (one agent turn can run for a long time with no
//!    new user message), its own older outputs are clipped, then its oldest steps are dropped,
//!    cut only where no call is left without its result. The user's message that opened it stays:
//!    it is the task. The last step's outputs are clipped only when nothing else is enough.
//!
//! Each stage removes a little more than it must, in whole eighths of the budget, so the start
//! of the request stays the same for many steps and the provider's prompt cache keeps working.
//!
//! Only a newest message that can't fit even alone is an error.

use std::borrow::Cow;
use std::collections::HashSet;

use breacher_contracts::{BrainError, Content, Message, Outcome, Role};
use serde_json::Value;

/// Bytes per token in the estimate.
const BYTES_PER_TOKEN: u64 = 3;

/// What is removed is rounded up to a multiple of this share of the budget.
const STEPS_PER_BUDGET: u64 = 8;

/// Characters kept of an old output's start and end: file names, symbols and errors usually
/// sit at one end, not in the middle.
const CLIP_HEAD: usize = 1_000;
const CLIP_TAIL: usize = 500;
/// The note a clipped output gets, and the room kept for it: an output shorter than both ends
/// and the note together would grow when clipped, so it isn't.
const CLIP_NOTE: usize = 64;

/// A conservative token estimate for anything that will be sent as JSON.
pub(crate) fn estimate(value: &Value) -> u64 {
    (value.to_string().len() as u64).div_ceil(BYTES_PER_TOKEN)
}

/// A message's estimate, for a provider that sends back `own`'s reasoning only. What it leaves
/// out (other reasoning, a summary) costs nothing.
fn estimate_message(message: &Message, own: Option<&str>) -> u64 {
    match &message.content {
        Content::Reasoning { provider, .. } if own != Some(provider.as_str()) => return 0,
        Content::Summary { .. } => return 0,
        _ => {}
    }
    serde_json::to_string(&message.content).map_or(0, |json| json.len() as u64).div_ceil(BYTES_PER_TOKEN) + 4
}

fn total(conversation: &[Message], own: Option<&str>) -> u64 {
    conversation.iter().map(|message| estimate_message(message, own)).sum()
}

/// The size to shorten `total` to: `budget` or a little less, so what goes is a whole number of
/// eighths of the budget. Without the rounding every step would move the cut, and with it the
/// start of the request that the provider's prompt cache is keyed on.
fn goal(total: u64, budget: u64) -> u64 {
    let step = (budget / STEPS_PER_BUDGET).max(1);
    total.saturating_sub(total.saturating_sub(budget).div_ceil(step) * step)
}

/// The messages to send (the conversation itself when nothing had to go), and whether anything
/// was left out or clipped, for the note the model gets about it.
#[derive(Debug)]
pub(crate) struct Fitted<'a> {
    pub(crate) messages: Cow<'a, [Message]>,
    pub(crate) trimmed: bool,
}

/// The conversation fitted into `budget` tokens (see the module's ladder), for a request sized
/// against a `window`-token context by a provider that sends back `own`'s reasoning (none when
/// `None`). `Err` only when the newest message can't fit, which no trimming can fix; the error
/// carries the window it was sized for.
pub(crate) fn fit<'a>(
    conversation: &'a [Message],
    own: Option<&str>,
    budget: u64,
    window: u64,
) -> Result<Fitted<'a>, BrainError> {
    let mut left = total(conversation, own);
    if left <= budget {
        return Ok(Fitted { messages: Cow::Borrowed(conversation), trimmed: false });
    }
    let trimmed = |messages| Ok(Fitted { messages: Cow::Owned(messages), trimmed: true });
    // Every stage aims for the goal, but the next one only starts when the budget itself isn't met.
    let goal = goal(left, budget);
    let mut messages = conversation.to_vec();

    // 1. The oldest exchanges' outputs, clipped.
    let starts = starts(&messages);
    let newest = starts.last().copied().unwrap_or(0);
    clip_until(&mut messages[..newest], &mut left, goal, own);
    if left <= budget {
        return trimmed(messages);
    }

    // 2. Whole exchanges, the oldest first.
    let mut kept = 0;
    while left > goal && kept + 1 < starts.len() {
        left -= total(&messages[starts[kept]..starts[kept + 1]], own);
        kept += 1;
    }
    messages.drain(..starts[kept]);
    if left <= budget {
        return trimmed(messages);
    }

    // 3. Only the newest exchange is left, and it is too large. Before the agent has done
    // anything in it, what is too large is the user's own message: never shortened unasked.
    if !messages.iter().any(|m| matches!(m.role, Role::Agent | Role::Observation)) {
        return Err(BrainError::ContextTooLarge { window: Some(window) });
    }
    let cuts = cuts(&messages);
    let results_end = messages.iter().rposition(|m| matches!(m.content, Content::Observation { .. }));
    let last_step = cuts.iter().rev().find(|cut| results_end.is_none_or(|end| **cut <= end)).copied().unwrap_or(0);
    clip_until(&mut messages[..last_step], &mut left, goal, own);
    if left <= budget {
        return trimmed(messages);
    }
    let task = matches!((&messages[0].role, &messages[0].content), (Role::User, Content::Text { .. }))
        .then(|| messages[0].clone());
    // Where the kept part may begin: right after the task (nothing dropped), or at a cut.
    let first = usize::from(task.is_some());
    let from: Vec<usize> = std::iter::once(first).chain(cuts.iter().copied().filter(|cut| *cut > first)).collect();
    let up_to_last: Vec<usize> = from.iter().copied().filter(|cut| *cut <= last_step.max(first)).collect();
    if let Some(kept) = cut(&messages, task.as_ref(), &up_to_last, budget, own) {
        return trimmed(kept);
    }
    // The last step alone is too large: its outputs are clipped too, then a long task. Only when
    // that isn't enough may the cut come after the last step (at a note, say), which loses the
    // outputs the model just asked for, and only then does the task go.
    clip_until(&mut messages[last_step..], &mut left, 0, own);
    let without_task = if task.is_some() { &cuts } else { &from };
    let shorter = task.as_ref().and_then(shorter_task);
    let beside_the_task = |from: &[usize]| {
        cut(&messages, task.as_ref(), from, budget, own)
            .or_else(|| cut(&messages, Some(shorter.as_ref()?), from, budget, own))
    };
    let kept = beside_the_task(&up_to_last)
        .or_else(|| beside_the_task(&from))
        .or_else(|| cut(&messages, None, without_task, budget, own));
    kept.map_or(Err(BrainError::ContextTooLarge { window: Some(window) }), trimmed)
}

/// Clips outputs, the oldest first, until `left` is down to `goal`.
fn clip_until(messages: &mut [Message], left: &mut u64, goal: u64, own: Option<&str>) {
    for message in messages {
        if *left <= goal {
            break;
        }
        if let Some(shorter) = clip(message) {
            *left -= estimate_message(message, own).saturating_sub(estimate_message(&shorter, own));
            *message = shorter;
        }
    }
}

/// `task` and the messages from the first of the places in `from` that fits.
fn cut(
    messages: &[Message],
    task: Option<&Message>,
    from: &[usize],
    budget: u64,
    own: Option<&str>,
) -> Option<Vec<Message>> {
    let task_cost = task.map_or(0, |task| estimate_message(task, own));
    let mut sizes = vec![task_cost; messages.len() + 1];
    for i in (0..messages.len()).rev() {
        sizes[i] = sizes[i + 1] + estimate_message(&messages[i], own);
    }
    let goal = goal(sizes[*from.first()?], budget);
    let fits = |most: u64| from.iter().copied().find(|at| sizes[*at] <= most);
    let at = fits(goal).or_else(|| fits(budget))?;
    Some(task.into_iter().chain(&messages[at..]).cloned().collect())
}

/// Where an exchange can be cut: every place after its first message that begins with neither
/// an output nor reasoning, and where every call before it has its result.
fn cuts(messages: &[Message]) -> Vec<usize> {
    let mut cuts = Vec::new();
    let mut open: HashSet<&str> = HashSet::new();
    for (i, message) in messages.iter().enumerate() {
        let begins_a_step = !matches!(message.content, Content::Observation { .. } | Content::Reasoning { .. });
        if i > 0 && open.is_empty() && begins_a_step {
            cuts.push(i);
        }
        match &message.content {
            Content::Action { request } => {
                open.insert(request.id.as_str());
            }
            Content::Observation { observation } => {
                open.remove(observation.action_id.as_str());
            }
            _ => {}
        }
    }
    cuts
}

/// A long task (a pasted log, say) shortened to its start and end.
fn shorter_task(task: &Message) -> Option<Message> {
    let Content::Text { text } = &task.content else { return None };
    Some(Message { content: Content::Text { text: cut_text(text)? }, ..task.clone() })
}

/// The index where each exchange starts: every message the user typed, and 0 when the first
/// message isn't one (a resumed conversation's first entry can be anything).
fn starts(conversation: &[Message]) -> Vec<usize> {
    let mut starts: Vec<usize> = conversation
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User && matches!(m.content, Content::Text { .. }))
        .map(|(i, _)| i)
        .collect();
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    starts
}

/// The message with its output clipped to [`CLIP_HEAD`] characters of its start and
/// [`CLIP_TAIL`] of its end, when it is an observation long enough to be worth it.
fn clip(message: &Message) -> Option<Message> {
    let Content::Observation { observation } = &message.content else { return None };
    let mut any = false;
    let mut cut = |text: &str| match cut_text(text) {
        Some(shorter) => {
            any = true;
            shorter
        }
        None => text.to_string(),
    };
    let outcome = match &observation.outcome {
        Outcome::Text { content } => Outcome::Text { content: cut(content) },
        Outcome::Exec { exit_code, stdout, stderr } => {
            Outcome::Exec { exit_code: *exit_code, stdout: cut(stdout), stderr: cut(stderr) }
        }
        Outcome::File { content, hash } => Outcome::File { content: cut(content), hash: hash.clone() },
        Outcome::Patched { diff, hash } => Outcome::Patched { diff: cut(diff), hash: hash.clone() },
        other => other.clone(),
    };
    if !any {
        return None;
    }
    let mut observation = observation.clone();
    observation.outcome = outcome;
    Some(Message { content: Content::Observation { observation }, ..message.clone() })
}

/// `text` shortened to its start and end, when that and the note are shorter than the whole;
/// the middle is a note saying how much went.
fn cut_text(text: &str) -> Option<String> {
    let length = text.chars().count();
    if length <= CLIP_HEAD + CLIP_TAIL + CLIP_NOTE {
        return None;
    }
    let head: String = text.chars().take(CLIP_HEAD).collect();
    let tail: String = text.chars().skip(length - CLIP_TAIL).collect();
    let left = length - CLIP_HEAD - CLIP_TAIL;
    Some(format!("{head}\n…[{left} characters left out]…\n{tail}"))
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{ActionId, Observation, Timestamp};

    use super::*;

    const WINDOW: u64 = 32_768;

    fn user(text: &str) -> Message {
        Message::text(Role::User, text, Timestamp(0))
    }

    fn agent(text: &str) -> Message {
        Message::text(Role::Agent, text, Timestamp(0))
    }

    fn call(id: &str) -> Message {
        let request = breacher_contracts::ActionRequest {
            id: ActionId::new(id),
            action: breacher_contracts::Action::Sandbox {
                action: breacher_contracts::SandboxAction::ReadFile { path: "a.rs".into() },
            },
            reason: None,
        };
        Message { role: Role::Agent, content: Content::Action { request }, at: Timestamp(0) }
    }

    fn result(id: &str, size: usize) -> Message {
        let observation = Observation::new(ActionId::new(id), Outcome::Text { content: "x".repeat(size) });
        Message { role: Role::Observation, content: Content::Observation { observation }, at: Timestamp(0) }
    }

    fn output(message: &Message) -> &str {
        let Content::Observation { observation } = &message.content else { panic!("not a result: {message:?}") };
        let Outcome::Text { content } = &observation.outcome else { panic!("not text") };
        content
    }

    fn sent<'a>(fitted: &'a Fitted) -> &'a [Message] {
        fitted.messages.as_ref()
    }

    #[test]
    fn nothing_is_trimmed_when_it_fits() {
        let conversation = vec![user("a"), agent("b"), user("c")];
        let fitted = fit(&conversation, None, total(&conversation, None), WINDOW).unwrap();
        assert_eq!(sent(&fitted), conversation.as_slice());
        assert!(!fitted.trimmed);
        assert!(matches!(fitted.messages, Cow::Borrowed(_)), "fits: nothing is copied");
    }

    #[test]
    fn the_oldest_whole_exchanges_go_first() {
        let conversation = vec![
            user("first"),
            agent("x".repeat(3000).as_str()),
            user("second"),
            result("t1", 3000),
            user("third"),
            agent("short"),
        ];
        let newest = total(&conversation[4..], None);
        let fitted = fit(&conversation, None, newest, WINDOW).unwrap();
        assert_eq!(sent(&fitted), &conversation[4..]);
        assert!(fitted.trimmed);
        let fitted = fit(&conversation, None, newest + total(&conversation[2..4], None), WINDOW).unwrap();
        // The second exchange is kept (its output clipped, since clipping comes first), and
        // the first is gone.
        assert_eq!(fitted.messages[0], conversation[2]);
        assert_eq!(fitted.messages.len(), 4);
        assert_eq!(&fitted.messages[2..], &conversation[4..]);
    }

    #[test]
    fn an_old_output_is_clipped_before_its_exchange_is_dropped() {
        let conversation = vec![user("first"), agent("reading"), result("t1", 30_000), user("second"), agent("done")];
        let newest = total(&conversation[3..], None);
        // Far too small for the first exchange whole, but enough for it clipped.
        let fitted = fit(&conversation, None, newest + 800, WINDOW).unwrap();
        assert_eq!(fitted.messages.len(), conversation.len(), "the exchange stays");
        assert!(fitted.trimmed);
        let Content::Observation { observation } = &fitted.messages[2].content else { panic!("still a result") };
        let Outcome::Text { content } = &observation.outcome else { panic!("still text") };
        assert!(content.contains("characters left out") && content.len() < 30_000, "{} bytes", content.len());
        // The newest exchange is never clipped: it is what the model is working with.
        assert_eq!(&fitted.messages[3..], &conversation[3..]);
    }

    #[test]
    fn a_tool_result_is_never_kept_without_its_exchange() {
        let conversation = vec![user("go"), agent("calling"), result("t1", 9000), user("next")];
        let fitted = fit(&conversation, None, total(&conversation[3..], None), WINDOW).unwrap();
        assert_eq!(sent(&fitted), &conversation[3..], "the call and its result go together");
    }

    #[test]
    fn the_newest_exchange_is_cut_at_a_whole_step() {
        // One turn with two steps; only the second step fits.
        let conversation = vec![user("go"), agent("first"), result("t1", 9000), agent("second"), result("t2", 300)];
        let only_the_second = total(&conversation[3..], None);
        assert_eq!(sent(&fit(&conversation, None, only_the_second, WINDOW).unwrap()), &conversation[3..]);
        // With room for the task beside it, the task stays.
        let with_the_task = only_the_second + total(&conversation[..1], None);
        let fitted = fit(&conversation, None, with_the_task, WINDOW).unwrap();
        assert_eq!(sent(&fitted), [&conversation[..1], &conversation[3..]].concat());
    }

    #[test]
    fn the_newest_exchange_keeps_its_task_and_clips_its_older_outputs_first() {
        let conversation = vec![user("go"), call("c1"), result("c1", 9000), call("c2"), result("c2", 3000)];
        let fitted = fit(&conversation, None, total(&conversation, None) - 1000, WINDOW).unwrap();
        assert_eq!(fitted.messages.len(), conversation.len(), "nothing dropped");
        assert!(output(&fitted.messages[2]).contains("characters left out"));
        assert_eq!(&fitted.messages[3..], &conversation[3..], "what the model just read stays whole");
        assert_eq!(fitted.messages[0], conversation[0]);
        assert!(fitted.trimmed);
        // Too small for the first step even clipped: it goes, the task doesn't.
        let small = total(&conversation[3..], None) + total(&conversation[..1], None);
        let fitted = fit(&conversation, None, small, WINDOW).unwrap();
        assert_eq!(sent(&fitted), [&conversation[..1], &conversation[3..]].concat());
    }

    #[test]
    fn one_output_too_large_for_the_window_is_clipped_not_refused() {
        // With or without a note after it: dropping the output would leave the model without it.
        let note = Message::text(Role::System, "the user switched the model", Timestamp(0));
        for tail in [vec![], vec![note]] {
            let conversation = [vec![user("go"), call("c1"), result("c1", 100_000)], tail].concat();
            let fitted = fit(&conversation, None, 2_000, WINDOW).unwrap();
            assert_eq!(fitted.messages.len(), conversation.len());
            assert_eq!(&fitted.messages[..2], &conversation[..2]);
            assert!(output(&fitted.messages[2]).contains("characters left out"));
        }
    }

    /// The rounded goal is a preference: meeting it must not cost the outputs the model just asked
    /// for, when they fit the budget.
    #[test]
    fn a_note_after_the_last_step_never_replaces_its_outputs_when_they_fit() {
        let note = Message::text(Role::System, "job j1 finished", Timestamp(0));
        let old_step = [call("c0"), result("c0", 1_500)];
        let last_step: Vec<Message> =
            (1..=4).map(|n| call(&format!("c{n}"))).chain((1..=4).map(|n| result(&format!("c{n}"), 9_000))).collect();
        let clipped: Vec<Message> = last_step.iter().map(|m| clip(m).unwrap_or_else(|| m.clone())).collect();
        // A whole task, and one that has to be shortened to make room.
        for task in ["t".repeat(1_500), "t".repeat(6_000)] {
            let task = user(&task);
            let kept = shorter_task(&task).unwrap_or_else(|| task.clone());
            let expected = [vec![kept], clipped.clone(), vec![note.clone()]].concat();
            let conversation = [vec![task], old_step.to_vec(), last_step.clone(), vec![note.clone()]].concat();
            // Just enough, so well over the goal (at least an eighth of the budget less).
            let fitted = fit(&conversation, None, total(&expected, None) + 20, WINDOW).unwrap();
            assert_eq!(sent(&fitted), expected);
        }
    }

    #[test]
    fn a_long_task_is_shortened_only_once_its_turn_outgrows_the_window() {
        let task = format!("fix this: {}", "l".repeat(5_000));
        let conversation = vec![user(&task), call("c1"), result("c1", 1_000)];
        let fitted = fit(&conversation, None, 1_200, WINDOW).unwrap();
        let Content::Text { text } = &fitted.messages[0].content else { panic!("{fitted:?}") };
        assert!(text.starts_with("fix this: ") && text.contains("characters left out"), "{text}");
        assert_eq!(&fitted.messages[1..], &conversation[1..]);
        // Before the agent has done anything, the user hears that their message is too long.
        assert!(fit(&conversation[..1], None, 1_200, WINDOW).is_err());
    }

    /// The provider's prompt cache is keyed on the start of the request: one more small step
    /// mustn't move what was cut (F020).
    #[test]
    fn the_cut_stays_put_while_the_turn_grows_a_little() {
        let mut conversation = vec![user("old"), call("o"), result("o", 9_000), user("go")];
        let step = |n: usize| [call(&format!("c{n}")), result(&format!("c{n}"), 300)];
        for n in 0..40 {
            conversation.extend(step(n));
        }
        // Over budget at each stage: outputs clipped, exchanges dropped, the turn itself cut.
        for budget in [total(&conversation, None) - 500, total(&conversation[3..], None) - 500] {
            let mut grown = conversation.clone();
            let mut starts_seen = Vec::new();
            for n in 40..52 {
                let fitted = fit(&grown, None, budget, WINDOW).unwrap();
                assert!(fitted.trimmed && total(&fitted.messages, None) <= budget);
                starts_seen.push(fitted.messages[..4].to_vec());
                grown.extend(step(n));
            }
            starts_seen.dedup();
            assert!(starts_seen.len() <= 4, "{} different starts in 12 steps", starts_seen.len());
        }
    }

    #[test]
    fn only_reasoning_that_is_sent_counts() {
        let thought = |provider: &str| Message {
            role: Role::Agent,
            content: Content::Reasoning {
                provider: breacher_contracts::ProviderId::new(provider),
                data: Value::String("x".repeat(200_000)),
            },
            at: Timestamp(0),
        };
        let conversation = vec![user("a"), thought("anthropic"), agent("b"), user("c")];
        for own in [None, Some("openai")] {
            let fitted = fit(&conversation, own, 1_000, WINDOW).unwrap();
            assert!(!fitted.trimmed, "{own:?}: another provider's reasoning isn't sent, so it takes no room");
        }
        let fitted = fit(&conversation, Some("anthropic"), 1_000, WINDOW).unwrap();
        assert_eq!(sent(&fitted), &conversation[3..], "its own is sent, and counts");
    }

    #[test]
    fn a_cut_waits_for_every_parallel_call() {
        let conversation =
            vec![user("go"), call("c1"), call("c2"), result("c1", 50), result("c2", 50), call("c3"), result("c3", 100)];
        let from_c3 = total(&conversation[5..], None);
        assert_eq!(
            sent(&fit(&conversation, None, from_c3, WINDOW).unwrap()),
            &conversation[5..],
            "c2's result is before c3's call"
        );
        // Between the parallel calls nothing fits a cut: c1 would lose its result. The room left
        // over keeps the task.
        let fitted = fit(&conversation, None, total(&conversation[4..], None), WINDOW).unwrap();
        assert_eq!(sent(&fitted), [&conversation[..1], &conversation[5..]].concat());
    }

    #[test]
    fn too_large_even_alone_is_an_error_that_says_the_window() {
        let conversation = vec![user("hi"), result("t1", 100_000)];
        let err = fit(&conversation, None, 100, WINDOW).unwrap_err();
        assert_eq!(err, BrainError::ContextTooLarge { window: Some(WINDOW) });
        assert!(err.to_string().contains("32768") && err.to_string().contains("raise"), "{err}");
    }

    #[test]
    fn the_estimate_is_pessimistic() {
        let value = serde_json::json!({ "text": "x".repeat(400) });
        assert!(estimate(&value) >= 400 / 3);
    }
}
