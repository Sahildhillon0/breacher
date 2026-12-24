//! Cloud accounts (D-114, D-115): Claude on Amazon Bedrock; Gemini or Claude on Google Vertex AI;
//! OpenAI models or Claude on Azure / Microsoft Foundry. The account keeps the name of the
//! user's own profile in the cloud's tool (an AWS profile, a gcloud configuration, an Entra
//! tenant); where it points (region, project, endpoint) and the model are its settings.
//!
//! The setup form is here too: no I/O, keys in and an [`Effect`] out.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use breacher_accounts::cloud::{AZURE, BEDROCK, VERTEX};
use breacher_brain::{AnthropicConfig, GeminiConfig, OpenAiConfig};
use serde::{Deserialize, Serialize};

use crate::app::{Effect, types_text};
use crate::providers::Hosting;
use crate::setup::SetupState;

/// The three clouds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloudKind {
    Bedrock,
    Vertex,
    Azure,
}

/// In the order the setup screen lists them.
pub(crate) const CLOUDS: [CloudKind; 3] = [CloudKind::Bedrock, CloudKind::Vertex, CloudKind::Azure];

impl CloudKind {
    /// The provider id its accounts are under.
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Bedrock => BEDROCK,
            Self::Vertex => VERTEX,
            Self::Azure => AZURE,
        }
    }

    /// The cloud with this provider id.
    pub(crate) fn of(provider: &str) -> Option<Self> {
        CLOUDS.into_iter().find(|kind| kind.id() == provider)
    }

    /// Its name, for the screen.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Bedrock => "Amazon Bedrock",
            Self::Vertex => "Google Vertex AI",
            Self::Azure => "Azure / Microsoft Foundry",
        }
    }

    /// What it offers and how it signs in, for the first step.
    pub(crate) fn blurb(self) -> &'static str {
        match self {
            Self::Bedrock => "Claude through your AWS profile (the aws CLI)",
            Self::Vertex => "Gemini or Claude through your gcloud sign-in",
            Self::Azure => "OpenAI models or Claude through your az sign-in",
        }
    }

    /// The tool that signs it in, and how, for the form's hint.
    pub(crate) fn sign_in(self) -> &'static str {
        match self {
            Self::Bedrock => {
                "Breacher runs `aws configure export-credentials` for the profile each time it needs keys; \
                              nothing of them is stored. Sign in with `aws sso login` or `aws configure` first."
            }
            Self::Vertex => {
                "Breacher runs `gcloud auth print-access-token` for the configuration; nothing of the token \
                             is stored. Sign in with `gcloud auth login` first."
            }
            Self::Azure => {
                "Breacher runs `az account get-access-token` for the tenant; nothing of the token is stored. \
                            Sign in with `az login` first."
            }
        }
    }
}

/// Where a cloud account points: the setting `cloud.<provider>:<label>`, as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cloud", rename_all = "snake_case")]
pub(crate) enum CloudPlace {
    Bedrock { region: String },
    Vertex { project: String, location: String },
    Azure { endpoint: String, api: AzureApi },
}

/// Which API an Azure deployment speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AzureApi {
    /// An OpenAI model, through the Responses API.
    OpenAi,
    /// Claude, through the Messages API.
    Claude,
}

impl CloudPlace {
    /// Its cloud.
    pub(crate) fn kind(&self) -> CloudKind {
        match self {
            Self::Bedrock { .. } => CloudKind::Bedrock,
            Self::Vertex { .. } => CloudKind::Vertex,
            Self::Azure { .. } => CloudKind::Azure,
        }
    }

    /// The brain for `model` here. On Vertex AI the model's id says which: a `claude-` id is
    /// Anthropic's, any other Google's.
    pub(crate) fn hosting(&self, model: &str) -> Hosting {
        match self {
            Self::Bedrock { region } => Hosting::Anthropic(Box::new(AnthropicConfig::bedrock(region, model))),
            Self::Vertex { project, location } if model.starts_with("claude") => {
                Hosting::Anthropic(Box::new(AnthropicConfig::vertex(project, location, model)))
            }
            Self::Vertex { project, location } => Hosting::Gemini(GeminiConfig::vertex(project, location, model)),
            Self::Azure { endpoint, api: AzureApi::OpenAi } => Hosting::OpenAi(OpenAiConfig::azure(endpoint, model)),
            Self::Azure { endpoint, api: AzureApi::Claude } => {
                Hosting::Anthropic(Box::new(AnthropicConfig::foundry(endpoint, model)))
            }
        }
    }
}

/// The setting that holds where `account` points.
pub(crate) fn place_setting(account: &breacher_contracts::AccountRef) -> String {
    format!("cloud.{account}")
}

/// One field of the form: typed, or one of a few choices.
#[derive(Debug, Clone)]
pub(crate) struct Field {
    pub(crate) label: &'static str,
    pub(crate) hint: &'static str,
    pub(crate) value: String,
    /// The choices, for a field chosen rather than typed (`value` is one of them).
    pub(crate) choices: &'static [&'static str],
}

impl Field {
    fn typed(label: &'static str, hint: &'static str, value: &str) -> Self {
        Self { label, hint, value: value.into(), choices: &[] }
    }
}

const OPENAI_CHOICE: &str = "OpenAI model (Responses API)";
const CLAUDE_CHOICE: &str = "Claude (Messages API)";

/// A whole URL typed or pasted after what the field held (its `https://`, or a server's address)
/// takes its place. A one-line paste arrives as typed keys on Windows, so both come here (D-185).
pub(crate) fn keep_last_url(value: &mut String) {
    if let Some(at) = value.rfind("https://").max(value.rfind("http://")) {
        value.drain(..at);
    }
}

/// The form for one cloud: its profile, where it points, and the model.
pub(crate) struct CloudForm {
    pub(crate) kind: CloudKind,
    pub(crate) fields: Vec<Field>,
    pub(crate) selected: usize,
    pub(crate) state: SetupState,
}

impl CloudForm {
    pub(crate) fn new(kind: CloudKind) -> Self {
        let fields = match kind {
            CloudKind::Bedrock => vec![
                Field::typed("AWS profile", "its name in ~/.aws/config", "default"),
                Field::typed("Region", "where Bedrock runs the model, e.g. us-east-1", "us-east-1"),
                Field::typed("Model", "a model or inference profile id, e.g. global.anthropic.claude-sonnet-5-5", ""),
            ],
            CloudKind::Vertex => vec![
                Field::typed("gcloud configuration", "its name in `gcloud config configurations list`", "default"),
                Field::typed("Project id", "the Google Cloud project with Vertex AI on", ""),
                Field::typed(
                    "Location",
                    "global, us, eu or a region; newer Claude models need global, us or eu",
                    "global",
                ),
                Field::typed("Model", "e.g. gemini-3.8-flash, or claude-sonnet-5-5", ""),
            ],
            CloudKind::Azure => vec![
                Field::typed("Tenant", "default (az's signed-in tenant), or a tenant id or domain", "default"),
                Field::typed("Endpoint", "https://<resource>.openai.azure.com or …services.ai.azure.com", "https://"),
                Field {
                    label: "API",
                    hint: "space changes it",
                    value: OPENAI_CHOICE.into(),
                    choices: &[OPENAI_CHOICE, CLAUDE_CHOICE],
                },
                Field::typed("Deployment", "the deployment's name in the resource", ""),
            ],
        };
        Self { kind, fields, selected: 0, state: SetupState::Editing }
    }

    /// A field's value, trimmed.
    fn value(&self, index: usize) -> String {
        self.fields[index].value.trim().to_string()
    }

    /// Handles a key; `Some` once the form is complete and sent to be checked and saved.
    pub(crate) fn key(&mut self, key: KeyEvent) -> Option<Effect> {
        let last = self.fields.len() - 1;
        let field = &mut self.fields[self.selected];
        match key.code {
            KeyCode::Up | KeyCode::BackTab => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => self.selected = (self.selected + 1).min(last),
            KeyCode::Char(' ') if !field.choices.is_empty() => {
                let at = field.choices.iter().position(|c| *c == field.value).unwrap_or(0);
                field.value = field.choices[(at + 1) % field.choices.len()].to_string();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) && field.choices.is_empty() => {
                field.value.clear();
            }
            KeyCode::Char(c) if types_text(&key) && field.choices.is_empty() && !c.is_whitespace() => {
                field.value.push(c);
                keep_last_url(&mut field.value);
            }
            KeyCode::Backspace if field.choices.is_empty() => {
                field.value.pop();
            }
            KeyCode::Enter if self.selected < last => self.selected += 1,
            KeyCode::Enter => return self.submit(),
            _ => return None,
        }
        self.state = SetupState::Editing;
        None
    }

    /// Pasted text goes into the selected typed field, one line of it.
    pub(crate) fn paste(&mut self, text: &str) {
        let field = &mut self.fields[self.selected];
        if field.choices.is_empty() {
            field.value.extend(text.chars().filter(|c| !c.is_control() && !c.is_whitespace()));
            keep_last_url(&mut field.value);
            self.state = SetupState::Editing;
        }
    }

    fn submit(&mut self) -> Option<Effect> {
        if let Some(empty) = self.fields.iter().position(|f| f.value.trim().is_empty() || f.value.trim() == "https://")
        {
            self.selected = empty;
            self.state = SetupState::Failed(format!("Fill in {}.", self.fields[empty].label.to_lowercase()));
            return None;
        }
        let place = match self.kind {
            CloudKind::Bedrock => CloudPlace::Bedrock { region: self.value(1) },
            CloudKind::Vertex => CloudPlace::Vertex { project: self.value(1), location: self.value(2) },
            CloudKind::Azure => CloudPlace::Azure {
                endpoint: self.value(1),
                api: if self.value(2) == CLAUDE_CHOICE { AzureApi::Claude } else { AzureApi::OpenAi },
            },
        };
        self.state = SetupState::Checking;
        Some(Effect::SaveCloud { profile: self.value(0), place, model: self.value(self.fields.len() - 1) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::key;

    fn type_text(form: &mut CloudForm, text: &str) -> Option<Effect> {
        let mut last = None;
        for c in text.chars() {
            last = form.key(key(KeyCode::Char(c)));
        }
        last
    }

    fn clear(form: &mut CloudForm) {
        form.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    }

    #[test]
    fn the_bedrock_form_fills_in_and_asks_for_what_is_missing() {
        let mut form = CloudForm::new(CloudKind::Bedrock);
        clear(&mut form);
        type_text(&mut form, "work");
        form.key(key(KeyCode::Enter));
        form.key(key(KeyCode::Enter));
        assert!(form.key(key(KeyCode::Enter)).is_none(), "no model yet");
        assert!(matches!(&form.state, SetupState::Failed(why) if why.contains("model")));
        type_text(&mut form, "global.anthropic.claude-sonnet-5-5");
        let effect = form.key(key(KeyCode::Enter));
        let Some(Effect::SaveCloud { profile, place, model }) = effect else { panic!() };
        assert_eq!(profile, "work");
        assert_eq!(place, CloudPlace::Bedrock { region: "us-east-1".into() });
        assert_eq!(model, "global.anthropic.claude-sonnet-5-5");
        assert_eq!(form.state, SetupState::Checking);
    }

    #[test]
    fn azure_chooses_its_api_and_vertex_picks_by_the_model() {
        let mut form = CloudForm::new(CloudKind::Azure);
        form.key(key(KeyCode::Down));
        clear(&mut form);
        form.paste("https://my-res.services.ai.azure.com\n");
        form.key(key(KeyCode::Down));
        form.key(key(KeyCode::Char(' ')));
        form.key(key(KeyCode::Char('x')));
        assert_eq!(form.fields[2].value, CLAUDE_CHOICE, "a choice isn't typed into");
        form.key(key(KeyCode::Enter));
        type_text(&mut form, "claude-team");
        let Some(Effect::SaveCloud { place, .. }) = form.key(key(KeyCode::Enter)) else { panic!() };
        assert_eq!(
            place,
            CloudPlace::Azure { endpoint: "https://my-res.services.ai.azure.com".into(), api: AzureApi::Claude }
        );
        assert!(matches!(place.hosting("claude-team"), Hosting::Anthropic(_)));

        let vertex = CloudPlace::Vertex { project: "p".into(), location: "global".into() };
        assert!(matches!(vertex.hosting("claude-sonnet-5-5"), Hosting::Anthropic(_)));
        assert!(matches!(vertex.hosting("gemini-3.8-flash"), Hosting::Gemini(_)));
    }

    #[test]
    fn a_whole_url_replaces_what_the_field_held() {
        let mut form = CloudForm::new(CloudKind::Azure);
        form.key(key(KeyCode::Down));
        form.paste("https://my-res.openai.azure.com");
        assert_eq!(form.fields[1].value, "https://my-res.openai.azure.com");
        type_text(&mut form, "https://other.openai.azure.com");
        assert_eq!(form.fields[1].value, "https://other.openai.azure.com", "a paste as Windows sends it");
        let mut form = CloudForm::new(CloudKind::Azure);
        form.key(key(KeyCode::Down));
        form.paste("my-res.openai.azure.com");
        assert_eq!(form.fields[1].value, "https://my-res.openai.azure.com", "without a scheme the prefix stays");
    }

    #[test]
    fn a_place_is_kept_as_json_and_read_back() {
        let place = CloudPlace::Azure { endpoint: "https://r.openai.azure.com".into(), api: AzureApi::OpenAi };
        let json = serde_json::to_string(&place).unwrap();
        assert_eq!(json, r#"{"cloud":"azure","endpoint":"https://r.openai.azure.com","api":"open_ai"}"#);
        assert_eq!(serde_json::from_str::<CloudPlace>(&json).unwrap(), place);
    }
}
