//! The terminal loop: owns the terminal, feeds keys and controller events into [`App`], draws.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use breacher_contracts::Credentials;
use breacher_contracts::{
    AccountRef, ActionId, Brain, Engagement, EventSink, KnowledgeEntry, NewEngagement, OpenTerminal, Sandbox,
    SessionId, SourceId, SourceStatus, Store, TargetKind, TerminalEvent, TerminalSize, TubeTarget, WorkspaceInfo,
};
use breacher_contracts::{ApprovalMode, Knowledge};
use breacher_controller::scrub::Scrubber;
use breacher_controller::{Command, UserMessage};
use breacher_knowledge::fake::FakeKnowledge;
use breacher_knowledge::{ClaudeMem, Context7, Memory, Obsidian};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
    EnableMouseCapture, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use futures::StreamExt;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::app::{ActivityState, App, Effect, Speaker};
use crate::engage_view::Draft;
use crate::place::Place;
use crate::ports::{ChannelSink, UiEvent, UiLink};
use crate::serve::signals::{self, Asked, Stop, Who};
use crate::settings::Settings;
use crate::setup::Setup;
use crate::wiring::{self, Models, Services};
use crate::workplace::{self, Workplace};
use crate::{browser, logging, paths, policy, ui};
use breacher_accounts::StorageStatus;
use breacher_accounts::methods::SignInError;
use breacher_accounts::methods::anthropic::{self, AnthropicSignIn, AnthropicSignInConfig};
use breacher_accounts::methods::openrouter::{OpenRouterConfig, OpenRouterSignIn};
use breacher_contracts::{Credential, Secret};

use crate::setup::SignInKind;

/// How long quitting waits for the controller to end the session.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
/// How long quitting waits for the session to be written back to memory and the vault.
const WRITE_BACK_GRACE: Duration = Duration::from_secs(3);
/// How long the session of a closed tab, or one replaced by a resume, gets to end before it is cut
/// off: a little more than the controller gives its background jobs to stop.
const END_GRACE: Duration = Duration::from_secs(6);
/// How long quitting waits for a sign-in being renewed: one cut off can lose the only refresh
/// token that still works.
const RENEWAL_GRACE: Duration = Duration::from_secs(5);
/// How long quitting waits for all of that once the console closed on Windows, which ends the
/// process about five seconds later. The write-backs began before the controllers were waited
/// for, so theirs is over by then.
const CONSOLE_GONE_GRACE: Duration = WRITE_BACK_GRACE;
/// How long the sandbox gets to start and answer once a sandboxed place is chosen.
const SANDBOX_START: Duration = Duration::from_secs(30);

/// How long a start waits for the models a key from the environment can use.
const ENV_MODELS: Duration = Duration::from_secs(10);

/// How long the start-up looks for sandboxes before the screen says so.
const LOOKING_QUIET: Duration = Duration::from_millis(500);
/// How long the screen may lag behind text that arrives as a burst of keys.
const TYPING_REDRAW: Duration = Duration::from_millis(50);

/// Terminal output the UI loop may hold before the sandbox has to wait for it.
const TERMINAL_BACKLOG: usize = 16;

/// What the open terminal's task tells the UI loop, with the terminal's number (so a replaced
/// terminal's last words are dropped).
enum TermMsg {
    Opened(u64, Result<(), String>),
    Output(u64, Vec<u8>),
    Closed(u64, String),
}

/// What the UI loop asks of the open terminal.
enum TermOp {
    Write(Vec<u8>),
    Resize(TerminalSize),
}

/// The open terminal's task. Dropping it (or its `ops`) closes the terminal.
struct TermLink {
    number: u64,
    ops: mpsc::UnboundedSender<TermOp>,
    task: JoinHandle<()>,
}

/// A tab's stable id: messages from its session find it after tabs move.
type TabId = u64;

/// One tab: everything a session has of its own, as if it were the only one. Each has its own
/// [`App`] (so its own overlays, mode and input), its own workplace (so its own sandbox), its own
/// terminal, and its own way into the controller.
struct Tab {
    id: TabId,
    app: App,
    /// The directory this tab works in: the launch directory, or a worktree of it (Stage 13).
    workspace: WorkspaceInfo,
    /// The running session, if one has started.
    session: Option<Session>,
    /// Where this tab works: its own sandbox, once the place is chosen.
    workplace: Option<Workplace>,
    /// The place being set up in the background, and the task that does it.
    preparing: Option<(tokio::task::Id, Place)>,
    /// Messages sent while it is: the session takes them once it starts.
    held: Vec<UserMessage>,
    /// A brain and account ready to go, waiting for the place answer.
    waiting: Option<(Arc<dyn Brain>, AccountRef)>,
    /// `--continue`: the first session of this tab to start is the latest one here.
    continue_latest: bool,
    /// The user's terminal (`ctrl+t`) of this tab.
    shell: Option<TermLink>,
    /// The last terminal number given in this tab.
    opened: u64,
    /// The controller's way into this tab's UI, and its Auto switch.
    link: UiLink,
    /// This tab's end of the terminal messages' channel (a forwarder tags them with the tab).
    term_tx: mpsc::Sender<TermMsg>,
    /// The latest search of the session list.
    search: Option<JoinHandle<()>>,
}

impl Tab {
    /// Whether a controller runs here. One that failed is over, though the tab still holds it.
    fn runs(&self) -> bool {
        self.session.as_ref().is_some_and(|session| !session.task.is_finished())
    }

    /// Whether this tab thinks with `account`, is about to, or will start with it.
    fn uses(&self, account: &AccountRef) -> bool {
        let session = self.session.as_ref().map(|session| &session.account);
        let waiting = self.waiting.as_ref().map(|(_, account)| account);
        // Until a switch applies, a running turn still thinks with the account on its screen.
        [session, waiting, self.app.account.as_ref()].contains(&Some(account))
    }

    /// Lets go of a session whose controller has stopped by itself (it couldn't start, or it
    /// failed), so nothing more is sent to nobody. Its brain and account wait for the next one.
    fn forget_ended(&mut self, endings: &mut Endings) {
        if self.session.as_ref().is_some_and(|session| session.task.is_finished()) {
            if let Some(session) = self.session.take() {
                self.waiting = Some((session.brain.clone(), session.account.clone()));
                self.end(session, endings);
            }
        }
    }

    /// Ends `session`, this tab's, in the background; its conversation is still on screen. Returns
    /// what closes once its controller has stopped.
    fn end(&self, session: Session, endings: &mut Endings) -> Stopped {
        end_session(endings, session, self.app.session.clone(), write_back_entry(&self.app, &self.workspace))
    }

    /// The directory this tab's agent works in, when that is the user's real files.
    fn real_files(&self) -> Option<std::path::PathBuf> {
        let place = self.workplace.as_ref()?.place;
        matches!(place, Place::Here | Place::SandboxHere).then(|| crate::worktree::real(&self.workspace.root))
    }

    /// Whether this tab's agent may be changing files now.
    fn at_work(&self) -> bool {
        self.app.working() || self.app.jobs.values().any(|running| *running)
    }

    /// The place is set up, or can't be: the messages written meanwhile go to the session, or back
    /// into the message box when none started.
    async fn release(&mut self) {
        let mut held = std::mem::take(&mut self.held);
        if held.is_empty() {
            return;
        }
        self.app.queued.clear();
        if self.session.is_some() {
            // Each waits until its turn starts, like one sent during a turn.
            let scrubber = self.app.scrubber.clone();
            let shown = |text: &String| scrubber.as_ref().map_or_else(|| text.clone(), |s| s.scrub(text).text);
            self.app.queued.extend(held.iter().map(|message| shown(&message.text)));
        } else {
            // Each goes back in front of what is in the box.
            held.reverse();
        }
        for message in held {
            self.send(Command::UserMessage(message)).await;
        }
    }

    /// Sends `command` to the tab's session. While its place is being set up, the user's message
    /// waits for it. With no session to take it, the message goes back into the message box, and
    /// they are told; the other commands had nothing to change.
    async fn send(&mut self, command: Command) {
        let unsent = match &self.session {
            Some(session) => match session.commands.send(command).await {
                Ok(()) => return,
                Err(mpsc::error::SendError(command)) => command,
            },
            None => command,
        };
        let Command::UserMessage(message) = unsent else { return };
        if self.preparing.is_some() {
            self.app.queued.push_back(message.text.clone());
            self.held.push(message);
            return;
        }
        if self.app.working() {
            self.app.queued.pop_back();
        }
        let written = std::mem::replace(&mut self.app.input, message.text);
        if !written.is_empty() {
            self.app.input.push('\n');
            self.app.input.push_str(&written);
        }
        self.app.send_anyway.extend(message.send_anyway);
        self.app.shared |= message.from_terminal;
        self.app.notice = Some(if self.workplace.is_none() {
            "That wasn't sent: choose where the agent works first.".into()
        } else {
            "No session is running, so that wasn't sent: ctrl-s resumes one, /connect starts one with an account."
                .into()
        });
    }
}

/// The open tabs; the active one is drawn and takes the keys.
struct Tabs {
    tabs: Vec<Tab>,
    active: usize,
    next_id: TabId,
}

impl Tabs {
    fn new(first: Tab) -> Self {
        Self { tabs: vec![first], active: 0, next_id: 2 }
    }

    fn len(&self) -> usize {
        self.tabs.len()
    }

    fn active(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn active_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    fn active_id(&self) -> TabId {
        self.tabs[self.active].id
    }

    /// The tab with this id, if it is still open.
    fn find(&mut self, id: TabId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut Tab> {
        self.tabs.iter_mut()
    }

    /// A new tab, made active; returns its id.
    fn add(&mut self, tab: Tab) -> TabId {
        let id = tab.id;
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        id
    }

    fn new_id(&mut self) -> TabId {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Closes the active tab; its neighbour becomes active. The last tab is never closed here
    /// (the loop quits instead).
    fn close_active(&mut self) -> Option<Tab> {
        if self.tabs.len() <= 1 {
            return None;
        }
        let removed = self.tabs.remove(self.active);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        Some(removed)
    }

    /// The tab whose place the task `task` sets up, and the place.
    fn preparing(&self, task: tokio::task::Id) -> Option<(TabId, Place)> {
        self.tabs.iter().find_map(|tab| tab.preparing.filter(|(id, _)| *id == task).map(|(_, place)| (tab.id, place)))
    }

    /// The other tabs whose agents change the same real files as tab `id`'s, as the tab bar
    /// numbers them.
    fn beside(&self, id: TabId) -> Vec<(usize, &Tab)> {
        let Some(files) = self.tabs.iter().find(|tab| tab.id == id).and_then(Tab::real_files) else {
            return Vec::new();
        };
        let same = |tab: &Tab| tab.id != id && tab.real_files().as_ref() == Some(&files);
        (1..).zip(&self.tabs).filter(|(_, tab)| same(tab)).collect()
    }

    /// The sessions the tabs other than `id` run.
    fn open_beside(&self, id: TabId) -> Vec<SessionId> {
        let others = self.tabs.iter().filter(|tab| tab.id != id && tab.runs());
        others.filter_map(|tab| tab.app.session.clone()).collect()
    }

    /// Why `effect`, asked for in tab `id`, would break the session of another tab, if it would.
    fn refused(&self, id: TabId, effect: &Effect) -> Option<String> {
        // As the tab bar numbers them.
        let another = |wanted: &dyn Fn(&Tab) -> bool| {
            self.tabs.iter().position(|tab| tab.id != id && wanted(tab)).map(|at| at + 1)
        };
        match effect {
            // Two controllers would write into the same history.
            Effect::Resume(session) => {
                let open = another(&|tab| tab.runs() && tab.app.session.as_ref() == Some(session))?;
                Some(format!("That session is open in tab {open}: go on with it there, or close that tab first."))
            }
            // It takes back what every agent changed there since, not only this one.
            Effect::Send(Command::Undo { .. }) => {
                let (busy, _) = self.beside(id).into_iter().find(|(_, tab)| tab.at_work())?;
                Some(format!(
                    "Tab {busy} works in this directory too, and is busy: an undo would take its changes back while it \
                     works. Undo once it is done."
                ))
            }
            // A session asks for its account's key by name on every request.
            Effect::RenameAccount { account, .. } | Effect::RemoveAccount(account) => {
                let user = another(&|tab| tab.uses(account))?;
                Some(format!("Tab {user} uses {account}: switch that tab to another account first."))
            }
            // Its own tab too: removing the folder a sandbox and a shell work in leaves half of it.
            Effect::RemoveWorktree(worktree) => {
                let at = self.tabs.iter().position(|tab| tab.workspace.root == worktree.path)? + 1;
                Some(format!("Tab {at} works in {}: close that tab, then remove it from another.", worktree.branch))
            }
            _ => None,
        }
    }

    /// Shows tab `number` (from 1), if there is one.
    fn switch(&mut self, number: usize) {
        if number < self.tabs.len() {
            self.active = number;
        }
    }

    fn next(&mut self) {
        self.active = (self.active + 1) % self.tabs.len();
    }

    fn previous(&mut self) {
        self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
    }

    /// Ends a closed tab's session and terminal (its session is written back).
    fn finish(mut closed: Tab, endings: &mut Endings) {
        if let Some(link) = closed.shell.take() {
            link.task.abort();
        }
        if let Some(session) = closed.session.take() {
            closed.end(session, endings);
        }
    }
}

/// A key that belongs to the tabs, not the active one's app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabKey {
    /// Show tab `n` (from 0).
    Switch(usize),
    Next,
    Previous,
    New,
    Close,
}

/// The tabs' keys: `ctrl+1`…`ctrl+9` switch, `ctrl+pgup/pgdn` move, `ctrl+g` opens a tab and
/// `ctrl+w` closes one. Not while typing in the terminal, where every key is the shell's.
fn tab_key(key: KeyEvent) -> Option<TabKey> {
    // Letting the key go must not do it again (Windows reports that too).
    if key.kind == KeyEventKind::Release || !key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    match key.code {
        KeyCode::Char(c @ '1'..='9') => c.to_digit(10).map(|n| TabKey::Switch(n as usize - 1)),
        KeyCode::PageUp => Some(TabKey::Previous),
        KeyCode::PageDown => Some(TabKey::Next),
        KeyCode::Char('g') => Some(TabKey::New),
        KeyCode::Char('w') => Some(TabKey::Close),
        _ => None,
    }
}

/// A tab's title for the tab bar: its first request, else its session, else "new".
fn tab_title(tab: &Tab) -> String {
    tab.app.marked_title()
}

/// A new tab, with its own app state, channels and terminal. Its messages go to `ui` and
/// `term` tagged with its id, through a forwarder each, so the loop hears every tab.
#[allow(clippy::too_many_arguments)]
fn new_tab(
    id: TabId,
    color: bool,
    workspace: &WorkspaceInfo,
    commands: &crate::commands::Commands,
    blocked: &[(Place, String)],
    notify: crate::notify::Channels,
    mode: ApprovalMode,
    ui: &mpsc::UnboundedSender<(TabId, UiEvent)>,
    term: &mpsc::Sender<(TabId, TermMsg)>,
) -> Tab {
    let mut app = App::new(color);
    app.start_in(mode);
    app.directory = workspace.root.display().to_string();
    app.root = workspace.root.clone();
    app.commands = commands.clone();
    app.notifications.channels = notify;
    app.ask_place(blocked.to_vec());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let merged = ui.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if merged.send((id, event)).is_err() {
                break;
            }
        }
    });
    let (term_tx, mut term_rx) = mpsc::channel(TERMINAL_BACKLOG);
    let merged = term.clone();
    tokio::spawn(async move {
        // Awaited, not dropped: a slow UI must make the shell wait (the sandbox's window),
        // not pile output up in memory.
        while let Some(message) = term_rx.recv().await {
            if merged.send((id, message)).await.is_err() {
                break;
            }
        }
    });
    let link = UiLink::new(tx, app.auto.clone());
    Tab {
        id,
        app,
        workspace: workspace.clone(),
        session: None,
        workplace: None,
        preparing: None,
        held: Vec::new(),
        waiting: None,
        continue_latest: false,
        shell: None,
        opened: 0,
        link,
        term_tx,
        search: None,
    }
}

/// What starting a session needs that doesn't change in the loop.
struct Fixed<'a> {
    /// The directory Breacher was started in, whatever a tab works in.
    launch: &'a WorkspaceInfo,
    models: Option<&'a Models>,
    store: &'a Arc<dyn Store>,
    config: &'a crate::config::Config,
}

/// Once where the accounts are kept is settled (D-090): the stored account starts a session if
/// the workplace is chosen, or waits for it; with none, the setup screen opens.
async fn settle(tab: &mut Tab, fixed: &Fixed<'_>, open: &[SessionId], endings: &Endings) {
    let Some(found) = fixed.models else { return };
    if let Some(start) = choose_start(found, &mut tab.app).await {
        begin(tab, start, fixed, open, endings).await;
    }
}

/// Starts `tab`'s session with `start`, or keeps it for when the place is chosen. With
/// `--continue` it is the latest session of the launch directory, unless another tab has it open
/// (`open`): a new worktree has none of its own.
async fn begin(
    tab: &mut Tab,
    start: (Arc<dyn Brain>, AccountRef),
    fixed: &Fixed<'_>,
    open: &[SessionId],
    endings: &Endings,
) {
    let Some(place) = tab.workplace.clone() else {
        tab.waiting = Some(start);
        return;
    };
    let mut resume = continue_target(&mut tab.continue_latest, &**fixed.store, fixed.launch, open, &mut tab.app).await;
    let mut engagement = None;
    if let Some(id) = &resume {
        match engagement_of(&**fixed.store, id).await {
            Ok(found) => engagement = found,
            Err(why) => {
                tab.app.note(format!("The latest session can't be continued ({why}): starting a new one."));
                resume = None;
            }
        }
    }
    match session_services(fixed.models, &tab.workspace, fixed.config, &mut tab.app, &place.sandbox).await {
        Some(mut services) => {
            services.engagement.clone_from(&engagement);
            tab.app.engagement = engagement;
            // Confine the sandbox's network to the engagement's scope (#21); the proxy enforces it.
            place.sandbox.set_scope(tab.app.engagement.as_ref().and_then(crate::engage_view::enforced_scope));
            // Open a raw tube to each in-scope remote target (#22), and note the SOCKS port, so the
            // agent and the /targets view can reach them. Guarded: a failure never blocks the session.
            open_target_tubes(&mut tab.app, &place.sandbox).await;
            if resume.is_some() {
                // Known before the controller says so: no other tab may resume it meanwhile.
                tab.app.session = resume.clone();
            }
            let after = endings.of(resume.as_ref());
            let (workspace, store) = (tab.workspace.clone(), fixed.store.clone());
            tab.waiting = None;
            tab.session = Some(start_session(start, workspace, &place, store, &tab.link, resume, services, after));
        }
        None => tab.waiting = Some(start),
    }
}

fn effect_is_keep(effect: &Effect) -> bool {
    matches!(effect, Effect::KeepKeychain)
}

/// Opens a raw tube to each in-scope remote target of the session's engagement (#22), and records
/// the sandbox's SOCKS port, for the agent and the `/targets` view. Each failure is logged and
/// skipped so a backend without tubes — or one target that won't open — never blocks the session.
async fn open_target_tubes(app: &mut App, sandbox: &Arc<dyn Sandbox>) {
    app.targets.tubes.clear();
    app.targets.socks_port = sandbox.socks_port();
    let Some(engagement) = app.engagement.as_ref() else { return };
    // Only open tubes to in-scope targets (#22): use the same scope the sandbox enforces
    // (a CTF's is built from its targets, a bounty's is its authored scope).
    let scope = crate::engage_view::enforced_scope(engagement);
    let remotes: Vec<TubeTarget> = engagement
        .targets
        .iter()
        .filter_map(|target| match &target.kind {
            TargetKind::Remote { host, port, tls }
                if scope
                    .as_ref()
                    .is_none_or(|s| s.decide(host, *port, None) == breacher_contracts::ScopeDecision::InScope) =>
            {
                Some(TubeTarget { host: host.clone(), port: *port, tls: *tls })
            }
            _ => None,
        })
        .collect();
    for target in remotes {
        match sandbox.open_tube(target.clone()).await {
            Ok(info) => app.targets.tubes.push(info),
            Err(err) => tracing::info!(host = %target.host, port = target.port, %err, "couldn't open a target tube"),
        }
    }
}

/// Sets up `tab` with the accounts found: they can be changed in it, and the one to start with
/// waits for the place answer (or the setup screen opens).
async fn start_with(found: &Models, tab: &mut Tab) {
    tab.app.setup_available = true;
    tab.waiting = choose_start(found, &mut tab.app).await;
}

/// The account and brain to start with, from what is stored; or the setup screen when there is
/// none, or its brain can't be made.
async fn choose_start(found: &Models, app: &mut App) -> Option<(Arc<dyn Brain>, AccountRef)> {
    // The account pinned to this directory first (D-105); a pin that can't be used is said.
    let start = match found.pinned(&app.root).await {
        Ok(Some(account)) => {
            app.note(format!("This directory is pinned to {account}."));
            Some(account)
        }
        Ok(None) => found.start_account().await,
        Err(why) => {
            app.note(why);
            found.start_account().await
        }
    };
    match start {
        Some(account) => match found.brain_for(&account).await {
            Ok(brain) => {
                tracing::info!(account = %account, "starting with the active account");
                Some((brain, account))
            }
            Err(why) => {
                // A key from the environment with no model yet: pick one with that key (D-102).
                if let Some(provider) = Models::env_provider(&account) {
                    // Nothing is drawn meanwhile, in any tab.
                    let listed = tokio::time::timeout(ENV_MODELS, found.list_env_models(provider)).await;
                    match listed.unwrap_or_else(|_| Err("its models didn't come in time".into())) {
                        Ok(models) if models.iter().any(|m| m.supports_tools != Some(false)) => {
                            app.note(format!(
                                "Using the {} key from the environment. Choose a model; only the choice is saved.",
                                provider.name
                            ));
                            app.setup = Some(Setup::env_picker(true, provider, models));
                            return None;
                        }
                        Ok(_) => app.note(format!(
                            "{} offers the environment's key no model that can use tools.",
                            provider.name
                        )),
                        Err(err) => {
                            app.note(format!("The {} key in the environment didn't work: {err}", provider.name))
                        }
                    }
                    app.setup = Some(Setup::new(true));
                    return None;
                }
                app.note(why);
                app.setup = Some(match found.local_url(&account).await {
                    Some(url) => Setup::local(true, &url),
                    None => Setup::new(true),
                });
                None
            }
        },
        None => {
            app.open_setup(true);
            None
        }
    }
}

/// Opens the user's terminal and runs it: its output to the UI loop (waiting while the loop is
/// behind, so the sandbox holds the shell instead of anything piling up), and the loop's input
/// and resizes to it, in order. Ends when the terminal does, or when the loop lets go.
async fn run_terminal(
    sandbox: Arc<dyn Sandbox>,
    size: TerminalSize,
    number: u64,
    tx: mpsc::Sender<TermMsg>,
    mut ops: mpsc::UnboundedReceiver<TermOp>,
) {
    let OpenTerminal { terminal, mut events } = match sandbox.open_terminal(size).await {
        Ok(open) => open,
        Err(err) => {
            tracing::warn!(%err, "the terminal couldn't open");
            let _ = tx.send(TermMsg::Opened(number, Err(err.to_string()))).await;
            return;
        }
    };
    tracing::info!("terminal opened");
    if tx.send(TermMsg::Opened(number, Ok(()))).await.is_err() {
        return;
    }
    let output = async {
        while let Some(event) = events.next().await {
            match event {
                TerminalEvent::Output(bytes) => {
                    if tx.send(TermMsg::Output(number, bytes)).await.is_err() {
                        return;
                    }
                }
                TerminalEvent::Closed { reason } => {
                    tracing::info!("terminal closed");
                    let _ = tx.send(TermMsg::Closed(number, reason)).await;
                    return;
                }
            }
        }
        let _ = tx.send(TermMsg::Closed(number, "its output ended".into())).await;
    };
    let input = async {
        while let Some(op) = ops.recv().await {
            // A failure means it has ended; its Closed says why.
            let _ = match op {
                TermOp::Write(bytes) => terminal.write(&bytes).await,
                TermOp::Resize(size) => terminal.resize(size).await,
            };
        }
    };
    tokio::select! {
        () = output => {}
        () = input => {}
    }
}

/// A running session.
struct Session {
    commands: mpsc::Sender<Command>,
    task: JoinHandle<()>,
    brain: Arc<dyn Brain>,
    account: AccountRef,
    /// The sources a session's end is written back to (Stage 11).
    personal: Vec<Arc<dyn Knowledge>>,
    /// The session's sources as one set, for the write-back's on/off check (D-148).
    sources: Arc<breacher_knowledge::Sources>,
}

/// Starts a controller for `account` and runs its loop in the background: a new session, or
/// the stored session `resume` (D-057). One that can't be read gives a new session, so the tab
/// always has one to talk to. It waits for `after`, the end of the session it replaces and of any
/// that ran `resume` itself: what those last record belongs in it before it is read.
#[allow(clippy::too_many_arguments)]
fn start_session(
    (brain, account): (Arc<dyn Brain>, AccountRef),
    workspace: WorkspaceInfo,
    workplace: &Workplace,
    store: Arc<dyn Store>,
    ui: &UiLink,
    resume: Option<SessionId>,
    services: Services,
    after: Vec<Stopped>,
) -> Session {
    let (commands, rx) = command_channel(services.mode);
    let personal = services.personal.clone();
    let sources = Arc::clone(&services.sources);
    let mut controller = wiring::controller(brain.clone(), account.clone(), workspace, workplace, store, ui, services);
    let events = ChannelSink::new(ui.tx.clone(), ui.generation.clone());
    let task = tokio::spawn(async move {
        for mut stopped in after {
            while stopped.changed().await.is_ok() {}
        }
        let failed = |message| events.emit(breacher_contracts::Event::Error { turn: None, message });
        let mut started = false;
        if let Some(id) = &resume {
            match controller.resume_session(id).await {
                Ok(_) => started = true,
                Err(err) => failed(format!("could not resume the session: {err}. Starting a new one instead.")),
            }
        }
        if !started {
            if let Err(err) = controller.start_session().await {
                return failed(format!("could not start a session: {err}"));
            }
        }
        controller.run(rx).await;
    });
    Session { commands, task, brain, account, personal, sources }
}

/// The channel to a new controller. Its first command is the mode the screen shows, so the
/// controller and the UI agree from the first turn (D-163); a new channel has room for it.
fn command_channel(mode: ApprovalMode) -> (mpsc::Sender<Command>, mpsc::Receiver<Command>) {
    let (commands, rx) = mpsc::channel(32);
    commands.try_send(Command::Mode(mode)).expect("a new channel has room for its first command");
    (commands, rx)
}

/// A new session's scrubber (D-074) and library documentation (D-135), knowing every secret Breacher holds (D-075), shared with the
/// app to show what a message will have replaced. Without one no session starts: nothing would
/// stand between a key and the provider.
async fn session_services(
    models: Option<&Models>,
    workspace: &WorkspaceInfo,
    config: &crate::config::Config,
    app: &mut App,
    sandbox: &Arc<dyn Sandbox>,
) -> Option<Services> {
    let scrubber = match Scrubber::new() {
        Ok(scrubber) => Arc::new(scrubber),
        Err(err) => {
            app.note(format!("No session can start: {err}."));
            return None;
        }
    };
    // Secrets that come later (a cloud session, a renewed token) are learnt before they are
    // handed out, so text holding them is scrubbed from the start (D-114). Asked for first, so
    // one that comes while the held ones are read isn't missed.
    if let Some(models) = models {
        models.credentials.teach_new_secrets(&scrubber, |scrubber, prints| scrubber.set_known(prints));
    }
    learn_secrets(models, &scrubber, app).await;
    app.scrubber = Some(scrubber.clone());
    app.send_anyway.clear();
    let docs = match models {
        Some(models) => match models.docs_key().await {
            Ok(key) => Some(Arc::new(Context7::remote(key)) as Arc<dyn Knowledge>),
            Err(err) => {
                app.note(format!("Library documentation is off this session: the Context7 key can't be read ({err})."));
                None
            }
        },
        None => None,
    };
    let mut instructions = String::new();
    // Where each source lives, for the knowledge panel (`ctrl-k`, D-148).
    let mut details: std::collections::HashMap<SourceId, String> = std::collections::HashMap::new();
    let personal: Vec<Arc<dyn Knowledge>> = match models {
        // Found once per session: the user's own memory and vault, on the host. claude-mem is
        // told the project, so what a session writes is what the next one's primer finds.
        // `[knowledge.<id>] path` in the config overrides where mem and the vault live (D-148).
        Some(found) => {
            let mem = match config.knowledge("mem").and_then(|source| source.path.as_ref()) {
                Some(path) if path.is_dir() => ClaudeMem::in_dir(path.clone()),
                Some(path) => {
                    app.note(format!(
                        "claude-mem: {} is not a folder, so Breacher looks where it usually lives.",
                        path.display()
                    ));
                    ClaudeMem::discover()
                }
                None => ClaudeMem::discover(),
            }
            .with_project(workspace.name.clone())
            .with_cwd(workspace.root.clone());
            details.insert(
                SourceId::new("mem"),
                mem.data_dir().map_or_else(
                    || "no claude-mem data folder was found".to_string(),
                    |path| path.display().to_string(),
                ),
            );
            let vault = match config.knowledge("vault").and_then(|source| source.path.as_ref()) {
                Some(path) if path.is_dir() => Obsidian::in_vault(path.clone()),
                Some(path) => {
                    app.note(format!(
                        "the vault: {} is not a folder, so Breacher looks for a vault where it usually does.",
                        path.display()
                    ));
                    Obsidian::discover()
                }
                None => Obsidian::discover(),
            };
            details.insert(
                SourceId::new("vault"),
                vault.vault_path().map_or_else(|| "no vault was found".to_string(), |path| path.display().to_string()),
            );
            let mut personal: Vec<Arc<dyn Knowledge>> = vec![Arc::new(mem), Arc::new(vault)];
            let folders: Vec<(std::path::PathBuf, bool)> = [
                (crate::paths::skills_dir(), true),
                (Some(workspace.root.join(".breacher").join("skills")), false),
                (Some(workspace.root.join(".claude").join("skills")), false),
            ]
            .into_iter()
            .filter_map(|(path, trusted)| path.map(|path| (path, trusted)))
            .collect();
            details.insert(
                SourceId::new("skills"),
                folders
                    .iter()
                    .map(|(path, trusted)| {
                        format!("{} ({})", path.display(), if *trusted { "yours" } else { "this project's" })
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            let skills = Arc::new(breacher_knowledge::Skills::discover_with_shipped(folders));
            // A skills source the config turns off isn't listed either: a listing without the
            // `load` tool would only invite calls that can't work (D-148).
            if config.knowledge("skills").is_none_or(|source| source.enabled) {
                instructions = skills.listing();
            }
            app.skills = Some(skills.clone());
            personal.push(skills);
            // The left pane lists them by name; each one's source carries its status.
            app.mcp = config.mcp.iter().map(|server| server.name.clone()).collect();
            for server in &config.mcp {
                use crate::config::{Kind, Run};
                let detail = match &server.transport {
                    Kind::Stdio { command, args } => {
                        let place = if server.run == Run::Sandbox { "in the sandbox" } else { "on the host" };
                        let mut words = vec![command.as_str()];
                        words.extend(args.iter().map(String::as_str));
                        format!("{} — {place}", words.join(" "))
                    }
                    Kind::Http { url } => format!("{url} — remote"),
                };
                details.insert(SourceId::new(&server.name), detail);
            }
            let (servers, notes) = crate::wiring::mcp_servers(config, found, sandbox).await;
            for note in notes {
                app.note(note);
            }
            // One set per server, so turning one off in the panel (`ctrl-k`) leaves it unstarted
            // instead of starting it with its credentials and hiding its tools (D-148).
            for server in servers {
                personal.push(Arc::new(breacher_knowledge::UserMcp::new(vec![server], workspace.root.clone())));
            }
            personal
        }
        // The scripted demo answers from the Stage 2 fake instead.
        None => vec![Arc::new(FakeKnowledge)],
    };
    if models.is_some() {
        // A missing source is not an error, but the session says it starts without it.
        let mut missing = Vec::new();
        for source in &personal {
            for info in source.sources().await {
                if info.status == SourceStatus::Missing {
                    missing.push(info.name);
                }
            }
        }
        if !missing.is_empty() {
            app.note(format!("Not found on this machine: {}. The session starts without it.", missing.join(", ")));
        }
    }
    // One set for the whole session (the controller reads it; the panel turns sources off
    // in it, D-148), with the config's off-switches in force from the start.
    let graph_dir = workspace.root.join(".codegraph");
    details.insert(
        SourceId::new("codegraph"),
        format!(
            "{} — {}",
            graph_dir.display(),
            if graph_dir.is_dir() { "indexed (run /index to refresh)" } else { "not indexed (run /index)" }
        ),
    );
    if docs.is_some() {
        details.insert(SourceId::new("context7"), "https://mcp.context7.com/mcp".into());
    }
    let mut parts: Vec<Arc<dyn Knowledge>> = personal.clone();
    // The agent's own memory (D-166), outside the write-back (it takes notes one at a time) and
    // only in a real session: the scripted demo never writes the user's data (D-058).
    if models.is_some() {
        match crate::paths::memory_dirs(&workspace.root) {
            Some((user, project)) => {
                details.insert(SourceId::new("user-memory"), user.display().to_string());
                details.insert(SourceId::new("project-memory"), project.display().to_string());
                parts.push(Arc::new(Memory::discover(user, project, &workspace.root)));
            }
            None => app.note("Agent memory is off this session: there is no data folder to keep it in."),
        }
    }
    parts.push(Arc::new(breacher_knowledge::CodeGraph::discover(workspace.root.clone())));
    if let Some(docs) = &docs {
        parts.push(Arc::clone(docs));
    }
    let sources = Arc::new(breacher_knowledge::Sources::new(parts));
    for source in &config.knowledge {
        if !source.enabled {
            sources.set_enabled(&SourceId::new(&source.id), false);
        }
    }
    app.knowledge_sources = Some(Arc::clone(&sources));
    app.knowledge_details = details;
    app.knowledge = None;
    app.mcp_view = None;
    Some(Services { scrubber, sources, personal, instructions, mode: app.mode, engagement: None })
}

/// Gives `scrubber` the fingerprints of every secret Breacher holds now. With `--fake` it holds
/// none.
async fn learn_secrets(models: Option<&Models>, scrubber: &Scrubber, app: &mut App) {
    let Some(models) = models else { return };
    match models.credentials.fingerprints().await {
        Ok(prints) => scrubber.set_known(prints),
        Err(err) => app.note(format!(
            "Breacher's own keys can't be recognised in text this session ({err}); known kinds of secret are still \
             replaced before anything reaches the model."
        )),
    }
}

/// With `--continue`, the first session to start is the latest one for the directory Breacher was
/// started in. Asked once; says so when there is nothing to continue, or another tab has it `open`.
async fn continue_target(
    pending: &mut bool,
    store: &dyn Store,
    launch: &WorkspaceInfo,
    open: &[SessionId],
    app: &mut App,
) -> Option<SessionId> {
    if !std::mem::take(pending) {
        return None;
    }
    match wiring::latest_session(store, &launch.root).await {
        Ok(Some(id)) if open.contains(&id) => {
            app.note("The latest session in this directory is open in another tab: starting a new one.");
            None
        }
        Ok(Some(id)) => {
            tracing::info!("continuing the latest session for this directory");
            Some(id)
        }
        Ok(None) => {
            app.note("There is no earlier session in this directory to continue: starting a new one.");
            None
        }
        Err(err) => {
            app.note(format!("Couldn't look for an earlier session ({err}): starting a new one."));
            None
        }
    }
}

/// A sign-in problem, in words for the setup screen.
fn sign_in_words(err: &SignInError) -> String {
    let mut words = err.to_string();
    if let Some(first) = words.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    words
}

/// Closes once a controller has stopped.
type Stopped = watch::Receiver<()>;

/// Sessions on their way out: of closed tabs, replaced by a resume, and all of them at the end.
#[derive(Default)]
struct Endings {
    tasks: JoinSet<()>,
    /// The sessions whose controller may still record something.
    stopping: Vec<(SessionId, Stopped)>,
}

impl Endings {
    /// Forgets the ones that are over.
    fn tidy(&mut self) {
        while self.tasks.try_join_next().is_some() {}
        self.stopping.retain(|(_, stopped)| stopped.has_changed().is_ok());
    }

    /// What a controller that resumes `session` waits for: those of the same session still ending.
    fn of(&self, session: Option<&SessionId>) -> Vec<Stopped> {
        self.stopping.iter().filter(|(id, _)| Some(id) == session).map(|(_, stopped)| stopped.clone()).collect()
    }
}

/// Ends the session `id` in the background (the controller emits `SessionEnded`), leaving `entry`
/// behind in the user's memory and vault. Quitting waits for the `endings`. Returns what closes
/// once the controller has stopped.
fn end_session(
    endings: &mut Endings,
    session: Session,
    id: Option<SessionId>,
    entry: Option<KnowledgeEntry>,
) -> Stopped {
    let (stopped, after) = watch::channel(());
    endings.stopping.extend(id.map(|id| (id, after.clone())));
    endings.tasks.spawn(async move {
        let Session { commands, task, personal, sources, .. } = session;
        let cut = task.abort_handle();
        let stop = async {
            let ends = async {
                let _ = commands.send(Command::Shutdown).await;
                let _ = task.await;
            };
            if tokio::time::timeout(END_GRACE, ends).await.is_err() {
                tracing::warn!("a controller did not end its session in time and was cut off");
                cut.abort();
            }
            drop(stopped);
        };
        tokio::join!(stop, leave(entry, &personal, &sources));
    });
    after
}

/// Resumes the stored session `id` in `tab`, in place of the one it runs, which is saved as it
/// goes: ending it loses nothing but its running jobs. A session that can't be read changes
/// nothing.
async fn resume(
    tab: &mut Tab,
    id: SessionId,
    models: Option<&Models>,
    store: &Arc<dyn Store>,
    config: &crate::config::Config,
    endings: &mut Endings,
) {
    if tab.preparing.is_some() {
        tab.app.note("Where the agent works is still being set up: resume the session once it is ready.");
        return;
    }
    let Some((start, place)) = ready(tab) else {
        tab.app.note("Set up a model first (/connect); then the session can be resumed.");
        return;
    };
    let engagement = match engagement_of(&**store, &id).await {
        Ok(engagement) => engagement,
        Err(why) => {
            tab.app.note(format!("That session can't be resumed: {why}. Nothing has changed here."));
            return;
        }
    };
    tracing::info!("resuming a stored session");
    replace_session(tab, start, place, Some(id), engagement, models, store, config, endings).await;
}

/// A brain, and the account it thinks with.
type Start = (Arc<dyn Brain>, AccountRef);

/// What a new session of `tab` starts with: the account of the one it runs, or the one waiting.
fn ready(tab: &Tab) -> Option<(Start, Workplace)> {
    let start = tab.session.as_ref().map(|s| (s.brain.clone(), s.account.clone())).or_else(|| tab.waiting.clone());
    start.zip(tab.workplace.clone())
}

/// The engagement the stored session `id` belongs to, if any. One that can't be read is an error:
/// the agent would go on without being told the scope.
async fn engagement_of(store: &dyn Store, id: &SessionId) -> Result<Option<Engagement>, String> {
    let info = store.load_session(id).await.map_err(|err| err.to_string())?.info;
    match &info.engagement {
        Some(id) => store.load_engagement(id).await.map(Some).map_err(|err| err.to_string()),
        None => Ok(None),
    }
}

/// Reads an engagement's recognised flags and, when `BREACHER_FLAG_SUBMIT_URL` is set, POSTs the
/// first one there (form field `flag`) and reports the response status (`/submit`, Stage 21, #24).
/// Full CTF-platform auto-submit is a configured CTFd MCP, not built here.
async fn submit_flag(
    store: &dyn Store,
    engagement: &breacher_contracts::EngagementId,
) -> Result<crate::evidence_view::SubmitReport, String> {
    let items = store.load_evidence(engagement).await.map_err(|err| err.to_string())?;
    let flags = crate::evidence_view::flags(&items);
    let posted = match (std::env::var("BREACHER_FLAG_SUBMIT_URL"), flags.first()) {
        (Ok(url), Some(flag)) if !url.trim().is_empty() => Some(post_flag(url.trim(), flag).await),
        _ => None,
    };
    Ok(crate::evidence_view::SubmitReport { flags, posted })
}

/// POSTs one flag to the submit URL (form field `flag`) and returns its response status as a line to
/// show. Failures are reported, not propagated: the flag is still shown to copy.
async fn post_flag(url: &str, flag: &str) -> String {
    let client = match reqwest::Client::builder()
        .user_agent(concat!("breacher/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(20))
        .build()
    {
        Ok(client) => client,
        Err(err) => return format!("couldn't set up the request: {err}"),
    };
    match client.post(url).form(&[("flag", flag)]).send().await {
        Ok(response) => format!("POST {url} → {}", response.status()),
        Err(err) => format!("POST {url} failed: {err}"),
    }
}

/// Captures the latest intercepted web request(s), builds a re-runnable PoC (scrubbed of the user's
/// secrets) and records it in the engagement's evidence set (`/poc`, Stage 21, #24).
async fn capture_poc(
    sandbox: &Arc<dyn Sandbox>,
    store: &dyn Store,
    scrubber: Option<Arc<breacher_controller::scrub::Scrubber>>,
    engagement: breacher_contracts::EngagementId,
) -> Result<String, String> {
    let mut recent = sandbox.intercepted().await.map_err(|err| err.to_string())?;
    // Scrub the user's own secrets from the captured exchanges — URL, header values and bodies —
    // before any of it is stored in the evidence db or shown.
    if let Some(scrubber) = scrubber.as_ref() {
        let scrub_bytes = |bytes: &[u8]| scrubber.scrub(&String::from_utf8_lossy(bytes)).text.into_bytes();
        for exchange in &mut recent {
            exchange.url = scrubber.scrub(&exchange.url).text;
            for (_, value) in exchange.request_headers.iter_mut().chain(exchange.response_headers.iter_mut()) {
                *value = scrubber.scrub(value).text;
            }
            exchange.request_body = scrub_bytes(&exchange.request_body);
            exchange.response_body = scrub_bytes(&exchange.response_body);
        }
    }
    let Some(mut poc) = crate::evidence_view::build_poc(&recent) else {
        return Err("no web request was captured yet — drive the target through the proxy first".into());
    };
    if let Some(scrubber) = scrubber.as_ref() {
        poc.script = scrubber.scrub(&poc.script).text;
    }
    let (summary, count) = (poc.summary.clone(), poc.requests.len());
    let new = breacher_contracts::NewEvidence { engagement, kind: breacher_contracts::EvidenceKind::Poc { poc } };
    store.append_evidence(new).await.map_err(|err| err.to_string())?;
    Ok(format!("Captured a PoC from {count} request(s): {summary}. See it in /evidence."))
}

/// Appends a free-text note to the engagement's evidence set, so a later `/report` can cite it
/// (`/note`, Stage 21, #25). The note is scrubbed of the user's own secrets before it is stored.
async fn add_note(
    store: &dyn Store,
    scrubber: Option<Arc<breacher_controller::scrub::Scrubber>>,
    engagement: breacher_contracts::EngagementId,
    text: &str,
) -> Result<String, String> {
    let text = match scrubber.as_ref() {
        Some(scrubber) => scrubber.scrub(text).text,
        None => text.to_string(),
    };
    let new = breacher_contracts::NewEvidence { engagement, kind: breacher_contracts::EvidenceKind::Note { text } };
    store.append_evidence(new).await.map_err(|err| err.to_string())?;
    Ok("Noted. It is in the evidence set, and /report will cite it.".to_string())
}

/// Builds the engagement's evidence report and writes it as Markdown under `reports_dir`, returning
/// where it went (`/report`, Stage 21, #25). The evidence is already stored scrubbed (D-074); this
/// only reads and formats it.
async fn write_report(
    store: &dyn Store,
    scrubber: Option<Arc<breacher_controller::scrub::Scrubber>>,
    engagement: &Engagement,
) -> Result<String, String> {
    let items = store.load_evidence(&engagement.id).await.map_err(|err| err.to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| breacher_contracts::Timestamp(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
        .unwrap_or(breacher_contracts::Timestamp(0));
    let mut markdown = crate::report::build(engagement, &items, now);
    // A backstop: the engagement's title and targets are stored scrubbed, but scrub the whole draft
    // too, as the audit export does, so no secret can reach the file (D-074).
    if let Some(scrubber) = scrubber.as_ref() {
        markdown = scrubber.scrub(&markdown).text;
    }
    let dir = paths::reports_dir().ok_or("no data directory to write the report in")?;
    let stem = format!("{}-{}", slug(&engagement.title), compact(now.0));
    let count = items.len();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir).map_err(|err| format!("could not create {}: {err}", dir.display()))?;
        let path = dir.join(format!("{stem}.md"));
        std::fs::write(&path, markdown).map_err(|err| format!("could not write {}: {err}", path.display()))?;
        Ok(format!("Wrote the report ({count} evidence item(s)) to {}. Review it before sharing it.", path.display()))
    })
    .await
    .unwrap_or_else(|err| Err(format!("writing the report failed: {err}")))
}

/// An engagement title as a file-name slug: lowercase, ASCII alphanumerics kept, every other run
/// becomes one dash, trimmed. Empty titles fall back to `report`.
fn slug(title: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            out.extend(c.to_lowercase());
            dash = false;
        } else {
            dash = true;
        }
    }
    let out: String = out.chars().take(60).collect();
    if out.is_empty() { "report".to_string() } else { out }
}

/// Milliseconds since the epoch as `YYYYMMDDTHHMMSSmmm`, for a file's name (Windows allows no `:`).
fn compact(ms: u64) -> String {
    let digits: String =
        crate::sessions::stamp(breacher_contracts::Timestamp(ms)).chars().filter(char::is_ascii_digit).collect();
    let (day, time) = digits.split_at(digits.len().saturating_sub(6));
    format!("{day}T{time}{:03}", ms % 1000)
}

/// The engagement to start a session for.
enum Engage {
    New(Box<Draft>),
    Stored(Box<Engagement>),
}

/// Starts a new session for an engagement in `tab`, in place of the one it runs. When it can't, the
/// screen says why and nothing is stored or ended.
async fn engage(
    tab: &mut Tab,
    what: Engage,
    models: Option<&Models>,
    store: &Arc<dyn Store>,
    config: &crate::config::Config,
    endings: &mut Endings,
) {
    if tab.preparing.is_some() {
        return tab.app.engage_failed("Where the agent works is still being set up: try again in a moment.".into());
    }
    let Some((start, place)) = ready(tab) else {
        return tab.app.engage_failed("Set up a model first (/connect); then an engagement can start.".into());
    };
    let engagement = match what {
        Engage::Stored(engagement) => *engagement,
        Engage::New(draft) => {
            // What is stored holds no secret, as with messages (D-074).
            let scrub = |text: String| match &tab.app.scrubber {
                Some(scrubber) => scrubber.scrub(&text).text,
                None => text,
            };
            let toolkit = draft.toolkit();
            let Draft { kind, title, targets, mut scope, flag_format } = *draft;
            scope.roe_note = scope.roe_note.map(scrub);
            let new = NewEngagement {
                kind,
                title: scrub(title),
                workspace: tab.workspace.clone(),
                targets,
                scope,
                toolkit,
                flag_format,
                created_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| breacher_contracts::Timestamp(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
                    .unwrap_or(breacher_contracts::Timestamp(0)),
            };
            match store.create_engagement(new).await {
                Ok(engagement) => engagement,
                Err(err) => return tab.app.engage_failed(format!("It couldn't be stored: {err}.")),
            }
        }
    };
    tracing::info!("starting a session for an engagement");
    tab.app.engage = None;
    let (title, made_in) = (engagement.title.clone(), engagement.workspace.root.clone());
    replace_session(tab, start, place, None, Some(engagement), models, store, config, endings).await;
    tab.app.note(format!(
        "A new session for the engagement \"{title}\". The agent is told its targets and limits, but Breacher does \
         not enforce them yet: watch what it does."
    ));
    if !crate::paths::same_directory(&made_in, &tab.workspace.root) {
        tab.app.note(format!("It was set up in {}: its files may be only there.", made_in.display()));
    }
}

/// Ends the session `tab` runs, which is saved as it goes, and starts another in its place: the
/// stored session `resume`, or a new one.
#[allow(clippy::too_many_arguments)]
async fn replace_session(
    tab: &mut Tab,
    start: Start,
    place: Workplace,
    resume: Option<SessionId>,
    engagement: Option<Engagement>,
    models: Option<&Models>,
    store: &Arc<dyn Store>,
    config: &crate::config::Config,
    endings: &mut Endings,
) {
    let had_jobs = tab.session.is_some() && tab.app.jobs.values().any(|running| *running);
    tab.link.generation.advance();
    let mut after = endings.of(resume.as_ref());
    if let Some(old) = tab.session.take() {
        after.push(tab.end(old, endings));
    }
    tab.waiting = None;
    tab.continue_latest = false;
    tab.app.start_over();
    tab.app.note(place_note(&place, &tab.workspace, tab.app.mode));
    if had_jobs {
        tab.app.note("The background jobs of the session you left are stopped.");
    }
    match session_services(models, &tab.workspace, config, &mut tab.app, &place.sandbox).await {
        Some(mut services) => {
            services.engagement.clone_from(&engagement);
            tab.app.engagement = engagement;
            // Confine the sandbox's network to the engagement's scope (#21); the proxy enforces it.
            place.sandbox.set_scope(tab.app.engagement.as_ref().and_then(crate::engage_view::enforced_scope));
            // Open a raw tube to each in-scope remote target (#22), and note the SOCKS port, so the
            // agent and the /targets view can reach them. Guarded: a failure never blocks the session.
            open_target_tubes(&mut tab.app, &place.sandbox).await;
            // Known before the controller says so: no other tab may resume it meanwhile.
            tab.app.session.clone_from(&resume);
            tab.session = Some(start_session(
                start,
                tab.workspace.clone(),
                &place,
                store.clone(),
                &tab.link,
                resume,
                services,
                after,
            ));
        }
        None => tab.waiting = Some(start),
    }
}

/// The entry a session leaves behind, scrubbed like everything else that leaves it (D-074), or
/// `None` when the user said nothing.
fn write_back_entry(app: &App, workspace: &WorkspaceInfo) -> Option<KnowledgeEntry> {
    let mut entry = session_entry(app, workspace)?;
    if let Some(scrubber) = &app.scrubber {
        entry.title = scrubber.scrub(&entry.title).text;
        entry.body = scrubber.scrub(&entry.body).text;
    }
    Some(entry)
}

/// Leaves `entry` in every source found, at once: each shapes it its own way (claude-mem as a
/// memory, the vault as a note). One that failed earlier is tried too: it may work again. A
/// failure is logged, never shown as an error of the user's, and none holds up the others, even
/// one that doesn't say how it is (an MCP server still starting).
async fn leave(entry: Option<KnowledgeEntry>, personal: &[Arc<dyn Knowledge>], sources: &breacher_knowledge::Sources) {
    let Some(entry) = entry else { return };
    let id = ActionId::new(format!("write-back-{}", entry.title));
    let writes = personal.iter().map(|source| {
        let (entry, id) = (&entry, &id);
        async move {
            for info in source.sources().await {
                // A source the user turned off this session gets no write-back either (D-148).
                if info.status == SourceStatus::Missing || !sources.is_enabled(&info.id) {
                    continue;
                }
                match source.record(id.clone(), &info.id, entry.clone()).await {
                    Ok(_) => tracing::info!(source = %info.id, "the session was written back"),
                    Err(err) => tracing::warn!(source = %info.id, %err, "the session was not written back"),
                }
            }
        }
    });
    if tokio::time::timeout(WRITE_BACK_GRACE, futures::future::join_all(writes)).await.is_err() {
        tracing::warn!("writing the session back took too long and was cut");
    }
}

/// What a session leaves behind: its first request as the title, the agent's last words as the
/// summary, and the actions it ran. `None` when the user said nothing.
fn session_entry(app: &App, workspace: &WorkspaceInfo) -> Option<KnowledgeEntry> {
    let session = app.session.as_ref()?;
    let said = |speaker: Speaker| {
        app.conversation
            .iter()
            .filter(move |entry| entry.speaker == speaker)
            .map(|entry| entry.text.trim())
            .filter(|text| !text.is_empty())
    };
    let first = said(Speaker::User).next()?;
    let title = first.lines().next().unwrap_or(first).trim();
    let title = if title.chars().count() > 60 {
        format!("{}…", title.chars().take(60).collect::<String>())
    } else {
        title.to_string()
    };
    let mut body = format!("A Breacher session in `{}` (`{session}`).\n", workspace.name);
    if let Some(last) = said(Speaker::Agent).next_back() {
        body.push_str(&format!("\n## Summary\n\n{}\n", short(last, 2000)));
    }
    if !app.activity.is_empty() {
        body.push_str("\n## Actions\n\n");
        for activity in &app.activity {
            let (kind, target) = crate::ui::describe(&activity.request);
            let state = match activity.state {
                ActivityState::Proposed => "proposed",
                ActivityState::Asking => "asked",
                ActivityState::Running => "running",
                ActivityState::Done => "done",
                ActivityState::Denied => "denied",
                ActivityState::Failed => "failed",
            };
            body.push_str(&format!("- {kind}: {} ({state})\n", short(&target, 200)));
        }
    }
    Some(KnowledgeEntry { title, body, tags: vec!["breacher".into(), "session".into()] })
}

/// `text` cut to `cap` characters.
fn short(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    format!("{}…", text.chars().take(cap).collect::<String>())
}

/// Where the agent works and the mode it starts in, in words for the conversation once the
/// start-up question is answered.
fn place_note(workplace: &Workplace, workspace: &WorkspaceInfo, mode: ApprovalMode) -> String {
    let root = workspace.root.display();
    let modes = match mode {
        ApprovalMode::Auto => {
            "Auto mode: actions run without asking, except reading a secrets file and what your policy says \
             asks; shift-tab switches to Ask (default_mode in config.toml sets the start)."
        }
        ApprovalMode::Plan => "Plan mode: the agent reads, then proposes one plan for you; shift-tab switches mode.",
        ApprovalMode::Ask | ApprovalMode::Locked => {
            "Every action asks first; shift-tab switches between Ask, Plan and Auto."
        }
    };
    match workplace.place {
        _ if workplace.is_fake() => {
            format!("Working in the demo's in-memory sandbox: nothing on this machine is read or changed. {modes}")
        }
        Place::Sandbox => format!(
            "Working in an empty sandbox: your files aren't visible to the agent, and there is no internet. {modes}"
        ),
        Place::Here => format!(
            "Working in {root}, without isolation: the agent can read, edit and run commands on your real files there. {modes}"
        ),
        Place::SandboxHere | Place::Worktree => format!(
            "Working on {root} inside the sandbox: changes to it are real, but nothing else on this machine is reachable. {modes}"
        ),
        Place::SandboxCopy => {
            let copy = workplace.copy.as_deref().map(|c| c.display().to_string()).unwrap_or_default();
            format!(
                "Working on a copy of {root}, at {copy}: your real directory is not changed, and the copy stays there after you quit. {modes}"
            )
        }
    }
}

/// Runs blocking `work` on a thread of its own. Quitting doesn't wait for it, as it would for the
/// runtime's: a large copy, or a container engine that doesn't answer, takes long.
async fn apart<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    let (done, result) = oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    let thread = std::thread::Builder::new().name("breacher-place".into()).spawn(move || {
        let _runtime = runtime.enter();
        let _ = done.send(work());
    });
    thread.map_err(|err| format!("no thread for it: {err}"))?;
    result.await.map_err(|_| "it stopped unexpectedly".to_string())
}

/// A place that is set up, or why it can't be.
type Ready = Result<(Workplace, workplace::PolicyRead), String>;

/// What came of the place a tab chose.
struct Prepared {
    choice: Place,
    /// The directory to work in: the tab's, or the worktree just made.
    workspace: WorkspaceInfo,
    ready: Ready,
}

/// The places being set up, each for its tab.
type Places = JoinSet<(TabId, Prepared)>;

/// Sets up the place chosen in `tab` in the background: a checkout, a copy or a sandbox that
/// doesn't start takes long, and the other tabs, their approvals and the keys go on meanwhile.
fn choose_place(
    tab: &mut Tab,
    choice: Place,
    fake: bool,
    trees: Option<crate::worktree::Worktrees>,
    places: &mut Places,
) {
    let demo = fake && choice == Place::Sandbox;
    match choice {
        _ if demo => {}
        Place::Here => {}
        Place::Worktree => tab.app.note("Making a worktree on a new branch, then starting the sandbox…"),
        Place::SandboxCopy => tab.app.note("Copying this directory, then starting the sandbox…"),
        Place::Sandbox | Place::SandboxHere => tab.app.note("Starting the sandbox…"),
    }
    let (id, workspace) = (tab.id, tab.workspace.clone());
    let task = places.spawn(async move {
        if demo {
            let place = Workplace::fake();
            let read = place.apply_policy(&workspace, policy::user_file()).await;
            return (id, Prepared { choice, workspace, ready: Ok((place, read)) });
        }
        (id, set_up(choice, workspace, trees, prepare).await)
    });
    tab.preparing = Some((task.id(), choice));
}

/// Sets up `choice` with `start`. A worktree comes first: the sandbox then works in it, on its own
/// branch; it is removed again when the sandbox doesn't start.
async fn set_up<F: Future<Output = Ready>>(
    choice: Place,
    mut workspace: WorkspaceInfo,
    trees: Option<crate::worktree::Worktrees>,
    start: impl FnOnce(Place, WorkspaceInfo) -> F,
) -> Prepared {
    // Two made at once would take the same name.
    static MAKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if choice != Place::Worktree {
        let ready = start(choice, workspace.clone()).await;
        return Prepared { choice, workspace, ready };
    }
    let failed = |workspace, why| Prepared { choice, workspace, ready: Err(why) };
    let Some(trees) = trees else {
        return failed(workspace, "a worktree needs a git repository and a data directory".into());
    };
    let making = trees.clone();
    let made = apart(move || {
        let _one = MAKING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        making.create()
    });
    let worktree = match made.await.and_then(|made| made) {
        Ok(worktree) => worktree,
        Err(why) => return failed(workspace, format!("a worktree can't be made: {why}")),
    };
    workspace.root = worktree.path.clone();
    // Not removed from the review (`ctrl-r`) of another tab meanwhile.
    let busy = crate::worktree::Busy::new(&worktree);
    let started = start(Place::SandboxHere, workspace.clone()).await;
    drop(busy);
    match started {
        Ok((mut place, read)) => {
            // Its workers branch from it in the launch repository.
            place.worktree = Some((trees, worktree));
            Prepared { choice, workspace, ready: Ok((place, read)) }
        }
        Err(why) => {
            let left = remove_worktree(trees, worktree).await.err();
            let left = left.map(|left| format!("; its new worktree stays ({left})")).unwrap_or_default();
            failed(workspace, format!("{why}{left}"))
        }
    }
}

/// Removes a worktree no agent worked in.
async fn remove_worktree(
    trees: crate::worktree::Worktrees,
    worktree: crate::worktree::Worktree,
) -> Result<String, String> {
    apart(move || trees.remove(&worktree)).await?
}

/// Takes back a place nobody waits for any more: its tab was closed, or Breacher quits.
async fn discard(prepared: Prepared) {
    let Ok((place, _)) = prepared.ready else { return };
    let (copy, worktree) = (place.copy.clone(), place.worktree.clone());
    // The sandbox first: it works in them.
    drop(place);
    if let Some(copy) = copy {
        let _ = apart(move || std::fs::remove_dir_all(copy)).await;
    }
    if let Some((trees, worktree)) = worktree {
        if let Err(why) = remove_worktree(trees, worktree).await {
            tracing::warn!(%why, "a worktree nobody used was not removed");
        }
    }
}

/// The place tab `id` chose is set up: its session starts there. When it can't be used the
/// question is asked again, never answered with something less isolated (D-008). Returns whether
/// it worked.
async fn place_ready(
    tabs: &mut Tabs,
    id: TabId,
    prepared: Prepared,
    blocked: &[(Place, String)],
    fixed: &Fixed<'_>,
    endings: &mut Endings,
) -> bool {
    let open = tabs.open_beside(id);
    let Some(tab) = tabs.find(id) else {
        endings.tasks.spawn(discard(prepared));
        return true;
    };
    tab.preparing = None;
    let Prepared { choice, workspace, ready } = prepared;
    match ready {
        Ok(ready) => settle_in(tab, workspace, ready, fixed, &open, endings).await,
        Err(why) => {
            tracing::warn!(place = ?choice, "the chosen place can't be used");
            tab.app.note(format!("{why}. Choose again."));
            tab.app.ask_place(blocked.to_vec());
            if let Some(picker) = tab.app.place.as_mut() {
                picker.didnt_start(choice, why);
            }
            tab.release().await;
            return false;
        }
    }
    tab.release().await;
    let beside = tabs.beside(id).first().map(|(number, _)| *number);
    if let (Some(number), Some(tab)) = (beside, tabs.find(id)) {
        tab.app.note(format!(
            "Tab {number} works in this directory too: each agent finds the other's changes, and an undo takes back \
             both. A sandbox in a new worktree keeps them apart."
        ));
    }
    true
}

/// Puts `tab` to work in the place that is ready.
async fn settle_in(
    tab: &mut Tab,
    workspace: WorkspaceInfo,
    (chosen, (sources, protection)): (Workplace, workplace::PolicyRead),
    fixed: &Fixed<'_>,
    open: &[SessionId],
    endings: &Endings,
) {
    tracing::info!(place = ?chosen.place, "workplace chosen");
    if let Some((_, worktree)) = &chosen.worktree {
        tab.app.note(format!(
            "On a new branch {} in {}: review and merge it with ctrl-r.",
            worktree.branch,
            worktree.path.display()
        ));
    }
    tab.workspace = workspace;
    tab.app.root = tab.workspace.root.clone();
    tab.app.directory = tab.workspace.root.display().to_string();
    tab.app.here = chosen.place == Place::Here;
    // @ mentions are the files the agent can see; the empty sandbox has none of the user's.
    tab.app.mentions_from(match chosen.place {
        Place::Sandbox => None,
        Place::SandboxCopy => chosen.copy.clone(),
        // A worktree is never a workplace: it becomes one of the sandboxed places.
        Place::Here | Place::SandboxHere | Place::Worktree => Some(tab.workspace.root.clone()),
    });
    tab.app.note(place_note(&chosen, &tab.workspace, tab.app.mode));
    tab.app.policy_in_force(sources, protection);
    // Confirmed checks go to the first session; others wait for the user.
    let (found, confirmed) = find_checks(&chosen, &tab.workspace);
    chosen.set_checks(match (&found, confirmed) {
        (Some(checks), true) => checks.commands.clone(),
        _ => Vec::new(),
    });
    let _ = tab.app.checks_found(found, confirmed);
    if let Some(why) = &chosen.undo_off {
        tab.app.note(format!("Undo is off for this run: {why}."));
    }
    watch_sandbox(&chosen, &tab.link.tx);
    tab.workplace = Some(chosen);
    if let Some(start) = tab.waiting.take() {
        begin(tab, start, fixed, open, endings).await;
    }
}

/// Sets up the chosen place and, for the sandboxed ones, starts the sandbox and waits for its
/// answer, so the status line shows the real backend before the first action and a start
/// failure is reported here. The setup itself (a copy, probing systemd) blocks.
async fn prepare(place: Place, workspace: WorkspaceInfo) -> Ready {
    let shown = workspace.clone();
    let chosen = apart(move || Workplace::new(place, &workspace)).await??;
    let read = chosen.apply_policy(&shown, policy::user_file()).await;
    if place.sandboxed() {
        let started = match tokio::time::timeout(SANDBOX_START, chosen.sandbox.health()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(format!("the sandbox did not start: {err}")),
            Err(_) => Err("the sandbox did not answer in time".to_string()),
        };
        if let Err(why) = started {
            let copy = chosen.copy.clone();
            // It works in the copy, and in the worktree the caller removes.
            drop(chosen);
            if let Some(copy) = copy {
                let _ = apart(move || std::fs::remove_dir_all(copy)).await;
            }
            return Err(why);
        }
    }
    Ok((chosen, read))
}

/// Runs the TUI: attached to the background service when one is running (or asked for), else
/// as the terminal in this process, exactly as before the service existed (Stage 13, D-151).
pub(crate) async fn run(settings: Settings) -> io::Result<()> {
    if settings.serve {
        return crate::serve::run_service(settings).await;
    }
    if settings.stop {
        return crate::serve::stop().await;
    }
    match launch(&settings, crate::serve::is_running().await) {
        Launch::Here => run_engine(settings, Frontend::local()).await,
        Launch::Attach(note) => {
            // Before the terminal is taken: it is read there once the TUI is left.
            if let Some(note) = note {
                eprintln!("breacher: {note}");
            }
            crate::serve::attach(&settings).await
        }
        Launch::Refuse(why) => Err(io::Error::other(why)),
    }
}

/// Where a launch runs.
#[derive(Debug, PartialEq, Eq)]
enum Launch {
    /// In this process.
    Here,
    /// In the background service, with what to tell the user about their options.
    Attach(Option<&'static str>),
    Refuse(&'static str),
}

/// A running service has its own settings, so the options that choose the session don't reach it:
/// the demo never becomes a real session, and `--continue` is said to do nothing.
fn launch(settings: &Settings, running: bool) -> Launch {
    match (settings.attach, running) {
        (true, true) if settings.fake => Launch::Refuse(
            "a Breacher service is already running, so --fake can't apply to it: `breacher --attach` joins it as it is, \
             `breacher --stop` ends it, and `breacher --fake` alone runs the demo beside it",
        ),
        (false, true) if settings.fake => Launch::Here,
        (_, true) => Launch::Attach(settings.resume_latest.then_some(
            "--continue does nothing when joining the running Breacher service, which shows what it had open; ctrl-s \
             lists the sessions",
        )),
        (true, false) => Launch::Attach(None),
        (false, false) => Launch::Here,
    }
}

/// Takes this process's terminal: raw mode, the alternate screen, and reports of pastes, focus
/// and the mouse. A panic on this thread gives it back; one on another thread (tokio contains it)
/// is only logged, since the TUI goes on.
pub(crate) fn take_terminal() -> ratatui::DefaultTerminal {
    let print = std::panic::take_hook();
    let terminal = ratatui::init();
    // Over ratatui's own hook, which gives the screen back whichever thread panics.
    let ui = std::thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            give_back_terminal();
            print(info);
        } else {
            // Where, but not the message: it can quote what the task worked on.
            let at = info.location().map(ToString::to_string).unwrap_or_default();
            tracing::error!(at, "a background task panicked");
        }
    }));
    // Focus reporting tells whether the user is looking (D-069); terminals without it never
    // say they lost focus, and then only the idle time counts. Mouse reporting is what turns
    // the wheel into events Breacher scrolls with instead of the terminal's own scrollback
    // (D-195): text is still selected with shift held.
    let _ = crossterm::execute!(io::stdout(), EnableBracketedPaste, EnableFocusChange, EnableMouseCapture);
    terminal
}

/// Undoes [`take_terminal`]. The terminal may be gone (its window was closed), which is no reason
/// to fail: the session is still to be written back.
pub(crate) fn give_back_terminal() {
    stop_reports(&mut io::stdout());
    let _ = ratatui::try_restore();
}

/// Each on its own: one the terminal can't do doesn't leave the others on.
fn stop_reports(out: &mut impl io::Write) {
    let _ = crossterm::execute!(out, DisableBracketedPaste);
    let _ = crossterm::execute!(out, DisableFocusChange);
    let _ = crossterm::execute!(out, DisableMouseCapture);
}

/// The run loop's two ends: this process's terminal, or the background service's virtual
/// screen with an attached client's input (Stage 13, D-151).
pub(crate) struct Frontend {
    display: Display,
    input: Input,
    /// Ends the engine: the OS, or for the service `breacher --stop`.
    stop: mpsc::UnboundedReceiver<Stop>,
    /// Why it was told to end.
    stopped: Option<Stop>,
    /// Set in the service: the way to leave an attached client while the engine goes on.
    service: Option<Arc<crate::serve::ServiceState>>,
}

enum Display {
    Local(ratatui::Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>),
    Service(ratatui::Terminal<crate::serve::ServiceScreen>),
}

enum Input {
    /// The terminal's key reader. It is momentarily `None` only while the host installer runs
    /// (`Effect::RunHostInstall`), so stdin is the installer's alone; a fresh one is made after.
    Local(Option<crate::paste::Keys>),
    Service(mpsc::UnboundedReceiver<TermEvent>),
}

impl Frontend {
    /// The terminal in this process: the TUI as it was before the service existed.
    fn local() -> Self {
        let (tx, stop) = mpsc::unbounded_channel();
        // Before the terminal is taken, so there is no moment a signal leaves it in raw mode.
        signals::end_engine(Who::Terminal, Asked::listen(Who::Terminal), move |why| {
            let _ = tx.send(why);
        });
        Self {
            display: Display::Local(take_terminal()),
            input: Input::Local(Some(crate::paste::Keys::new())),
            stop,
            stopped: None,
            service: None,
        }
    }

    /// The service's engine: a virtual screen sent to the client, and the client's input.
    pub(crate) fn service(side: crate::serve::Side) -> io::Result<Self> {
        Ok(Self {
            display: Display::Service(ratatui::Terminal::new(side.screen)?),
            input: Input::Service(side.events),
            stop: side.stop,
            stopped: None,
            service: Some(side.state),
        })
    }

    fn draw(&mut self, app: &mut App, titles: &[String], active: usize) -> io::Result<()> {
        match &mut self.display {
            Display::Local(terminal) => draw_on(terminal, app, titles, active),
            Display::Service(terminal) => draw_on(terminal, app, titles, active),
        }
    }

    /// The attached client's terminal changed size: the service's screen follows it.
    fn resize(&mut self, columns: u16, rows: u16) {
        if let Some(service) = &self.service {
            service.resize(columns, rows);
        }
    }

    /// What rings and notifies: here, or for the service in the attached client's terminal.
    fn notifier(&self) -> Box<dyn crate::notify::Notifier + Send> {
        match &self.service {
            Some(service) => Box::new(crate::serve::ServiceNotifier(service.clone())),
            None => Box::new(crate::notify::SystemNotifier),
        }
    }

    /// Whether this engine has a client that can be detached.
    fn can_detach(&self) -> bool {
        self.service.is_some()
    }

    /// Whether this is the local interactive terminal, not the background service.
    fn is_local(&self) -> bool {
        matches!(self.display, Display::Local(_))
    }

    /// Leaves the attached client, keeping the service and its sessions. Whether there was one.
    fn detach(&self) -> bool {
        match &self.service {
            Some(service) => {
                service.detach();
                true
            }
            None => false,
        }
    }

    /// The next event; `None` when the engine is to end.
    pub(crate) async fn next_event(&mut self) -> Option<io::Result<TermEvent>> {
        let Self { input, stop, stopped, .. } = self;
        let event = async {
            match input {
                Input::Local(Some(keys)) => keys.next().await,
                // Only `None` while the host installer runs, which never awaits input: wait forever.
                Input::Local(None) => std::future::pending::<Option<io::Result<TermEvent>>>().await,
                // Its sender is held by the service itself: this waits, and never ends.
                Input::Service(events) => events.recv().await.map(Ok),
            }
        };
        tokio::select! {
            event = event => event,
            why = stop.recv() => {
                *stopped = why;
                None
            }
        }
    }

    /// Whether the OS ends this process soon. The terminal's input can end a moment before the OS
    /// says why.
    pub(crate) fn ended_by_os(&mut self) -> bool {
        self.stopped = self.stopped.or_else(|| self.stop.try_recv().ok());
        self.stopped == Some(Stop::ByOs)
    }

    /// Whether more input is here already.
    fn input_waiting(&self) -> bool {
        match &self.input {
            Input::Local(keys) => keys.as_ref().is_some_and(crate::paste::Keys::waiting),
            Input::Service(events) => !events.is_empty(),
        }
    }

    fn restore(&mut self) {
        if matches!(self.display, Display::Local(_)) {
            give_back_terminal();
        }
    }

    /// Suspends the local TUI to run the host offensive-tools installer with a real terminal (sudo
    /// needs a TTY), then takes the terminal back. `Ok(true)` when the installer finished cleanly,
    /// `Ok(false)` when it exited with an error, `Err` when it couldn't run or there is no host
    /// terminal (the background service). The terminal is taken back on every path, so Breacher is
    /// never left in raw mode or the alternate screen whatever the installer did.
    fn run_host_install(&mut self, script: &std::path::Path, ghidra: bool) -> Result<bool, String> {
        if !self.is_local() {
            return Err("The installer needs this computer's terminal, so it can't run from an attached client. \
                        Run `sudo bash packaging/toolkit/setup.sh` in a terminal instead."
                .into());
        }
        // Hand stdin to the installer: stop the background key reader while it runs.
        if let Input::Local(keys) = &mut self.input {
            *keys = None;
        }
        // Leave raw mode and the alternate screen so sudo and the script own a normal terminal.
        give_back_terminal();
        let outcome = install_on_host(script, ghidra);
        let _ = wait_for_enter(&outcome);
        // Whatever happened, take the terminal back and start reading keys again.
        self.display = Display::Local(take_terminal());
        if let Input::Local(keys) = &mut self.input {
            *keys = Some(crate::paste::Keys::new());
        }
        outcome
    }
}

/// Runs the host toolkit installer (`sudo bash <script> [--ghidra]`) with inherited stdio, so its
/// output and any sudo password prompt reach the user's terminal. Whether it finished cleanly.
fn install_on_host(script: &std::path::Path, ghidra: bool) -> Result<bool, String> {
    use io::Write as _;
    let mut out = io::stdout();
    let _ = writeln!(out, "\nbreacher: installing the offensive OS tools. sudo may ask for your password.\n");
    let _ = out.flush();
    let mut command = std::process::Command::new("sudo");
    command.arg("bash").arg(script);
    if ghidra {
        command.arg("--ghidra");
    }
    match command.status() {
        Ok(status) => Ok(status.success()),
        Err(err) => Err(format!("couldn't start the installer (is sudo installed?): {err}")),
    }
}

/// Shows how the install went and waits for Enter on the normal screen, so the user reads it before
/// the TUI returns. Errors reading the line are ignored: the TUI is taken back regardless.
fn wait_for_enter(outcome: &Result<bool, String>) -> io::Result<()> {
    use io::Write as _;
    let mut out = io::stdout();
    match outcome {
        Ok(true) => writeln!(out, "\nbreacher: the toolkit tools are installed.")?,
        Ok(false) => writeln!(out, "\nbreacher: the installer exited with an error (see the output above).")?,
        Err(why) => writeln!(out, "\nbreacher: {why}")?,
    }
    write!(out, "Press Enter to return to Breacher… ")?;
    out.flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(())
}

fn draw_on<B: ratatui::backend::Backend>(
    terminal: &mut ratatui::Terminal<B>,
    app: &mut App,
    titles: &[String],
    active: usize,
) -> io::Result<()> {
    terminal.draw(|frame| ui::draw_with_tabs(frame, app, titles, active)).map(|_| ())
}

/// On the first run in this data directory, opens the tools wizard once if any OS tools are missing,
/// and records that it has been shown so it never opens by itself again. All I/O is guarded: a
/// missing data directory or an unwritable marker only means the wizard isn't auto-shown.
#[cfg(target_os = "linux")]
fn first_run_tools(app: &mut App) {
    let Some(marker) = crate::paths::tools_wizard_marker() else {
        return;
    };
    if marker.exists() {
        return;
    }
    // Record it first, so a failure to detect or draw never nags on every start.
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&marker, b"1\n");
    app.tools.refresh();
    if app.tools.missing_os() > 0 {
        app.tools.open = true;
        app.tools.scroll = 0;
        app.tools.note = Some("First run: some offensive tools are missing. Press i to install them.".into());
    }
}

/// Runs the engine until it quits (or, in the service, until it is stopped).
pub(crate) async fn run_engine(settings: Settings, mut frontend: Frontend) -> io::Result<()> {
    let workspace = wiring::workspace(&std::env::current_dir()?);
    let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let (config, config_problems) = crate::config::read(crate::paths::config_file().as_deref());
    let project_commands = workspace.root.join(".breacher").join("commands");
    let commands = crate::commands::Commands::read(crate::paths::commands_dir().as_deref(), Some(&project_commands));
    workplace::remove_old_scratch();
    workplace::remove_old_checkpoints();
    // Asked on every launch; no session starts until it is answered.
    let (root, fake) = (workspace.root.clone(), settings.fake);
    let mut looking = tokio::task::spawn_blocking(move || workplace::blocked(&root, fake));
    let looked = match tokio::time::timeout(LOOKING_QUIET, &mut looking).await {
        Ok(looked) => looked,
        // A container engine that doesn't answer takes seconds: no empty screen meanwhile.
        Err(_) => {
            let mut waiting = App::new(color);
            waiting.start_in(config.default_mode);
            waiting.directory = workspace.root.display().to_string();
            waiting.note("Looking for the sandboxes this machine can run…");
            frontend.draw(&mut waiting, &["new".to_string()], 0)?;
            looking.await
        }
    };
    let mut blocked = looked.map_err(io::Error::other)?;
    // The worktrees agents work in, kept under the data directory (Stage 13, D-150).
    let worktrees = crate::worktree::Worktrees::discover(&workspace.root);
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<(TabId, UiEvent)>();
    // A newer release, from the daily check in the background (D-189); start-up never waits on it.
    let (update_tx, mut update_rx) = mpsc::unbounded_channel::<crate::update::Release>();
    let mut newer: Option<crate::update::Release> = None;
    if crate::update::enabled(settings.fake, config.update_check_off, &|name| std::env::var(name).ok()) {
        tokio::spawn(async move {
            if let Some(release) = crate::update::check_daily().await {
                let _ = update_tx.send(release);
            }
        });
    }
    let (term_tx, mut term_rx) = mpsc::channel::<(TabId, TermMsg)>(TERMINAL_BACKLOG);
    let mut tabs = Tabs::new(new_tab(
        1,
        color,
        &workspace,
        &commands,
        &blocked,
        settings.notify,
        config.default_mode,
        &ui_tx,
        &term_tx,
    ));
    for problem in &config_problems {
        tabs.active_mut().app.note(format!("Config: {problem}"));
    }
    tabs.active_mut().continue_latest = settings.resume_latest;
    let log_filter = std::env::var("BREACHER_LOG").ok();
    match logging::init(paths::log_dir(), log_filter.as_deref()) {
        Ok(dir) => tracing::info!(version = env!("CARGO_PKG_VERSION"), logs = %dir.display(), "breacher starting"),
        Err(why) => tabs.active_mut().app.note(format!("logging is off: {why}")),
    }

    let (store, history_off) = wiring::store(settings.fake, paths::db_path()).await;
    if let Some(note) = history_off {
        tabs.active_mut().app.note(note);
    }

    let mut models: Option<Arc<Models>> = None;
    // The running OpenRouter sign-in, and the key it produced until a model is chosen.
    let mut sign_in: Option<JoinHandle<()>> = None;
    let mut signed_in_key: Option<Secret> = None;
    // Anthropic's code-paste sign-in, waiting for the code the user pastes.
    let mut anthropic_sign_in: Option<anthropic::Pending> = None;
    if settings.fake {
        tracing::info!(brain = "scripted", "using the fake brain");
        tabs.active_mut().waiting = Some(wiring::scripted());
    } else {
        match Models::new(&settings) {
            Ok(found) => {
                let found = Arc::new(found);
                tabs.active_mut().app.setup_available = true;
                match found.storage().await {
                    // Accounts kept in the encrypted file on a day without a keychain are never
                    // dropped silently when it works again: the user moves them in or keeps the file.
                    StorageStatus::Ready => match paths::accounts_file().filter(|file| file.exists()) {
                        Some(file) => {
                            tabs.active_mut().app.setup = Some(Setup::vault_found(&file.display().to_string()));
                        }
                        None => {
                            start_with(&found, tabs.active_mut()).await;
                        }
                    },
                    StorageStatus::Locked(problem) => {
                        tracing::warn!("the OS keychain refused access");
                        tabs.active_mut().app.note(format!(
                            "The OS keychain is locked or refused access: {problem}. Unlock your keyring (or allow \
                             Breacher to use it) and start again; until then your accounts can't be read or saved."
                        ));
                        start_with(&found, tabs.active_mut()).await;
                    }
                    StorageStatus::Unreadable(problem) => {
                        tracing::warn!("the account registry is unreadable");
                        let fallback =
                            if settings.env_keys.is_empty() { "" } else { " Keys from the environment still work." };
                        tabs.active_mut().app.note(format!(
                            "The stored accounts can't be read: {problem}. Accounts can't be saved.{fallback}"
                        ));
                        start_with(&found, tabs.active_mut()).await;
                    }
                    // No keychain: offer the encrypted file, or ask for its passphrase (D-090);
                    // the session starts once it is open, or the user goes on without it.
                    StorageStatus::NoKeychain(problem) => {
                        tracing::warn!("the OS keychain is unavailable");
                        match paths::accounts_file() {
                            Some(file) => {
                                tabs.active_mut().app.setup =
                                    Some(Setup::vault(&problem, &file.display().to_string(), file.exists()));
                            }
                            None => {
                                tabs.active_mut().app.note(format!(
                                    "The OS keychain can't be used: {problem}. Accounts can't be saved."
                                ));
                                start_with(&found, tabs.active_mut()).await;
                            }
                        }
                    }
                }
                models = Some(found);
            }
            Err(err) => tabs.active_mut().app.note(err),
        }
    }

    // The offensive-tools wizard is shown once on the first run here (Linux only; it is where the
    // toolkit installs), so missing tools are seen before they are first needed. Only on the local
    // terminal: the background service has no one to answer it and renders to clients.
    #[cfg(target_os = "linux")]
    if frontend.is_local() {
        first_run_tools(&mut tabs.active_mut().app);
    }

    let mut notifier = frontend.notifier();
    // While a turn runs, a short tick moves the spinner by the message box and the loop
    // redraws, so a model that is still working looks different from one that is stuck (#4).
    // Four frames a second is enough to read as motion, and each draw of a served screen is a
    // whole frame over the wire. Idle, or waiting on the user, the branch is off and nothing
    // redraws.
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut endings = Endings::default();
    let mut places = Places::new();
    // The places that can't be used, looked at again: an engine that was off may run by now.
    let mut looks: JoinSet<Result<Vec<(Place, String)>, String>> = JoinSet::new();
    let look_again = |looks: &mut JoinSet<_>| {
        if looks.is_empty() {
            let (root, fake) = (workspace.root.clone(), settings.fake);
            looks.spawn(apart(move || workplace::blocked(&root, fake)));
        }
    };
    let fixed = Fixed { launch: &workspace, models: models.as_deref(), store: &store, config: &config };
    let mut redraw = true;
    let mut drawn = std::time::Instant::now();
    let result = loop {
        let shown = tabs.active;
        for (at, tab) in tabs.iter_mut().enumerate() {
            tab.app.background = at != shown;
        }
        if redraw {
            let titles: Vec<String> = tabs.tabs.iter().map(tab_title).collect();
            let active = tabs.active;
            if let Err(err) = frontend.draw(&mut tabs.active_mut().app, &titles, active) {
                break Err(err);
            }
            drawn = std::time::Instant::now();
            // The terminal pane's size follows the layout; its shell is told of every change.
            let resize = tabs.active_mut().app.terminal.take_resize();
            if let (Some(size), Some(link)) = (resize, tabs.active().shell.as_ref()) {
                let _ = link.ops.send(TermOp::Resize(size));
            }
        }
        // Whatever happens next is drawn, but for the few things that say they needn't be.
        redraw = true;
        endings.tidy();
        let effects: Vec<(TabId, Effect)> = tokio::select! {
            input = frontend.next_event() => match input {
                Some(Ok(TermEvent::Key(key))) => {
                    let key = crate::app::shortcut(key);
                    // In the terminal, every key is the shell's (ctrl+c and ctrl+t too).
                    let typing = tabs.active().app.typing_in_terminal();
                    // ctrl-q leaves the attached client; the service and its sessions go on (D-151).
                    let detaching = !typing && frontend.can_detach() && crate::serve::is_detach_key(key);
                    match (detaching, tab_key(key).filter(|_| !typing)) {
                        (true, _) => {
                            frontend.detach();
                            Vec::new()
                        }
                        (false, Some(TabKey::Switch(number))) => {
                            tabs.switch(number);
                            Vec::new()
                        }
                        (false, Some(TabKey::Next)) => {
                            tabs.next();
                            Vec::new()
                        }
                        (false, Some(TabKey::Previous)) => {
                            tabs.previous();
                            Vec::new()
                        }
                        (false, Some(TabKey::New)) => {
                            let id = tabs.new_id();
                            tabs.add(new_tab(id, color, &workspace, &commands, &blocked, settings.notify, config.default_mode, &ui_tx, &term_tx));
                            if let Some(release) = &newer {
                                tabs.active_mut().app.update_available(release.clone());
                            }
                            if settings.fake {
                                tabs.active_mut().waiting = Some(wiring::scripted());
                            } else if let Some(found) = &models {
                                start_with(found, tabs.active_mut()).await;
                            }
                            look_again(&mut looks);
                            Vec::new()
                        }
                        (false, Some(TabKey::Close)) => {
                            let last = tabs.len() == 1;
                            // The service's last tab isn't closed, only left (D-151): nothing is lost.
                            let leaves = last && frontend.can_detach();
                            if !leaves && !tabs.active_mut().app.may_close_tab(std::time::Instant::now(), last) {
                                Vec::new()
                            } else if last {
                                // The last tab: closing it quits.
                                vec![(tabs.active_id(), Effect::Quit)]
                            } else {
                                if let Some(closed) = tabs.close_active() {
                                    Tabs::finish(closed, &mut endings);
                                }
                                Vec::new()
                            }
                        }
                        (false, None) => {
                            let id = tabs.active_id();
                            let app = &mut tabs.active_mut().app;
                            let before = app.input.len();
                            let effects = app.handle_key(key);
                            // A line pasted as keys is drawn once, not once a key.
                            redraw = !(typed_text(before, app, &effects)
                                && frontend.input_waiting()
                                && drawn.elapsed() < TYPING_REDRAW);
                            effects.into_iter().map(|effect| (id, effect)).collect()
                        }
                    }
                }
                Some(Ok(TermEvent::Mouse(mouse))) => {
                    // The wheel scrolls the chat, or the terminal's scrollback over it (D-195);
                    // a left click expands or folds the thinking line it lands on (D-198).
                    if matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) {
                        tabs.active_mut().app.wheel(mouse.kind == MouseEventKind::ScrollUp);
                    }
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                        tabs.active_mut().app.click(mouse.row);
                    }
                    Vec::new()
                }
                Some(Ok(TermEvent::Paste(text))) => {
                    let id = tabs.active_id();
                    tabs.active_mut().app.paste(&text).into_iter().map(|effect| (id, effect)).collect()
                }
                Some(Ok(TermEvent::FocusGained)) => {
                    for tab in tabs.iter_mut() {
                        tab.app.focus_changed(true);
                    }
                    Vec::new()
                }
                Some(Ok(TermEvent::FocusLost)) => {
                    for tab in tabs.iter_mut() {
                        tab.app.focus_changed(false);
                    }
                    Vec::new()
                }
                Some(Ok(TermEvent::Resize(columns, rows))) => {
                    frontend.resize(columns, rows);
                    Vec::new()
                }
                Some(Err(err)) => break Err(err),
                None => break Ok(()),
            },
            Some(first) = term_rx.recv() => {
                // What else is here goes with it, so a flood of output costs one redraw a batch;
                // no more than the channel holds, so the keys get their turn.
                let mut messages = vec![first];
                while messages.len() < TERMINAL_BACKLOG {
                    let Ok(message) = term_rx.try_recv() else { break };
                    messages.push(message);
                }
                let active = tabs.active_id();
                // Output of a tab that isn't shown changes nothing on screen.
                redraw = messages.iter().any(|(id, message)| *id == active || !matches!(message, TermMsg::Output(..)));
                messages.into_iter().flat_map(|(id, message)| terminal_message(&mut tabs, id, message)).collect()
            }
            Some(release) = update_rx.recv() => {
                for tab in tabs.iter_mut() {
                    tab.app.update_available(release.clone());
                }
                newer = Some(release);
                Vec::new()
            }
            Some(done) = places.join_next() => {
                let ready = match done {
                    Ok(ready) => Some(ready),
                    // It panicked: the tab is told, and asks again.
                    Err(err) => tabs.preparing(err.id()).map(|(id, choice)| {
                        let ready = Err("setting it up failed".to_string());
                        (id, Prepared { choice, workspace: workspace.clone(), ready })
                    }),
                };
                if let Some((id, prepared)) = ready {
                    if !place_ready(&mut tabs, id, prepared, &blocked, &fixed, &mut endings).await {
                        look_again(&mut looks);
                    }
                }
                Vec::new()
            }
            Some(looked) = looks.join_next() => {
                if let Ok(Ok(found)) = looked {
                    blocked = found;
                    for picker in tabs.iter_mut().filter_map(|tab| tab.app.place.as_mut()) {
                        picker.block(blocked.clone());
                    }
                }
                Vec::new()
            }
            Some((id, event)) = ui_rx.recv() => {
                let mut events = vec![(id, event)];
                // Take whatever else arrived, so a burst of deltas costs one redraw.
                while let Ok(event) = ui_rx.try_recv() {
                    events.push(event);
                }
                let mut produced = Vec::new();
                for (id, event) in events {
                    let open = match &event {
                        UiEvent::VaultOpened(Ok(_)) | UiEvent::AccountSaved(Ok(_)) => tabs.open_beside(id),
                        _ => Vec::new(),
                    };
                    let Some(tab) = tabs.find(id) else { continue };
                    tab.forget_ended(&mut endings);
                    match &event {
                        UiEvent::VaultOpened(Err(why)) => {
                            if let Some(setup) = tab.app.setup.as_mut() {
                                setup.failed(why);
                            }
                            continue;
                        }
                        UiEvent::VaultOpened(Ok(note)) => {
                            tab.app.setup = None;
                            tab.app.note(note.clone());
                            settle(tab, &fixed, &open, &endings).await;
                            continue;
                        }
                        UiEvent::SignInStarted(Ok(url)) => {
                            let opened = browser::open(url);
                            if let Some(setup) = tab.app.setup.as_mut() {
                                setup.sign_in_started(url.clone(), opened);
                            }
                            continue;
                        }
                        UiEvent::SignInStarted(Err(why)) | UiEvent::SignedIn(Err(why)) => {
                            tracing::warn!("OpenRouter sign-in failed");
                            if let Some(setup) = tab.app.setup.as_mut() {
                                setup.failed(why);
                            }
                            continue;
                        }
                        UiEvent::SignedIn(Ok(key)) => {
                            tracing::info!("OpenRouter sign-in finished");
                            signed_in_key = Some(key.clone());
                            if let Some(setup) = tab.app.setup.as_mut() {
                                setup.signed_in();
                            }
                            if let Some(found) = models.clone() {
                                let (ui_tx, key) = (tab.link.tx.clone(), key.clone());
                                tokio::spawn(async move {
                                    let result = found.list_openrouter_models(&key).await;
                                    let _ = ui_tx.send(UiEvent::ModelsListed(result));
                                });
                            }
                            continue;
                        }
                        UiEvent::AnthropicSignedIn(Err(why)) => {
                            sign_in = None;
                            tracing::warn!("Anthropic sign-in failed");
                            if let Some(setup) = tab.app.setup.as_mut() {
                                setup.failed(why);
                            }
                            continue;
                        }
                        UiEvent::AnthropicSignedIn(Ok(credential)) => {
                            sign_in = None;
                            tracing::info!("Anthropic sign-in finished");
                            if let Some(setup) = tab.app.setup.as_mut() {
                                setup.signed_in();
                            }
                            if let Some(found) = models.clone() {
                                let (ui_tx, credential) = (tab.link.tx.clone(), credential.clone());
                                tokio::spawn(async move {
                                    let result = found.save_anthropic_sign_in(credential).await;
                                    let _ = ui_tx.send(UiEvent::AccountSaved(result));
                                });
                            }
                            continue;
                        }
                        UiEvent::AccountSaved(Ok(info)) if info.account.provider.as_str() == wiring::OPENROUTER => {
                            signed_in_key = None;
                        }
                        // The user switched accounts (D-104): the open session thinks with the new
                        // one from its next turn, the conversation going on.
                        UiEvent::Switched(Ok(switch)) => match tab.session.as_mut() {
                            Some(running) => {
                                running.account = switch.account.clone();
                                running.brain = switch.brain.clone();
                                drop(running.commands.send(Command::Switch(switch.clone())).await);
                            }
                            None => {
                                produced.extend(
                                    tab.app
                                        .accounts_changed(Err("No session is open to switch.".into()))
                                        .into_iter()
                                        .map(|effect| (id, effect)),
                                );
                                continue;
                            }
                        },
                        _ => {}
                    }
                    let saved = match (&event, &models) {
                        (UiEvent::AccountSaved(Ok(info)), Some(found)) => Some((info.account.clone(), found.clone())),
                        _ => None,
                    };
                    let new_model = match &event {
                        UiEvent::AccountModelSaved(Ok(saved)) => Some(saved.account.clone()),
                        _ => None,
                    };
                    produced.extend(receive(&mut tab.app, event).into_iter().map(|effect| (id, effect)));
                    // An account's new model reaches every other tab thinking with it too, not
                    // only the one whose accounts screen changed it.
                    if let Some(account) = new_model {
                        produced.extend(
                            others_on(tabs.iter_mut().map(|t| (t.id, t.session.as_ref().map(|s| &s.account))), id, &account)
                                .into_iter()
                                .map(|other| (other, Effect::SwitchAccount(account.clone()))),
                        );
                        continue;
                    }
                    if let Some((account, found)) = saved {
                        // The new key is a secret Breacher holds from now on, whichever tab saved it.
                        for tab in tabs.iter_mut() {
                            if let Some(scrubber) = tab.app.scrubber.clone() {
                                learn_secrets(Some(&found), &scrubber, &mut tab.app).await;
                            }
                        }
                        // A key rotation for the account in use needs nothing: the brain reads the
                        // key on every request. Anything else starts a session with the new brain.
                        let claude = account.provider.as_str() == wiring::ANTHROPIC;
                        let brain = found.brain_for(&account).await;
                        // The other tabs on this account follow it too: where it points, or its
                        // model, may have changed, and the old place no longer gets its key.
                        for tab in tabs.iter_mut().filter(|tab| tab.id != id && !claude) {
                            if tab.session.as_ref().is_some_and(|session| session.account == account) {
                                tab.app.note(format!(
                                    "{account} was set up again in another tab: this session follows it."
                                ));
                                produced.push((tab.id, Effect::SwitchAccount(account.clone())));
                            }
                            if let (Some(waiting), Ok(brain)) = (tab.waiting.as_mut(), &brain) {
                                if waiting.1 == account {
                                    waiting.0 = brain.clone();
                                }
                            }
                        }
                        let Some(tab) = tabs.find(id) else { continue };
                        let rotation = claude && tab.session.as_ref().is_some_and(|s| s.account == account);
                        if !rotation {
                            match brain {
                                // An open session switches to it and goes on (D-104).
                                Ok(brain) => match tab.session.as_mut() {
                                    Some(running) => {
                                        running.account = account.clone();
                                        running.brain = brain.clone();
                                        let switch = breacher_controller::Switch { account: account.clone(), brain };
                                        drop(running.commands.send(Command::Switch(switch)).await);
                                        tab.app.note(format!("Now using {account}; the conversation goes on."));
                                    }
                                    None => begin(tab, (brain, account), &fixed, &open, &endings).await,
                                },
                                Err(why) => tab.app.note(why),
                            }
                        }
                    }
                }
                produced
            }
            // A turn (or its checks) runs: one tick moves its spinner. The redraw at the top of the
            // loop is the point; no effects follow. A prompt waiting on the user isn't a turn
            // moving, but it shows when the message has rested long enough for it to be answered.
            _ = tick.tick(), if tabs.active().app.working()
                && (!tabs.active().app.awaiting_approval() || tabs.active().app.shows_typing()) => {
                tabs.active_mut().app.spin();
                Vec::new()
            }
        };
        for tab in tabs.iter_mut() {
            crate::notify::deliver(tab.app.take_alerts(), &mut *notifier);
        }
        let mut quit = false;
        // Each tab's checks, for the worktree review: the worktree a tab works in, with how
        // its checks last went.
        let checks: std::collections::HashMap<std::path::PathBuf, String> = tabs
            .tabs
            .iter()
            .filter_map(|tab| {
                tab.app.checks_status.as_ref().map(|(text, _)| (tab.workspace.root.clone(), text.clone()))
            })
            .collect();
        // A handler may queue more (confirming the checks sends them to the session).
        let mut effects: std::collections::VecDeque<(TabId, Effect)> = effects.into();
        while let Some((id, effect)) = effects.pop_front() {
            if matches!(effect, Effect::Quit) {
                quit = true;
                continue;
            }
            let refused = tabs.refused(id, &effect);
            let open = tabs.open_beside(id);
            let Some(tab) = tabs.find(id) else { continue };
            if let Some(why) = refused {
                match effect {
                    Effect::Resume(_) | Effect::Send(_) => tab.app.notice = Some(why),
                    Effect::RemoveWorktree(_) => drop(tab.app.worktree_changed(Err(why))),
                    _ => effects.extend(tab.app.accounts_changed(Err(why)).into_iter().map(|effect| (id, effect))),
                }
                continue;
            }
            tab.forget_ended(&mut endings);
            let ui_tx = tab.link.tx.clone();
            match effect {
                Effect::Quit => unreachable!("quit is handled above"),
                Effect::Send(command) => {
                    // The checks in force go to the sessions started later too.
                    if let (Command::Checks(checks), Some(place)) = (&command, &tab.workplace) {
                        place.set_checks(checks.clone());
                    }
                    tab.send(command).await;
                }
                Effect::SaveKey(key) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_key(key).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::UseVault { passphrase, create } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.use_vault(passphrase, create).await.map(|file| {
                                format!("Your accounts are kept in the encrypted file {} this session.", file.display())
                            });
                            let _ = ui_tx.send(UiEvent::VaultOpened(result));
                        });
                    }
                }
                Effect::SkipVault | Effect::KeepKeychain => {
                    tab.app.setup = None;
                    tab.app.note(if effect_is_keep(&effect) {
                        match paths::accounts_file() {
                            Some(file) => format!(
                                "Using the keychain. The accounts in {} aren't used; it is left as it is.",
                                file.display()
                            ),
                            None => "Using the keychain.".to_string(),
                        }
                    } else {
                        let fallback =
                            if settings.env_keys.is_empty() { "" } else { " Keys from the environment still work." };
                        format!("Going on without a keychain: accounts can't be saved this session.{fallback}")
                    });
                    settle(tab, &fixed, &open, &endings).await;
                }
                Effect::ImportVault { passphrase } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.import_vault(passphrase).await;
                            let _ = ui_tx.send(UiEvent::VaultOpened(result));
                        });
                    }
                }
                Effect::ListKeyModels { provider, url, key } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.list_key_models(provider, &key, url.as_deref()).await;
                            let _ = ui_tx.send(UiEvent::ModelsListed(result));
                        });
                    }
                }
                Effect::SaveKeyProvider { provider, url, key, model } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_key_provider(provider, key, url, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::SaveCloud { profile, place, model } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_cloud(&profile, place, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::SaveEnvModel { provider, model } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_env_model(provider, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::ListModels(url) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.list_local_models(&url).await;
                            let _ = ui_tx.send(UiEvent::ModelsListed(result));
                        });
                    }
                }
                Effect::SaveLocal { url, model } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_local(&url, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::StartSignIn(kind) => {
                    if let Some(old) = sign_in.take() {
                        old.abort();
                    }
                    anthropic_sign_in = None;
                    signed_in_key = None;
                    match kind {
                        SignInKind::OpenRouter => {
                            tracing::info!("OpenRouter sign-in started");
                            let ui_tx = ui_tx.clone();
                            sign_in = Some(tokio::spawn(async move {
                                let started = match OpenRouterSignIn::new(OpenRouterConfig::default()) {
                                    Ok(flow) => flow.start().await,
                                    Err(err) => Err(err),
                                };
                                let pending = match started {
                                    Ok((url, pending)) => {
                                        let _ = ui_tx.send(UiEvent::SignInStarted(Ok(url)));
                                        pending
                                    }
                                    Err(err) => {
                                        let _ = ui_tx.send(UiEvent::SignInStarted(Err(sign_in_words(&err))));
                                        return;
                                    }
                                };
                                let result = match pending.finish().await {
                                    Ok(Credential::BearerToken { token, .. }) => Ok(token),
                                    Ok(_) => Err("OpenRouter answered with an unexpected credential.".to_string()),
                                    Err(err) => Err(sign_in_words(&err)),
                                };
                                let _ = ui_tx.send(UiEvent::SignedIn(result));
                            }));
                        }
                        SignInKind::Anthropic(mode) => {
                            tracing::info!("Anthropic sign-in started");
                            match AnthropicSignIn::new(AnthropicSignInConfig::default())
                                .and_then(|flow| flow.start(mode))
                            {
                                Ok((url, pending)) => {
                                    anthropic_sign_in = Some(pending);
                                    let _ = ui_tx.send(UiEvent::SignInStarted(Ok(url)));
                                }
                                Err(err) => {
                                    let _ = ui_tx.send(UiEvent::SignInStarted(Err(sign_in_words(&err))));
                                }
                            }
                        }
                    }
                }
                Effect::FinishSignIn(code) => match anthropic_sign_in.take() {
                    Some(pending) => {
                        if let Some(old) = sign_in.take() {
                            old.abort();
                        }
                        let ui_tx = ui_tx.clone();
                        sign_in = Some(tokio::spawn(async move {
                            let result = pending.finish(code.expose()).await.map_err(|err| sign_in_words(&err));
                            let _ = ui_tx.send(UiEvent::AnthropicSignedIn(result));
                        }));
                    }
                    None => {
                        if let Some(setup) = tab.app.setup.as_mut() {
                            setup.failed("The sign-in expired; start it again.");
                        }
                    }
                },
                Effect::CancelSignIn => {
                    if let Some(task) = sign_in.take() {
                        task.abort();
                        tracing::info!("OpenRouter sign-in cancelled");
                    }
                    if anthropic_sign_in.take().is_some() {
                        tracing::info!("Anthropic sign-in cancelled");
                    }
                    signed_in_key = None;
                }
                Effect::SaveOpenRouter { model } => match (models.clone(), signed_in_key.clone()) {
                    (Some(found), Some(key)) => {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_openrouter(key, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                    _ => tab.app.account_saved(&Err("The sign-in expired; sign in again.".into())),
                },
                Effect::ChoosePlace(choice) => {
                    choose_place(tab, choice, settings.fake, worktrees.clone(), &mut places);
                }
                Effect::ListAccounts => {
                    if let Some(found) = models.clone() {
                        let (store, ui_tx, here) = (store.clone(), ui_tx.clone(), tab.app.root.clone());
                        tokio::spawn(async move {
                            let result = found.overview(&*store, &here).await;
                            let _ = ui_tx.send(UiEvent::AccountsListed(result));
                        });
                    }
                }
                Effect::SwitchAccount(account) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found
                                .brain_for(&account)
                                .await
                                .map(|brain| breacher_controller::Switch { account: account.clone(), brain })
                                .map_err(|why| format!("Couldn't switch to {account}: {why}"));
                            let _ = ui_tx.send(UiEvent::Switched(result));
                        });
                    }
                }
                Effect::DefaultAccount(account) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.make_default(&account).await.map(|()| {
                                format!(
                                    "New sessions start with {account} (unless this directory is pinned to another)."
                                )
                            });
                            let _ = ui_tx.send(UiEvent::AccountsChanged(result));
                        });
                    }
                }
                Effect::PinAccount(account) => {
                    if let Some(found) = models.clone() {
                        let (ui_tx, here) = (ui_tx.clone(), tab.app.root.clone());
                        tokio::spawn(async move {
                            let done = match &account {
                                Some(account) => {
                                    format!("Pinned {account} to this directory: sessions started here use it.")
                                }
                                None => "Unpinned this directory: sessions started here use the default.".to_string(),
                            };
                            let result = found.pin(&here, account).await.map(|()| done);
                            let _ = ui_tx.send(UiEvent::AccountsChanged(result));
                        });
                    }
                }
                Effect::RenameAccount { account, label } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found
                                .rename(&account, &label)
                                .await
                                .map(|info| format!("Renamed {account} to {}.", info.account));
                            let _ = ui_tx.send(UiEvent::AccountsChanged(result));
                        });
                    }
                }
                Effect::LoadProfile(account) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.profile_view(&account).await;
                            let _ = ui_tx.send(UiEvent::ProfileLoaded(result));
                        });
                    }
                }
                Effect::SaveProfile { account, profile } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_profile(&account, &profile).await.map(|()| account);
                            let _ = ui_tx.send(UiEvent::ProfileSaved(result));
                        });
                    }
                }
                Effect::ListAccountModels(account) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.list_account_models(&account).await;
                            let _ = ui_tx.send(UiEvent::AccountModelsListed { account, result });
                        });
                    }
                }
                Effect::SaveAccountModel { account, model } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_account_model(&account, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountModelSaved(result));
                        });
                    }
                }
                Effect::RemoveAccount(account) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.remove(&account).await;
                            let _ = ui_tx.send(UiEvent::AccountsChanged(result));
                        });
                    }
                }
                Effect::ListSessions => {
                    let (store, ui_tx) = (store.clone(), ui_tx.clone());
                    tokio::spawn(async move {
                        let result = store.list_sessions().await.map_err(|err| err.to_string());
                        let _ = ui_tx.send(UiEvent::SessionsListed(result));
                    });
                }
                Effect::ListEngagements => {
                    let (store, ui_tx) = (store.clone(), ui_tx.clone());
                    tokio::spawn(async move {
                        let result = store.list_engagements().await.map_err(|err| err.to_string());
                        let _ = ui_tx.send(UiEvent::EngagementsListed(result));
                    });
                }
                Effect::ListIntercepted => {
                    // Read from the same sandbox the session runs in, so captured traffic shows.
                    if let Some(sandbox) = tab.workplace.as_ref().map(|place| place.sandbox.clone()) {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = sandbox.intercepted().await.map_err(|err| err.to_string());
                            let _ = ui_tx.send(UiEvent::Intercepted(result));
                        });
                    }
                }
                Effect::ListEvidence(engagement) => {
                    let (store, ui_tx) = (store.clone(), ui_tx.clone());
                    tokio::spawn(async move {
                        let result = store.load_evidence(&engagement).await.map_err(|err| err.to_string());
                        let _ = ui_tx.send(UiEvent::EvidenceListed(result));
                    });
                }
                Effect::SubmitFlag(engagement) => {
                    let (store, ui_tx) = (store.clone(), ui_tx.clone());
                    tokio::spawn(async move {
                        let result = submit_flag(store.as_ref(), &engagement).await;
                        let _ = ui_tx.send(UiEvent::FlagSubmitted(result));
                    });
                }
                Effect::CapturePoc(engagement) => match tab.workplace.as_ref().map(|place| place.sandbox.clone()) {
                    Some(sandbox) => {
                        let (store, ui_tx, scrubber) = (store.clone(), ui_tx.clone(), tab.app.scrubber.clone());
                        tokio::spawn(async move {
                            let result = capture_poc(&sandbox, store.as_ref(), scrubber, engagement).await;
                            let _ = ui_tx.send(UiEvent::PocCaptured(result));
                        });
                    }
                    None => produced_now(&mut tab.app, UiEvent::PocCaptured(Err("choose where to work first".into()))),
                },
                Effect::WriteReport(engagement) => {
                    let (store, ui_tx, scrubber) = (store.clone(), ui_tx.clone(), tab.app.scrubber.clone());
                    tokio::spawn(async move {
                        let result = write_report(store.as_ref(), scrubber, &engagement).await;
                        let _ = ui_tx.send(UiEvent::ReportWritten(result));
                    });
                }
                Effect::AddNote { engagement, text } => {
                    let (store, ui_tx, scrubber) = (store.clone(), ui_tx.clone(), tab.app.scrubber.clone());
                    tokio::spawn(async move {
                        let result = add_note(store.as_ref(), scrubber, engagement, &text).await;
                        let _ = ui_tx.send(UiEvent::NoteAdded(result));
                    });
                }
                Effect::CreateEngagement(draft) => {
                    engage(tab, Engage::New(draft), models.as_deref(), &store, &config, &mut endings).await;
                }
                Effect::OpenEngagement(engagement) => {
                    engage(tab, Engage::Stored(engagement), models.as_deref(), &store, &config, &mut endings).await;
                }
                Effect::SearchSessions(query) => {
                    let (store, ui_tx) = (store.clone(), ui_tx.clone());
                    // Each letter typed asks again: a search that hasn't started yet is skipped.
                    if let Some(old) = tab.search.take() {
                        old.abort();
                    }
                    tab.search = Some(tokio::spawn(async move {
                        let result = store.search(&query).await.map_err(|err| err.to_string());
                        let _ = ui_tx.send(UiEvent::SessionsFound { query, result });
                    }));
                }
                Effect::LoadReplay(id) => {
                    // Read-only: the stored session is loaded, never resumed or changed.
                    let (store, ui_tx) = (store.clone(), ui_tx.clone());
                    tokio::spawn(async move {
                        let result = store.load_session(&id).await.map_err(|err| err.to_string());
                        let _ = ui_tx.send(UiEvent::Replayed(result));
                    });
                }
                Effect::Export(id) => {
                    let (store, ui_tx) = (store.clone(), ui_tx.clone());
                    tokio::spawn(async move {
                        let result = match store.load_session(&id).await {
                            Err(err) => Err(err.to_string()),
                            Ok(record) => match paths::exports_dir() {
                                None => Err("no data directory to write the export in".to_string()),
                                Some(dir) => {
                                    let id = record.info.id.to_string();
                                    let usage = crate::audit::usage(store.as_ref(), &record).await;
                                    tokio::task::spawn_blocking(move || {
                                        let now = std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| breacher_contracts::Timestamp(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
                                            .unwrap_or(breacher_contracts::Timestamp(0));
                                        crate::audit::write(&dir, &record, usage.as_deref(), now).map(|written| {
                                            format!(
                                                "Exported session {id} ({} audit records, hash-chained) to {} · {} · {}. \
                                                 The chain's head is {}: keep it apart from the files to show a later edit.",
                                                written.records,
                                                written.jsonl.display(),
                                                written.markdown.display(),
                                                written.html.display(),
                                                written.head
                                            )
                                        })
                                    })
                                    .await
                                    .unwrap_or_else(|err| Err(format!("writing the export failed: {err}")))
                                }
                            },
                        };
                        let _ = ui_tx.send(UiEvent::Exported(result));
                    });
                }
                Effect::Resume(id) => resume(tab, id, models.as_deref(), &store, &config, &mut endings).await,
                Effect::SetNetwork(policy) => match &tab.workplace {
                    Some(place) => {
                        let (sandbox, ui_tx) = (place.sandbox.clone(), ui_tx.clone());
                        tokio::spawn(async move {
                            let result =
                                sandbox.set_network(policy.clone()).await.map(|()| policy).map_err(|e| e.to_string());
                            if result.is_err() {
                                // Part of it may hold all the same: the screen shows what the sandbox applies.
                                let capabilities = sandbox.capabilities();
                                let _ = ui_tx.send(UiEvent::Controller(breacher_contracts::Event::SandboxStatus {
                                    capabilities,
                                }));
                            }
                            let _ = ui_tx.send(UiEvent::NetworkSet(result));
                        });
                    }
                    None => produced_now(&mut tab.app, UiEvent::NetworkSet(Err("choose where to work first".into()))),
                },
                Effect::UndoDiff(checkpoint) => match &tab.workplace {
                    Some(place) => {
                        let (sandbox, ui_tx) = (place.sandbox.clone(), ui_tx.clone());
                        tokio::spawn(async move {
                            let result = sandbox.diff(&checkpoint, None).await.map_err(|err| err.to_string());
                            let _ = ui_tx.send(UiEvent::UndoDiff { checkpoint, result });
                        });
                    }
                    None => produced_now(
                        &mut tab.app,
                        UiEvent::UndoDiff { checkpoint, result: Err("choose where to work first".into()) },
                    ),
                },
                Effect::OpenTerminal(size) => match &tab.workplace {
                    Some(place) => {
                        if let Some(old) = tab.shell.take() {
                            old.task.abort();
                        }
                        tab.opened += 1;
                        let (ops, rx) = mpsc::unbounded_channel();
                        let task = tokio::spawn(run_terminal(
                            place.sandbox.clone(),
                            size,
                            tab.opened,
                            tab.term_tx.clone(),
                            rx,
                        ));
                        tab.shell = Some(TermLink { number: tab.opened, ops, task });
                    }
                    None => {
                        let _ = tab.app.terminal_opened(Err("choose where to work first".into()));
                    }
                },
                Effect::TerminalInput(bytes) => {
                    if let Some(link) = &tab.shell {
                        let _ = link.ops.send(TermOp::Write(bytes));
                    }
                }
                Effect::ReadPolicy => {
                    if let Some(place) = &tab.workplace {
                        read_policy(place, &tab.workspace, &ui_tx);
                    }
                }
                Effect::ConfirmChecks => {
                    if let Some((checks, false)) = &tab.app.checks {
                        let result = crate::checks::Confirmed::user().add(&tab.workspace.root, checks);
                        let more = tab.app.checks_confirmed(result).into_iter().map(|effect| (id, effect));
                        effects.extend(more);
                    }
                }
                Effect::AcceptPolicy { pending, remount } => {
                    if let Some(place) = &tab.workplace {
                        place.set_policy(pending.policy.clone());
                        if let Some(running) = &tab.session {
                            let _ = running.commands.send(Command::Policy(Box::new(pending.policy.clone()))).await;
                        }
                        let protect: Vec<String> = pending.policy.protect.iter().map(|r| r.pattern.clone()).collect();
                        if remount {
                            let (sandbox, ui_tx) = (place.sandbox.clone(), ui_tx.clone());
                            let restarted = place.place.sandboxed() && !place.is_fake();
                            tokio::spawn(async move {
                                let result = sandbox.protect(protect).await.map_err(|err| err.to_string());
                                let _ = ui_tx.send(UiEvent::Protected { result, restarted });
                            });
                        } else {
                            let holds = tab.app.policy_holds();
                            tab.app.note(format!("The new policy {holds}."));
                        }
                        // Its checks may differ: found again, and confirmed again if so.
                        read_policy(place, &tab.workspace, &ui_tx);
                    }
                }
                Effect::Index(source) => {
                    if let Some(running) = &tab.session {
                        let _ = running.commands.send(Command::Index(source)).await;
                    }
                }
                Effect::ListWorktrees => {
                    let (ui_tx, trees, checks) = (ui_tx.clone(), worktrees.clone(), checks.clone());
                    tokio::spawn(async move {
                        let result = tokio::task::spawn_blocking(move || match trees {
                            Some(trees) => Ok(trees
                                .list()
                                .into_iter()
                                .map(|worktree| {
                                    let stat = trees.stat(&worktree);
                                    let checks = checks.get(&worktree.path).cloned();
                                    crate::worktree_view::WorktreeRow { worktree, stat, checks }
                                })
                                .collect()),
                            None => Err("worktrees need a git repository and a data directory".to_string()),
                        })
                        .await
                        .unwrap_or_else(|_| Err("listing the worktrees failed".to_string()));
                        let _ = ui_tx.send(UiEvent::WorktreesListed(result));
                    });
                }
                Effect::WorktreeDiff(worktree) => {
                    let (ui_tx, trees) = (ui_tx.clone(), worktrees.clone());
                    tokio::spawn(async move {
                        let path = worktree.path.clone();
                        let result = tokio::task::spawn_blocking(move || match trees {
                            Some(trees) => Ok(trees.diff(&worktree)),
                            None => Err("no repository to read a diff from".to_string()),
                        })
                        .await
                        .unwrap_or_else(|_| Err("reading the diff failed".to_string()));
                        let _ = ui_tx.send(UiEvent::WorktreeDiff { path, result });
                    });
                }
                Effect::MergeWorktree(worktree) => {
                    worktree_action(worktree, false, worktrees.clone(), ui_tx.clone());
                }
                Effect::RemoveWorktree(worktree) => {
                    worktree_action(worktree, true, worktrees.clone(), ui_tx.clone());
                }
                Effect::RunHostInstall { ghidra } => match crate::tools_view::setup_script() {
                    Some(script) => {
                        // Suspends the TUI, runs setup.sh with sudo on the host, then returns.
                        let outcome = frontend.run_host_install(&script, ghidra);
                        tab.app.tools.note = Some(match &outcome {
                            Ok(true) => "Installed. The tools below are re-checked.".to_string(),
                            Ok(false) => "The installer exited with an error (see your terminal). The tools below are \
                                 re-checked."
                                .to_string(),
                            Err(why) => why.clone(),
                        });
                        // Re-detect so the checklist reflects what is now installed.
                        tab.app.tools.refresh();
                    }
                    None => {
                        tab.app.tools.note = Some(
                            "Couldn't find packaging/toolkit/setup.sh. Run Breacher from the Breacher repository, \
                             or run it yourself: sudo bash packaging/toolkit/setup.sh."
                                .into(),
                        );
                    }
                },
            }
        }
        if quit {
            // In the service, quitting the TUI only leaves it: the sessions go on, and the
            // next client re-attaches (Stage 13, D-151).
            if frontend.detach() {
                continue;
            }
            break Ok(());
        }
    };

    // The terminal ends with Breacher.
    for tab in tabs.iter_mut() {
        if let Some(link) = tab.shell.take() {
            link.task.abort();
            let _ = link.task.await;
        }
        // Stops showing events from every sink made so far.
        tab.link.generation.advance();
    }
    let mut stopping = Vec::new();
    for tab in tabs.iter_mut() {
        if let Some(session) = tab.session.take() {
            let Session { commands, task, personal, sources, .. } = session;
            let entry = write_back_entry(&tab.app, &tab.workspace);
            endings.tasks.spawn(async move { leave(entry, &personal, &sources).await });
            stopping.push(async move {
                let ends = async {
                    let _ = commands.send(Command::Shutdown).await;
                    let _ = task.await;
                };
                // One that is late goes on behind the write-back.
                if tokio::time::timeout(SHUTDOWN_GRACE, ends).await.is_err() {
                    tracing::warn!("a controller did not end its session in time");
                }
            });
        }
    }
    futures::future::join_all(stopping).await;
    // Log what the controllers said while shutting down (session ended).
    while let Ok((_, event)) = ui_rx.try_recv() {
        if let UiEvent::Controller(event) = event {
            logging::event(&event);
        }
    }
    frontend.restore();
    let settled = settle_up(endings, places, models.as_deref());
    if cfg!(windows) && frontend.ended_by_os() {
        let _ = tokio::time::timeout(CONSOLE_GONE_GRACE, settled).await;
    } else {
        settled.await;
    }
    for copy in tabs.tabs.iter().filter_map(|tab| tab.workplace.as_ref().and_then(|place| place.copy.as_ref())) {
        use io::Write as _;
        // Not `println`, which panics when the terminal is gone.
        let _ =
            writeln!(io::stdout(), "breacher: the copy the agent worked on is at {} (kept for 3 days)", copy.display());
    }
    match &result {
        Ok(()) => tracing::info!("breacher quit"),
        Err(err) => tracing::error!(%err, "terminal error"),
    }
    result
}

/// What quitting still waits for, all at once and each for a limited time: the write-backs, the
/// sessions closed or replaced earlier that are still ending, the places no tab will work in, and a
/// sign-in being renewed.
async fn settle_up(mut endings: Endings, mut places: Places, models: Option<&Models>) {
    let taken_back = async {
        let all = async {
            while let Some(done) = places.join_next().await {
                if let Ok((_, prepared)) = done {
                    discard(prepared).await;
                }
            }
        };
        if tokio::time::timeout(SHUTDOWN_GRACE + WRITE_BACK_GRACE, all).await.is_err() {
            tracing::warn!("a place was still being set up when Breacher quit: what was made of it stays");
        }
    };
    let ended = async {
        let all = async { while endings.tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(SHUTDOWN_GRACE + WRITE_BACK_GRACE, all).await.is_err() {
            tracing::warn!("a closed session did not end in time");
        }
    };
    let renewals = async {
        if let Some(models) = models {
            if !models.credentials.finish_renewals(RENEWAL_GRACE).await {
                tracing::warn!("a sign-in was still being renewed when Breacher quit");
            }
        }
    };
    tokio::join!(ended, taken_back, renewals);
}

/// Whether a key only put text in the message box (`before` bytes long until then) or the shell.
/// Its redraw can wait for the keys right behind it; one that answers or chooses something is
/// always drawn, and so is what the next key answers (D-164).
fn typed_text(before: usize, app: &App, effects: &[Effect]) -> bool {
    match effects {
        [] => app.input.len() > before,
        [Effect::TerminalInput(_)] => true,
        _ => false,
    }
}

/// Applies what a tab's terminal said; returns what its app asks for in turn.
fn terminal_message(tabs: &mut Tabs, id: TabId, message: TermMsg) -> Vec<(TabId, Effect)> {
    let Some(tab) = tabs.find(id) else { return Vec::new() };
    let current = tab.shell.as_ref().map(|link| link.number);
    let effects = match message {
        TermMsg::Opened(number, result) if Some(number) == current => {
            if result.is_err() {
                tab.shell = None;
            }
            tab.app.terminal_opened(result)
        }
        TermMsg::Output(number, bytes) if Some(number) == current => tab.app.terminal_output(&bytes),
        TermMsg::Closed(number, reason) if Some(number) == current => {
            tab.shell = None;
            tab.app.terminal_closed(reason)
        }
        _ => Vec::new(),
    };
    effects.into_iter().map(|effect| (id, effect)).collect()
}

/// The project's checks for `workplace` (from the policy in force, or detected where the agent
/// works), and whether the user confirmed them for this launch directory (D-085).
pub(crate) fn find_checks(workplace: &Workplace, workspace: &WorkspaceInfo) -> (Option<crate::checks::Checks>, bool) {
    let found = crate::checks::find(&workplace.policy(), workplace.policy_root(workspace).as_deref());
    let confirmed = found.as_ref().is_some_and(|checks| crate::checks::Confirmed::user().has(&workspace.root, checks));
    (found, confirmed)
}

/// Reads the policy files and finds the checks again, on a blocking thread: after a turn, when
/// the view opens, after a change is accepted.
fn read_policy(workplace: &Workplace, workspace: &WorkspaceInfo, ui_tx: &mpsc::UnboundedSender<UiEvent>) {
    let (place, workspace, ui_tx) = (workplace.clone(), workspace.clone(), ui_tx.clone());
    tokio::task::spawn_blocking(move || {
        let root = place.policy_root(&workspace);
        let sources = policy::Sources::read(root.as_deref(), policy::user_file().as_deref());
        let checks = find_checks(&place, &workspace);
        let _ = ui_tx.send(UiEvent::PolicyRead { sources, checks });
    });
}

/// Merges or removes a worktree on a blocking thread, then tells the tab.
fn worktree_action(
    worktree: crate::worktree::Worktree,
    remove: bool,
    trees: Option<crate::worktree::Worktrees>,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
) {
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || match trees {
            Some(trees) if remove => trees.remove(&worktree),
            Some(trees) => trees.merge(&worktree),
            None => Err("no repository".to_string()),
        })
        .await
        .unwrap_or_else(|_| Err("the worktree action failed".to_string()));
        let _ = ui_tx.send(UiEvent::WorktreeChanged(result));
    });
}

/// Forwards the sandbox's events (network requests) to the UI loop for as long as it runs.
fn watch_sandbox(place: &Workplace, ui_tx: &mpsc::UnboundedSender<UiEvent>) {
    let mut events = place.sandbox.subscribe();
    let ui_tx = ui_tx.clone();
    tokio::spawn(async move {
        while let Some(event) = events.next().await {
            if ui_tx.send(UiEvent::Sandbox(event)).is_err() {
                return;
            }
        }
    });
}

/// Applies an event at once, outside the event branch (its effects are only notes here).
fn produced_now(app: &mut App, event: UiEvent) {
    let _ = receive(app, event);
}

/// Applies an event from the controller side; returns what it asks for in turn.
/// The tabs other than `except` whose session thinks with `account`, from each tab's id and the
/// account its session uses (none before a session starts).
fn others_on<'a>(
    tabs: impl Iterator<Item = (TabId, Option<&'a AccountRef>)>,
    except: TabId,
    account: &AccountRef,
) -> Vec<TabId> {
    tabs.filter(|(id, used)| *id != except && *used == Some(account)).map(|(id, _)| id).collect()
}

fn receive(app: &mut App, event: UiEvent) -> Vec<Effect> {
    match event {
        UiEvent::Controller(event) => {
            logging::event(&event);
            // A turn may have changed a policy file: read them again (#5).
            let read = matches!(event, breacher_contracts::Event::TurnDone { .. });
            app.apply(event);
            if read {
                return vec![Effect::ReadPolicy];
            }
        }
        UiEvent::Approval(prompt) => app.ask(prompt),
        UiEvent::PlanApproval(prompt) => app.ask_plan(prompt),
        UiEvent::AutoApproved(id) => app.auto_approved(&id),
        UiEvent::AccountSaved(result) => app.account_saved(&result),
        // Handled in the loop, which owns the session.
        UiEvent::VaultOpened(_) => {}
        UiEvent::ModelsListed(result) => app.models_listed(result),
        UiEvent::AccountsListed(result) => app.accounts_listed(result),
        UiEvent::AccountModelsListed { account, result } => app.account_models_listed(&account, result),
        UiEvent::AccountModelSaved(result) => {
            if let Some(saved) = result.as_ref().ok().filter(|saved| saved.profile_reset) {
                app.note(format!(
                    "The model profile of {} was set up for the model it had: it starts again from what suits {} \
                     (/connect, e shows and changes it).",
                    saved.account, saved.model
                ));
            }
            return app.account_model_saved(result.map(|saved| (saved.account, saved.model)));
        }
        UiEvent::ProfileLoaded(result) => app.profile_loaded(result),
        UiEvent::ProfileSaved(result) => return app.profile_saved(result),
        UiEvent::AccountsChanged(result) => return app.accounts_changed(result),
        UiEvent::Switched(result) => return app.switched(result.map(|switch| switch.account)),
        UiEvent::SessionsListed(result) => app.sessions_listed(result),
        UiEvent::EngagementsListed(result) => app.engagements_listed(result),
        UiEvent::Intercepted(result) => app.intercepted(result),
        UiEvent::EvidenceListed(result) => app.evidence_listed(result),
        UiEvent::FlagSubmitted(result) => app.flag_submitted(result),
        UiEvent::PocCaptured(result) => app.poc_captured(result),
        UiEvent::ReportWritten(result) => app.report_written(result),
        UiEvent::NoteAdded(result) => app.note_added(result),
        UiEvent::SessionsFound { query, result } => app.sessions_found(&query, result),
        UiEvent::Replayed(result) => app.replayed(result),
        UiEvent::Exported(result) => app.exported(result),
        UiEvent::NetworkSet(result) => return app.network_set(result),
        UiEvent::Sandbox(event) => app.sandbox_event(event),
        UiEvent::UndoDiff { checkpoint, result } => app.undo_diff(&checkpoint, result),
        UiEvent::PolicyRead { sources, checks: (found, confirmed) } => {
            app.policy_read(sources);
            return app.checks_found(found, confirmed);
        }
        UiEvent::Protected { result, restarted } => app.protected(result, restarted),
        UiEvent::WorktreesListed(result) => app.worktrees_listed(result),
        UiEvent::WorktreeDiff { path, result } => app.worktree_diff(&path, result),
        UiEvent::WorktreeChanged(result) => return app.worktree_changed(result),
        // Handled in the loop, which holds the sign-in state.
        UiEvent::SignInStarted(_) | UiEvent::SignedIn(_) | UiEvent::AnthropicSignedIn(_) => {}
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use breacher_brain::Replay;
    use breacher_contracts::{Credential, Credentials, Secret};

    use super::*;

    #[test]
    fn a_new_model_reaches_the_other_tabs_on_that_account_only() {
        let claude = AccountRef::new("anthropic", "default");
        let other = AccountRef::new("openai", "default");
        let tabs = [(1, Some(&claude)), (2, Some(&claude)), (3, Some(&other)), (4, None)];
        assert_eq!(others_on(tabs.into_iter(), 1, &claude), vec![2], "not the tab that changed it, nor the others");
    }

    /// Tabs, made the way the loop makes them (forwarders and all).
    async fn three_tabs() -> Tabs {
        let workspace = workspace();
        let commands = crate::commands::Commands::default();
        let blocked = Vec::new();
        let (ui, _ui_rx) = mpsc::unbounded_channel();
        let (term, _term_rx) = mpsc::channel(4);
        let make = |id, ui: &_, term: &_| {
            new_tab(
                id,
                false,
                &workspace,
                &commands,
                &blocked,
                crate::notify::Channels::Off,
                ApprovalMode::Auto,
                ui,
                term,
            )
        };
        let mut tabs = Tabs::new(make(1, &ui, &term));
        for id in [2, 3] {
            tabs.add(make(id, &ui, &term));
        }
        tabs
    }

    #[tokio::test]
    async fn tabs_switch_wrap_and_close_to_a_neighbour() {
        let mut tabs = three_tabs().await;
        assert_eq!((tabs.len(), tabs.active_id()), (3, 3), "a new tab is active");
        tabs.switch(0);
        assert_eq!(tabs.active_id(), 1);
        tabs.previous();
        assert_eq!(tabs.active_id(), 3, "previous wraps to the last");
        tabs.next();
        assert_eq!(tabs.active_id(), 1, "next wraps to the first");
        tabs.switch(9);
        assert_eq!(tabs.active_id(), 1, "a tab that isn't there changes nothing");
        // Closing the active tab leaves its neighbour active.
        tabs.switch(1);
        let closed = tabs.close_active().expect("closed");
        assert_eq!(closed.id, 2);
        assert_eq!((tabs.len(), tabs.active_id()), (2, 3));
        assert!(tabs.find(2).is_none(), "the closed tab is gone");
        assert!(tabs.find(3).is_some());
        // The last tab is never closed here: the loop quits instead.
        let _ = tabs.close_active();
        assert!(tabs.close_active().is_none());
        assert_eq!(tabs.len(), 1);
    }

    #[test]
    fn tab_keys_are_ctrl_numbers_pages_and_g_and_w() {
        let ctrl = |code| KeyEvent::new(code, KeyModifiers::CONTROL);
        assert_eq!(tab_key(ctrl(KeyCode::Char('1'))), Some(TabKey::Switch(0)));
        assert_eq!(tab_key(ctrl(KeyCode::Char('9'))), Some(TabKey::Switch(8)));
        assert_eq!(tab_key(ctrl(KeyCode::PageUp)), Some(TabKey::Previous));
        assert_eq!(tab_key(ctrl(KeyCode::PageDown)), Some(TabKey::Next));
        assert_eq!(tab_key(ctrl(KeyCode::Char('g'))), Some(TabKey::New));
        assert_eq!(tab_key(ctrl(KeyCode::Char('w'))), Some(TabKey::Close));
        // Without ctrl (or for another key) it is the app's.
        assert_eq!(tab_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE)), None);
        assert_eq!(tab_key(ctrl(KeyCode::Char('x'))), None);
        // Letting go of the key before ctrl doesn't open a second tab.
        let release = KeyEvent::new_with_kind(KeyCode::Char('g'), KeyModifiers::CONTROL, KeyEventKind::Release);
        assert_eq!(tab_key(release), None);
    }

    #[test]
    fn the_demo_and_continue_never_silently_join_a_running_service() {
        let launched = |args: &[&str], running| {
            let parsed = crate::settings::parse(args.iter().map(ToString::to_string), &|_| None);
            let Ok(crate::settings::Parsed::Run(settings)) = parsed else { panic!("{args:?}") };
            launch(&settings, running)
        };
        assert_eq!(launched(&[], false), Launch::Here);
        assert_eq!(launched(&["--continue"], false), Launch::Here);
        assert_eq!(launched(&[], true), Launch::Attach(None));
        assert_eq!(launched(&["--attach"], false), Launch::Attach(None));
        assert_eq!(launched(&["--attach", "--fake"], false), Launch::Attach(None), "it starts with the option");
        assert_eq!(launched(&["--fake"], true), Launch::Here, "the demo stays a demo");
        assert!(matches!(launched(&["--attach", "--fake"], true), Launch::Refuse(_)));
        assert!(matches!(launched(&["--continue"], true), Launch::Attach(Some(note)) if note.contains("ctrl-s")));
    }

    /// Only typed text may be drawn late: never a key that answers a prompt, nor one that sends.
    #[test]
    fn only_text_in_the_message_box_waits_for_its_redraw() {
        let mut app = App::new(false);
        let press = |app: &mut App, code| {
            let before = app.input.len();
            let effects = app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
            typed_text(before, app, &effects)
        };
        assert!(press(&mut app, KeyCode::Char('h')));
        assert!(!press(&mut app, KeyCode::Backspace));
        assert!(press(&mut app, KeyCode::Char('i')));
        assert!(!press(&mut app, KeyCode::Enter), "it sends");
        let request = breacher_contracts::ActionRequest {
            id: ActionId::new("a1"),
            action: breacher_contracts::Action::Sandbox {
                action: breacher_contracts::SandboxAction::ReadFile { path: "a.txt".into() },
            },
            reason: None,
        };
        // A `y` right behind text is still text; this one answers.
        let mut app = App::new(false);
        let (prompt, mut answer) = crate::ports::PendingApproval::for_test(request, "");
        app.ask(prompt);
        assert!(!press(&mut app, KeyCode::Char('y')), "it answers");
        assert!(answer.try_recv().is_ok());
    }

    /// Every report `take_terminal` turns on is turned off, on a panic too.
    #[test]
    fn giving_the_terminal_back_stops_its_reports() {
        let mut out = Vec::new();
        stop_reports(&mut out);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("\x1b[?2004l") && out.contains("\x1b[?1004l"), "{out:?}");
        // On Windows the mouse is the console mode's, not a sequence.
        assert!(cfg!(windows) || out.contains("\x1b[?1003l"), "{out:?}");
    }

    /// A tab in the demo's place with a scripted session, and what its session says.
    async fn running_tab(store: &Arc<dyn Store>) -> (Tab, mpsc::UnboundedReceiver<(TabId, UiEvent)>) {
        let (ui, ui_rx) = mpsc::unbounded_channel();
        let (term, _) = mpsc::channel(4);
        let commands = crate::commands::Commands::default();
        let channels = crate::notify::Channels::Off;
        let mut tab = new_tab(1, false, &workspace(), &commands, &[], channels, ApprovalMode::Auto, &ui, &term);
        let place = Workplace::fake();
        tab.app.place = None;
        tab.session = Some(start(&mut tab.app, &tab.link, &place, store, None, Vec::new()).await);
        tab.workplace = Some(place);
        (tab, ui_rx)
    }

    async fn start(
        app: &mut App,
        link: &UiLink,
        place: &Workplace,
        store: &Arc<dyn Store>,
        resume: Option<SessionId>,
        after: Vec<Stopped>,
    ) -> Session {
        let config = crate::config::Config::default();
        let services = session_services(None, &workspace(), &config, app, &place.sandbox).await.expect("services");
        start_session(wiring::scripted(), workspace(), place, store.clone(), link, resume, services, after)
    }

    /// The next controller event `wanted` picks; panics when none comes.
    async fn heard<T>(
        ui: &mut mpsc::UnboundedReceiver<(TabId, UiEvent)>,
        mut wanted: impl FnMut(breacher_contracts::Event) -> Option<T>,
    ) -> T {
        let hear = async {
            loop {
                if let Some((_, UiEvent::Controller(event))) = ui.recv().await {
                    if let Some(found) = wanted(event) {
                        return found;
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), hear).await.expect("the event never came")
    }

    fn started(event: breacher_contracts::Event) -> Option<SessionId> {
        match event {
            breacher_contracts::Event::SessionStarted { session, .. } => Some(session),
            _ => None,
        }
    }

    fn empty_store() -> Arc<dyn Store> {
        Arc::new(breacher_db::memory::MemoryStore::default())
    }

    #[tokio::test]
    async fn a_resume_that_fails_keeps_the_session_that_runs() {
        let store = empty_store();
        let (mut tab, mut ui) = running_tab(&store).await;
        heard(&mut ui, started).await;
        tab.app.conversation.push(crate::app::Entry { speaker: Speaker::User, text: "still here".into() });
        let mut endings = Endings::default();
        let config = crate::config::Config::default();
        resume(&mut tab, SessionId::new("gone"), None, &store, &config, &mut endings).await;
        assert!(endings.tasks.is_empty(), "nothing was ended");
        assert!(tab.app.conversation.iter().any(|entry| entry.text == "still here"));
        assert!(tab.app.conversation.iter().any(|entry| entry.text.contains("can't be resumed")));
        tab.send(Command::UserMessage("hello".into())).await;
        heard(&mut ui, |event| matches!(event, breacher_contracts::Event::TurnStarted { .. }).then_some(())).await;
    }

    /// `--continue` with a session that can't be read: the tab still gets one that answers.
    #[tokio::test]
    async fn a_session_that_cant_be_read_gives_a_new_one() {
        let store = empty_store();
        let (mut tab, mut ui) = running_tab(&store).await;
        let place = tab.workplace.clone().unwrap();
        tab.link.generation.advance();
        let gone = Some(SessionId::new("gone"));
        tab.session = Some(start(&mut tab.app, &tab.link, &place, &store, gone, Vec::new()).await);
        let why = heard(&mut ui, |event| match event {
            breacher_contracts::Event::Error { message, .. } => Some(message),
            _ => None,
        })
        .await;
        assert!(why.contains("Starting a new one"), "{why}");
        tab.send(Command::UserMessage("hello".into())).await;
        heard(&mut ui, |event| matches!(event, breacher_contracts::Event::TurnStarted { .. }).then_some(())).await;
    }

    /// The jobs a replaced session stops are noted in it before a resume may read it.
    #[tokio::test]
    async fn a_session_starts_only_once_the_one_it_replaces_has_ended() {
        let store = empty_store();
        let (mut tab, mut ui) = running_tab(&store).await;
        let first = heard(&mut ui, started).await;
        let place = tab.workplace.clone().unwrap();
        let (ended, after) = watch::channel(());
        let _again = start(&mut tab.app, &tab.link, &place, &store, Some(first.clone()), vec![after]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Ok((_, event)) = ui.try_recv() {
            let UiEvent::Controller(event) = event else { continue };
            assert!(started(event).is_none(), "too early");
        }
        drop(ended);
        assert_eq!(heard(&mut ui, started).await, first);
    }

    #[tokio::test]
    async fn a_message_with_no_session_to_take_it_goes_back_into_the_box() {
        let (mut tab, _ui) = running_tab(&empty_store()).await;
        let session = tab.session.as_mut().unwrap();
        session.task.abort();
        while !session.task.is_finished() {
            tokio::task::yield_now().await;
        }
        let message = breacher_controller::UserMessage { text: "a long prompt".into(), ..Default::default() };
        tab.send(Command::UserMessage(message)).await;
        assert_eq!(tab.app.input, "a long prompt");
        assert!(tab.app.notice.as_ref().is_some_and(|notice| notice.contains("wasn't sent")));
        // The tab lets go of it, keeping what a resume starts with.
        let mut endings = Endings::default();
        tab.forget_ended(&mut endings);
        assert!(tab.session.is_none() && tab.waiting.is_some());
    }

    /// A session has one controller, and its account's key is asked for by name: what another tab
    /// uses can't be resumed, renamed or removed under it.
    #[tokio::test]
    async fn what_another_tab_uses_is_left_alone() {
        let store = empty_store();
        let (tab, mut ui) = running_tab(&store).await;
        let live = heard(&mut ui, started).await;
        let account = tab.session.as_ref().unwrap().account.clone();
        let mut tabs = three_tabs().await;
        tabs.tabs[0] = tab;
        tabs.tabs[0].app.session = Some(live.clone());
        let resume = Effect::Resume(live.clone());
        let effects = [
            resume.clone(),
            Effect::RemoveAccount(account.clone()),
            Effect::RenameAccount { account: account.clone(), label: "new".into() },
        ];
        for effect in &effects {
            assert!(tabs.refused(2, effect).is_some_and(|why| why.contains("tab 1") || why.contains("Tab 1")));
            assert_eq!(tabs.refused(1, effect), None, "its own screen says what applies there");
        }
        assert_eq!(tabs.refused(2, &Effect::Resume(SessionId::new("other"))), None);
        // A worktree a tab works in stays, asked for in that tab or in another.
        let path = std::env::temp_dir().join("breacher-a-tabs-worktree");
        let worktree = crate::worktree::Worktree { branch: "breacher/work-1".into(), path: path.clone() };
        let remove = Effect::RemoveWorktree(worktree);
        assert_eq!(tabs.refused(2, &remove), None);
        tabs.tabs[1].workspace.root = path;
        for id in [1, 2] {
            assert!(tabs.refused(id, &remove).is_some_and(|why| why.contains("Tab 2 works in breacher/work-1")));
        }
        assert_eq!(tabs.refused(2, &Effect::RemoveAccount(AccountRef::new("openai", "other"))), None);
        // Resumed in another tab, but the controller hasn't said so yet.
        let mut endings = Endings::default();
        let config = crate::config::Config::default();
        let (mut second, _ui) = running_tab(&store).await;
        second.id = 2;
        super::resume(&mut second, live, None, &store, &config, &mut endings).await;
        tabs.tabs[0].session = None;
        tabs.tabs[1] = second;
        assert!(tabs.refused(3, &resume).is_some_and(|why| why.contains("tab 2")));
    }

    /// A fresh repository with a commit (or none), and where its worktrees go; removed when dropped.
    struct Repo(std::path::PathBuf);

    impl Repo {
        fn new(name: &str, commit: bool) -> Self {
            let dir = std::env::temp_dir().join(format!("breacher-tui-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("repo")).unwrap();
            let git = |args: &[&str]| {
                let user = ["-c", "user.name=Breacher Test", "-c", "user.email=breacher@example.invalid"];
                let out =
                    std::process::Command::new("git").arg("-C").arg(dir.join("repo")).args(user).args(args).output();
                assert!(out.unwrap().status.success(), "git {args:?}");
            };
            git(&["init", "-q"]);
            if commit {
                git(&["commit", "-q", "--allow-empty", "-m", "first"]);
            }
            Self(dir)
        }

        fn trees(&self) -> crate::worktree::Worktrees {
            crate::worktree::Worktrees::at(self.0.join("repo"), self.0.join("worktrees"))
        }

        fn branches(&self) -> Vec<String> {
            self.trees().list().into_iter().map(|worktree| worktree.branch).collect()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fake_place() -> Ready {
        Ok((Workplace::fake(), (policy::Sources::default(), None)))
    }

    fn fixed<'a>(launch: &'a WorkspaceInfo, store: &'a Arc<dyn Store>, config: &'a crate::config::Config) -> Fixed<'a> {
        Fixed { launch, models: None, store, config }
    }

    fn said(tab: &Tab, text: &str) -> bool {
        tab.app.conversation.iter().any(|entry| entry.text.contains(text))
    }

    /// A sandbox that doesn't start leaves no branch and no checkout behind; one that does keeps its
    /// worktree, unless its tab is gone by then.
    #[tokio::test]
    async fn a_worktree_nobody_works_in_is_removed() {
        let repo = Repo::new("unused-worktree", true);
        let start = async |place, workspace: WorkspaceInfo| {
            assert_eq!((place, repo.branches().len()), (Place::SandboxHere, 1));
            assert!(workspace.root.ends_with("work-1"), "{workspace:?}");
            Err("the sandbox did not answer in time".to_string())
        };
        let failed = set_up(Place::Worktree, workspace(), Some(repo.trees()), start).await;
        assert_eq!(failed.ready.err().as_deref(), Some("the sandbox did not answer in time"));
        assert!(repo.branches().is_empty());

        let made = set_up(Place::Worktree, workspace(), Some(repo.trees()), async |_, _| fake_place()).await;
        assert_eq!(repo.branches(), ["breacher/work-1"]);
        let (mut tabs, mut endings) = (three_tabs().await, Endings::default());
        let (store, config, launch) = (empty_store(), crate::config::Config::default(), workspace());
        place_ready(&mut tabs, 9, made, &[], &fixed(&launch, &store, &config), &mut endings).await;
        settle_up(endings, Places::new(), None).await;
        assert!(repo.branches().is_empty());
    }

    /// With no commit there is nothing to branch from. The question comes back with why, and the
    /// place can be picked again: the user may commit meanwhile.
    #[tokio::test]
    async fn a_place_that_cant_be_set_up_asks_again_and_can_be_tried_again() {
        let repo = Repo::new("no-commit", false);
        let failed = set_up(Place::Worktree, workspace(), Some(repo.trees()), async |_, _| fake_place()).await;
        assert!(failed.ready.as_ref().err().is_some_and(|why| why.contains("a worktree can't be made")));
        let (mut tabs, mut endings) = (three_tabs().await, Endings::default());
        let (store, config, launch) = (empty_store(), crate::config::Config::default(), workspace());
        tabs.tabs[0].app.place = None;
        assert!(!place_ready(&mut tabs, 1, failed, &[], &fixed(&launch, &store, &config), &mut endings).await);
        let app = &mut tabs.tabs[0].app;
        let picker = app.place.as_ref().expect("asked again");
        assert!(picker.failure(3).is_some_and(|why| why.contains("a worktree can't be made")));
        let again = app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
        assert_eq!(again, [Effect::ChoosePlace(Place::Worktree)]);
    }

    /// While a place is set up the loop goes on: what is sent in its tab waits for the session, or
    /// comes back when there is none.
    #[tokio::test]
    async fn messages_sent_while_the_place_is_set_up_wait_for_the_session() {
        let store = empty_store();
        let (tab, mut ui) = running_tab(&store).await;
        let mut tabs = Tabs::new(tab);
        let (config, launch, mut endings) = (crate::config::Config::default(), workspace(), Endings::default());
        let mut places = Places::new();
        let say = |text: &str| Command::UserMessage(text.into());
        for works in [false, true] {
            let tab = tabs.active_mut();
            (tab.session, tab.workplace, tab.waiting) = (None, None, Some(wiring::scripted()));
            let task = places.spawn(std::future::pending());
            tab.preparing = Some((task.id(), Place::Sandbox));
            tab.send(say("one")).await;
            tab.send(say("two")).await;
            assert_eq!(tab.app.queued, ["one", "two"]);
            assert_eq!(tabs.preparing(task.id()), Some((1, Place::Sandbox)));
            let ready = if works { fake_place() } else { Err("the sandbox did not start".into()) };
            let done = Prepared { choice: Place::Sandbox, workspace: workspace(), ready };
            tabs.active_mut().app.input = "three".into();
            place_ready(&mut tabs, 1, done, &[], &fixed(&launch, &store, &config), &mut endings).await;
            let tab = tabs.active();
            assert!(tab.held.is_empty());
            if works {
                assert_eq!((tab.app.queued.len(), tab.app.input.as_str()), (2, "three"));
                heard(&mut ui, |event| matches!(event, breacher_contracts::Event::TurnStarted { .. }).then_some(()))
                    .await;
            } else {
                assert_eq!((tab.app.queued.len(), tab.app.input.as_str()), (0, "one\ntwo\nthree"));
                assert!(tab.app.place.is_some());
                tabs.active_mut().app.input.clear();
            }
        }
    }

    /// `--continue` means the directory Breacher was started in: a worktree just made has no session of
    /// its own. One another tab has open is left to it.
    #[tokio::test]
    async fn continue_finds_the_launch_directorys_session_from_a_new_worktree() {
        use breacher_contracts::{Message, NewSession, Role, Timestamp};
        let store = empty_store();
        let (launch, config) = (workspace(), crate::config::Config::default());
        let new = NewSession {
            workspace: launch.clone(),
            account: wiring::scripted().1,
            started_at: Timestamp(1),
            engagement: None,
        };
        let latest = store.create_session(new).await.unwrap().id;
        store.append_message(&latest, Message::text(Role::User, "fix the build", Timestamp(2))).await.unwrap();
        for open in [Vec::new(), vec![latest.clone()]] {
            let mut tabs = three_tabs().await;
            let tab = tabs.active_mut();
            tab.workplace = Some(Workplace::fake());
            tab.workspace.root = std::env::temp_dir().join("breacher-a-new-worktree");
            tab.continue_latest = true;
            let fixed = fixed(&launch, &store, &config);
            begin(tab, wiring::scripted(), &fixed, &open, &Endings::default()).await;
            assert!(tab.runs() && !said(tab, "no earlier session"));
            if open.is_empty() {
                assert_eq!(tab.app.session.as_ref(), Some(&latest));
            } else {
                assert!(tab.app.session.is_none() && said(tab, "open in another tab"));
            }
        }
    }

    /// `/engage` starts a session that belongs to the engagement, and resuming that session brings the
    /// engagement back. A session started otherwise belongs to none.
    #[tokio::test]
    async fn an_engagements_session_belongs_to_it_also_when_resumed() {
        let (store, config) = (empty_store(), crate::config::Config::default());
        let (mut tab, mut ui) = running_tab(&store).await;
        let started = |event| match event {
            breacher_contracts::Event::SessionStarted { session, .. } => Some(session),
            _ => None,
        };
        let plain = heard(&mut ui, started).await;
        let draft = Draft {
            kind: breacher_contracts::EngagementKind::Ctf { category: breacher_contracts::Category::Pwn },
            title: "baby".into(),
            targets: Vec::new(),
            scope: breacher_contracts::Scope::empty(),
            flag_format: None,
        };
        let mut endings = Endings::default();
        engage(&mut tab, Engage::New(Box::new(draft)), None, &store, &config, &mut endings).await;
        let engagement = store.list_engagements().await.unwrap().remove(0);
        assert_eq!((engagement.title.as_str(), &engagement.workspace), ("baby", &tab.workspace));
        let linked = heard(&mut ui, started).await;
        let of = async |id: &SessionId| store.load_session(id).await.unwrap().info.engagement;
        assert_eq!((of(&plain).await, of(&linked).await), (None, Some(engagement.id.clone())));
        assert_eq!(tab.app.engagement.as_ref(), Some(&engagement));
        assert!(said(&tab, "does not enforce them yet"));

        resume(&mut tab, plain, None, &store, &config, &mut endings).await;
        assert!(tab.app.engagement.is_none(), "the plain session's");
        resume(&mut tab, linked, None, &store, &config, &mut endings).await;
        assert_eq!(tab.app.engagement.as_ref(), Some(&engagement));

        // Gone on with: another session, the same engagement.
        engage(&mut tab, Engage::Stored(Box::new(engagement.clone())), None, &store, &config, &mut endings).await;
        let again = heard(&mut ui, started).await;
        assert_eq!(of(&again).await, Some(engagement.id));
        assert_eq!(store.list_engagements().await.unwrap().len(), 1);
    }

    /// With no model yet nothing is stored, and what was typed stays.
    #[tokio::test]
    async fn an_engagement_that_cannot_start_is_not_stored() {
        let (store, config) = (empty_store(), crate::config::Config::default());
        let mut tabs = three_tabs().await;
        let tab = tabs.active_mut();
        tab.app.engage = Some(crate::engage_view::EngageView::new(None));
        let draft = Draft {
            kind: breacher_contracts::EngagementKind::Bounty { classes: Vec::new() },
            title: "acme".into(),
            targets: Vec::new(),
            scope: breacher_contracts::Scope::empty(),
            flag_format: None,
        };
        engage(tab, Engage::New(Box::new(draft)), None, &store, &config, &mut Endings::default()).await;
        let why = tab.app.engage.as_ref().expect("still open").error.clone();
        assert!(why.as_deref().is_some_and(|why| why.contains("/connect")), "{why:?}");
        assert!(store.list_engagements().await.unwrap().is_empty());
    }

    /// Two agents may work in one directory, but neither tab's undo takes back the other's changes
    /// while it works.
    #[tokio::test]
    async fn an_undo_waits_for_the_other_tab_in_the_same_directory() {
        let undo = Effect::Send(Command::Undo { to: breacher_contracts::CheckpointId::new("c1"), seen: None });
        let mut tabs = three_tabs().await;
        for tab in tabs.iter_mut() {
            let mut place = Workplace::fake();
            place.place = Place::Here;
            tab.workplace = Some(place);
        }
        assert_eq!(tabs.beside(1).iter().map(|(number, _)| *number).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(tabs.refused(1, &undo), None, "nothing runs there");
        tabs.tabs[2].app.busy = true;
        assert!(tabs.refused(1, &undo).is_some_and(|why| why.contains("Tab 3")));
        tabs.tabs[2].app.busy = false;
        tabs.tabs[1].app.jobs.insert(breacher_contracts::JobId::new("j1"), true);
        assert!(tabs.refused(1, &undo).is_some_and(|why| why.contains("Tab 2")));
        // A copy, an empty sandbox or a worktree is a tab's own.
        tabs.tabs[1].workplace.as_mut().unwrap().place = Place::SandboxCopy;
        assert_eq!(tabs.refused(1, &undo), None);
        tabs.tabs[1].workplace.as_mut().unwrap().place = Place::SandboxHere;
        tabs.tabs[1].workspace.root = std::env::temp_dir().join("breacher-another-worktree");
        assert_eq!(tabs.refused(1, &undo), None);
    }

    /// The session of a tab just closed may still record its last result: a resume of it waits.
    #[tokio::test]
    async fn a_session_still_ending_is_waited_for() {
        let store = empty_store();
        let (mut tab, mut ui) = running_tab(&store).await;
        let id = heard(&mut ui, started).await;
        tab.app.session = Some(id.clone());
        // Held up, like a controller whose job doesn't stop.
        let (go, held) = oneshot::channel::<()>();
        let session = tab.session.as_mut().unwrap();
        let ending = std::mem::replace(&mut session.task, tokio::spawn(async {}));
        session.task = tokio::spawn(async move {
            let _ = held.await;
            let _ = ending.await;
        });
        let mut endings = Endings::default();
        Tabs::finish(tab, &mut endings);
        endings.tidy();
        assert_eq!((endings.of(Some(&id)).len(), endings.of(Some(&SessionId::new("other"))).len()), (1, 0));
        let mut stopped = endings.of(Some(&id)).remove(0);
        go.send(()).unwrap();
        while stopped.changed().await.is_ok() {}
        endings.tidy();
        assert!(endings.of(Some(&id)).is_empty());
    }

    /// Accounts and models can be changed in every tab, not only the first.
    #[test]
    fn a_profile_reset_with_the_model_is_said() {
        let account = AccountRef::new("local", "default");
        let mut app = App::new(false);
        for (profile_reset, notes) in [(false, 0), (true, 1)] {
            let saved = wiring::ModelSaved { account: account.clone(), model: "llama-3.3-8b".into(), profile_reset };
            receive(&mut app, UiEvent::AccountModelSaved(Ok(saved)));
            let said = app.conversation.iter().filter(|entry| entry.text.contains("model profile of local:default"));
            assert_eq!(said.count(), notes);
        }
    }

    #[tokio::test]
    async fn a_later_tab_can_change_the_model_too() {
        let found = crate::wiring::tests::replaying(&Replay::new());
        let account = AccountRef::new("openai", "work");
        found.credentials.add(account.clone(), Credential::ApiKey(Secret::new("sk-test-0000"))).await.unwrap();
        found.credentials.set_setting(&format!("model.{account}"), Some("gpt-5.4")).await.unwrap();
        let mut tabs = three_tabs().await;
        let tab = tabs.active_mut();
        start_with(&found, tab).await;
        assert_eq!(tab.waiting.as_ref().map(|(_, account)| account), Some(&account));
        tab.app.place = None;
        tab.app.account = Some(account);
        for command in ["/model", "/connect"] {
            tab.app.input = command.into();
            let effects = tab.app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(effects.iter().any(|effect| matches!(effect, Effect::ListAccounts)), "{command}: {effects:?}");
            tab.app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
    }

    /// A directory pinned to an account starts with it, whatever the default (D-105); a pin to
    /// an account that is gone is said, and the default is used.
    #[tokio::test]
    async fn the_pinned_account_starts_here_and_a_dead_pin_is_said() {
        let dir = std::env::temp_dir().join(format!("breacher-tui-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut found = crate::wiring::tests::replaying(&Replay::new());
        found.pins = Some(crate::pins::Pins::at(dir.join("pins.json")));
        let (home, work) = (AccountRef::new("openai", "home"), AccountRef::new("openai", "work"));
        for account in [&home, &work] {
            found.credentials.add(account.clone(), Credential::ApiKey(Secret::new("sk-test-0000"))).await.unwrap();
            found.credentials.set_setting(&format!("model.{account}"), Some("gpt-5.4")).await.unwrap();
        }
        found.make_default(&home).await.unwrap();
        let mut app = App::new(false);
        found.pin(&app.root, Some(work.clone())).await.unwrap();
        let (_, started) = choose_start(&found, &mut app).await.expect("a brain");
        assert_eq!(started, work, "the pin wins over the default");

        found.credentials.remove(&work).await.unwrap();
        let mut app = App::new(false);
        let (_, started) = choose_start(&found, &mut app).await.expect("a brain");
        assert_eq!(started, home);
        assert!(app.conversation.iter().any(|e| e.text.contains("which no longer exists")), "said, not skipped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A session started before any cloud session exists: the step that gets one teaches the
    /// session's scrubber its token, so a tool output holding the bare token is scrubbed
    /// (D-114). Through the app's own path: `save_cloud`, `session_scrubber`, the real wiring.
    #[tokio::test]
    async fn a_cloud_session_fetched_mid_session_is_scrubbed_from_what_reaches_the_brain() {
        use breacher_accounts::cloud::CloudSource;
        use breacher_contracts::{CloudSession, ProviderId};
        use futures::StreamExt;

        const TOKEN: &str = "ya29.a0AfB_gcloud-token-only-in-memory-9c2e";
        struct Gcloud;
        #[async_trait::async_trait]
        impl CloudSource for Gcloud {
            fn provider(&self) -> ProviderId {
                ProviderId::new("vertex")
            }
            async fn session(&self, _profile: &str) -> Result<CloudSession, String> {
                Ok(CloudSession::Bearer { token: Secret::new(TOKEN), expires_at: None })
            }
        }

        let replay = Replay::new();
        replay.push(200, "{}").push_fixture("gemini/fixtures/text.sse");
        let found = crate::wiring::tests::replaying_with_clouds(&replay, vec![Arc::new(Gcloud)]);
        let place = crate::cloud::CloudPlace::Vertex { project: "p".into(), location: "global".into() };
        found.save_cloud("prod", place, "gemini-3.8-flash").await.unwrap();
        let mut app = App::new(false);
        let sandbox: Arc<dyn Sandbox> = Arc::new(breacher_sandbox::fake::FakeSandbox::default());
        let scrubber =
            session_services(Some(&found), &workspace(), &crate::config::Config::default(), &mut app, &sandbox)
                .await
                .expect("a scrubber")
                .scrubber;
        // Another tab's session, started later, doesn't stop this one from learning.
        let mut other = App::new(false);
        let later =
            session_services(Some(&found), &workspace(), &crate::config::Config::default(), &mut other, &sandbox)
                .await
                .expect("a scrubber")
                .scrubber;
        let output = format!("ran it: {TOKEN}");
        assert!(scrubber.scrub(&output).text.contains(TOKEN), "no cloud session yet: nothing to know");

        let account = AccountRef::new("vertex", "default");
        let brain = found.brain_for(&account).await.unwrap();
        let context = breacher_contracts::Context {
            session: breacher_contracts::SessionId::new("s"),
            account,
            model: None,
            instructions: "x".into(),
            primer: breacher_contracts::Primer::default(),
            messages: vec![breacher_contracts::Message::text(
                breacher_contracts::Role::User,
                "hello",
                breacher_contracts::Timestamp(0),
            )],
            sandbox_actions: vec![],
            knowledge_tools: vec![],
            planning: false,
            subagents: true,
            limits: breacher_contracts::Limits::default(),
        };
        let _: Vec<_> = brain.think(context).await.unwrap().collect().await;
        for scrubber in [scrubber, later] {
            let scrubbed = scrubber.scrub(&output).text;
            assert!(!scrubbed.contains(TOKEN), "each session's scrubber learnt the token the step got: {scrubbed}");
        }
    }

    fn workspace() -> WorkspaceInfo {
        WorkspaceInfo { name: "w".into(), root: std::path::PathBuf::from("/nowhere") }
    }

    /// One entry per session, with the first request as its title, the last answer as the
    /// summary and the actions as a list; nothing is written for an empty session.
    #[test]
    fn a_session_leaves_a_note_with_its_summary_and_actions() {
        let mut app = App::new(false);
        assert_eq!(session_entry(&app, &workspace()), None, "no session, nothing to write");
        app.session = Some(SessionId::new("s1"));
        assert_eq!(session_entry(&app, &workspace()), None, "nothing said, nothing to write");
        app.conversation.push(crate::app::Entry { speaker: Speaker::User, text: "fix the parser\nplease".into() });
        app.conversation.push(crate::app::Entry { speaker: Speaker::Agent, text: "Fixed it.".into() });
        app.activity.push(crate::app::Activity {
            at: 2,
            request: breacher_contracts::ActionRequest {
                id: ActionId::new("a1"),
                action: breacher_contracts::Action::Sandbox {
                    action: breacher_contracts::SandboxAction::Exec {
                        command: "cargo test".into(),
                        cwd: None,
                        timeout_ms: None,
                        background: false,
                    },
                },
                reason: None,
            },
            state: ActivityState::Done,
            observation: None,
            auto_approved: false,
        });
        let entry = session_entry(&app, &workspace()).expect("a note");
        assert_eq!(entry.title, "fix the parser");
        assert_eq!(entry.tags, ["breacher", "session"]);
        assert!(entry.body.contains("Fixed it."), "{}", entry.body);
        assert!(entry.body.contains("exec: cargo test (done)"), "{}", entry.body);
        assert!(entry.body.contains("s1"), "{}", entry.body);
    }

    /// A source that counts what is written to it.
    struct Recorder {
        id: &'static str,
        status: SourceStatus,
        fails: bool,
        /// How long it takes to say how it is.
        slow: Duration,
        written: std::sync::Mutex<usize>,
    }

    impl Recorder {
        fn new(id: &'static str, status: SourceStatus, fails: bool) -> Arc<Self> {
            Self::slow(id, status, fails, Duration::ZERO)
        }

        fn slow(id: &'static str, status: SourceStatus, fails: bool, slow: Duration) -> Arc<Self> {
            Arc::new(Self { id, status, fails, slow, written: std::sync::Mutex::new(0) })
        }

        fn written(&self) -> usize {
            *self.written.lock().unwrap()
        }
    }

    #[async_trait::async_trait]
    impl Knowledge for Recorder {
        async fn sources(&self) -> Vec<breacher_contracts::SourceInfo> {
            tokio::time::sleep(self.slow).await;
            vec![breacher_contracts::SourceInfo {
                id: SourceId::new(self.id),
                name: self.id.into(),
                status: self.status.clone(),
            }]
        }
        async fn tools(&self) -> Vec<breacher_contracts::ToolSpec> {
            Vec::new()
        }
        async fn primer(
            &self,
            _workspace: &WorkspaceInfo,
        ) -> Result<breacher_contracts::Primer, breacher_contracts::KnowledgeError> {
            Ok(breacher_contracts::Primer::default())
        }
        async fn call(
            &self,
            _id: ActionId,
            source: &SourceId,
            _tool: &str,
            _args: serde_json::Value,
        ) -> Result<breacher_contracts::Observation, breacher_contracts::KnowledgeError> {
            Err(breacher_contracts::KnowledgeError::SourceUnavailable(source.clone()))
        }
        async fn record(
            &self,
            id: ActionId,
            _source: &SourceId,
            _entry: KnowledgeEntry,
        ) -> Result<breacher_contracts::Observation, breacher_contracts::KnowledgeError> {
            if self.fails {
                return Err(breacher_contracts::KnowledgeError::Other("no room".into()));
            }
            *self.written.lock().unwrap() += 1;
            Ok(breacher_contracts::Observation::new(id, breacher_contracts::Outcome::Recorded { location: None }))
        }
    }

    fn an_entry() -> Option<KnowledgeEntry> {
        let mut app = App::new(false);
        app.session = Some(SessionId::new("s2"));
        app.conversation.push(crate::app::Entry { speaker: Speaker::User, text: "hello".into() });
        write_back_entry(&app, &workspace())
    }

    /// Write-back goes to every source found, never to a missing one, and one source's failure
    /// doesn't stop the others.
    #[tokio::test]
    async fn write_back_reaches_every_source_found() {
        let ready = Recorder::new("ready", SourceStatus::Ready, false);
        let missing = Recorder::new("missing", SourceStatus::Missing, false);
        let broken = Recorder::new("broken", SourceStatus::Ready, true);
        let after = Recorder::new("after", SourceStatus::Ready, false);
        let recovered = Recorder::new("recovered", SourceStatus::Error("it failed earlier".into()), false);
        let personal: Vec<Arc<dyn Knowledge>> =
            vec![ready.clone(), missing.clone(), broken.clone(), after.clone(), recovered.clone()];
        let sources = Arc::new(breacher_knowledge::Sources::new(vec![]));
        sources.set_enabled(&SourceId::new("after"), false);
        leave(an_entry(), &personal, &sources).await;
        assert_eq!(ready.written(), 1);
        assert_eq!(missing.written(), 0, "missing sources are left alone");
        assert_eq!(broken.written(), 0, "a failing source writes nothing");
        assert_eq!(after.written(), 0, "a source turned off gets no write-back");
        assert_eq!(recovered.written(), 1, "one that failed earlier is tried again");
    }

    /// An MCP server still starting doesn't say how it is for a minute: quitting doesn't wait for
    /// that, and the sources after it are written.
    #[tokio::test]
    async fn a_source_that_doesnt_answer_holds_up_neither_the_others_nor_quitting() {
        let stuck = Recorder::slow("stuck", SourceStatus::Ready, false, Duration::from_secs(60));
        let ready = Recorder::new("ready", SourceStatus::Ready, false);
        let sources = breacher_knowledge::Sources::new(vec![]);
        let begun = std::time::Instant::now();
        leave(an_entry(), &[stuck.clone(), ready.clone()], &sources).await;
        assert!(begun.elapsed() < WRITE_BACK_GRACE + Duration::from_secs(5), "{:?}", begun.elapsed());
        assert_eq!((stuck.written(), ready.written()), (0, 1));
    }

    #[tokio::test]
    async fn quitting_waits_for_the_write_back_of_a_tab_just_closed() {
        let (mut tab, _ui) = running_tab(&empty_store()).await;
        let vault = Recorder::slow("vault", SourceStatus::Ready, false, Duration::from_millis(200));
        tab.session.as_mut().unwrap().personal = vec![vault.clone()];
        tab.app.session = Some(SessionId::new("s3"));
        tab.app.conversation.push(crate::app::Entry { speaker: Speaker::User, text: "hello".into() });
        let mut endings = Endings::default();
        Tabs::finish(tab, &mut endings);
        settle_up(endings, Places::new(), None).await;
        assert_eq!(vault.written(), 1);
    }

    #[tokio::test]
    async fn a_new_tab_follows_the_start_mode_and_its_controller_is_told_the_same() {
        let workspace = workspace();
        let commands = crate::commands::Commands::default();
        let (ui, _ui_rx) = mpsc::unbounded_channel();
        let (term, _term_rx) = mpsc::channel(4);
        for mode in [ApprovalMode::Auto, ApprovalMode::Ask, ApprovalMode::Plan] {
            let tab = new_tab(1, false, &workspace, &commands, &[], crate::notify::Channels::Off, mode, &ui, &term);
            assert_eq!(tab.app.mode, mode);
            assert_eq!(tab.app.auto.is_on(), mode == ApprovalMode::Auto);
            // The first thing the controller hears is the mode the screen shows.
            let (_commands, mut rx) = command_channel(tab.app.mode);
            assert!(matches!(rx.try_recv(), Ok(Command::Mode(told)) if told == tab.app.mode));
        }
    }

    #[tokio::test]
    async fn a_tab_started_in_auto_still_asks_before_reading_a_secrets_file() {
        use breacher_contracts::{Action, ActionId, ActionRequest, ApprovalPort, Asking, SandboxAction, Verdict};
        let workspace = workspace();
        let commands = crate::commands::Commands::default();
        let (ui, _ui_rx) = mpsc::unbounded_channel();
        let (term, _term_rx) = mpsc::channel(4);
        let tab =
            new_tab(1, false, &workspace, &commands, &[], crate::notify::Channels::Off, ApprovalMode::Auto, &ui, &term);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approvals = crate::ports::TuiApprovals::new(tx, tab.app.auto.clone());
        let read = ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox { action: SandboxAction::ReadFile { path: ".env".into() } },
            reason: None,
        };
        let asking =
            tokio::spawn(async move { approvals.ask(&read, "it usually holds secrets", Asking::Always).await });
        let Some(UiEvent::Approval(prompt)) = rx.recv().await else { panic!("Auto must still ask") };
        prompt.answer(Verdict::Deny("no".into()));
        assert_eq!(asking.await.unwrap(), Verdict::Deny("no".into()));
    }
}
