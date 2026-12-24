//! The background service and its attachable client (Stage 13, #9, D-151).
//!
//! `breacher --serve` hosts the whole engine (every tab, session and controller) with a virtual
//! screen instead of a terminal, and listens for clients: on a Unix socket at
//! `<data dir>/breacher/serve.sock`, or on Windows on a named pipe whose name and token are in a
//! file only the user can read (D-184; see [`transport`]). A TUI started while it runs
//! (`breacher`, or `breacher --attach`) connects to it, draws the screen it is sent and forwards its
//! keys: the engine keeps running when the client leaves, and the next client re-attaches to
//! the same sessions. Only one client is attached at a time (a second is refused).
//!
//! The wire format itself is in [`crate::wire`].

pub(crate) mod signals;
mod transport;

use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::Event as TermEvent;
use ratatui::backend::{Backend, WindowSize};
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Rect, Size};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::sync::{mpsc, watch};

use self::signals::{Asked, Stop, Who};
use crate::notify::{Notifier, SystemNotifier};
use crate::paths::same_directory;
use crate::settings::Settings;
use crate::wire::{self, ClientMessage, ServerMessage, WireFrame, WireInput};

/// How long a connection gets to say what it wants before it is dropped.
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);
/// How long an attach waits for a service it just started to listen.
const START_WAIT: Duration = Duration::from_secs(10);
/// How often attaching retries while the service starts.
const START_POLL: Duration = Duration::from_millis(50);
/// How long `breacher --stop` waits for the service to end: its sessions are written back first.
const STOP_WAIT: Duration = Duration::from_secs(15);
/// How long an ending service waits for its client to be told.
const GOODBYE: Duration = Duration::from_secs(1);
/// The virtual screen's size before any client has said its own.
const FIRST_SIZE: (u16, u16) = (120, 36);
/// The most a client's terminal size is taken as, each side: far past any real terminal.
const MAX_SIDE: u16 = 1_000;

/// Connects to the running service, if there is one.
async fn connect() -> io::Result<(transport::ClientConn, String)> {
    let address = transport::address()?;
    let stream = transport::connect(&address).await?;
    Ok((stream, address.token().to_string()))
}

/// Whether a service is listening for this user now.
pub(crate) async fn is_running() -> bool {
    connect().await.is_ok()
}

/// `breacher --serve`: hosts the engine and listens until stopped (`breacher --stop`, or the OS: see
/// [`signals`]). Runs headless: it never takes a terminal.
pub(crate) async fn run_service(settings: Settings) -> io::Result<()> {
    let dir = transport::dir()?;
    std::fs::create_dir_all(&dir)?;
    transport::make_private(&dir)?;
    // One service per data directory, even when two start at once: a lock held for the
    // service's life, which the OS releases however it ends, so there is no stale lock to take
    // over (and no pid to reuse).
    let Some(_lock) = transport::take_lock(&dir)? else {
        eprintln!("breacher: a Breacher service is already running (or starting) for this data directory");
        return Ok(());
    };
    if is_running().await {
        eprintln!("breacher: a Breacher service is already running for this data directory");
        return Ok(());
    }
    // Before anyone can reach it, so there is no moment a closing terminal ends a service in use.
    let asked = Asked::listen(Who::Service);
    let listener = transport::listen(&dir)?;

    let (events, events_rx) = mpsc::unbounded_channel();
    let (stop, stop_rx) = mpsc::unbounded_channel();
    let (frame, _) = watch::channel(None);
    let state = Arc::new(ServiceState {
        size: Mutex::new(FIRST_SIZE),
        frame,
        client: Mutex::new(None),
        events,
        stop,
        stopping: AtomicBool::new(false),
        next_client: AtomicU64::new(1),
        directory: std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default(),
        token: listener.token(),
    });
    let side =
        Side { screen: ServiceScreen::new(state.clone()), events: events_rx, stop: stop_rx, state: state.clone() };
    tracing::info!(at = %listener.describe(), "the Breacher service is listening");
    let accepting = tokio::spawn(accept_loop(listener, state.clone()));
    let hosted = state.clone();
    let signals = signals::end_engine(Who::Service, asked, move |why| hosted.end(why));
    let result = crate::tui::run_engine(settings, crate::tui::Frontend::service(side)?).await;
    signals.abort();
    state.farewell();
    // Every writer holds a receiver: gone once the client has been told.
    let _ = tokio::time::timeout(GOODBYE, state.frame.closed()).await;
    // Dropping the listener removes the socket or the pipe's file.
    accepting.abort();
    let _ = accepting.await;
    result
}

/// `breacher --attach`: joins the running service, starting one with this launch's settings
/// when none is running.
pub(crate) async fn attach(settings: &Settings) -> io::Result<()> {
    let (stream, token) = match connect().await {
        Ok(connected) => connected,
        Err(_) => {
            spawn_service(settings)?;
            connect_waiting().await?
        }
    };
    run_client(stream, &token, settings.attach).await
}

/// `breacher --stop`: asks the service to end, and with it the sessions it hosts, and waits until it
/// has: a `breacher` started right after would otherwise join the service on its way out.
pub(crate) async fn stop() -> io::Result<()> {
    let Ok((mut stream, _)) = connect().await else {
        println!("breacher: no Breacher service is running");
        return Ok(());
    };
    stream.write_all(&wire::encode(&ClientMessage::Shutdown)).await?;
    stream.flush().await?;
    drop(stream);
    match tokio::time::timeout(STOP_WAIT, ended()).await {
        Ok(ended) => {
            ended?;
            println!("breacher: the Breacher service has stopped");
        }
        Err(_) => println!("breacher: the Breacher service is still stopping (it writes its sessions back first)"),
    }
    Ok(())
}

/// Returns once no service listens and none holds the lock.
async fn ended() -> io::Result<()> {
    while is_running().await {
        tokio::time::sleep(START_POLL).await;
    }
    let dir = transport::dir()?;
    // Taken only to see that it is free, and let go of at once for a service that starts.
    while transport::take_lock(&dir)?.is_none() {
        tokio::time::sleep(START_POLL).await;
    }
    Ok(())
}

/// Starts the same binary as a service, detached from this terminal (null streams, and what
/// [`transport::detach`] does), so closing the terminal that started it doesn't end it.
fn spawn_service(_settings: &Settings) -> io::Result<()> {
    let mut args: Vec<std::ffi::OsString> =
        std::env::args_os().skip(1).filter(|arg| arg != "--attach" && arg != "--serve" && arg != "--stop").collect();
    args.push("--serve".into());
    let mut command = Command::new(std::env::current_exe()?);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    transport::detach(&mut command).map(|_child| ())
}

async fn connect_waiting() -> io::Result<(transport::ClientConn, String)> {
    let mut last = None;
    for _ in 0..(START_WAIT.as_millis() / START_POLL.as_millis()) {
        match connect().await {
            Ok(connected) => return Ok(connected),
            Err(err) => last = Some(err),
        }
        tokio::time::sleep(START_POLL).await;
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the Breacher service didn't start")))
}

/// The detach key: `ctrl-q`, outside the `ctrl+t` terminal (where every key is the shell's).
pub(crate) fn is_detach_key(key: crossterm::event::KeyEvent) -> bool {
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    key.kind != KeyEventKind::Release && key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q')
}

/// What the engine needs from the service side: its virtual screen and its input.
pub(crate) struct Side {
    pub(crate) screen: ServiceScreen,
    pub(crate) events: mpsc::UnboundedReceiver<TermEvent>,
    pub(crate) stop: mpsc::UnboundedReceiver<Stop>,
    pub(crate) state: Arc<ServiceState>,
}

/// What the engine and the client connections share.
pub(crate) struct ServiceState {
    /// The size the screen is drawn at: the attached client's terminal.
    size: Mutex<(u16, u16)>,
    /// The latest whole screen, coalesced: a slow client never queues old frames. It is kept
    /// as the backend's buffer, so a client-less service doesn't turn every redraw into wire
    /// cells; the frame is made when it is sent.
    frame: watch::Sender<Option<Screen>>,
    /// The one attached client, if any.
    client: Mutex<Option<Client>>,
    /// Input for the engine.
    events: mpsc::UnboundedSender<TermEvent>,
    /// Ends the engine (and the service) gracefully.
    stop: mpsc::UnboundedSender<Stop>,
    /// The service is on its way out: no client joins it any more. Set with `client` locked.
    stopping: AtomicBool,
    next_client: AtomicU64,
    /// Where the service works, told to clients so one launched elsewhere doesn't join it
    /// by accident.
    directory: String,
    /// What proves to a client that the service is this user's (Windows, D-184); empty on Unix.
    token: String,
}

/// The screen as the engine last drew it, ready to become a [`WireFrame`] for a client.
#[derive(Clone, PartialEq)]
struct Screen {
    buffer: Buffer,
    cursor: Option<(u16, u16)>,
}

/// An attached client, as the engine can reach it.
struct Client {
    id: u64,
    /// The messages to this client; dropped to end its connection.
    control: mpsc::UnboundedSender<ServerMessage>,
}

impl ServiceState {
    /// The attached client's terminal is this size now. A terminal that doesn't know its
    /// size (0 columns or rows: a pty with no window size) changes nothing.
    pub(crate) fn resize(&self, columns: u16, rows: u16) {
        if columns == 0 || rows == 0 {
            return;
        }
        // Bounded: a client asking for 65535×65535 would want a 4-billion-cell buffer.
        *self.size.lock().unwrap() = (columns.min(MAX_SIDE), rows.min(MAX_SIDE));
    }

    fn size(&self) -> (u16, u16) {
        *self.size.lock().unwrap()
    }

    /// Ends the attached client's connection; the engine goes on without one.
    pub(crate) fn detach(&self) {
        let client = self.client.lock().unwrap().take();
        if let Some(client) = client {
            let _ = client.control.send(ServerMessage::Detached);
        }
        // Nobody is looking: notifications should treat the user as away.
        let _ = self.events.send(TermEvent::FocusLost);
    }

    /// Ends the engine, and with it the service. The attached client is told first: its screen
    /// stands still from here on.
    fn end(&self, why: Stop) {
        self.farewell();
        let _ = self.stop.send(why);
    }

    /// Lets no client join from now on, and tells the attached one that the service is ending.
    fn farewell(&self) {
        let mut slot = self.client.lock().unwrap();
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(client) = slot.take() {
            let _ = client.control.send(ServerMessage::Stopping);
        }
    }

    /// Makes `client` the attached one, or gives what to tell it instead.
    fn admit(&self, client: Client) -> Result<(), ServerMessage> {
        let mut slot = self.client.lock().unwrap();
        if self.stopping.load(Ordering::SeqCst) {
            return Err(ServerMessage::Stopping);
        }
        if slot.is_some() {
            return Err(ServerMessage::Busy);
        }
        *slot = Some(client);
        Ok(())
    }

    /// Rings the attached client's terminal; without one there is nobody to hear it.
    fn bell(&self) {
        if let Some(client) = &*self.client.lock().unwrap() {
            let _ = client.control.send(ServerMessage::Bell);
        }
    }

    /// Clears `id` if it is still the attached client; whether it was. Tells the engine the
    /// client is gone when the connection ended without a detach.
    fn clear_client(&self, id: u64) -> bool {
        let mut slot = self.client.lock().unwrap();
        if slot.as_ref().is_some_and(|client| client.id == id) {
            slot.take();
            drop(slot);
            let _ = self.events.send(TermEvent::FocusLost);
            return true;
        }
        false
    }
}

/// The service's notifier: the bell rings where the user is, not in the terminal the service was
/// started from (it may have none).
pub(crate) struct ServiceNotifier(pub(crate) Arc<ServiceState>);

impl Notifier for ServiceNotifier {
    fn bell(&mut self) {
        self.0.bell();
    }

    fn desktop(&mut self, title: &str, body: &str) {
        SystemNotifier.desktop(title, body);
    }
}

/// The engine's screen in the service: a ratatui backend that keeps the whole screen and
/// publishes it for whichever client is attached, instead of writing a terminal.
pub(crate) struct ServiceScreen {
    state: Arc<ServiceState>,
    buffer: Buffer,
    cursor: (u16, u16),
    cursor_visible: bool,
}

impl ServiceScreen {
    fn new(state: Arc<ServiceState>) -> Self {
        let (width, height) = state.size();
        Self { state, buffer: Buffer::empty(Rect::new(0, 0, width, height)), cursor: (0, 0), cursor_visible: false }
    }
}

impl Backend for ServiceScreen {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let (width, height) = self.state.size();
        if self.buffer.area.width != width || self.buffer.area.height != height {
            self.buffer = Buffer::empty(Rect::new(0, 0, width, height));
        }
        for (x, y, cell) in content {
            if let Some(target) = self.buffer.cell_mut((x, y)) {
                *target = cell.clone();
            }
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = false;
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = true;
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<ratatui::layout::Position> {
        let (x, y) = self.cursor;
        Ok(ratatui::layout::Position { x, y })
    }

    fn set_cursor_position<P: Into<ratatui::layout::Position>>(&mut self, position: P) -> io::Result<()> {
        let position = position.into();
        self.cursor = (position.x, position.y);
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        let (width, height) = self.state.size();
        self.buffer = Buffer::empty(Rect::new(0, 0, width, height));
        Ok(())
    }

    fn size(&self) -> io::Result<Size> {
        let (width, height) = self.state.size();
        Ok(Size { width, height })
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize { columns_rows: self.size()?, pixels: Size { width: 0, height: 0 } })
    }

    fn flush(&mut self) -> io::Result<()> {
        let cursor = self.cursor_visible.then_some(self.cursor);
        self.state.frame.send_replace(Some(Screen { buffer: self.buffer.clone(), cursor }));
        Ok(())
    }
}

/// Takes connections for as long as the service runs.
async fn accept_loop(mut listener: transport::Listener, state: Arc<ServiceState>) {
    loop {
        match listener.accept().await {
            Ok(stream) => {
                tokio::spawn(handle_client(stream, state.clone()));
            }
            Err(err) => {
                tracing::warn!(%err, "a client connection failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// One client connection: say Hello, then bring its input to the engine and the engine's
/// screen back, until it goes.
async fn handle_client<S>(stream: S, state: Arc<ServiceState>)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = TokioBufReader::new(read).lines();
    let first = match tokio::time::timeout(HELLO_TIMEOUT, lines.next_line()).await {
        Ok(Ok(Some(line))) => line,
        _ => return,
    };
    match serde_json::from_str::<ClientMessage>(&first) {
        // A stop works whatever else is attached.
        Ok(ClientMessage::Shutdown) => {
            state.end(Stop::Asked);
            return;
        }
        Ok(ClientMessage::Hello { protocol }) if protocol == wire::PROTOCOL => {}
        Ok(ClientMessage::Hello { .. }) => {
            let ours = ServerMessage::Incompatible { protocol: wire::PROTOCOL };
            let _ = write_message(&mut write, &ours).await;
            return;
        }
        _ => return,
    }
    let id = state.next_client.fetch_add(1, Ordering::SeqCst);
    let (control, control_rx) = mpsc::unbounded_channel();
    if let Err(why) = state.admit(Client { id, control }) {
        let _ = write_message(&mut write, &why).await;
        return;
    }
    // Hello first; the writer then sends the screen as it is at attach, and the latest after.
    let hello = ServerMessage::Hello {
        protocol: wire::PROTOCOL,
        directory: state.directory.clone(),
        token: state.token.clone(),
    };
    if write_message(&mut write, &hello).await.is_err() {
        state.clear_client(id);
        return;
    }
    let frames = state.frame.subscribe();
    let writer = tokio::spawn(write_client(write, control_rx, frames));
    let _ = state.events.send(TermEvent::FocusGained);
    while let Ok(Some(line)) = lines.next_line().await {
        match serde_json::from_str::<ClientMessage>(&line) {
            Ok(ClientMessage::Input(input)) => {
                if let WireInput::Resize { columns, rows } = &input {
                    state.resize(*columns, *rows);
                }
                if let Some(event) = input.to_event() {
                    if state.events.send(event).is_err() {
                        break;
                    }
                }
            }
            Ok(ClientMessage::Shutdown) => {
                state.end(Stop::Asked);
                break;
            }
            _ => {}
        }
    }
    // One that was let go of (detached, or told that the service stops) still gets that message.
    if state.clear_client(id) {
        writer.abort();
    }
}

/// Sends one client its control messages and the latest screen, when it isn't the one it has.
async fn write_client<W>(
    mut write: W,
    mut control: mpsc::UnboundedReceiver<ServerMessage>,
    mut frames: watch::Receiver<Option<Screen>>,
) where
    W: AsyncWrite + Unpin,
{
    let mut shown: Option<Screen> = None;
    // The frame as it was at attach, first: the client shows it while the engine redraws.
    frames.mark_changed();
    loop {
        tokio::select! {
            message = control.recv() => match message {
                Some(message) => {
                    if write_message(&mut write, &message).await.is_err() {
                        return;
                    }
                }
                None => return,
            },
            changed = frames.changed() => {
                if changed.is_err() {
                    return;
                }
                let screen = frames.borrow_and_update().clone();
                let Some(screen) = screen.filter(|screen| shown.as_ref() != Some(screen)) else { continue };
                let frame = WireFrame::of(&screen.buffer, screen.cursor);
                shown = Some(screen);
                if write_message(&mut write, &ServerMessage::Frame(frame)).await.is_err() {
                    return;
                }
            }
        }
    }
}

async fn write_message<W: AsyncWrite + Unpin>(write: &mut W, message: &ServerMessage) -> io::Result<()> {
    write.write_all(&wire::encode(message)).await?;
    write.flush().await
}

/// The client: draws the service's screen in this terminal and sends it this terminal's input.
///
/// Unless the user asked for it (`--attach`), it refuses a service working in another
/// directory: joining it would show another project's sessions, and a place picked there
/// would be that project's, not this directory's (D-151). On Windows it refuses a service
/// whose `Hello` lacks the token in the user's private file (D-184): nothing typed is sent and
/// nothing shown before that.
async fn run_client<S>(stream: S, token: &str, explicit: bool) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read, write) = tokio::io::split(stream);
    let (outgoing, outgoing_rx) = mpsc::unbounded_channel::<ClientMessage>();
    let writer = tokio::spawn(write_inputs(write, outgoing_rx));
    let mut incoming = read_messages(read);
    let _ = outgoing.send(ClientMessage::Hello { protocol: wire::PROTOCOL });
    // The service's Hello first, before this terminal is taken or anything typed is sent.
    let note = match tokio::time::timeout(START_WAIT, incoming.recv()).await {
        Ok(Some(ServerMessage::Hello { token: given, .. })) if given != token => {
            writer.abort();
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "whatever answered as the Breacher service didn't prove it is yours: not joining it",
            ));
        }
        Ok(Some(ServerMessage::Hello { directory, .. })) => {
            let here = std::env::current_dir().unwrap_or_default();
            let elsewhere = !same_directory(Path::new(&directory), &here);
            if elsewhere && !explicit {
                writer.abort();
                return Err(io::Error::other(format!(
                    "a Breacher service is running for {directory}, not for this directory: not joining it (breacher --attach joins it on purpose)"
                )));
            }
            elsewhere.then(|| format!("joining the Breacher service for {directory}"))
        }
        // No number: an older service answers with the client's own.
        Ok(Some(ServerMessage::Incompatible { .. })) => {
            writer.abort();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the running Breacher service is another version's: end it with `breacher --stop`, then start breacher again",
            ));
        }
        Ok(Some(ServerMessage::Stopping)) => {
            writer.abort();
            return Err(io::Error::other("the Breacher service is stopping: start breacher again in a moment"));
        }
        Ok(Some(ServerMessage::Busy)) => {
            writer.abort();
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another Breacher client is attached to the service; detach it first",
            ));
        }
        Ok(Some(_)) | Ok(None) => {
            writer.abort();
            return Err(io::Error::other("the Breacher service ended the connection"));
        }
        Err(_) => {
            writer.abort();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the Breacher service didn't answer"));
        }
    };
    let mut terminal = crate::tui::take_terminal();
    let (columns, rows) = match crossterm::terminal::size() {
        Ok((columns, rows)) if columns > 0 && rows > 0 => (columns, rows),
        _ => (80, 24),
    };
    let _ = outgoing.send(ClientMessage::Input(WireInput::Resize { columns, rows }));
    let mut keys = crate::paste::Keys::new();
    let mut asked = Asked::listen(Who::Terminal);
    // What to say in the terminal once it is given back.
    let result = loop {
        tokio::select! {
            message = incoming.recv() => match message {
                message @ (Some(ServerMessage::Detached | ServerMessage::Stopping) | None) => {
                    break last_words(message.as_ref()).map(Some);
                }
                Some(ServerMessage::Frame(frame)) => {
                    if let Err(err) = draw_frame(&mut terminal, &frame) {
                        break Err(err);
                    }
                }
                // Between two draws, so it never lands inside one's escape sequences.
                Some(ServerMessage::Bell) => SystemNotifier.bell(),
                Some(_) => {}
            },
            event = keys.next() => match event {
                Some(Ok(event)) => {
                    if let Some(input) = WireInput::of(event) {
                        let _ = outgoing.send(ClientMessage::Input(input));
                    }
                }
                Some(Err(err)) => break Err(err),
                None => break Ok(None),
            },
            // The terminal may be gone: nothing is said in it.
            () = asked.next() => break Ok(None),
        }
    };
    crate::tui::give_back_terminal();
    writer.abort();
    if let Some(said) = result? {
        for line in note.iter().map(String::as_str).chain([said]) {
            eprintln!("breacher: {line}");
        }
    }
    Ok(())
}

/// What the client says as it leaves, from the service's last message. A connection that ends
/// without one (`None`) is a service that crashed or was killed, never a detach.
fn last_words(message: Option<&ServerMessage>) -> io::Result<&'static str> {
    match message {
        Some(ServerMessage::Detached) => Ok(
            "detached; the sessions keep running (`breacher --attach` joins them again, `breacher --stop` ends them)",
        ),
        Some(ServerMessage::Stopping) => Ok(
            "the Breacher service was stopped, and its sessions with it (`breacher --continue` reopens the last one)",
        ),
        _ => Err(io::Error::other(
            "the Breacher service ended unexpectedly, and its sessions with it (`breacher --continue` reopens the last one)",
        )),
    }
}

/// Draws one whole frame in the real terminal (ratatui diffs it against the last).
fn draw_frame(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>,
    frame: &WireFrame,
) -> io::Result<()> {
    terminal.draw(|screen| frame.draw_into(screen.buffer_mut()))?;
    match frame.cursor {
        Some((x, y)) => {
            terminal.set_cursor_position((x, y))?;
            terminal.show_cursor()?;
        }
        None => terminal.hide_cursor()?,
    }
    Ok(())
}

/// Sends the client's messages to the service, in order.
async fn write_inputs<W: AsyncWrite + Unpin>(mut write: W, mut outgoing: mpsc::UnboundedReceiver<ClientMessage>) {
    while let Some(message) = outgoing.recv().await {
        if write.write_all(&wire::encode(&message)).await.is_err() || write.flush().await.is_err() {
            return;
        }
    }
    let _ = write.shutdown().await;
}

/// Reads the service's messages, in order.
fn read_messages<R: AsyncRead + Unpin + Send + 'static>(read: R) -> mpsc::UnboundedReceiver<ServerMessage> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = TokioBufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(message) = serde_json::from_str::<ServerMessage>(&line) {
                if tx.send(message).is_err() {
                    return;
                }
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;

    fn state() -> (Arc<ServiceState>, mpsc::UnboundedReceiver<TermEvent>, mpsc::UnboundedReceiver<Stop>) {
        let (events, events_rx) = mpsc::unbounded_channel();
        let (stop, stop_rx) = mpsc::unbounded_channel();
        let (frame, _) = watch::channel(None);
        let state = Arc::new(ServiceState {
            size: Mutex::new((10, 3)),
            frame,
            client: Mutex::new(None),
            events,
            stop,
            stopping: AtomicBool::new(false),
            next_client: AtomicU64::new(1),
            directory: "/somewhere".into(),
            token: String::new(),
        });
        (state, events_rx, stop_rx)
    }

    /// One service per data directory: the lock is held until its holder ends.
    #[test]
    fn one_service_holds_the_lock_until_it_ends() {
        let dir = std::env::temp_dir().join(format!("breacher-serve-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = transport::take_lock(&dir).unwrap().expect("the first start takes it");
        assert!(transport::take_lock(&dir).unwrap().is_none(), "a second start at once is refused");
        drop(first);
        // Briefly retried: a process another test is starting holds a copy of every descriptor
        // between its fork and exec (close-on-exec closes it only then).
        let free = (0..100).any(|_| {
            let taken = transport::take_lock(&dir).unwrap().is_some();
            if !taken {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            taken
        });
        assert!(free, "free again once the first has ended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_service_screen_publishes_whole_frames() {
        let (state, _, _) = state();
        let mut frame_rx = state.frame.subscribe();
        let mut screen = ServiceScreen::new(state.clone());
        assert_eq!(screen.size().unwrap(), Size { width: 10, height: 3 });
        let mut cell = Cell::default();
        cell.set_symbol("$").set_fg(Color::Red);
        screen.draw([(1u16, 1u16, &cell)].into_iter()).unwrap();
        screen.set_cursor_position((4u16, 2u16)).unwrap();
        screen.show_cursor().unwrap();
        screen.flush().unwrap();
        let shown = frame_rx.borrow_and_update().clone().expect("a screen");
        let frame = WireFrame::of(&shown.buffer, shown.cursor);
        assert_eq!((frame.width, frame.height, frame.cursor), (10, 3, Some((4, 2))));
        let mut drawn = Buffer::empty(Rect::new(0, 0, 10, 3));
        frame.draw_into(&mut drawn);
        assert_eq!((drawn[(1, 1)].symbol(), drawn[(1, 1)].fg), ("$", Color::Red));

        // Resizing empties the screen at the new size; a hidden cursor is not sent.
        state.resize(4, 2);
        screen.hide_cursor().unwrap();
        screen.clear().unwrap();
        screen.flush().unwrap();
        let shown = frame_rx.borrow_and_update().clone().expect("a screen");
        let frame = WireFrame::of(&shown.buffer, shown.cursor);
        assert_eq!((frame.width, frame.height, frame.cursor), (4, 2, None));
        frame.draw_into(&mut drawn);
        assert_eq!(drawn[(1, 1)].symbol(), " ");
    }

    /// The other end of a client's connection, after its Hello.
    async fn attached(state: &Arc<ServiceState>) -> (mpsc::UnboundedReceiver<ServerMessage>, impl AsyncWrite + use<>) {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        tokio::spawn(handle_client(theirs, state.clone()));
        let (read, mut write) = tokio::io::split(ours);
        write.write_all(&wire::encode(&ClientMessage::Hello { protocol: wire::PROTOCOL })).await.unwrap();
        (read_messages(read), write)
    }

    async fn next(messages: &mut mpsc::UnboundedReceiver<ServerMessage>) -> Option<ServerMessage> {
        tokio::time::timeout(Duration::from_secs(5), messages.recv()).await.expect("no stall")
    }

    /// Breacher redraws on every tick and event; a screen that came out the same isn't sent again.
    #[tokio::test]
    async fn the_same_screen_is_sent_once() {
        let (state, _events, _stop) = state();
        let mut screen = ServiceScreen::new(state.clone());
        screen.flush().unwrap();
        let (mut messages, _write) = attached(&state).await;
        assert!(matches!(next(&mut messages).await, Some(ServerMessage::Hello { .. })));
        assert!(matches!(next(&mut messages).await, Some(ServerMessage::Frame(_))), "the screen as it is at attach");
        screen.flush().unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        screen.set_cursor_position((1u16, 0u16)).unwrap();
        screen.show_cursor().unwrap();
        screen.flush().unwrap();
        let Some(ServerMessage::Frame(frame)) = next(&mut messages).await else { panic!("a frame") };
        assert_eq!(frame.cursor, Some((1, 0)), "the next one sent is the one that differs");
    }

    /// A service on its way out says so to its client and lets no other join.
    #[tokio::test]
    async fn a_stopping_service_tells_its_client_and_lets_none_join() {
        let (state, _events, mut stop) = state();
        let (mut messages, _write) = attached(&state).await;
        assert!(matches!(next(&mut messages).await, Some(ServerMessage::Hello { .. })));
        state.end(Stop::Asked);
        assert_eq!(stop.try_recv(), Ok(Stop::Asked));
        assert_eq!(next(&mut messages).await, Some(ServerMessage::Stopping));
        let written = tokio::time::timeout(Duration::from_secs(5), state.frame.closed()).await;
        assert!(written.is_ok(), "the writer is done once the client was told");
        let (mut late, _write) = attached(&state).await;
        assert_eq!(next(&mut late).await, Some(ServerMessage::Stopping));
    }

    /// `breacher --stop` and the OS both end the engine's loop, and it can tell which it was.
    #[tokio::test]
    async fn the_engine_hears_that_it_is_to_end_and_from_whom() {
        for why in [Stop::Asked, Stop::ByOs] {
            let (state, events, stop) = state();
            let side = Side { screen: ServiceScreen::new(state.clone()), events, stop, state: state.clone() };
            let mut frontend = crate::tui::Frontend::service(side).unwrap();
            state.events.send(TermEvent::FocusGained).unwrap();
            assert!(matches!(frontend.next_event().await, Some(Ok(TermEvent::FocusGained))));
            state.end(why);
            assert!(frontend.next_event().await.is_none());
            assert_eq!(frontend.ended_by_os(), why == Stop::ByOs);
        }
    }

    /// Losing the service must not look like leaving it.
    #[test]
    fn a_lost_service_is_an_error_and_a_detach_is_not() {
        assert!(last_words(Some(&ServerMessage::Detached)).unwrap().contains("keep running"));
        assert!(last_words(Some(&ServerMessage::Stopping)).unwrap().contains("stopped"));
        assert!(last_words(None).unwrap_err().to_string().contains("service ended unexpectedly"));
    }

    /// One client at a time: a second is refused, detaching frees the place and tells the
    /// engine the user is away.
    #[test]
    fn one_client_at_a_time_and_detach_frees_it() {
        let (state, mut events, _) = state();
        let (control, mut control_rx) = mpsc::unbounded_channel();
        *state.client.lock().unwrap() = Some(Client { id: 1, control });
        assert!(!state.clear_client(2), "another client's end changes nothing");
        assert!(state.client.lock().unwrap().is_some());

        state.detach();
        assert_eq!(control_rx.try_recv(), Ok(ServerMessage::Detached));
        assert!(control_rx.try_recv().is_err(), "the connection is closed after");
        assert!(state.client.lock().unwrap().is_none());
        assert!(matches!(events.try_recv(), Ok(TermEvent::FocusLost)));
        assert!(!state.clear_client(1), "already detached: no second FocusLost");

        // A client that goes without detaching is cleared, and the engine told.
        let (control, _) = mpsc::unbounded_channel();
        *state.client.lock().unwrap() = Some(Client { id: 3, control });
        assert!(state.clear_client(3));
        assert!(matches!(events.try_recv(), Ok(TermEvent::FocusLost)));
    }

    #[test]
    fn the_bell_goes_to_the_attached_client() {
        let (state, _events, _) = state();
        let mut notifier = ServiceNotifier(state.clone());
        notifier.bell();
        let (control, mut control_rx) = mpsc::unbounded_channel();
        *state.client.lock().unwrap() = Some(Client { id: 1, control });
        crate::notify::deliver(vec![crate::notify::Alert::Bell], &mut notifier);
        let message = control_rx.try_recv().expect("the bell");
        assert!(control_rx.try_recv().is_err(), "one, and not the one nobody was there for");
        let line = wire::encode(&message);
        assert_eq!(serde_json::from_slice::<ServerMessage>(&line).expect("read back"), ServerMessage::Bell);
    }

    #[test]
    fn the_detach_key_is_ctrl_q() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        assert!(is_detach_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)));
        assert!(!is_detach_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
        assert!(!is_detach_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)));
    }
}
