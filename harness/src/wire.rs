//! The wire between the background service and an attached client (Stage 13, #9, D-151): the
//! screen as rows of styled text and the input as events, each as Breacher's own serde enums over
//! newline-delimited JSON.
//!
//! Only the two ends of one Breacher talk here, over a Unix socket in the user's data directory, or
//! on Windows a named pipe (D-184).
//! The screen is sent whole (not as diffs): a client that attaches late gets the current screen
//! in one message, and there is no state to resynchronise.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::{Buffer, Cell};
use ratatui::style::{Color, Modifier};
use serde::{Deserialize, Serialize};

/// The wire format's version, checked on both ends. A service left running by another Breacher
/// version is refused rather than drawn wrongly. 2: rows are runs of cells, and `Stopping`.
/// `Hello` and `Shutdown` stay as they are, so `breacher --stop` ends a service of any version.
pub(crate) const PROTOCOL: u32 = 2;

/// What a client says to the service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ClientMessage {
    /// The first message of a client that wants to attach.
    Hello { protocol: u32 },
    /// A key, a paste, focus or resize.
    Input(WireInput),
    /// Ask the service to end (and with it the sessions it hosts).
    Shutdown,
}

/// What the service says to a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ServerMessage {
    /// The first message of an attached client's stream.
    Hello {
        protocol: u32,
        /// The directory the service works in, so a launch elsewhere knows it would join
        /// another project's sessions (D-151).
        directory: String,
        /// On Windows, the token from the user's private `serve.pipe` file, proving the
        /// service is the user's own (D-184). Empty, and not sent, on Unix.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        token: String,
    },
    /// The service speaks another version: nothing more will be sent.
    Incompatible { protocol: u32 },
    /// Another client is attached already: nothing more will be sent.
    Busy,
    /// The engine asked the client to leave (the quit keys); the service goes on.
    Detached,
    /// The service is ending, and its sessions with it: nothing more will be sent.
    Stopping,
    /// The whole screen, with where the cursor is.
    Frame(WireFrame),
    /// Ring the client's terminal bell (D-069). A client that doesn't know it skips it.
    Bell,
}

/// One whole screen: every row, and the cursor (`None` when hidden).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WireFrame {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) cursor: Option<(u16, u16)>,
    /// Each row's cells from the left; the ones missing at its end are blank.
    pub(crate) rows: Vec<Vec<WireRun>>,
}

impl WireFrame {
    /// The frame a ratatui buffer holds now.
    pub(crate) fn of(buffer: &Buffer, cursor: Option<(u16, u16)>) -> Self {
        let area = buffer.area;
        let rows = (0..area.height).map(|y| WireRun::row((0..area.width).map(|x| &buffer[(x, y)]))).collect();
        Self { width: area.width, height: area.height, cursor, rows }
    }

    /// Draws the frame into `buffer` (the client's terminal): cells the frame doesn't have are
    /// cleared, so a frame from a larger terminal leaves nothing behind.
    pub(crate) fn draw_into(&self, buffer: &mut Buffer) {
        let area = buffer.area;
        for y in 0..area.height {
            let mut cells = self.rows.get(y as usize).into_iter().flatten().flat_map(WireRun::cells);
            for x in 0..area.width {
                let Some(cell) = buffer.cell_mut((x, y)) else { continue };
                *cell = cells.next().unwrap_or_default();
            }
        }
    }
}

/// Cells beside each other that look the same: their text and how it is drawn. What is as in a
/// blank cell isn't sent: a screen is mostly blank, and is sent several times a second.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WireRun {
    /// Each character is one cell's.
    pub(crate) text: String,
    /// `text` is one cell's instead: a symbol of several characters (an accent or an emoji put
    /// together from parts), or of none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) one: bool,
    #[serde(default, skip_serializing_if = "WireColor::is_reset")]
    pub(crate) fg: WireColor,
    #[serde(default, skip_serializing_if = "WireColor::is_reset")]
    pub(crate) bg: WireColor,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) modifiers: Vec<WireModifier>,
    /// The rest of a wide character: the terminal keeps the previous cell's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) skip: bool,
}

impl WireRun {
    /// A row's cells as runs, the blank ones at its end left out.
    fn row<'a>(cells: impl Iterator<Item = &'a Cell>) -> Vec<Self> {
        let mut cells: Vec<&Cell> = cells.collect();
        while cells.last().is_some_and(|cell| **cell == Cell::EMPTY) {
            cells.pop();
        }
        let style = |cell: &Cell| (cell.fg, cell.bg, cell.modifier, cell.skip);
        let mut runs: Vec<Self> = Vec::new();
        let mut last = None;
        for cell in cells {
            let one = cell.symbol().chars().count() != 1;
            match runs.last_mut() {
                Some(run) if !one && !run.one && last == Some(style(cell)) => run.text.push_str(cell.symbol()),
                _ => runs.push(Self {
                    text: cell.symbol().to_string(),
                    one,
                    fg: WireColor::of(cell.fg),
                    bg: WireColor::of(cell.bg),
                    modifiers: WireModifier::all_of(cell.modifier),
                    skip: cell.skip,
                }),
            }
            last = Some(style(cell));
        }
        runs
    }

    /// The cells it stands for.
    fn cells(&self) -> impl Iterator<Item = Cell> + '_ {
        let mut like = Cell::EMPTY;
        like.fg = self.fg.into();
        like.bg = self.bg.into();
        like.modifier = self.modifiers.iter().fold(Modifier::empty(), |all, one| all | Modifier::from(*one));
        like.skip = self.skip;
        let symbols: Vec<&str> = if self.one {
            vec![&self.text]
        } else {
            self.text.char_indices().map(|(at, c)| &self.text[at..at + c.len_utf8()]).collect()
        };
        symbols.into_iter().map(move |symbol| {
            let mut cell = like.clone();
            cell.set_symbol(symbol);
            cell
        })
    }
}

/// A colour, as Breacher sends it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WireColor {
    #[default]
    Reset,
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    Gray,
    DarkGray,
    LightRed,
    LightGreen,
    LightYellow,
    LightBlue,
    LightMagenta,
    LightCyan,
    White,
    Rgb(u8, u8, u8),
    Indexed(u8),
}

impl WireColor {
    #[allow(clippy::trivially_copy_pass_by_ref)] // As serde calls it.
    fn is_reset(&self) -> bool {
        *self == Self::Reset
    }

    fn of(color: Color) -> Self {
        match color {
            Color::Reset => Self::Reset,
            Color::Black => Self::Black,
            Color::Red => Self::Red,
            Color::Green => Self::Green,
            Color::Yellow => Self::Yellow,
            Color::Blue => Self::Blue,
            Color::Magenta => Self::Magenta,
            Color::Cyan => Self::Cyan,
            Color::Gray => Self::Gray,
            Color::DarkGray => Self::DarkGray,
            Color::LightRed => Self::LightRed,
            Color::LightGreen => Self::LightGreen,
            Color::LightYellow => Self::LightYellow,
            Color::LightBlue => Self::LightBlue,
            Color::LightMagenta => Self::LightMagenta,
            Color::LightCyan => Self::LightCyan,
            Color::White => Self::White,
            Color::Rgb(r, g, b) => Self::Rgb(r, g, b),
            Color::Indexed(index) => Self::Indexed(index),
        }
    }
}

impl From<WireColor> for Color {
    fn from(color: WireColor) -> Self {
        match color {
            WireColor::Reset => Self::Reset,
            WireColor::Black => Self::Black,
            WireColor::Red => Self::Red,
            WireColor::Green => Self::Green,
            WireColor::Yellow => Self::Yellow,
            WireColor::Blue => Self::Blue,
            WireColor::Magenta => Self::Magenta,
            WireColor::Cyan => Self::Cyan,
            WireColor::Gray => Self::Gray,
            WireColor::DarkGray => Self::DarkGray,
            WireColor::LightRed => Self::LightRed,
            WireColor::LightGreen => Self::LightGreen,
            WireColor::LightYellow => Self::LightYellow,
            WireColor::LightBlue => Self::LightBlue,
            WireColor::LightMagenta => Self::LightMagenta,
            WireColor::LightCyan => Self::LightCyan,
            WireColor::White => Self::White,
            WireColor::Rgb(r, g, b) => Self::Rgb(r, g, b),
            WireColor::Indexed(index) => Self::Indexed(index),
        }
    }
}

/// A text attribute, as Breacher sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WireModifier {
    Bold,
    Dim,
    Italic,
    Underlined,
    SlowBlink,
    RapidBlink,
    Reversed,
    Hidden,
    CrossedOut,
}

impl WireModifier {
    /// Every modifier `modifier` holds, in a fixed order.
    fn all_of(modifier: Modifier) -> Vec<Self> {
        [
            (Modifier::BOLD, Self::Bold),
            (Modifier::DIM, Self::Dim),
            (Modifier::ITALIC, Self::Italic),
            (Modifier::UNDERLINED, Self::Underlined),
            (Modifier::SLOW_BLINK, Self::SlowBlink),
            (Modifier::RAPID_BLINK, Self::RapidBlink),
            (Modifier::REVERSED, Self::Reversed),
            (Modifier::HIDDEN, Self::Hidden),
            (Modifier::CROSSED_OUT, Self::CrossedOut),
        ]
        .into_iter()
        .filter(|(bit, _)| modifier.contains(*bit))
        .map(|(_, wire)| wire)
        .collect()
    }
}

impl From<WireModifier> for Modifier {
    fn from(modifier: WireModifier) -> Self {
        match modifier {
            WireModifier::Bold => Self::BOLD,
            WireModifier::Dim => Self::DIM,
            WireModifier::Italic => Self::ITALIC,
            WireModifier::Underlined => Self::UNDERLINED,
            WireModifier::SlowBlink => Self::SLOW_BLINK,
            WireModifier::RapidBlink => Self::RAPID_BLINK,
            WireModifier::Reversed => Self::REVERSED,
            WireModifier::Hidden => Self::HIDDEN,
            WireModifier::CrossedOut => Self::CROSSED_OUT,
        }
    }
}

/// An input event, as Breacher sends it. Only what the engine acts on: a key's code and
/// modifiers (only presses are sent, and no lock state), a paste, focus, size and the
/// mouse wheel's direction (where the pointer is and the other mouse events are not used).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WireInput {
    Key {
        code: WireKeyCode,
        modifiers: Vec<WireKeyModifier>,
    },
    Paste(String),
    FocusGained,
    FocusLost,
    Resize {
        columns: u16,
        rows: u16,
    },
    Scroll {
        up: bool,
    },
    /// A left click, with the row it landed on: the thinking line expands or folds when clicked.
    Click {
        row: u16,
    },
}

impl WireInput {
    /// The wire form of a terminal event; `None` for the ones Breacher doesn't act on (other clicks,
    /// pointer moves, and keys let go, which would arrive as a second press).
    pub(crate) fn of(event: Event) -> Option<Self> {
        Some(match event {
            Event::Key(key) if key.kind == KeyEventKind::Release => return None,
            Event::Key(key) => {
                Self::Key { code: WireKeyCode::of(key.code), modifiers: WireKeyModifier::all_of(key.modifiers) }
            }
            Event::Paste(text) => Self::Paste(text),
            Event::FocusGained => Self::FocusGained,
            Event::FocusLost => Self::FocusLost,
            Event::Resize(columns, rows) => Self::Resize { columns, rows },
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => Self::Scroll { up: true },
                MouseEventKind::ScrollDown => Self::Scroll { up: false },
                MouseEventKind::Down(MouseButton::Left) => Self::Click { row: mouse.row },
                _ => return None,
            },
        })
    }

    /// The terminal event it stands for; `None` for a key this end doesn't know.
    pub(crate) fn to_event(&self) -> Option<Event> {
        Some(match self {
            Self::Key { code, modifiers } => {
                let modifiers = modifiers.iter().fold(KeyModifiers::NONE, |all, one| all | KeyModifiers::from(*one));
                Event::Key(KeyEvent::new(code.to_code()?, modifiers))
            }
            Self::Paste(text) => Event::Paste(text.clone()),
            Self::FocusGained => Event::FocusGained,
            Self::FocusLost => Event::FocusLost,
            Self::Resize { columns, rows } => Event::Resize(*columns, *rows),
            // Where the pointer was is not sent: the wheel scrolls whatever is on screen.
            Self::Scroll { up } => Event::Mouse(MouseEvent {
                kind: if *up { MouseEventKind::ScrollUp } else { MouseEventKind::ScrollDown },
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            // Only the row matters: the thinking line is what a click acts on.
            Self::Click { row } => Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: *row,
                modifiers: KeyModifiers::NONE,
            }),
        })
    }
}

/// A key's code, as Breacher sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WireKeyCode {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Tab,
    BackTab,
    Delete,
    Insert,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
    Null,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    KeypadBegin,
    /// A key this end doesn't know (a media key): dropped.
    Other,
}

impl WireKeyCode {
    fn of(code: KeyCode) -> Self {
        match code {
            KeyCode::Char(c) => Self::Char(c),
            KeyCode::Enter => Self::Enter,
            KeyCode::Esc => Self::Esc,
            KeyCode::Backspace => Self::Backspace,
            KeyCode::Tab => Self::Tab,
            KeyCode::BackTab => Self::BackTab,
            KeyCode::Delete => Self::Delete,
            KeyCode::Insert => Self::Insert,
            KeyCode::Left => Self::Left,
            KeyCode::Right => Self::Right,
            KeyCode::Up => Self::Up,
            KeyCode::Down => Self::Down,
            KeyCode::Home => Self::Home,
            KeyCode::End => Self::End,
            KeyCode::PageUp => Self::PageUp,
            KeyCode::PageDown => Self::PageDown,
            KeyCode::F(n) => Self::F(n),
            KeyCode::Null => Self::Null,
            KeyCode::CapsLock => Self::CapsLock,
            KeyCode::ScrollLock => Self::ScrollLock,
            KeyCode::NumLock => Self::NumLock,
            KeyCode::PrintScreen => Self::PrintScreen,
            KeyCode::Pause => Self::Pause,
            KeyCode::Menu => Self::Menu,
            KeyCode::KeypadBegin => Self::KeypadBegin,
            KeyCode::Media(_) | KeyCode::Modifier(_) => Self::Other,
        }
    }

    fn to_code(self) -> Option<KeyCode> {
        Some(match self {
            Self::Char(c) => KeyCode::Char(c),
            Self::Enter => KeyCode::Enter,
            Self::Esc => KeyCode::Esc,
            Self::Backspace => KeyCode::Backspace,
            Self::Tab => KeyCode::Tab,
            Self::BackTab => KeyCode::BackTab,
            Self::Delete => KeyCode::Delete,
            Self::Insert => KeyCode::Insert,
            Self::Left => KeyCode::Left,
            Self::Right => KeyCode::Right,
            Self::Up => KeyCode::Up,
            Self::Down => KeyCode::Down,
            Self::Home => KeyCode::Home,
            Self::End => KeyCode::End,
            Self::PageUp => KeyCode::PageUp,
            Self::PageDown => KeyCode::PageDown,
            Self::F(n) => KeyCode::F(n),
            Self::Null => KeyCode::Null,
            Self::CapsLock => KeyCode::CapsLock,
            Self::ScrollLock => KeyCode::ScrollLock,
            Self::NumLock => KeyCode::NumLock,
            Self::PrintScreen => KeyCode::PrintScreen,
            Self::Pause => KeyCode::Pause,
            Self::Menu => KeyCode::Menu,
            Self::KeypadBegin => KeyCode::KeypadBegin,
            Self::Other => return None,
        })
    }
}

/// One of a key's modifiers, as Breacher sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WireKeyModifier {
    Shift,
    Control,
    Alt,
    Super,
    Hyper,
    Meta,
}

impl WireKeyModifier {
    fn all_of(modifiers: KeyModifiers) -> Vec<Self> {
        [
            (KeyModifiers::SHIFT, Self::Shift),
            (KeyModifiers::CONTROL, Self::Control),
            (KeyModifiers::ALT, Self::Alt),
            (KeyModifiers::SUPER, Self::Super),
            (KeyModifiers::HYPER, Self::Hyper),
            (KeyModifiers::META, Self::Meta),
        ]
        .into_iter()
        .filter(|(bit, _)| modifiers.contains(*bit))
        .map(|(_, wire)| wire)
        .collect()
    }
}

impl From<WireKeyModifier> for KeyModifiers {
    fn from(modifier: WireKeyModifier) -> Self {
        match modifier {
            WireKeyModifier::Shift => Self::SHIFT,
            WireKeyModifier::Control => Self::CONTROL,
            WireKeyModifier::Alt => Self::ALT,
            WireKeyModifier::Super => Self::SUPER,
            WireKeyModifier::Hyper => Self::HYPER,
            WireKeyModifier::Meta => Self::META,
        }
    }
}

/// One message as a line of JSON.
pub(crate) fn encode(message: &impl Serialize) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(message).expect("wire messages serialize");
    bytes.push(b'\n');
    bytes
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;
    use ratatui::style::Stylize;

    use super::*;

    #[test]
    fn every_colour_goes_over_and_comes_back() {
        let colors = [
            Color::Reset,
            Color::Black,
            Color::Red,
            Color::Green,
            Color::Yellow,
            Color::Blue,
            Color::Magenta,
            Color::Cyan,
            Color::Gray,
            Color::DarkGray,
            Color::LightRed,
            Color::LightGreen,
            Color::LightYellow,
            Color::LightBlue,
            Color::LightMagenta,
            Color::LightCyan,
            Color::White,
            Color::Rgb(12, 34, 56),
            Color::Indexed(200),
        ];
        for color in colors {
            assert_eq!(Color::from(WireColor::of(color)), color);
        }
    }

    #[test]
    fn every_modifier_goes_over_and_comes_back() {
        let all = Modifier::BOLD
            | Modifier::DIM
            | Modifier::ITALIC
            | Modifier::UNDERLINED
            | Modifier::SLOW_BLINK
            | Modifier::RAPID_BLINK
            | Modifier::REVERSED
            | Modifier::HIDDEN
            | Modifier::CROSSED_OUT;
        let wire = WireModifier::all_of(all);
        assert_eq!(wire.len(), 9);
        let back = wire.iter().fold(Modifier::empty(), |all, one| all | Modifier::from(*one));
        assert_eq!(back, all);
        assert!(WireModifier::all_of(Modifier::empty()).is_empty());
    }

    #[test]
    fn a_buffer_goes_over_as_a_frame_and_comes_back() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        buffer[(0, 0)].set_symbol("ä").set_fg(Color::Red).set_bg(Color::Indexed(3));
        buffer[(1, 0)].set_symbol("b").set_style(ratatui::style::Style::new().bold().italic());
        buffer[(2, 0)].set_symbol("界");
        buffer[(3, 0)].set_skip(true);
        buffer[(0, 1)].set_symbol("c").set_fg(Color::Rgb(1, 2, 3));
        buffer[(3, 1)].set_symbol("d").set_bg(Color::LightGreen);

        let frame = WireFrame::of(&buffer, Some((2, 1)));
        assert_eq!((frame.width, frame.height, frame.cursor), (4, 2, Some((2, 1))));
        assert_eq!(frame.rows[0][0].text, "ä");
        assert_eq!(frame.rows[0][1].modifiers, vec![WireModifier::Bold, WireModifier::Italic]);
        assert!(frame.rows[0][3].skip);

        let mut back = Buffer::empty(Rect::new(0, 0, 4, 2));
        frame.draw_into(&mut back);
        assert_eq!(back, buffer);
    }

    /// Symbols of several characters, wide ones and their second cells keep to their columns.
    #[test]
    fn runs_keep_every_cell_in_its_column() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 3));
        buffer.set_string(0, 0, "ab 界e\u{301}x 👩‍🚀", ratatui::style::Style::new().bold());
        buffer.set_string(2, 1, "plain", ratatui::style::Style::new());
        buffer.set_string(7, 1, "red", ratatui::style::Style::new().red());
        // A coloured blank at the end of a row is not a missing cell.
        buffer[(11, 2)].set_bg(Color::Blue);
        buffer[(5, 2)].set_symbol("");
        let frame = WireFrame::of(&buffer, None);
        assert_eq!(frame.rows[1].iter().map(|run| run.text.as_str()).collect::<Vec<_>>(), ["  plain", "red"]);
        let line = encode(&ServerMessage::Frame(frame));
        let Ok(ServerMessage::Frame(read)) = serde_json::from_slice(&line) else { panic!("a frame") };
        let mut back = Buffer::filled(Rect::new(0, 0, 12, 3), Cell::new("?"));
        read.draw_into(&mut back);
        assert_eq!(back, buffer);
    }

    /// The whole screen goes over on every redraw: a blank cell must cost next to nothing.
    #[test]
    fn a_blank_screen_is_small_on_the_wire() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 200, 50));
        let blank = encode(&ServerMessage::Frame(WireFrame::of(&buffer, None))).len();
        assert!(blank < 1_000, "{blank} bytes");
        for y in 0..50 {
            buffer.set_string(0, y, "a line of text ".repeat(13), ratatui::style::Style::new());
        }
        let full = encode(&ServerMessage::Frame(WireFrame::of(&buffer, None))).len();
        assert!(full < 20_000, "{full} bytes for 10000 cells");
    }

    #[test]
    fn a_frame_draws_clipped_and_clears_what_it_lacks() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 2));
        buffer[(2, 1)].set_symbol("stale");
        let frame = WireFrame {
            width: 2,
            height: 3,
            cursor: None,
            rows: vec![
                vec![WireRun {
                    text: "x".into(),
                    one: false,
                    fg: WireColor::Reset,
                    bg: WireColor::Reset,
                    modifiers: vec![],
                    skip: false,
                }],
                vec![],
            ],
        };
        frame.draw_into(&mut buffer);
        assert_eq!(buffer[(0, 0)].symbol(), "x");
        assert_eq!(buffer[(1, 0)].symbol(), " ", "missing cells are blank");
        assert_eq!(buffer[(2, 1)].symbol(), " ", "stale cells are cleared");
    }

    #[test]
    fn every_key_the_engine_uses_goes_over_and_comes_back() {
        let codes = [
            KeyCode::Char('a'),
            KeyCode::Char('ü'),
            KeyCode::Enter,
            KeyCode::Esc,
            KeyCode::Backspace,
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Delete,
            KeyCode::Insert,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::F(5),
            KeyCode::Null,
        ];
        for code in codes {
            let event = Event::Key(KeyEvent::new(code, KeyModifiers::CONTROL | KeyModifiers::ALT));
            let wire = WireInput::of(event.clone()).expect("a key");
            assert_eq!(wire.to_event(), Some(event), "{code:?}");
        }
        let release = KeyEvent::new_with_kind(KeyCode::Char('a'), KeyModifiers::NONE, KeyEventKind::Release);
        assert!(WireInput::of(Event::Key(release)).is_none(), "one key, one press");
        // The events that aren't keys.
        for event in [Event::Paste("two\nlines".into()), Event::FocusGained, Event::FocusLost, Event::Resize(90, 30)] {
            let wire = WireInput::of(event.clone()).expect("an event");
            assert_eq!(wire.to_event(), Some(event));
        }
        // The wheel goes over and comes back; a left click goes with its row; a move is not sent.
        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
            let event = Event::Mouse(MouseEvent { kind, column: 0, row: 0, modifiers: KeyModifiers::NONE });
            let wire = WireInput::of(event.clone()).expect("the wheel");
            assert_eq!(wire.to_event(), Some(event));
        }
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 12,
            row: 7,
            modifiers: KeyModifiers::NONE,
        });
        let wire = WireInput::of(click.clone()).expect("a click");
        // Only the row matters on the way back: the thinking line is what a click acts on.
        let back = wire.to_event().expect("a click");
        let Event::Mouse(back) = back else { panic!("still a mouse event") };
        assert_eq!((back.kind, back.row), (MouseEventKind::Down(MouseButton::Left), 7));
        assert_eq!(
            WireInput::of(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })),
            None
        );
        assert_eq!(WireInput::Key { code: WireKeyCode::Other, modifiers: vec![] }.to_event(), None);
    }

    #[test]
    fn messages_are_one_json_line() {
        let frame = WireFrame::of(&Buffer::empty(Rect::new(0, 0, 2, 1)), None);
        let line = encode(&ServerMessage::Frame(frame.clone()));
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(line.iter().filter(|byte| **byte == b'\n').count(), 1);
        let read: ServerMessage = serde_json::from_slice(&line).unwrap();
        assert_eq!(read, ServerMessage::Frame(frame));

        let input = ClientMessage::Input(WireInput::Key {
            code: WireKeyCode::Char('g'),
            modifiers: vec![WireKeyModifier::Control],
        });
        let read: ClientMessage = serde_json::from_slice(&encode(&input)).unwrap();
        assert_eq!(read, input);
        assert_eq!(
            serde_json::from_slice::<ClientMessage>(&encode(&ClientMessage::Shutdown)).unwrap(),
            ClientMessage::Shutdown
        );
    }
}
