//! The setup screen: choose how Breacher thinks, then set it up.
//!
//! 1. **Anthropic API key:** paste a key (masked, last four characters only), check it with
//!    Anthropic, store it in the keychain.
//! 2. **Local model:** the URL of an OpenAI-compatible server on this machine (LM Studio, Ollama),
//!    then a model it offers.
//!
//! No I/O here: keys produce [`Effect`]s the UI loop carries out, and results come back through
//! [`Setup::models_listed`] and [`Setup::failed`].

use breacher_accounts::methods::anthropic;
use breacher_brain::ModelInfo;
use breacher_contracts::Secret;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use zeroize::Zeroizing;

use crate::app::{Effect, types_text};
use crate::cloud::{CLOUDS, CloudForm};
use crate::providers::{KEY_PROVIDERS, KeyProvider};

/// Where LM Studio serves by default.
pub(crate) const LM_STUDIO_URL: &str = "http://localhost:1234/v1";
/// Where Ollama serves by default.
pub(crate) const OLLAMA_URL: &str = "http://localhost:11434/v1";

/// The choices on the first step, in order. The key providers after the first four are
/// [`KEY_PROVIDERS`], in that order; then the clouds, [`CLOUDS`].
pub(crate) const CHOICES: [&str; 13] = [
    "Anthropic API key",
    "Local model",
    "Sign in with OpenRouter",
    "Sign in with Anthropic",
    "Google Gemini API key",
    "OpenAI API key",
    "Mistral API key",
    "Groq API key",
    "Another OpenAI-compatible server",
    "OpenCode Go API key",
    "Amazon Bedrock",
    "Google Vertex AI",
    "Azure / Microsoft Foundry",
];

/// The first choice that is one of [`KEY_PROVIDERS`].
const FIRST_KEY_CHOICE: usize = 4;
/// The first choice that is one of [`CLOUDS`].
const FIRST_CLOUD_CHOICE: usize = FIRST_KEY_CHOICE + KEY_PROVIDERS.len();

/// What the user must accept before signing in with OpenRouter.
pub(crate) const PRIVACY_NOTICE: [&str; 3] = [
    "Everything in the conversation goes to OpenRouter and the model's host: files the agent reads from your workspace, your notes and memory.",
    "Free models may log your prompts or train on them.",
    "Don't use it with private code or anything you wouldn't share.",
];

/// The reminder on OpenRouter's model picker.
pub(crate) const PRIVACY_SHORT: &str =
    "Your conversation goes to OpenRouter and the model's host; free models may log or train on it.";

/// Where a form is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SetupState {
    Editing,
    Checking,
    Failed(String),
}

/// The API-key form. The typed key is zeroised when the form goes away.
pub(crate) struct KeyForm {
    key: Zeroizing<String>,
    /// Whose key: `None` is Anthropic (checked and saved at once); a key provider's key lists
    /// its models next.
    pub(crate) provider: Option<KeyProvider>,
    /// A custom server's URL, typed on the step before.
    pub(crate) url: Option<String>,
    pub(crate) state: SetupState,
}

impl KeyForm {
    fn new() -> Self {
        Self { key: Zeroizing::new(String::new()), provider: None, url: None, state: SetupState::Editing }
    }

    fn for_provider(provider: KeyProvider, url: Option<String>) -> Self {
        Self { provider: Some(provider), url, ..Self::new() }
    }

    /// The key as shown: bullets, and the last four characters once it is long enough to be a
    /// key. Never more.
    pub(crate) fn masked(&self) -> String {
        let n = self.key.chars().count();
        if n < 8 {
            return "•".repeat(n);
        }
        let tail: String = self.key.chars().skip(n - 4).collect();
        format!("{}{tail}", "•".repeat((n - 4).min(32)))
    }
}

/// The local server URL form, or a custom server's (which takes a key next).
pub(crate) struct UrlForm {
    pub(crate) url: String,
    /// A custom server with a key, not a local one.
    pub(crate) custom: bool,
    pub(crate) state: SetupState,
}

impl UrlForm {
    fn local(url: &str) -> Self {
        Self { url: url.to_string(), custom: false, state: SetupState::Editing }
    }

    fn custom(url: &str) -> Self {
        Self { url: url.to_string(), custom: true, state: SetupState::Editing }
    }
}

/// Whose models a picker shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Local,
    OpenRouter,
    /// A key provider's models, for the key just typed.
    Key(KeyProvider),
    /// An existing account's models, to change its model (the accounts screen).
    Account(breacher_contracts::AccountRef),
}

/// A model picker: a server's usable models, filtered by what's typed.
#[derive(Debug, Clone)]
pub(crate) struct ModelPicker {
    pub(crate) source: Source,
    /// The local server's URL (local pickers).
    pub(crate) url: String,
    pub(crate) models: Vec<ModelInfo>,
    /// Typed text narrowing the list (case-insensitive substring).
    pub(crate) filter: String,
    /// Index into [`ModelPicker::visible`].
    pub(crate) selected: usize,
    pub(crate) state: SetupState,
    /// The key the models were listed with (a key provider's picker), until it is saved.
    key: Option<Secret>,
    /// The models were listed with the key in the environment: only the model is saved.
    pub(crate) env: bool,
}

impl ModelPicker {
    pub(crate) fn new(source: Source, url: String, models: Vec<ModelInfo>) -> Self {
        Self {
            source,
            url,
            models,
            filter: String::new(),
            selected: 0,
            state: SetupState::Editing,
            key: None,
            env: false,
        }
    }

    /// The models matching the filter.
    pub(crate) fn visible(&self) -> Vec<&ModelInfo> {
        let filter = self.filter.to_lowercase();
        self.models.iter().filter(|m| m.id.to_lowercase().contains(&filter)).collect()
    }
}

/// Which sign-in the setup screen runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignInKind {
    OpenRouter,
    Anthropic(anthropic::Mode),
}

/// Waiting for a sign-in: the browser, or the code Anthropic shows.
pub(crate) struct SignInWait {
    pub(crate) kind: SignInKind,
    /// The page to open; `None` until the listener is up.
    pub(crate) url: Option<String>,
    /// Whether the browser was opened for the user.
    pub(crate) browser_opened: bool,
    /// `Checking` while waiting for the browser or exchanging the code.
    pub(crate) state: SetupState,
    /// Signed in; the models are loading (OpenRouter) or the account is being saved (Anthropic).
    pub(crate) signed_in: bool,
    /// The code pasted from Anthropic's callback page.
    pub(crate) code: Zeroizing<String>,
}

impl SignInWait {
    fn new(kind: SignInKind) -> Self {
        Self {
            kind,
            url: None,
            browser_opened: false,
            // Anthropic's code is typed by the user: the screen is ready for it at once.
            // OpenRouter's listener is still starting until the page is up.
            state: match kind {
                SignInKind::Anthropic(_) => SetupState::Editing,
                SignInKind::OpenRouter => SetupState::Checking,
            },
            signed_in: false,
            code: Zeroizing::new(String::new()),
        }
    }

    /// The code as shown: bullets only.
    pub(crate) fn masked(&self) -> String {
        "•".repeat(self.code.chars().count().min(128))
    }

    /// Whether the code is typed here (Anthropic), rather than a browser redirect finishing it.
    pub(crate) fn pastes_code(&self) -> bool {
        matches!(self.kind, SignInKind::Anthropic(_))
    }
}

/// Where the encrypted-file fallback is (D-090).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VaultStage {
    /// The keychain is missing: why, and the offer.
    Offer,
    /// Choosing a passphrase for a new file (typed twice).
    Create,
    /// The passphrase of the existing file, to keep using it.
    Unlock,
    /// The keychain works, and an encrypted file from a day it didn't exists: move its accounts
    /// into the keychain, or keep using it.
    Found,
    /// The file's passphrase, to move its accounts into the keychain.
    Move,
}

/// The fewest characters a new passphrase may have.
pub(crate) const MIN_PASSPHRASE: usize = 8;

/// Keeping the accounts in an encrypted file when there is no OS keychain. The typed
/// passphrases are zeroised when the form goes away and are never shown.
pub(crate) struct VaultForm {
    pub(crate) stage: VaultStage,
    /// Why the keychain can't be used.
    pub(crate) why: String,
    /// The file, for the user to see.
    pub(crate) path: String,
    passphrase: Zeroizing<String>,
    confirm: Zeroizing<String>,
    /// Typing the passphrase the second time.
    pub(crate) confirming: bool,
    /// The OS keychain works (the file was found next to it).
    pub(crate) keychain_works: bool,
    pub(crate) state: SetupState,
}

impl VaultForm {
    /// One bullet per character typed in the field being typed.
    pub(crate) fn masked(&self) -> String {
        let field = if self.confirming { &self.confirm } else { &self.passphrase };
        "•".repeat(field.chars().count().min(64))
    }

    fn field(&mut self) -> &mut Zeroizing<String> {
        if self.confirming { &mut self.confirm } else { &mut self.passphrase }
    }

    fn clear(&mut self) {
        self.passphrase = Zeroizing::new(String::new());
        self.confirm = Zeroizing::new(String::new());
        self.confirming = false;
    }
}

/// One step of the setup screen.
pub(crate) enum Step {
    /// The OS keychain is missing: the encrypted file (D-090).
    Vault(VaultForm),
    Choose {
        selected: usize,
    },
    Key(KeyForm),
    LocalUrl(UrlForm),
    /// A picker of local or OpenRouter models.
    Pick(ModelPicker),
    /// OpenRouter's privacy notice, confirmed before sign-in.
    OpenRouterNotice,
    /// Which Anthropic sign-in: a Claude subscription or a Console API key.
    AnthropicChoice {
        selected: usize,
    },
    SigningIn(SignInWait),
    /// A cloud's profile, where it points, and the model (D-114).
    Cloud(CloudForm),
}

/// The setup screen.
pub(crate) struct Setup {
    /// No account exists yet: the screen can't be dismissed, only completed (or quit).
    pub(crate) first_run: bool,
    pub(crate) step: Step,
}

/// What a key did to the setup screen.
pub(crate) struct Outcome {
    pub(crate) effects: Vec<Effect>,
    /// The screen should close.
    pub(crate) close: bool,
}

impl Outcome {
    fn none() -> Self {
        Self { effects: Vec::new(), close: false }
    }

    fn effect(effect: Effect) -> Self {
        Self { effects: vec![effect], close: false }
    }
}

impl Setup {
    /// The first step: choose how Breacher thinks.
    pub(crate) fn new(first_run: bool) -> Self {
        Self { first_run, step: Step::Choose { selected: 0 } }
    }

    /// Straight to a provider's model picker for the key in the environment (D-102): the key
    /// isn't asked for, and only the model is saved.
    pub(crate) fn env_picker(first_run: bool, provider: KeyProvider, models: Vec<ModelInfo>) -> Self {
        let usable: Vec<ModelInfo> = models.into_iter().filter(|m| m.supports_tools != Some(false)).collect();
        let mut picker = ModelPicker::new(Source::Key(provider), String::new(), usable);
        picker.env = true;
        Self { first_run, step: Step::Pick(picker) }
    }

    /// Straight to the local server form (e.g. a local account whose model is unknown).
    pub(crate) fn local(first_run: bool, url: &str) -> Self {
        Self { first_run, step: Step::LocalUrl(UrlForm::local(url)) }
    }

    /// The OS keychain can't be used (`why`): offer the encrypted file at `path`, or ask for
    /// its passphrase when it `exists`.
    pub(crate) fn vault(why: &str, path: &str, exists: bool) -> Self {
        let stage = if exists { VaultStage::Unlock } else { VaultStage::Offer };
        Self::vault_form(stage, why, path, false)
    }

    /// The OS keychain works, but the encrypted file at `path` holds accounts from a day it
    /// didn't: say so, and let the user move them into the keychain or keep using the file.
    pub(crate) fn vault_found(path: &str) -> Self {
        Self::vault_form(VaultStage::Found, "", path, true)
    }

    fn vault_form(stage: VaultStage, why: &str, path: &str, keychain_works: bool) -> Self {
        let form = VaultForm {
            stage,
            why: why.to_string(),
            path: path.to_string(),
            passphrase: Zeroizing::new(String::new()),
            confirm: Zeroizing::new(String::new()),
            confirming: false,
            keychain_works,
            state: SetupState::Editing,
        };
        Self { first_run: true, step: Step::Vault(form) }
    }

    /// The current form's state, if the step has one.
    pub(crate) fn state(&self) -> Option<&SetupState> {
        match &self.step {
            Step::Vault(form) => Some(&form.state),
            Step::Choose { .. } => None,
            Step::Key(form) => Some(&form.state),
            Step::LocalUrl(form) => Some(&form.state),
            Step::Pick(picker) => Some(&picker.state),
            Step::OpenRouterNotice | Step::AnthropicChoice { .. } => None,
            Step::SigningIn(wait) => Some(&wait.state),
            Step::Cloud(form) => Some(&form.state),
        }
    }

    fn checking(&self) -> bool {
        self.state() == Some(&SetupState::Checking)
    }

    /// Saving failed (or the server couldn't be read): show why on the current form.
    pub(crate) fn failed(&mut self, message: &str) {
        let failed = SetupState::Failed(message.to_string());
        match &mut self.step {
            Step::Choose { .. } => {}
            Step::Vault(form) => {
                // Type it again: a wrong passphrase or a refused file starts the field over.
                form.passphrase = Zeroizing::new(String::new());
                form.confirm = Zeroizing::new(String::new());
                form.confirming = false;
                form.state = failed;
            }
            Step::Key(form) => form.state = failed,
            Step::LocalUrl(form) => form.state = failed,
            Step::Pick(picker) => picker.state = failed,
            Step::OpenRouterNotice | Step::AnthropicChoice { .. } => {}
            Step::SigningIn(wait) => wait.state = failed,
            Step::Cloud(form) => form.state = failed,
        }
    }

    /// The sign-in listener is up: the page to open, and whether the browser opened it.
    pub(crate) fn sign_in_started(&mut self, url: String, browser_opened: bool) {
        if let Step::SigningIn(wait) = &mut self.step {
            wait.url = Some(url);
            wait.browser_opened = browser_opened;
        }
    }

    /// The browser came back and a key was issued; the models are loading next.
    pub(crate) fn signed_in(&mut self) {
        if let Step::SigningIn(wait) = &mut self.step {
            wait.signed_in = true;
        }
    }

    /// A server's models arrived (or why not): move on to the picker, usable models only.
    pub(crate) fn models_listed(&mut self, result: Result<Vec<ModelInfo>, String>) {
        if let Step::SigningIn(wait) = &mut self.step {
            let models = match result {
                Ok(models) => models,
                Err(message) => {
                    wait.state = SetupState::Failed(message);
                    return;
                }
            };
            // OpenRouter says which models can call tools; only those can act.
            let usable: Vec<ModelInfo> = models.into_iter().filter(|m| m.supports_tools == Some(true)).collect();
            if usable.is_empty() {
                wait.state = SetupState::Failed("OpenRouter listed no model that can use tools.".into());
                return;
            }
            self.step = Step::Pick(ModelPicker::new(Source::OpenRouter, String::new(), usable));
            return;
        }
        if let Step::Key(form) = &mut self.step {
            let Some(provider) = form.provider else { return };
            let models = match result {
                Ok(models) => models,
                Err(message) => {
                    form.state = SetupState::Failed(message);
                    return;
                }
            };
            let usable: Vec<ModelInfo> = models.into_iter().filter(|m| m.supports_tools != Some(false)).collect();
            if usable.is_empty() {
                form.state =
                    SetupState::Failed(format!("{} offers this key no model that can use tools.", provider.name));
                return;
            }
            let mut picker = ModelPicker::new(Source::Key(provider), form.url.clone().unwrap_or_default(), usable);
            picker.key = Some(Secret::new(form.key.as_str()));
            self.step = Step::Pick(picker);
            return;
        }
        let Step::LocalUrl(form) = &mut self.step else { return };
        let models = match result {
            Ok(models) => models,
            Err(message) => {
                form.state = SetupState::Failed(message);
                return;
            }
        };
        // Embedding models can't chat, and a model the server says can't use tools can't act.
        let usable: Vec<ModelInfo> = models
            .into_iter()
            .filter(|m| !m.id.to_lowercase().contains("embed") && m.supports_tools != Some(false))
            .collect();
        if usable.is_empty() {
            form.state = SetupState::Failed(
                "The server offers no chat model that can use tools. Load one (e.g. gpt-oss, qwen3) and try again."
                    .into(),
            );
            return;
        }
        let url = form.url.clone();
        self.step = Step::Pick(ModelPicker::new(Source::Local, url, usable));
    }

    /// Pasted text goes into the current text field.
    pub(crate) fn paste(&mut self, text: &str) {
        if self.checking() {
            return;
        }
        match &mut self.step {
            Step::Key(form) => {
                // Keys are one line: whatever a paste brings, keep only printable characters.
                form.key.extend(text.chars().filter(|c| !c.is_control() && !c.is_whitespace()));
                form.state = SetupState::Editing;
            }
            Step::LocalUrl(form) => {
                form.url.extend(text.chars().filter(|c| !c.is_control() && !c.is_whitespace()));
                crate::cloud::keep_last_url(&mut form.url);
                form.state = SetupState::Editing;
            }
            Step::Pick(picker) => {
                picker.filter.extend(text.chars().filter(|c| !c.is_control()));
                picker.selected = 0;
            }
            Step::Vault(form) if !matches!(form.stage, VaultStage::Offer | VaultStage::Found) => {
                form.field().extend(text.chars().filter(|c| !c.is_control()));
                form.state = SetupState::Editing;
            }
            Step::Cloud(form) => form.paste(text),
            Step::SigningIn(wait) if wait.pastes_code() && !wait.signed_in => {
                wait.code.extend(text.chars().filter(|c| !c.is_control()));
                wait.state = SetupState::Editing;
            }
            Step::Choose { .. }
            | Step::Vault(_)
            | Step::OpenRouterNotice
            | Step::AnthropicChoice { .. }
            | Step::SigningIn(_) => {}
        }
    }

    /// Handles one key press.
    pub(crate) fn key(&mut self, key: KeyEvent) -> Outcome {
        let checking = self.checking();
        // Waiting for the browser can always be cancelled.
        if key.code == KeyCode::Esc && (!checking || matches!(self.step, Step::SigningIn(_))) {
            return self.back();
        }
        if checking {
            return Outcome::none();
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut self.step {
            Step::Vault(form) => match (form.stage, key.code) {
                (VaultStage::Offer, KeyCode::Enter | KeyCode::Char('y' | 'Y')) => {
                    form.stage = VaultStage::Create;
                    form.state = SetupState::Editing;
                }
                (VaultStage::Offer, _) => {}
                (VaultStage::Found, KeyCode::Char('m' | 'M')) => {
                    form.stage = VaultStage::Move;
                    form.state = SetupState::Editing;
                }
                (VaultStage::Found, KeyCode::Char('f' | 'F')) => {
                    form.stage = VaultStage::Unlock;
                    form.state = SetupState::Editing;
                }
                (VaultStage::Found, _) => {}
                (_, KeyCode::Char('u')) if ctrl => {
                    *form.field() = Zeroizing::new(String::new());
                    form.state = SetupState::Editing;
                }
                (_, KeyCode::Char(c)) if types_text(&key) => {
                    form.field().push(c);
                    form.state = SetupState::Editing;
                }
                (_, KeyCode::Backspace) => {
                    form.field().pop();
                    form.state = SetupState::Editing;
                }
                (VaultStage::Unlock | VaultStage::Move, KeyCode::Enter) => {
                    if form.passphrase.is_empty() {
                        form.state = SetupState::Failed("Type the passphrase first.".into());
                        return Outcome::none();
                    }
                    form.state = SetupState::Checking;
                    let passphrase = Secret::new(form.passphrase.as_str());
                    return Outcome::effect(if form.stage == VaultStage::Move {
                        Effect::ImportVault { passphrase }
                    } else {
                        Effect::UseVault { passphrase, create: false }
                    });
                }
                (VaultStage::Create, KeyCode::Enter) if !form.confirming => {
                    if form.passphrase.chars().count() < MIN_PASSPHRASE {
                        form.state = SetupState::Failed(format!("Use at least {MIN_PASSPHRASE} characters."));
                        return Outcome::none();
                    }
                    form.confirming = true;
                    form.state = SetupState::Editing;
                }
                (VaultStage::Create, KeyCode::Enter) => {
                    if form.passphrase != form.confirm {
                        form.clear();
                        form.state = SetupState::Failed("The two passphrases differ; type it again.".into());
                        return Outcome::none();
                    }
                    form.state = SetupState::Checking;
                    let passphrase = Secret::new(form.passphrase.as_str());
                    return Outcome::effect(Effect::UseVault { passphrase, create: true });
                }
                _ => {}
            },
            Step::Choose { selected } => match key.code {
                KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *selected = (*selected + 1).min(CHOICES.len() - 1),
                KeyCode::Char(c @ '1'..='9') => self.step = choice(usize::from(c as u8 - b'1')),
                KeyCode::Enter => self.step = choice(*selected),
                _ => {}
            },
            Step::Key(form) => match key.code {
                KeyCode::Char('u') if ctrl => {
                    form.key = Zeroizing::new(String::new());
                    form.state = SetupState::Editing;
                }
                KeyCode::Char(c) if types_text(&key) => {
                    if !c.is_whitespace() {
                        form.key.push(c);
                    }
                    form.state = SetupState::Editing;
                }
                KeyCode::Backspace => {
                    form.key.pop();
                    form.state = SetupState::Editing;
                }
                KeyCode::Enter if form.key.is_empty() => form.state = SetupState::Failed("Paste a key first.".into()),
                KeyCode::Enter => {
                    form.state = SetupState::Checking;
                    let key = Secret::new(form.key.as_str());
                    return Outcome::effect(match form.provider {
                        None => Effect::SaveKey(key),
                        Some(provider) => Effect::ListKeyModels { provider, url: form.url.clone(), key },
                    });
                }
                _ => {}
            },
            Step::LocalUrl(form) => match key.code {
                KeyCode::Char('u') if ctrl => {
                    form.url.clear();
                    form.state = SetupState::Editing;
                }
                KeyCode::Char(c) if types_text(&key) => {
                    if !c.is_whitespace() {
                        form.url.push(c);
                        crate::cloud::keep_last_url(&mut form.url);
                    }
                    form.state = SetupState::Editing;
                }
                KeyCode::Backspace => {
                    form.url.pop();
                    form.state = SetupState::Editing;
                }
                KeyCode::Enter if form.url.is_empty() => {
                    form.state = SetupState::Failed(format!("Enter the server's URL, e.g. {LM_STUDIO_URL}."));
                }
                KeyCode::Enter if form.custom => {
                    // The key is next; the URL is checked with it, when the models are listed.
                    let url = form.url.clone();
                    self.step = Step::Key(KeyForm::for_provider(crate::providers::CUSTOM, Some(url)));
                }
                KeyCode::Enter => {
                    form.state = SetupState::Checking;
                    return Outcome::effect(Effect::ListModels(form.url.clone()));
                }
                _ => {}
            },
            Step::Pick(picker) => match key.code {
                KeyCode::Up => {
                    picker.selected = picker.selected.saturating_sub(1);
                    picker.state = SetupState::Editing;
                }
                KeyCode::Down => {
                    picker.selected = (picker.selected + 1).min(picker.visible().len().saturating_sub(1));
                    picker.state = SetupState::Editing;
                }
                KeyCode::Char(c) if types_text(&key) => {
                    picker.filter.push(c);
                    picker.selected = 0;
                    picker.state = SetupState::Editing;
                }
                KeyCode::Backspace => {
                    picker.filter.pop();
                    picker.selected = 0;
                    picker.state = SetupState::Editing;
                }
                KeyCode::Enter => {
                    let Some(model) = picker.visible().get(picker.selected).map(|m| m.id.clone()) else {
                        picker.state = SetupState::Failed("No model matches what you typed.".into());
                        return Outcome::none();
                    };
                    picker.state = SetupState::Checking;
                    let effect = match picker.source.clone() {
                        Source::Local => Effect::SaveLocal { url: picker.url.clone(), model },
                        Source::OpenRouter => Effect::SaveOpenRouter { model },
                        Source::Key(provider) if picker.env => Effect::SaveEnvModel { provider, model },
                        Source::Key(provider) => {
                            let Some(key) = picker.key.clone() else {
                                picker.state = SetupState::Failed("The key is gone; type it again.".into());
                                return Outcome::none();
                            };
                            let url = provider.custom_url.then(|| picker.url.clone());
                            Effect::SaveKeyProvider { provider, url, key, model }
                        }
                        // The accounts screen's picker, never the setup screen's.
                        Source::Account(_) => unreachable!("setup doesn't change an account's model"),
                    };
                    return Outcome::effect(effect);
                }
                _ => {}
            },
            Step::OpenRouterNotice => {
                if matches!(key.code, KeyCode::Enter | KeyCode::Char('y' | 'Y')) {
                    self.step = Step::SigningIn(SignInWait::new(SignInKind::OpenRouter));
                    return Outcome::effect(Effect::StartSignIn(SignInKind::OpenRouter));
                }
            }
            Step::AnthropicChoice { selected } => match key.code {
                KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *selected = (*selected + 1).min(1),
                KeyCode::Enter => {
                    let mode = if *selected == 0 { anthropic::Mode::Subscription } else { anthropic::Mode::Console };
                    self.step = Step::SigningIn(SignInWait::new(SignInKind::Anthropic(mode)));
                    return Outcome::effect(Effect::StartSignIn(SignInKind::Anthropic(mode)));
                }
                _ => {}
            },
            Step::SigningIn(wait) => {
                if wait.pastes_code() {
                    match key.code {
                        KeyCode::Char('u') if ctrl => {
                            wait.code = Zeroizing::new(String::new());
                            wait.state = SetupState::Editing;
                        }
                        KeyCode::Char(c) if types_text(&key) && !wait.signed_in => {
                            wait.code.push(c);
                            wait.state = SetupState::Editing;
                        }
                        KeyCode::Backspace if !wait.signed_in => {
                            wait.code.pop();
                            wait.state = SetupState::Editing;
                        }
                        KeyCode::Enter if !wait.signed_in => {
                            if matches!(wait.state, SetupState::Failed(_)) {
                                // The exchange used up the code (or never reached Anthropic):
                                // a new sign-in is the only way on.
                                let SignInKind::Anthropic(mode) = wait.kind else {
                                    unreachable!("a code belongs to Anthropic")
                                };
                                *wait = SignInWait::new(SignInKind::Anthropic(mode));
                                return Outcome::effect(Effect::StartSignIn(SignInKind::Anthropic(mode)));
                            }
                            if wait.code.trim().is_empty() {
                                wait.state = SetupState::Failed("Paste the code Anthropic showed first.".into());
                            } else {
                                wait.state = SetupState::Checking;
                                return Outcome::effect(Effect::FinishSignIn(Secret::new(wait.code.as_str())));
                            }
                        }
                        _ => {}
                    }
                } else if key.code == KeyCode::Enter && matches!(wait.state, SetupState::Failed(_)) {
                    // A failed sign-in can be tried again.
                    *wait = SignInWait::new(SignInKind::OpenRouter);
                    return Outcome::effect(Effect::StartSignIn(SignInKind::OpenRouter));
                }
            }
            Step::Cloud(form) => {
                if let Some(effect) = form.key(key) {
                    return Outcome::effect(effect);
                }
            }
        }
        Outcome::none()
    }

    /// `esc`: one step back; from the first step, close (unless nothing is set up yet).
    fn back(&mut self) -> Outcome {
        self.step = match &mut self.step {
            Step::Vault(form) => {
                let back = match (form.stage, form.keychain_works) {
                    // With a keychain: use it, and leave the file alone.
                    (VaultStage::Found, _) => return Outcome::effect(Effect::KeepKeychain),
                    (VaultStage::Unlock | VaultStage::Move, true) => VaultStage::Found,
                    // Without one: go on with nothing saved this session.
                    (VaultStage::Offer, _) | (VaultStage::Unlock | VaultStage::Move, false) => {
                        return Outcome::effect(Effect::SkipVault);
                    }
                    (VaultStage::Create, _) => VaultStage::Offer,
                };
                form.clear();
                form.stage = back;
                form.state = SetupState::Editing;
                return Outcome::none();
            }
            Step::Choose { .. } => return Outcome { effects: Vec::new(), close: !self.first_run },
            Step::Key(form) => match (form.provider, &form.url) {
                (Some(provider), Some(url)) if provider.custom_url => Step::LocalUrl(UrlForm::custom(url)),
                (Some(provider), _) => Step::Choose { selected: choice_of(provider) },
                (None, _) => Step::Choose { selected: 0 },
            },
            Step::LocalUrl(form) if form.custom => Step::Choose { selected: choice_of(crate::providers::CUSTOM) },
            Step::LocalUrl(_) => Step::Choose { selected: 1 },
            Step::Pick(picker) if picker.source == Source::Local => Step::LocalUrl(UrlForm::local(&picker.url)),
            // The environment's key isn't typed: back to the choices.
            Step::Pick(picker) if picker.env => {
                let Source::Key(provider) = picker.source.clone() else {
                    unreachable!("an env picker is a key provider's")
                };
                Step::Choose { selected: choice_of(provider) }
            }
            // Back to the key, which is typed again (it is never shown).
            Step::Pick(picker) if matches!(picker.source, Source::Key(_)) => {
                let Source::Key(provider) = picker.source.clone() else { unreachable!("matched above") };
                let url = provider.custom_url.then(|| picker.url.clone());
                Step::Key(KeyForm::for_provider(provider, url))
            }
            // Leaving OpenRouter's sign-in or picker forgets the sign-in (and the key held for it).
            Step::Pick(_) => {
                self.step = Step::Choose { selected: 2 };
                return Outcome::effect(Effect::CancelSignIn);
            }
            Step::SigningIn(wait) => {
                let back = match wait.kind {
                    SignInKind::OpenRouter => Step::Choose { selected: 2 },
                    SignInKind::Anthropic(_) => Step::AnthropicChoice { selected: 0 },
                };
                self.step = back;
                return Outcome::effect(Effect::CancelSignIn);
            }
            Step::OpenRouterNotice => Step::Choose { selected: 2 },
            Step::AnthropicChoice { .. } => Step::Choose { selected: 3 },
            Step::Cloud(form) => {
                Step::Choose { selected: FIRST_CLOUD_CHOICE + CLOUDS.iter().position(|k| *k == form.kind).unwrap_or(0) }
            }
        };
        Outcome::none()
    }
}

/// The step a choice on the first step opens.
fn choice(index: usize) -> Step {
    match index {
        0 => Step::Key(KeyForm::new()),
        1 => Step::LocalUrl(UrlForm::local(LM_STUDIO_URL)),
        2 => Step::OpenRouterNotice,
        3 => Step::AnthropicChoice { selected: 0 },
        n if n >= FIRST_CLOUD_CHOICE => match CLOUDS.get(n - FIRST_CLOUD_CHOICE) {
            Some(kind) => Step::Cloud(CloudForm::new(*kind)),
            None => Step::Choose { selected: 0 },
        },
        n => match KEY_PROVIDERS.get(n - FIRST_KEY_CHOICE) {
            Some(provider) if provider.custom_url => Step::LocalUrl(UrlForm::custom("https://")),
            Some(provider) => Step::Key(KeyForm::for_provider(*provider, None)),
            None => Step::Choose { selected: 0 },
        },
    }
}

/// Where a key provider is on the first step.
fn choice_of(provider: KeyProvider) -> usize {
    FIRST_KEY_CHOICE + KEY_PROVIDERS.iter().position(|p| *p == provider).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::key;

    fn model(id: &str, supports_tools: Option<bool>) -> ModelInfo {
        ModelInfo { id: id.into(), supports_tools, free: None }
    }

    fn type_text(setup: &mut Setup, text: &str) {
        for c in text.chars() {
            setup.key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn the_first_step_offers_both_choices() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Down));
        assert!(matches!(setup.step, Step::Choose { selected: 1 }));
        setup.key(key(KeyCode::Enter));
        let Step::LocalUrl(form) = &setup.step else { panic!("the local form") };
        assert_eq!(form.url, LM_STUDIO_URL, "LM Studio's address is filled in");
        setup.key(key(KeyCode::Esc));
        setup.key(key(KeyCode::Char('1')));
        assert!(matches!(setup.step, Step::Key(_)));
    }

    #[test]
    fn esc_goes_back_a_step_and_closes_only_when_something_is_set_up() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('2')));
        assert!(!setup.key(key(KeyCode::Esc)).close);
        assert!(matches!(setup.step, Step::Choose { .. }));
        assert!(!setup.key(key(KeyCode::Esc)).close, "first run: nothing to go back to");
        assert!(Setup::new(false).key(key(KeyCode::Esc)).close);
    }

    #[test]
    fn the_url_form_lists_the_servers_models() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('2')));
        setup.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        type_text(&mut setup, "http://localhost:11434/v1");
        let outcome = setup.key(key(KeyCode::Enter));
        assert_eq!(outcome.effects, vec![Effect::ListModels(OLLAMA_URL.into())]);
        assert_eq!(setup.state(), Some(&SetupState::Checking));
        type_text(&mut setup, "zz");
        let Step::LocalUrl(form) = &setup.step else { panic!() };
        assert_eq!(form.url, OLLAMA_URL, "no typing while checking");
    }

    #[test]
    fn a_whole_url_replaces_the_one_filled_in() {
        for pasted in [true, false] {
            let mut setup = Setup::local(false, LM_STUDIO_URL);
            if pasted {
                setup.paste(OLLAMA_URL)
            } else {
                type_text(&mut setup, OLLAMA_URL)
            }
            assert!(matches!(&setup.step, Step::LocalUrl(f) if f.url == OLLAMA_URL));
        }
    }

    #[test]
    fn the_picker_shows_chat_models_that_can_use_tools() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('2')));
        setup.key(key(KeyCode::Enter));
        setup.models_listed(Ok(vec![
            model("openai/gpt-oss-20b", None),
            model("text-embedding-nomic-embed-text-v1.5", None),
            model("no-tools-model", Some(false)),
            model("qwen3-8b", Some(true)),
        ]));
        let Step::Pick(picker) = &setup.step else { panic!("the picker") };
        let ids: Vec<_> = picker.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["openai/gpt-oss-20b", "qwen3-8b"]);
        setup.key(key(KeyCode::Down));
        let outcome = setup.key(key(KeyCode::Enter));
        assert_eq!(outcome.effects, vec![Effect::SaveLocal { url: LM_STUDIO_URL.into(), model: "qwen3-8b".into() }]);
    }

    #[test]
    fn an_unreachable_server_or_no_usable_model_is_explained() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('2')));
        setup.key(key(KeyCode::Enter));
        setup.models_listed(Err("couldn't reach http://localhost:1234/v1".into()));
        assert_eq!(setup.state(), Some(&SetupState::Failed("couldn't reach http://localhost:1234/v1".into())));
        setup.key(key(KeyCode::Enter));
        setup.models_listed(Ok(vec![model("nomic-embed-text", None)]));
        assert!(matches!(setup.state(), Some(SetupState::Failed(m)) if m.contains("no chat model")));
    }

    #[test]
    fn a_failed_save_stays_on_the_picker_and_esc_returns_to_the_url() {
        let mut setup = Setup::local(false, LM_STUDIO_URL);
        setup.key(key(KeyCode::Enter));
        setup.models_listed(Ok(vec![model("m", None)]));
        setup.key(key(KeyCode::Enter));
        setup.failed("`m` can't use tools.");
        assert!(matches!(&setup.step, Step::Pick(p) if p.state == SetupState::Failed("`m` can't use tools.".into())));
        setup.key(key(KeyCode::Esc));
        assert!(matches!(&setup.step, Step::LocalUrl(f) if f.url == LM_STUDIO_URL));
    }

    fn openrouter_model(id: &str, tools: bool, free: bool) -> ModelInfo {
        ModelInfo { id: id.into(), supports_tools: Some(tools), free: Some(free) }
    }

    #[test]
    fn openrouter_asks_for_the_privacy_confirmation_before_signing_in() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('3')));
        assert!(matches!(setup.step, Step::OpenRouterNotice));
        assert!(setup.key(key(KeyCode::Char('x'))).effects.is_empty(), "only an explicit yes starts it");
        assert_eq!(setup.key(key(KeyCode::Char('y'))).effects, vec![Effect::StartSignIn(SignInKind::OpenRouter)]);
        assert!(matches!(&setup.step, Step::SigningIn(wait) if wait.state == SetupState::Checking));
    }

    #[test]
    fn waiting_for_the_browser_can_be_cancelled_and_a_failure_retried() {
        let mut setup = Setup::new(false);
        setup.key(key(KeyCode::Char('3')));
        setup.key(key(KeyCode::Enter));
        setup.sign_in_started("https://openrouter.ai/auth?x".into(), false);
        assert!(matches!(&setup.step, Step::SigningIn(w) if w.url.is_some() && !w.browser_opened));
        let outcome = setup.key(key(KeyCode::Esc));
        assert_eq!(outcome.effects, vec![Effect::CancelSignIn], "esc works while waiting");
        assert!(matches!(setup.step, Step::Choose { selected: 2 }));

        setup.key(key(KeyCode::Enter));
        setup.key(key(KeyCode::Char('y')));
        setup.failed("Sign-in timed out; start it again");
        assert_eq!(
            setup.key(key(KeyCode::Enter)).effects,
            vec![Effect::StartSignIn(SignInKind::OpenRouter)],
            "enter tries again"
        );
    }

    #[test]
    fn the_openrouter_picker_offers_only_tool_models_and_filters_as_you_type() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('3')));
        setup.key(key(KeyCode::Char('y')));
        setup.signed_in();
        setup.models_listed(Ok(vec![
            openrouter_model("anthropic/claude-sonnet-5.5", true, false),
            openrouter_model("vendor/chat-only", false, false),
            openrouter_model("qwen/qwen3-coder:free", true, true),
        ]));
        let Step::Pick(picker) = &setup.step else { panic!("the picker") };
        assert_eq!(picker.source, Source::OpenRouter);
        assert_eq!(picker.models.len(), 2, "models without tools are left out");
        for c in "qwen".chars() {
            setup.key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            setup.key(key(KeyCode::Enter)).effects,
            vec![Effect::SaveOpenRouter { model: "qwen/qwen3-coder:free".into() }]
        );
    }

    #[test]
    fn leaving_the_openrouter_picker_forgets_the_sign_in() {
        let mut setup = Setup::new(false);
        setup.key(key(KeyCode::Char('3')));
        setup.key(key(KeyCode::Char('y')));
        setup.models_listed(Ok(vec![openrouter_model("m", true, false)]));
        assert_eq!(setup.key(key(KeyCode::Esc)).effects, vec![Effect::CancelSignIn]);
    }

    #[test]
    fn anthropic_signs_in_by_subscription_or_console_and_pastes_its_code() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('4')));
        assert!(matches!(setup.step, Step::AnthropicChoice { selected: 0 }));
        setup.key(key(KeyCode::Down));
        assert_eq!(
            setup.key(key(KeyCode::Enter)).effects,
            vec![Effect::StartSignIn(SignInKind::Anthropic(anthropic::Mode::Console))]
        );
        let Step::SigningIn(wait) = &setup.step else { panic!("signing in") };
        assert!(wait.pastes_code() && wait.masked().is_empty());

        setup.sign_in_started("https://platform.claude.com/oauth/authorize?x".into(), false);
        assert!(setup.key(key(KeyCode::Enter)).effects.is_empty(), "no code yet");
        assert!(matches!(setup.state(), Some(SetupState::Failed(m)) if m.contains("Paste the code")));
        type_text(&mut setup, "the-code#the-state");
        assert_eq!(
            setup.key(key(KeyCode::Enter)).effects,
            vec![Effect::FinishSignIn(Secret::new("the-code#the-state"))]
        );
        assert_eq!(setup.state(), Some(&SetupState::Checking));

        setup.failed("that code is from another sign-in");
        assert_eq!(setup.key(key(KeyCode::Esc)).effects, vec![Effect::CancelSignIn]);
        assert!(matches!(setup.step, Step::AnthropicChoice { .. }), "back to the method");
    }

    #[test]
    fn a_pasted_code_goes_into_the_anthropic_sign_in() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('4')));
        setup.key(key(KeyCode::Enter));
        setup.paste("abc#def\n");
        let Step::SigningIn(wait) = &setup.step else { panic!("signing in") };
        assert_eq!(wait.code.as_str(), "abc#def");
    }

    #[test]
    fn a_filter_that_matches_nothing_says_so() {
        let mut setup = Setup::local(false, LM_STUDIO_URL);
        setup.key(key(KeyCode::Enter));
        setup.models_listed(Ok(vec![model("qwen3-8b", None)]));
        setup.key(key(KeyCode::Char('z')));
        assert!(setup.key(key(KeyCode::Enter)).effects.is_empty());
        assert_eq!(setup.state(), Some(&SetupState::Failed("No model matches what you typed.".into())));
    }

    #[test]
    fn without_a_keychain_the_encrypted_file_is_offered_and_its_passphrase_typed_twice() {
        let mut setup = Setup::vault("no Secret Service", "/data/breacher/accounts.enc", false);
        assert!(matches!(&setup.step, Step::Vault(f) if f.stage == VaultStage::Offer));
        type_text(&mut setup, "abc");
        assert!(matches!(&setup.step, Step::Vault(f) if f.stage == VaultStage::Offer), "only y or enter agrees");
        setup.key(key(KeyCode::Char('y')));
        assert!(matches!(&setup.step, Step::Vault(f) if f.stage == VaultStage::Create));

        type_text(&mut setup, "short");
        assert!(setup.key(key(KeyCode::Enter)).effects.is_empty());
        assert!(matches!(setup.state(), Some(SetupState::Failed(m)) if m.contains("at least 8")));
        type_text(&mut setup, "-enough");
        setup.key(key(KeyCode::Enter));
        let Step::Vault(form) = &setup.step else { panic!() };
        assert!(form.confirming);
        assert_eq!(form.masked(), "", "the second field starts empty");
        type_text(&mut setup, "short-enougX");
        assert!(setup.key(key(KeyCode::Enter)).effects.is_empty(), "they differ");
        let Step::Vault(form) = &setup.step else { panic!() };
        assert!(!form.confirming && form.masked().is_empty(), "both are typed again");

        type_text(&mut setup, "short-enough");
        setup.key(key(KeyCode::Enter));
        type_text(&mut setup, "short-enough");
        assert_eq!(
            setup.key(key(KeyCode::Enter)).effects,
            vec![Effect::UseVault { passphrase: Secret::new("short-enough"), create: true }]
        );
        assert_eq!(setup.state(), Some(&SetupState::Checking));
    }

    #[test]
    fn an_existing_file_asks_for_its_passphrase_and_a_wrong_one_starts_over() {
        let mut setup = Setup::vault("no Secret Service", "/data/breacher/accounts.enc", true);
        assert!(setup.key(key(KeyCode::Enter)).effects.is_empty(), "nothing typed yet");
        type_text(&mut setup, "my passphrase");
        let Step::Vault(form) = &setup.step else { panic!() };
        assert_eq!(form.masked(), "•".repeat(13), "bullets only");
        assert_eq!(
            setup.key(key(KeyCode::Enter)).effects,
            vec![Effect::UseVault { passphrase: Secret::new("my passphrase"), create: false }]
        );
        setup.failed("the passphrase is wrong");
        let Step::Vault(form) = &setup.step else { panic!() };
        assert!(form.masked().is_empty(), "the field is cleared");
        assert!(matches!(setup.state(), Some(SetupState::Failed(m)) if m.contains("wrong")));
    }

    #[test]
    fn a_file_found_next_to_a_working_keychain_is_moved_in_or_kept_never_ignored_silently() {
        let mut found = Setup::vault_found("/data/breacher/accounts.enc");
        type_text(&mut found, "zz");
        assert!(matches!(&found.step, Step::Vault(f) if f.stage == VaultStage::Found), "only m, f or esc");
        found.key(key(KeyCode::Char('m')));
        type_text(&mut found, "the passphrase");
        assert_eq!(
            found.key(key(KeyCode::Enter)).effects,
            vec![Effect::ImportVault { passphrase: Secret::new("the passphrase") }]
        );
        found.failed("the passphrase is wrong");
        found.key(key(KeyCode::Esc));
        assert!(matches!(&found.step, Step::Vault(f) if f.stage == VaultStage::Found), "esc goes back to the choice");
        found.key(key(KeyCode::Char('f')));
        type_text(&mut found, "the passphrase");
        assert_eq!(
            found.key(key(KeyCode::Enter)).effects,
            vec![Effect::UseVault { passphrase: Secret::new("the passphrase"), create: false }]
        );
        let mut leave = Setup::vault_found("f");
        assert_eq!(leave.key(key(KeyCode::Esc)).effects, vec![Effect::KeepKeychain]);
    }

    #[test]
    fn esc_goes_on_without_the_file_or_back_to_the_offer() {
        let mut offer = Setup::vault("x", "f", false);
        assert_eq!(offer.key(key(KeyCode::Esc)).effects, vec![Effect::SkipVault]);
        let mut unlock = Setup::vault("x", "f", true);
        assert_eq!(unlock.key(key(KeyCode::Esc)).effects, vec![Effect::SkipVault]);
        let mut create = Setup::vault("x", "f", false);
        create.key(key(KeyCode::Char('y')));
        type_text(&mut create, "something");
        assert!(create.key(key(KeyCode::Esc)).effects.is_empty());
        assert!(matches!(&create.step, Step::Vault(f) if f.stage == VaultStage::Offer && f.masked().is_empty()));
    }

    #[test]
    fn a_key_provider_lists_its_models_with_the_key_and_saves_the_one_picked() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('5')));
        assert!(matches!(&setup.step, Step::Key(f) if f.provider == Some(crate::providers::GEMINI)));
        type_text(&mut setup, "AIza-key-0123");
        let key_secret = Secret::new("AIza-key-0123");
        assert_eq!(
            setup.key(key(KeyCode::Enter)).effects,
            vec![Effect::ListKeyModels { provider: crate::providers::GEMINI, url: None, key: key_secret.clone() }]
        );
        setup.models_listed(Ok(vec![model("gemini-3.8-flash", None), model("no-tools", Some(false))]));
        let Step::Pick(picker) = &setup.step else { panic!("the picker") };
        assert_eq!(picker.models.len(), 1, "a model that can't use tools is left out");
        assert_eq!(
            setup.key(key(KeyCode::Enter)).effects,
            vec![Effect::SaveKeyProvider {
                provider: crate::providers::GEMINI,
                url: None,
                key: key_secret,
                model: "gemini-3.8-flash".into()
            }]
        );
        setup.failed("nope");
        setup.key(key(KeyCode::Esc));
        let Step::Key(form) = &setup.step else { panic!("back to the key") };
        assert_eq!(form.masked(), "", "the key is typed again, never shown");
        setup.key(key(KeyCode::Esc));
        assert!(matches!(setup.step, Step::Choose { selected: 4 }));
    }

    #[test]
    fn a_custom_server_asks_for_its_url_then_its_key() {
        let mut setup = Setup::new(true);
        setup.key(key(KeyCode::Char('9')));
        assert!(matches!(&setup.step, Step::LocalUrl(f) if f.custom && f.url == "https://"));
        type_text(&mut setup, "llm.example.com/v1");
        assert!(setup.key(key(KeyCode::Enter)).effects.is_empty(), "nothing is checked before the key");
        let Step::Key(form) = &setup.step else { panic!("the key") };
        assert_eq!(form.url.as_deref(), Some("https://llm.example.com/v1"));
        type_text(&mut setup, "sk-x-1234");
        let effects = setup.key(key(KeyCode::Enter)).effects;
        assert!(
            matches!(&effects[..], [Effect::ListKeyModels { url: Some(u), .. }] if u == "https://llm.example.com/v1")
        );
        setup.models_listed(Ok(vec![model("m", None)]));
        let effects = setup.key(key(KeyCode::Enter)).effects;
        assert!(matches!(&effects[..], [Effect::SaveKeyProvider { url: Some(_), model, .. }] if model == "m"));
        setup.failed("x");
        setup.key(key(KeyCode::Esc));
        setup.key(key(KeyCode::Esc));
        assert!(matches!(&setup.step, Step::LocalUrl(f) if f.custom), "back through the key to the URL");
    }

    #[test]
    fn a_cloud_is_chosen_filled_in_and_left_back_to_its_row() {
        let mut setup = Setup::new(false);
        // Bedrock is the eleventh choice: past the digits, so it is reached with the arrows.
        for _ in 0..10 {
            setup.key(key(KeyCode::Down));
        }
        setup.key(key(KeyCode::Enter));
        let Step::Cloud(form) = &setup.step else { panic!("Bedrock's form") };
        assert_eq!(form.kind, crate::cloud::CloudKind::Bedrock);
        setup.key(key(KeyCode::Esc));
        assert!(matches!(setup.step, Step::Choose { selected: 10 }), "back on its row");
        for _ in 0..2 {
            setup.key(key(KeyCode::Down));
        }
        setup.key(key(KeyCode::Enter));
        let Step::Cloud(form) = &setup.step else { panic!() };
        assert_eq!(form.kind, crate::cloud::CloudKind::Azure);
        setup.failed("az gave no credentials");
        assert_eq!(setup.state(), Some(&SetupState::Failed("az gave no credentials".into())));
    }
}
