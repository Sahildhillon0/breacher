//! Pastes on Windows (D-185): the console has no bracketed paste, so a paste reaches crossterm
//! as one key press per character, each line break as `Enter`, and every pasted line would be
//! sent as a message of its own. [`Keys`] wraps the terminal's events: a burst of text keys
//! arriving faster than anyone types (each within [`BURST_GAP`] of the last) that holds a line
//! break is turned back into one [`Event::Paste`]. A burst without a line break goes through as
//! the keys it was, so nothing about typing changes. Elsewhere the terminal marks pastes itself
//! (bracketed paste) and the events pass through untouched.

use std::io;
use std::time::Duration;

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use futures::{Stream, StreamExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// The longest gap between two keys of one paste. A pasted burst comes in microseconds apart;
/// typing, even key repeat, is tens of milliseconds apart. `None` where the terminal marks pastes
/// itself.
const BURST_GAP: Option<Duration> = if cfg!(windows) { Some(Duration::from_millis(10)) } else { None };

/// The terminal's events, with Windows pastes put back together. They are read on a task of their
/// own: a burst half read is never lost when whoever waits in [`next`](Self::next) turns to
/// something else, and the gaps between keys stay the real ones while the UI is busy.
pub(crate) struct Keys {
    events: mpsc::UnboundedReceiver<io::Result<Event>>,
    reader: JoinHandle<()>,
}

impl Keys {
    pub(crate) fn new() -> Self {
        Self::over(EventStream::new(), BURST_GAP)
    }

    fn over(stream: impl Stream<Item = io::Result<Event>> + Send + 'static, gap: Option<Duration>) -> Self {
        let (tx, events) = mpsc::unbounded_channel();
        Self { events, reader: tokio::spawn(read(stream, gap, tx)) }
    }

    /// The next event; `None` when the terminal's events end. Dropping the wait loses nothing.
    pub(crate) async fn next(&mut self) -> Option<io::Result<Event>> {
        self.events.recv().await
    }

    /// Whether an event is here already.
    pub(crate) fn waiting(&self) -> bool {
        !self.events.is_empty()
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Whether anything in Breacher acts on `event`. Key releases (which only Windows reports) and
/// pointer moves don't count: a release taken for a press would do everything twice, and each
/// move would redraw the screen.
fn wanted(event: &Event) -> bool {
    match event {
        Event::Key(key) => key.kind != KeyEventKind::Release,
        Event::Mouse(mouse) => {
            !matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Drag(_) | MouseEventKind::Up(_))
        }
        _ => true,
    }
}

/// Passes `stream`'s events on, in order, with each burst of text keys closer together than `gap`
/// made one event if it is a paste.
async fn read(
    stream: impl Stream<Item = io::Result<Event>> + Send,
    gap: Option<Duration>,
    events: mpsc::UnboundedSender<io::Result<Event>>,
) {
    let stream = stream.filter(|event| std::future::ready(event.as_ref().map_or(true, wanted)));
    let mut stream = std::pin::pin!(stream);
    while let Some(first) = stream.next().await {
        let mut out = Vec::new();
        match (first, gap) {
            (Ok(Event::Key(key)), Some(gap)) if is_text(&key) => {
                let mut burst = vec![key];
                let after = loop {
                    match tokio::time::timeout(gap, stream.next()).await {
                        Ok(Some(Ok(Event::Key(key)))) if is_text(&key) => burst.push(key),
                        Ok(other) => break other,
                        Err(_) => break None,
                    }
                };
                out.extend(coalesce(burst).into_iter().map(Ok));
                out.extend(after);
            }
            (first, _) => out.push(first),
        }
        for event in out {
            if events.send(event).is_err() {
                return;
            }
        }
    }
}

/// A key that types text: a character (shifted or not), `Enter` or `Tab`, pressed or released.
fn is_text(key: &KeyEvent) -> bool {
    let plain = key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
    plain && matches!(key.code, KeyCode::Char(_) | KeyCode::Enter | KeyCode::Tab)
}

/// A burst of text keys as events: one paste when it holds a line break and more than one key
/// press, else the keys themselves.
fn coalesce(burst: Vec<KeyEvent>) -> Vec<Event> {
    let pressed: Vec<&KeyEvent> = burst.iter().filter(|key| key.kind != KeyEventKind::Release).collect();
    let breaks = pressed.iter().any(|key| key.code == KeyCode::Enter);
    if !breaks || pressed.len() < 2 {
        return burst.into_iter().map(Event::Key).collect();
    }
    let text = pressed
        .iter()
        .filter_map(|key| match key.code {
            KeyCode::Char(c) => Some(c),
            KeyCode::Enter => Some('\n'),
            KeyCode::Tab => Some('\t'),
            _ => None,
        })
        .collect();
    vec![Event::Paste(text)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn release(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release)
    }

    fn typed(text: &str) -> Vec<KeyEvent> {
        text.chars()
            .flat_map(|c| {
                let code = if c == '\n' { KeyCode::Enter } else { KeyCode::Char(c) };
                [press(code), release(code)]
            })
            .collect()
    }

    #[test]
    fn a_burst_with_line_breaks_is_one_paste() {
        assert_eq!(
            coalesce(typed("first line\nsecond\n\tthird")),
            vec![Event::Paste("first line\nsecond\n\tthird".into())]
        );
        let mut shifted = typed("a");
        shifted.push(KeyEvent::new(KeyCode::Char('B'), KeyModifiers::SHIFT));
        shifted.extend(typed("\n"));
        assert_eq!(coalesce(shifted), vec![Event::Paste("aB\n".into())]);
    }

    #[test]
    fn keys_without_a_line_break_stay_keys() {
        let keys = typed("abc");
        assert_eq!(coalesce(keys.clone()), keys.into_iter().map(Event::Key).collect::<Vec<_>>());
    }

    #[test]
    fn a_lone_enter_is_still_enter() {
        let keys = typed("\n");
        assert_eq!(coalesce(keys.clone()), keys.into_iter().map(Event::Key).collect::<Vec<_>>());
    }

    #[test]
    fn only_plain_typing_keys_make_a_burst() {
        assert!(is_text(&press(KeyCode::Char('x'))));
        assert!(is_text(&KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT)));
        assert!(is_text(&press(KeyCode::Enter)));
        assert!(!is_text(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(!is_text(&KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)));
        assert!(!is_text(&press(KeyCode::Up)));
    }

    /// A terminal whose events the test sends.
    fn keys() -> (mpsc::UnboundedSender<Event>, Keys) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let stream = futures::stream::poll_fn(move |cx| rx.poll_recv(cx).map(|event| event.map(Ok)));
        (tx, Keys::over(stream, Some(Duration::from_millis(10))))
    }

    /// Everything until the terminal's events end.
    async fn all(mut keys: Keys) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some(event) = keys.next().await {
            events.push(event.unwrap());
        }
        events
    }

    /// The UI loop drops the wait whenever anything else happens, a key's burst half read or not.
    #[tokio::test]
    async fn a_wait_cut_short_loses_no_key() {
        let (tx, mut keys) = keys();
        let feed = tokio::spawn(async move {
            for c in ['h', 'i'] {
                tx.send(Event::Key(press(KeyCode::Char(c)))).unwrap();
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            for c in "one\ntwo".chars() {
                let code = if c == '\n' { KeyCode::Enter } else { KeyCode::Char(c) };
                tx.send(Event::Key(press(code))).unwrap();
            }
        });
        let mut events = Vec::new();
        loop {
            tokio::select! {
                event = keys.next() => match event {
                    Some(event) => events.push(event.unwrap()),
                    None => break,
                },
                () = tokio::time::sleep(Duration::from_millis(1)) => {}
            }
        }
        feed.await.unwrap();
        let typed = ['h', 'i'].map(|c| Event::Key(press(KeyCode::Char(c))));
        assert_eq!(events, [&typed[..], &[Event::Paste("one\ntwo".into())]].concat());
    }

    #[tokio::test]
    async fn releases_and_pointer_moves_go_no_further() {
        use crossterm::event::{MouseButton, MouseEvent};
        let mouse = |kind| Event::Mouse(MouseEvent { kind, column: 1, row: 2, modifiers: KeyModifiers::NONE });
        let ctrl_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        let (tx, keys) = keys();
        for event in [
            Event::Key(ctrl_g),
            Event::Key(KeyEvent { kind: KeyEventKind::Release, ..ctrl_g }),
            mouse(MouseEventKind::Moved),
            mouse(MouseEventKind::ScrollUp),
            mouse(MouseEventKind::Drag(MouseButton::Left)),
            mouse(MouseEventKind::Up(MouseButton::Left)),
            Event::Key(release(KeyCode::Char('a'))),
            Event::Key(press(KeyCode::Char('b'))),
            Event::Resize(80, 24),
        ] {
            tx.send(event).unwrap();
        }
        drop(tx);
        let kept = vec![
            Event::Key(ctrl_g),
            mouse(MouseEventKind::ScrollUp),
            Event::Key(press(KeyCode::Char('b'))),
            Event::Resize(80, 24),
        ];
        assert_eq!(all(keys).await, kept, "in order, a burst before what ended it");
    }
}
