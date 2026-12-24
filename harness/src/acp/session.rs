//! An editor session always mounts the requested directory in the sandbox, never on the host.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use breacher_contracts::{AccountRef, ApprovalMode, Brain, Credentials, Knowledge};
use breacher_controller::{Command, Controller, ControllerConfig, Switch, scrub::Scrubber};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::events::{Notice, Ports, View};
use crate::{
    place::Place,
    ports::AutoApprove,
    settings::Settings,
    wiring::{self, Models},
    workplace::{self, Workplace},
};

/// How long the end of a session waits for a sign-in being renewed.
const RENEWAL_GRACE: Duration = Duration::from_secs(5);

pub(super) struct Session {
    pub commands: mpsc::Sender<Command>,
    pub task: tokio::task::JoinHandle<()>,
    pub prompt: Option<Value>,
    pub pending: Option<(Value, oneshot::Sender<bool>)>,
    pub cancelled: bool,
    pub view: View,
    models: Option<Models>,
    choices: Vec<(AccountRef, String)>,
    current: usize,
    mode: ApprovalMode,
    auto: AutoApprove,
    locks: Arc<AtomicU64>,
}

impl Session {
    pub async fn new(
        settings: &Settings,
        fake: Option<Arc<dyn Brain>>,
        notices: mpsc::UnboundedSender<(String, Notice)>,
        key: &str,
        root: PathBuf,
    ) -> Result<Self, String> {
        let workspace = wiring::workspace(&root);
        let (store, note) = wiring::store(fake.is_some(), crate::paths::db_path()).await;
        if let Some(why) = note {
            return Err(why);
        }
        let scrubber = Arc::new(Scrubber::new().map_err(|e| e.to_string())?);
        let mut choices = Vec::new();
        let mut current = 0;
        let (place, models, brain, knowledge): (_, _, Arc<dyn Brain>, Arc<dyn Knowledge>) = if let Some(fake) = fake {
            choices.push((AccountRef::new("scripted", "default"), fake.describe().model));
            (Workplace::fake(), None, fake, Arc::new(breacher_knowledge::fake::FakeKnowledge))
        } else {
            let launch = workspace.clone();
            let place = tokio::task::spawn_blocking(move || {
                if let Some((_, why)) =
                    workplace::blocked(&launch.root, false).into_iter().find(|(p, _)| *p == Place::SandboxHere)
                {
                    return Err(why);
                }
                Workplace::new(Place::SandboxHere, &launch)
            })
            .await
            .map_err(|e| e.to_string())??;
            let (_, protection) = place.apply_policy(&workspace, crate::policy::user_file()).await;
            if let Some(result) = protection {
                let protection = result?;
                if !protection.gaps.is_empty() {
                    return Err(protection.gaps.join("; "));
                }
            }
            let models = Models::new(settings)?;
            // Asked for before the held ones are read, so one that comes in between isn't missed.
            models.credentials.teach_new_secrets(&scrubber, |scrubber, prints| scrubber.set_known(prints));
            scrubber.set_known(models.credentials.fingerprints().await.map_err(|e| e.to_string())?);
            let overview = models.overview(store.as_ref(), &root).await?;
            if !overview.problems.is_empty() {
                return Err(overview.problems.join("; "));
            }
            let mut rows = overview.rows;
            rows.sort_by_key(|row| (!row.pinned_here, !row.default));
            let mut selected = None;
            for row in rows {
                if let Some(model) = row.model {
                    if selected.is_none() && (row.default || row.pinned_here) {
                        selected = Some(choices.len());
                    }
                    choices.push((row.info.account, model));
                }
            }
            current = selected.ok_or("Configure a default account and model in breacher first")?;
            let brain = models.brain_for(&choices[current].0).await?;
            (place, Some(models), brain, Arc::new(breacher_knowledge::Sources::new(Vec::new())))
        };
        tokio::time::timeout(Duration::from_secs(30), place.sandbox.health())
            .await
            .map_err(|_| "Sandbox startup timed out")?
            .map_err(|e| e.to_string())?;
        let mut config = ControllerConfig::new(workspace, choices[current].0.clone(), place.instructions(), scrubber);
        config.policy = place.policy();
        // Every ACP turn must be associated with a client prompt.
        config.max_wakes = 0;
        let auto = AutoApprove::default();
        let locks = Arc::new(AtomicU64::new(0));
        let ports = Arc::new(Ports { key: key.into(), tx: notices, auto: auto.clone(), locks: locks.clone() });
        let mut controller = Controller::new(brain, place.sandbox, store, knowledge, ports.clone(), ports, config);
        controller.start_session().await.map_err(|e| e.to_string())?;
        let (commands, rx) = mpsc::channel(32);
        let task = tokio::spawn(async move { controller.run(rx).await });
        Ok(Self {
            commands,
            task,
            prompt: None,
            pending: None,
            cancelled: false,
            view: View::new(root),
            models,
            choices,
            current,
            mode: ApprovalMode::Ask,
            auto,
            locks,
        })
    }

    /// Waits for a session that was told to shut down, and for a sign-in it is renewing: cut off,
    /// that could lose the only refresh token that still works.
    pub async fn ended(self) -> Result<(), tokio::task::JoinError> {
        let ended = self.task.await;
        if let Some(models) = &self.models {
            if !models.credentials.finish_renewals(RENEWAL_GRACE).await {
                tracing::warn!("a sign-in was still being renewed when the editor closed");
            }
        }
        ended
    }

    pub fn options(&self) -> Value {
        let options: Vec<_> = self
            .choices
            .iter()
            .map(|(account, model)| {
                json!({
                    "value":account.to_string(),"name":format!("{account} · {model}")
                })
            })
            .collect();
        json!([
            {"type":"select","id":"mode","category":"mode","name":"Mode","currentValue":self.mode,
             "options":[{"value":"ask","name":"Ask"},{"value":"plan","name":"Plan"},
                        {"value":"auto","name":"Auto"},{"value":"locked","name":"Locked"}]},
            {"type":"select","id":"model","category":"model","name":"Account and model",
             "currentValue":self.choices[self.current].0.to_string(),"options":options}
        ])
    }

    pub async fn configure(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        let legacy = method == "session/set_mode";
        let (key, value) = if legacy {
            ("mode", &params["modeId"])
        } else {
            (params["configId"].as_str().ok_or("Expected configId")?, &params["value"])
        };
        match key {
            "mode" => {
                let mode: ApprovalMode = serde_json::from_value(value.clone()).map_err(|_| "Unknown mode")?;
                self.commands.send(Command::Mode(mode)).await.map_err(|_| "Controller stopped")?;
                if mode == ApprovalMode::Locked {
                    // Refuse what is still waiting for the editor, including a request already
                    // queued but not yet sent; a later reply to it finds nothing to release.
                    self.locks.fetch_add(1, Ordering::SeqCst);
                    if let Some((_, reply)) = self.pending.take() {
                        let _ = reply.send(false);
                    }
                }
                self.auto.set(mode == ApprovalMode::Auto);
                self.mode = mode;
            }
            "model" => {
                let index =
                    self.choices.iter().position(|(a, _)| a.to_string() == *value).ok_or("Unknown account/model")?;
                if index != self.current {
                    let account = self.choices[index].0.clone();
                    let brain = self.models.as_ref().ok_or("No model registry")?.brain_for(&account).await?;
                    if brain.describe().model != self.choices[index].1 {
                        return Err("Model changed; reopen session".into());
                    }
                    self.commands
                        .send(Command::Switch(Switch { account, brain }))
                        .await
                        .map_err(|_| "Controller stopped")?;
                    self.current = index;
                }
            }
            _ => return Err("Unknown configuration option".into()),
        }
        Ok(if legacy { json!({}) } else { json!({"configOptions":self.options()}) })
    }
}
