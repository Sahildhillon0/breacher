//! The accounts screen (`/connect`, D-106; `/model` opens its model picker alone): every account with its model, what it has used and
//! whether sessions start with it; from here the user switches the session to another account,
//! makes one the default, pins one to this directory, renames or removes one, or adds one
//! (the setup screen). No I/O here: the TUI loop reads and changes the accounts, and feeds the
//! answers back.

use breacher_contracts::AccountRef;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::types_text;
use crate::setup::{ModelPicker, SetupState, Source};
use crate::wiring::{AccountRow, Overview};

/// The longest label an account can be given here.
const LABEL_MAX: usize = 64;

/// What a key on the screen asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountsKey {
    Nothing,
    Close,
    /// Open the setup screen to add an account.
    Add,
    /// Think with this account in this session, from the next turn on.
    Switch(AccountRef),
    /// Start sessions with this account.
    MakeDefault(AccountRef),
    /// Pin this account to the directory Breacher runs in; `None` unpins.
    Pin(Option<AccountRef>),
    Rename {
        account: AccountRef,
        label: String,
    },
    Remove(AccountRef),
    /// Open a local account's model profile (#13).
    EditProfile(AccountRef),
    /// List this account's models, to change its model.
    ListModels(AccountRef),
    /// Think with this model on the account from the next turn on.
    SaveModel {
        account: AccountRef,
        model: String,
    },
}

/// What the keys are doing.
#[derive(Debug, Clone)]
pub(crate) enum Mode {
    List,
    /// Typing a new label for the selected account.
    Renaming(String),
    /// Asking before removing the selected account.
    ConfirmRemove,
    /// Waiting for the selected account's models.
    LoadingModel(AccountRef),
    /// Choosing a new model for the account.
    ChoosingModel(ModelPicker),
}

/// The screen's state.
#[derive(Debug)]
pub(crate) struct AccountsView {
    /// `None` while loading; `Err` when the accounts couldn't be read.
    overview: Option<Result<Overview, String>>,
    pub(crate) selected: usize,
    /// The account the open session thinks with.
    pub(crate) in_use: Option<AccountRef>,
    /// The account a switch was sent for, until the session confirms it (D-104): it is about to
    /// be in use, so it can't be renamed or removed either.
    pub(crate) pending: Option<AccountRef>,
    pub(crate) mode: Mode,
    /// What the last change did, or why it failed (`false`).
    pub(crate) message: Option<(String, bool)>,
    /// Opened by `/model` for the account in use: leaving or finishing the picker closes the
    /// screen instead of going back to the list.
    pub(crate) only_model: bool,
}

impl AccountsView {
    pub(crate) fn new(in_use: Option<AccountRef>) -> Self {
        Self { overview: None, selected: 0, in_use, pending: None, mode: Mode::List, message: None, only_model: false }
    }

    /// The model picker for `account` alone (`/model`), waiting for its models.
    pub(crate) fn model_for(account: AccountRef) -> Self {
        Self { mode: Mode::LoadingModel(account.clone()), only_model: true, ..Self::new(Some(account)) }
    }

    /// The accounts arrived, or why not. The selection stays on the same account if it can.
    pub(crate) fn listed(&mut self, result: Result<Overview, String>) {
        // The first time, the account in use; after a change, the one that was selected.
        let was = if self.overview.is_none() { self.in_use.clone() } else { self.selected_account() };
        self.overview = Some(result);
        if let Some(was) = was {
            if let Some(i) = self.rows().iter().position(|r| r.info.account == was) {
                self.selected = i;
            }
        }
        self.selected = self.selected.min(self.rows().len().saturating_sub(1));
    }

    pub(crate) fn loading(&self) -> bool {
        self.overview.is_none()
    }

    pub(crate) fn error(&self) -> Option<&str> {
        match &self.overview {
            Some(Err(why)) => Some(why),
            _ => None,
        }
    }

    pub(crate) fn rows(&self) -> &[AccountRow] {
        match &self.overview {
            Some(Ok(overview)) => &overview.rows,
            _ => &[],
        }
    }

    pub(crate) fn overview(&self) -> Option<&Overview> {
        self.overview.as_ref().and_then(|o| o.as_ref().ok())
    }

    fn selected_row(&self) -> Option<&AccountRow> {
        self.rows().get(self.selected)
    }

    fn selected_account(&self) -> Option<AccountRef> {
        self.selected_row().map(|r| r.info.account.clone())
    }

    fn refuse(&mut self, why: impl Into<String>) -> AccountsKey {
        self.message = Some((why.into(), false));
        AccountsKey::Nothing
    }

    /// The account's models arrived (or why not): the picker opens with the ones that can use
    /// tools (the rest can't act).
    pub(crate) fn models_arrived(
        &mut self,
        account: &AccountRef,
        result: Result<Vec<breacher_brain::ModelInfo>, String>,
    ) {
        // The user may have left the listing while it ran.
        if !matches!(self.mode, Mode::LoadingModel(_)) {
            return;
        }
        let models = match result {
            Ok(models) => models.into_iter().filter(|m| m.supports_tools != Some(false)).collect::<Vec<_>>(),
            Err(why) => {
                self.mode = Mode::List;
                self.message = Some((why, false));
                return;
            }
        };
        if models.is_empty() {
            self.mode = Mode::List;
            self.message = Some((format!("{account} offers no model that can use tools."), false));
            return;
        }
        self.mode = Mode::ChoosingModel(ModelPicker::new(Source::Account(account.clone()), String::new(), models));
    }

    /// Saving the chosen model failed: the picker stays open with the reason, to choose again.
    pub(crate) fn model_failed(&mut self, why: String) {
        if let Mode::ChoosingModel(picker) = &mut self.mode {
            picker.state = SetupState::Failed(why);
        } else {
            self.message = Some((why, false));
        }
    }

    /// Pasted text, for the field being typed in; without one it does nothing.
    pub(crate) fn paste(&mut self, text: &str) {
        match &mut self.mode {
            Mode::Renaming(label) => {
                let room = LABEL_MAX.saturating_sub(label.chars().count());
                label.extend(text.chars().take(room));
            }
            Mode::ChoosingModel(picker) => {
                picker.filter.push_str(text);
                picker.selected = 0;
            }
            Mode::List | Mode::ConfirmRemove | Mode::LoadingModel(_) => {}
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> AccountsKey {
        match &mut self.mode {
            Mode::Renaming(label) => {
                match key.code {
                    KeyCode::Esc => self.mode = Mode::List,
                    KeyCode::Backspace => {
                        label.pop();
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => label.clear(),
                    KeyCode::Enter => {
                        let label = label.trim().to_string();
                        self.mode = Mode::List;
                        let Some(account) = self.selected_account() else { return AccountsKey::Nothing };
                        if label.is_empty() || label == account.account {
                            return AccountsKey::Nothing;
                        }
                        return AccountsKey::Rename { account, label };
                    }
                    KeyCode::Char(c) if types_text(&key) && label.chars().count() < LABEL_MAX => label.push(c),
                    _ => {}
                }
                return AccountsKey::Nothing;
            }
            Mode::ConfirmRemove => {
                self.mode = Mode::List;
                return match (key.code, self.selected_account()) {
                    (KeyCode::Char('y' | 'Y'), Some(account)) => AccountsKey::Remove(account),
                    _ => AccountsKey::Nothing,
                };
            }
            // The listing is quick; esc leaves it while it runs.
            Mode::LoadingModel(_) => {
                if key.code == KeyCode::Esc {
                    if self.only_model {
                        return AccountsKey::Close;
                    }
                    self.mode = Mode::List;
                }
                return AccountsKey::Nothing;
            }
            Mode::ChoosingModel(picker) => {
                match key.code {
                    KeyCode::Esc if self.only_model => return AccountsKey::Close,
                    KeyCode::Esc => self.mode = Mode::List,
                    KeyCode::Up => picker.selected = picker.selected.saturating_sub(1),
                    KeyCode::Down => {
                        picker.selected = (picker.selected + 1).min(picker.visible().len().saturating_sub(1))
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        picker.filter.clear();
                        picker.selected = 0;
                    }
                    KeyCode::Char(c) if types_text(&key) => {
                        picker.filter.push(c);
                        picker.selected = 0;
                    }
                    KeyCode::Backspace => {
                        picker.filter.pop();
                        picker.selected = 0;
                    }
                    KeyCode::Enter => {
                        let Some(model) = picker.visible().get(picker.selected).map(|m| m.id.clone()) else {
                            picker.state = SetupState::Failed("No model matches what you typed.".into());
                            return AccountsKey::Nothing;
                        };
                        let Source::Account(account) = picker.source.clone() else {
                            unreachable!("the accounts screen picks a model for an account")
                        };
                        picker.state = SetupState::Checking;
                        return AccountsKey::SaveModel { account, model };
                    }
                    _ => {}
                }
                return AccountsKey::Nothing;
            }
            Mode::List => {}
        }
        self.message = None;
        let Some(row) = self.selected_row().cloned() else {
            return match key.code {
                KeyCode::Esc => AccountsKey::Close,
                KeyCode::Char('a') => AccountsKey::Add,
                _ => AccountsKey::Nothing,
            };
        };
        let account = row.info.account.clone();
        let in_use = self.in_use.as_ref() == Some(&account);
        let pending = self.pending.as_ref() == Some(&account);
        match key.code {
            KeyCode::Esc => AccountsKey::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                AccountsKey::Nothing
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(self.rows().len().saturating_sub(1));
                AccountsKey::Nothing
            }
            KeyCode::Char('a') => AccountsKey::Add,
            KeyCode::Char('m') => {
                self.mode = Mode::LoadingModel(account.clone());
                AccountsKey::ListModels(account)
            }
            KeyCode::Char('e') if account.provider.as_str() == "local" => AccountsKey::EditProfile(account),
            KeyCode::Char('e') => {
                self.refuse("Only local models have a profile; hosted ones run as their provider sets.")
            }
            KeyCode::Enter if in_use => self.refuse(format!("This session already uses {account}.")),
            KeyCode::Enter if pending => self.refuse(format!("The session switches to {account} when its turn ends.")),
            KeyCode::Char('r' | 'x') if pending => self.refuse(format!(
                "The session switches to {account} when its turn ends: it can't be renamed or removed until then."
            )),
            KeyCode::Enter => AccountsKey::Switch(account),
            KeyCode::Char('d') if row.default => self.refuse(format!("Sessions already start with {account}.")),
            KeyCode::Char('d') => AccountsKey::MakeDefault(account),
            KeyCode::Char('p') if row.pinned_here => AccountsKey::Pin(None),
            KeyCode::Char('p') => AccountsKey::Pin(Some(account)),
            KeyCode::Char('r') if row.env => {
                self.refuse(format!("{account} comes from an environment variable and can't be renamed."))
            }
            // The session asks for its account's key by name on every request.
            KeyCode::Char('r') if in_use => {
                self.refuse(format!("This session uses {account}: switch to another account to rename it."))
            }
            KeyCode::Char('r') => {
                self.mode = Mode::Renaming(account.account);
                AccountsKey::Nothing
            }
            KeyCode::Char('x') if row.env => {
                self.refuse(format!("{account} comes from an environment variable: unset the variable to remove it."))
            }
            KeyCode::Char('x') if in_use => {
                self.refuse(format!("This session uses {account}: switch to another account first."))
            }
            KeyCode::Char('x') => {
                self.mode = Mode::ConfirmRemove;
                AccountsKey::Nothing
            }
            _ => AccountsKey::Nothing,
        }
    }
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{AccountInfo, AuthMethod};

    use super::*;
    use crate::app::tests::key;

    fn row(provider: &str, label: &str) -> AccountRow {
        AccountRow {
            info: AccountInfo {
                account: AccountRef::new(provider, label),
                method: AuthMethod::ApiKey,
                is_default: false,
                hint: Some("1234".into()),
            },
            model: Some("m".into()),
            usage: None,
            default: false,
            pinned_here: false,
            env: label == "env",
        }
    }

    fn view(rows: Vec<AccountRow>, in_use: &AccountRef) -> AccountsView {
        let mut view = AccountsView::new(Some(in_use.clone()));
        view.listed(Ok(Overview { rows, gone: vec![], problems: vec![] }));
        view
    }

    #[test]
    fn enter_switches_d_makes_default_p_pins_and_a_adds() {
        let (home, work) = (AccountRef::new("gemini", "home"), AccountRef::new("gemini", "work"));
        let mut rows = vec![row("gemini", "home"), row("gemini", "work")];
        rows[1].pinned_here = true;
        let mut view = view(rows, &home);
        assert_eq!(view.key(key(KeyCode::Enter)), AccountsKey::Nothing, "the one in use");
        assert!(view.message.as_ref().is_some_and(|(m, ok)| m.contains("already uses") && !ok));
        view.key(key(KeyCode::Down));
        assert_eq!(view.key(key(KeyCode::Enter)), AccountsKey::Switch(work.clone()));
        assert_eq!(view.key(key(KeyCode::Char('d'))), AccountsKey::MakeDefault(work.clone()));
        assert_eq!(view.key(key(KeyCode::Char('p'))), AccountsKey::Pin(None), "pinned here: p unpins");
        view.key(key(KeyCode::Up));
        assert_eq!(view.key(key(KeyCode::Char('p'))), AccountsKey::Pin(Some(home)));
        assert_eq!(view.key(key(KeyCode::Char('a'))), AccountsKey::Add);
        assert_eq!(view.key(key(KeyCode::Esc)), AccountsKey::Close);
    }

    #[test]
    fn rename_takes_a_label_and_remove_asks_first() {
        let home = AccountRef::new("gemini", "home");
        let mut view = view(vec![row("gemini", "home"), row("openai", "default")], &home);
        view.key(key(KeyCode::Char('r')));
        assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("to rename it")), "not the one in use");
        let mut view = self::view(vec![row("gemini", "home"), row("openai", "default")], &AccountRef::new("x", "y"));
        view.key(key(KeyCode::Char('r')));
        assert!(matches!(view.mode, Mode::Renaming(ref label) if label == "home"));
        view.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        for c in "job".chars() {
            view.key(key(KeyCode::Char(c)));
        }
        assert_eq!(view.key(key(KeyCode::Enter)), AccountsKey::Rename { account: home.clone(), label: "job".into() });

        let mut view = self::view(vec![row("gemini", "home"), row("openai", "default")], &home);
        assert_eq!(view.key(key(KeyCode::Char('x'))), AccountsKey::Nothing);
        assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("switch to another account first")));
        view.key(key(KeyCode::Down));
        view.key(key(KeyCode::Char('x')));
        assert!(matches!(view.mode, Mode::ConfirmRemove));
        assert_eq!(view.key(key(KeyCode::Char('n'))), AccountsKey::Nothing, "anything but y keeps it");
        view.key(key(KeyCode::Char('x')));
        assert_eq!(view.key(key(KeyCode::Char('y'))), AccountsKey::Remove(AccountRef::new("openai", "default")));
    }

    #[test]
    fn an_environment_account_is_neither_renamed_nor_removed_here() {
        let home = AccountRef::new("anthropic", "default");
        let mut view = view(vec![row("gemini", "env")], &home);
        assert_eq!(view.key(key(KeyCode::Char('r'))), AccountsKey::Nothing);
        assert_eq!(view.key(key(KeyCode::Char('x'))), AccountsKey::Nothing);
        assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("unset the variable")));
        assert!(matches!(view.mode, Mode::List));
    }

    #[test]
    fn an_account_being_switched_to_can_be_neither_renamed_nor_removed() {
        let mut view = view(vec![row("gemini", "home"), row("gemini", "work")], &AccountRef::new("gemini", "home"));
        view.pending = Some(AccountRef::new("gemini", "work"));
        view.key(key(KeyCode::Down));
        for c in ['x', 'r'] {
            assert_eq!(view.key(key(KeyCode::Char(c))), AccountsKey::Nothing);
            assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("when its turn ends")), "{c}");
            assert!(matches!(view.mode, Mode::List));
        }
    }

    #[test]
    fn m_lists_an_accounts_models_and_the_picker_saves_one() {
        let home = AccountRef::new("anthropic", "default");
        let mut view = view(vec![row("anthropic", "default")], &home);
        assert_eq!(view.key(key(KeyCode::Char('m'))), AccountsKey::ListModels(home.clone()));
        assert!(matches!(view.mode, Mode::LoadingModel(ref account) if account == &home));
        // The list arrives: models that can't call tools are left out.
        let model = |id: &str, tools| breacher_brain::ModelInfo { id: id.into(), supports_tools: tools, free: None };
        view.models_arrived(&home, Ok(vec![model("claude-opus-5-5", None), model("embedding", Some(false))]));
        assert!(matches!(view.mode, Mode::ChoosingModel(_)));
        // Type to narrow, then enter chooses.
        for c in "opus".chars() {
            view.key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            view.key(key(KeyCode::Enter)),
            AccountsKey::SaveModel { account: home.clone(), model: "claude-opus-5-5".into() }
        );
        // A failed save keeps the picker open with the reason.
        view.model_failed("Anthropic refused it".into());
        assert!(matches!(&view.mode, Mode::ChoosingModel(picker) if matches!(picker.state, SetupState::Failed(_))));
        // Esc goes back to the list.
        view.key(key(KeyCode::Esc));
        assert!(matches!(view.mode, Mode::List));
    }

    #[test]
    fn a_model_list_that_fails_or_is_empty_says_so_and_stays_on_the_list() {
        let home = AccountRef::new("anthropic", "default");
        for result in [
            Err("the network is down".to_string()),
            Ok(vec![breacher_brain::ModelInfo { id: "embed".into(), supports_tools: Some(false), free: None }]),
        ] {
            let mut view = view(vec![row("anthropic", "default")], &home);
            view.key(key(KeyCode::Char('m')));
            view.models_arrived(&home, result);
            assert!(matches!(view.mode, Mode::List));
            assert!(view.message.as_ref().is_some_and(|(_, ok)| !ok));
        }
        // Leaving the listing before the answer arrives ignores it.
        let mut view = view(vec![row("anthropic", "default")], &home);
        view.key(key(KeyCode::Char('m')));
        view.key(key(KeyCode::Esc));
        view.models_arrived(
            &home,
            Ok(vec![breacher_brain::ModelInfo { id: "claude-opus-5-5".into(), supports_tools: None, free: None }]),
        );
        assert!(matches!(view.mode, Mode::List));
    }

    #[test]
    fn the_screen_opens_on_the_account_in_use() {
        let view =
            view(vec![row("anthropic", "default"), row("gemini", "default")], &AccountRef::new("gemini", "default"));
        assert_eq!(view.selected, 1);
    }

    #[test]
    fn the_selection_stays_on_its_account_when_the_list_changes() {
        let home = AccountRef::new("anthropic", "default");
        let mut view = view(vec![row("gemini", "a"), row("gemini", "b")], &home);
        view.key(key(KeyCode::Down));
        view.listed(Ok(Overview {
            rows: vec![row("gemini", "0"), row("gemini", "a"), row("gemini", "b")],
            gone: vec![],
            problems: vec![],
        }));
        assert_eq!(view.selected, 2);
    }
}
