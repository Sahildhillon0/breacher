//! A local model's profile (`e` on the accounts screen, #13, D-110): what the server has the
//! model loaded with, the preset for it, and each setting, edited in place and saved with `s`.
//! No I/O here: the TUI loop reads and saves, and feeds the answers back.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use breacher_brain::{EFFORTS, MAX_EXTRA_INSTRUCTIONS, Profile, ToolMode};
use breacher_contracts::AccountRef;

use crate::app::types_text;
use crate::wiring::ProfileData;

/// One setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Context,
    Output,
    Temperature,
    TopP,
    Tools,
    Effort,
    Parallel,
    Extra,
    Timeout,
}

pub(crate) const FIELDS: [Field; 9] = [
    Field::Context,
    Field::Output,
    Field::Temperature,
    Field::TopP,
    Field::Tools,
    Field::Effort,
    Field::Parallel,
    Field::Extra,
    Field::Timeout,
];

impl Field {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Context => "Context window (tokens, at most)",
            Self::Output => "Output limit (tokens)",
            Self::Temperature => "Temperature",
            Self::TopP => "Top-p",
            Self::Tools => "Tool calls",
            Self::Effort => "Reasoning effort",
            Self::Parallel => "Parallel tool calls",
            Self::Extra => "Extra instructions",
            Self::Timeout => "Timeout (seconds)",
        }
    }

    /// Typed in, rather than chosen from a few.
    fn typed(self) -> bool {
        !matches!(self, Self::Tools | Self::Effort | Self::Parallel)
    }

    /// The setting as shown; unset is the server's (or the model's) own.
    pub(crate) fn value(self, profile: &Profile) -> String {
        let or_default = |value: Option<String>| value.unwrap_or_else(|| "server default".into());
        match self {
            Self::Context => or_default(profile.context_window.map(|n| n.to_string())),
            Self::Output => or_default(profile.max_output_tokens.map(|n| n.to_string())),
            Self::Temperature => or_default(profile.temperature.map(|t| t.to_string())),
            Self::TopP => or_default(profile.top_p.map(|p| p.to_string())),
            Self::Tools => match profile.tool_mode {
                ToolMode::Native => "native".into(),
                ToolMode::Prompted => "prompted (JSON in the answer)".into(),
            },
            Self::Effort => or_default(profile.reasoning_effort.clone()),
            Self::Parallel => or_default(profile.parallel_tool_calls.map(|on| if on { "on" } else { "off" }.into())),
            Self::Extra => profile.extra_instructions.clone().unwrap_or_else(|| "none".into()),
            Self::Timeout => or_default(profile.timeout_secs.map(|s| s.to_string())),
        }
    }

    /// Sets it from typed text; empty unsets it. `Err` says why the text isn't a value.
    fn set(self, profile: &mut Profile, text: &str) -> Result<(), String> {
        let text = text.trim();
        let number = |what: &str| -> Result<Option<u64>, String> {
            if text.is_empty() {
                return Ok(None);
            }
            text.parse().map(Some).map_err(|_| format!("{what} must be a whole number"))
        };
        let decimal = |what: &str| -> Result<Option<f64>, String> {
            if text.is_empty() {
                return Ok(None);
            }
            text.parse().map(Some).map_err(|_| format!("{what} must be a number, like 0.7"))
        };
        match self {
            Self::Context => profile.context_window = number("the context window")?,
            Self::Output => {
                profile.max_output_tokens = number("the output limit")?
                    .map(|n| u32::try_from(n).map_err(|_| "the output limit is too large".to_string()))
                    .transpose()?;
            }
            Self::Temperature => profile.temperature = decimal("the temperature")?,
            Self::TopP => profile.top_p = decimal("top-p")?,
            Self::Extra => profile.extra_instructions = (!text.is_empty()).then(|| text.to_string()),
            Self::Timeout => profile.timeout_secs = number("the timeout")?,
            Self::Tools | Self::Effort | Self::Parallel => {}
        }
        Ok(())
    }

    /// Steps a setting chosen from a few to its next choice.
    fn cycle(self, profile: &mut Profile) {
        match self {
            Self::Tools => {
                profile.tool_mode = match profile.tool_mode {
                    ToolMode::Native => ToolMode::Prompted,
                    ToolMode::Prompted => ToolMode::Native,
                };
            }
            Self::Effort => {
                let at = profile.reasoning_effort.as_deref().and_then(|e| EFFORTS.iter().position(|x| *x == e));
                profile.reasoning_effort = match at {
                    None => Some(EFFORTS[0].into()),
                    Some(i) if i + 1 < EFFORTS.len() => Some(EFFORTS[i + 1].into()),
                    Some(_) => None,
                };
            }
            Self::Parallel => {
                profile.parallel_tool_calls = match profile.parallel_tool_calls {
                    None => Some(true),
                    Some(true) => Some(false),
                    Some(false) => None,
                };
            }
            _ => {}
        }
    }

    fn clear(self, profile: &mut Profile) {
        match self {
            Self::Context => profile.context_window = None,
            Self::Output => profile.max_output_tokens = None,
            Self::Temperature => profile.temperature = None,
            Self::TopP => profile.top_p = None,
            Self::Tools => profile.tool_mode = ToolMode::Native,
            Self::Effort => profile.reasoning_effort = None,
            Self::Parallel => profile.parallel_tool_calls = None,
            Self::Extra => profile.extra_instructions = None,
            Self::Timeout => profile.timeout_secs = None,
        }
    }
}

/// What a key on the profile screen asks for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProfileKey {
    Nothing,
    /// Back to the accounts screen, nothing saved.
    Close,
    Save(AccountRef, Profile),
}

/// The screen's state.
#[derive(Debug)]
pub(crate) struct ProfileView {
    pub(crate) data: ProfileData,
    /// The profile as edited so far.
    pub(crate) draft: Profile,
    pub(crate) selected: usize,
    /// Text being typed for the selected setting.
    pub(crate) editing: Option<String>,
    /// What the last key did, or why not (`false`).
    pub(crate) message: Option<(String, bool)>,
}

impl ProfileView {
    pub(crate) fn new(data: ProfileData) -> Self {
        let draft = data.profile.clone();
        Self { data, draft, selected: 0, editing: None, message: None }
    }

    pub(crate) fn field(&self) -> Field {
        FIELDS[self.selected]
    }

    pub(crate) fn changed(&self) -> bool {
        self.draft != self.data.profile
    }

    /// Pasted text, for the setting being typed; without one it does nothing.
    pub(crate) fn paste(&mut self, text: &str) {
        if let Some(editing) = self.editing.as_mut() {
            let room = MAX_EXTRA_INSTRUCTIONS.saturating_sub(editing.chars().count());
            editing.extend(text.chars().take(room));
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> ProfileKey {
        if let Some(text) = self.editing.as_mut() {
            match key.code {
                KeyCode::Esc => self.editing = None,
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => text.clear(),
                KeyCode::Enter => {
                    let text = self.editing.take().unwrap_or_default();
                    let before = self.draft.clone();
                    self.message = match self.field().set(&mut self.draft, &text).and_then(|()| self.draft.check()) {
                        Ok(()) => None,
                        Err(why) => {
                            // Not kept: the draft goes back to what it was.
                            self.draft = before;
                            Some((why, false))
                        }
                    };
                }
                KeyCode::Char(c) if types_text(&key) && text.chars().count() < MAX_EXTRA_INSTRUCTIONS => text.push(c),
                _ => {}
            }
            return ProfileKey::Nothing;
        }
        self.message = None;
        match key.code {
            KeyCode::Esc => return ProfileKey::Close,
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(FIELDS.len() - 1),
            KeyCode::Enter | KeyCode::Char(' ') if !self.field().typed() => self.field().cycle(&mut self.draft),
            KeyCode::Enter => self.editing = Some(raw(self.field(), &self.draft)),
            KeyCode::Char('d') => self.field().clear(&mut self.draft),
            KeyCode::Char('p') => match &self.data.preset {
                Some((name, preset)) => {
                    self.draft = preset.clone();
                    self.message = Some((format!("The {name} preset is filled in; s saves it."), true));
                }
                None => self.message = Some((format!("There is no preset for {}.", self.data.model), false)),
            },
            KeyCode::Char('s') => {
                return match self.draft.check() {
                    Ok(()) => ProfileKey::Save(self.data.account.clone(), self.draft.clone()),
                    Err(why) => {
                        self.message = Some((why, false));
                        ProfileKey::Nothing
                    }
                };
            }
            _ => {}
        }
        ProfileKey::Nothing
    }
}

/// The setting as text to edit: empty when unset.
fn raw(field: Field, profile: &Profile) -> String {
    match field {
        Field::Extra => profile.extra_instructions.clone().unwrap_or_default(),
        field if field.value(profile) == "server default" => String::new(),
        field => field.value(profile),
    }
}

#[cfg(test)]
mod tests {
    use breacher_brain::ServerContext;

    use super::*;
    use crate::app::tests::key;

    fn view(preset: bool) -> ProfileView {
        ProfileView::new(ProfileData {
            account: AccountRef::new("local", "default"),
            model: "openai/gpt-oss-20b".into(),
            profile: Profile::default(),
            preset: preset.then(|| breacher_brain::preset("openai/gpt-oss-20b").unwrap()),
            context: Ok(ServerContext::Loaded(8_192)),
        })
    }

    fn typed(view: &mut ProfileView, text: &str) {
        view.key(key(KeyCode::Enter));
        for c in text.chars() {
            view.key(key(KeyCode::Char(c)));
        }
        view.key(key(KeyCode::Enter));
    }

    #[test]
    fn settings_are_typed_or_chosen_and_saved_with_s() {
        let mut view = view(true);
        typed(&mut view, "16384");
        assert_eq!(view.draft.context_window, Some(16_384));
        view.key(key(KeyCode::Down));
        view.key(key(KeyCode::Down));
        typed(&mut view, "0.7");
        assert_eq!(view.draft.temperature, Some(0.7));
        for _ in 0..2 {
            view.key(key(KeyCode::Down));
        }
        assert_eq!(view.field(), Field::Tools);
        view.key(key(KeyCode::Enter));
        assert_eq!(view.draft.tool_mode, ToolMode::Prompted);
        view.key(key(KeyCode::Down));
        view.key(key(KeyCode::Char(' ')));
        assert_eq!(view.draft.reasoning_effort.as_deref(), Some("low"));
        view.key(key(KeyCode::Char('d')));
        assert_eq!(view.draft.reasoning_effort, None, "d: back to the server's own");
        assert!(view.changed());
        let ProfileKey::Save(account, saved) = view.key(key(KeyCode::Char('s'))) else { panic!() };
        assert_eq!((account.to_string(), saved), ("local:default".into(), view.draft.clone()));
    }

    #[test]
    fn a_bad_value_is_refused_and_the_old_one_kept() {
        let mut view = view(false);
        typed(&mut view, "12");
        assert_eq!(view.draft.context_window, None, "below 1024: refused");
        assert!(view.message.as_ref().is_some_and(|(m, ok)| m.contains("context window") && !ok));
        typed(&mut view, "lots");
        assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("whole number")));
        assert_eq!(view.key(key(KeyCode::Char('p'))), ProfileKey::Nothing);
        assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("no preset")));
        assert_eq!(view.key(key(KeyCode::Esc)), ProfileKey::Close);
    }

    #[test]
    fn p_fills_in_the_preset() {
        let mut view = view(true);
        view.key(key(KeyCode::Char('p')));
        assert_eq!(view.draft.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(view.draft.max_output_tokens, Some(8_192));
    }
}
