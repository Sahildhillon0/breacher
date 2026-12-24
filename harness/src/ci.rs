//! One unattended turn. No TUI, personal knowledge, setup, history or host sandbox.

mod output;
mod policy;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use breacher_contracts::{
    ApprovalMode, Content, Event, EventSink, Message, ProjectPolicy, Role, Secret, Store, WorkspaceInfo,
};
use breacher_controller::scrub::Scrubber;
use breacher_controller::{Command, Controller, ControllerConfig, NO_REPO_MAP};
use breacher_db::memory::MemoryStore;
use tokio::sync::mpsc;

use crate::place::Place;
use crate::providers::{Hosted, HostedFactory};
use crate::settings::Settings;
use crate::wiring;
use crate::workplace::{self, Workplace};

pub(crate) use policy::parse;

#[derive(Debug)]
pub(crate) struct Run {
    pub(crate) fake: bool,
    pub(crate) provider: Option<String>,
    task: Secret,
    events: Option<PathBuf>,
    output: PathBuf,
    edits: bool,
    budgets: String,
}

struct Task {
    text: String,
    workspace: WorkspaceInfo,
    policy: ProjectPolicy,
}

pub(crate) async fn run(args: &Run, settings: &Settings) -> ExitCode {
    let task = match args.prepare() {
        Ok(prepared) => prepared,
        Err(why) => {
            eprintln!("breacher run: {why}");
            return ExitCode::from(2);
        }
    };
    match args.session(settings, task, &Hosted::real).await {
        Ok(status) => status,
        Err(why) => {
            eprintln!("breacher run: {why}");
            ExitCode::FAILURE
        }
    }
}

/// The channel keeps filesystem I/O out of EventSink. Text and reasoning deltas aren't complete
/// enough to scrub; the controller sends the complete, stored message too.
struct Events(mpsc::UnboundedSender<Event>);

impl EventSink for Events {
    fn emit(&self, event: Event) {
        if !matches!(event, Event::TextDelta { .. } | Event::ReasoningDelta { .. }) && self.0.send(event).is_err() {
            tracing::error!("CI event receiver closed");
        }
    }
}

/// How the run ends once `event` came after `status`. A failure stays one, whatever stops the turn
/// after it.
fn status_after(status: ExitCode, event: &Event) -> ExitCode {
    match event {
        // The turn goes on without its map.
        Event::Error { message, .. } if message.starts_with(NO_REPO_MAP) => status,
        Event::Error { .. } => ExitCode::FAILURE,
        Event::Message { message: Message { role: Role::System, content: Content::Text { text }, .. }, .. }
            if text.starts_with("stopped: ") && status != ExitCode::FAILURE =>
        {
            ExitCode::from(3)
        }
        _ => status,
    }
}

impl Run {
    fn prepare(&self) -> Result<Task, String> {
        let root = std::env::current_dir().map_err(|e| e.to_string())?;
        let policy = self.policy(&root)?;
        let text = self.task_text()?;
        // The patch is the last thing made: find out now, not after the model was paid for.
        output::repo(&root).map_err(|why| format!("a Git workspace is needed for the patch: {why}"))?;
        Ok(Task { text, workspace: wiring::workspace(&root), policy })
    }

    /// What `--task` says: the text of the regular file it names, or else itself.
    fn task_text(&self) -> Result<String, String> {
        let path = Path::new(self.task.expose());
        let task = match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => std::fs::read_to_string(path).map_err(|_| "can't read task as UTF-8")?,
            Ok(_) => return Err("--task must be text or a regular file, not a link or directory".into()),
            Err(e)
                if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
                    // Windows has no file by such a name: a `?`, a quote or a line break is in it
                    // (ERROR_INVALID_NAME, ERROR_BAD_PATHNAME; their `ErrorKind` is newer than our Rust).
                    || cfg!(windows) && matches!(e.raw_os_error(), Some(123 | 161))
                    || self.task.expose().len() > 255 =>
            {
                self.task.expose().to_owned()
            }
            Err(_) => return Err("can't inspect --task file".into()),
        };
        if task.trim().is_empty() {
            return Err("empty --task".into());
        }
        Ok(task)
    }

    async fn session(&self, settings: &Settings, task: Task, hosted: &HostedFactory) -> Result<ExitCode, String> {
        let Task { text, workspace, policy } = task;
        let scrubber = Arc::new(Scrubber::new().map_err(|e| e.to_string())?);
        let (brain, account) = wiring::Models::for_ci(settings, &scrubber, hosted).await?;
        let place = if self.fake {
            Workplace::fake()
        } else {
            if let Some((_, why)) =
                workplace::blocked(&workspace.root, false).into_iter().find(|(place, _)| *place == Place::SandboxHere)
            {
                return Err(why);
            }
            Workplace::new(Place::SandboxHere, &workspace)?
        };
        let rules = policy.protect.iter().map(|rule| rule.pattern.clone()).collect();
        let protection = place.sandbox.protect(rules).await.map_err(|e| e.to_string())?;
        if !protection.gaps.is_empty() {
            return Err("sandbox cannot fully protect CI policy paths".into());
        }
        tokio::time::timeout(std::time::Duration::from_secs(30), place.sandbox.health())
            .await
            .map_err(|_| "sandbox startup timed out")?
            .map_err(|e| e.to_string())?;
        let mut out = output::Files::open(self, scrubber.clone()).map_err(|e| format!("opening CI outputs: {e}"))?;
        let instructions = format!("{}\nCI: use file tools only. Shell commands are denied.", place.instructions());
        let mut config = ControllerConfig::new(workspace, account, instructions, scrubber);
        config.policy = policy;
        let store = Arc::new(MemoryStore::default());
        let (events, mut rx) = mpsc::unbounded_channel();
        let mut controller = Controller::new(
            brain,
            place.sandbox,
            store.clone(),
            Arc::new(breacher_knowledge::Sources::new(Vec::new())),
            Arc::new(policy::Approvals { edits: self.edits }),
            Arc::new(Events(events)),
            config,
        );
        let session = controller.start_session().await.map_err(|e| e.to_string())?;
        let (commands, incoming) = mpsc::channel(2);
        if self.edits {
            commands.send(Command::Mode(ApprovalMode::Auto)).await.map_err(|_| "cannot set CI mode")?;
        }
        commands.send(Command::UserMessage(text.into())).await.map_err(|_| "cannot start CI turn")?;
        let drive = async {
            controller.run(incoming).await;
            drop(controller);
        };
        let collect = async {
            let mut status = ExitCode::SUCCESS;
            let mut write_error = None;
            while let Some(event) = rx.recv().await {
                status = status_after(status, &event);
                if matches!(event, Event::TurnDone { .. }) {
                    commands.send(Command::Shutdown).await.map_err(|_| "cannot end CI session")?;
                }
                if write_error.is_none() {
                    write_error = out.event(&event).err();
                }
            }
            let record = store.load_session(&session.id).await.map_err(|e| e.to_string())?;
            let usage = crate::audit::usage(store.as_ref(), &record).await;
            out.finish(&record, usage.as_deref(), status)?;
            match write_error {
                Some(err) => Err(format!("writing CI events: {err}")),
                None => Ok(status),
            }
        };
        let ((), result) = tokio::join!(drive, collect);
        result
    }
}
