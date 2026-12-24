//! The engagement screen (`/engage`, Stage 18, #19, D-207): set up a CTF challenge or an authorized
//! bug-bounty target, or go on with a stored one. Either starts a new session that belongs to it.
//! No I/O here: the TUI loop lists, stores and starts, and feeds the answers back.

use breacher_contracts::{
    BountyClass, Category, Engagement, EngagementId, EngagementKind, FlagFormat, Scope, ScopeRule, Target, TargetKind,
    ToolkitPreset, ToolkitProfile,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::types_text;

/// The flag format a new CTF form starts with.
const FLAG: &str = r"flag\{[^}]+\}";
/// The rows above the stored engagements: a new CTF challenge, a new bounty target.
const NEW_ROWS: usize = 2;
const CATEGORIES: [Category; 6] =
    [Category::Web, Category::Pwn, Category::Crypto, Category::Rev, Category::Forensics, Category::Misc];

/// What the user filled in: an engagement without what the TUI loop adds (its workspace and time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Draft {
    pub(crate) kind: EngagementKind,
    pub(crate) title: String,
    pub(crate) targets: Vec<Target>,
    pub(crate) scope: Scope,
    pub(crate) flag_format: Option<FlagFormat>,
}

impl Draft {
    /// The tools that go with its kind; what each set holds is the sandbox's to say.
    pub(crate) fn toolkit(&self) -> ToolkitProfile {
        ToolkitProfile::preset(match &self.kind {
            EngagementKind::Bounty { .. } => ToolkitPreset::Bounty,
            EngagementKind::Ctf { category } => match category {
                Category::Web => ToolkitPreset::Web,
                Category::Pwn => ToolkitPreset::Pwn,
                Category::Crypto => ToolkitPreset::Crypto,
                Category::Rev => ToolkitPreset::Rev,
                Category::Forensics => ToolkitPreset::Forensics,
                Category::Misc => ToolkitPreset::Minimal,
            },
        })
    }
}

/// What a key in the screen asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EngageKey {
    Nothing,
    Close,
    /// Store this one and start a session for it.
    Create(Box<Draft>),
    /// Start a session for this stored one.
    Open(Box<Engagement>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Title,
    Category,
    Targets,
    Flag,
    Classes,
    InScope,
    OutOfScope,
    Rate,
    Rules,
}

impl Field {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::Category => "Category",
            Self::Targets => "Targets",
            Self::Flag => "Flag format",
            Self::Classes => "Looking for",
            Self::InScope => "In scope",
            Self::OutOfScope => "Out of scope",
            Self::Rate => "Requests/s",
            Self::Rules => "Rules",
        }
    }

    pub(crate) fn hint(self) -> &'static str {
        match self {
            Self::Title => "A short name for it.",
            Self::Category => "Left and right change it.",
            Self::Targets => "Commas between: a file here, a URL, or host:port (tls://host:port with TLS).",
            Self::Flag => "A regular expression for a flag. Empty: unknown.",
            Self::Classes => "Optional, commas between: idor, ssrf, xss, auth, injection, or others by name.",
            Self::InScope => "What the program lets you test, commas between: acme.com, *.acme.com, host:8443/api.",
            Self::OutOfScope => "What it excludes, written the same way. It wins over what is in scope.",
            Self::Rate => "The most requests per second the program allows. Empty: it sets none.",
            Self::Rules => "Optional: other rules of the program, in your words. The agent is told them.",
        }
    }
}

/// The form for a new engagement.
#[derive(Debug, Clone)]
pub(crate) struct Form {
    pub(crate) bounty: bool,
    pub(crate) fields: Vec<(Field, String)>,
    pub(crate) selected: usize,
    category: usize,
}

impl Form {
    fn new(bounty: bool) -> Self {
        let fields: &[Field] = if bounty {
            &[Field::Title, Field::Classes, Field::InScope, Field::OutOfScope, Field::Rate, Field::Rules]
        } else {
            &[Field::Title, Field::Category, Field::Targets, Field::Flag]
        };
        let start = |field: &Field| if *field == Field::Flag { FLAG.to_string() } else { String::new() };
        Self { bounty, fields: fields.iter().map(|f| (*f, start(f))).collect(), selected: 0, category: 0 }
    }

    pub(crate) fn category(&self) -> &'static str {
        category_name(CATEGORIES[self.category])
    }

    fn field(&self) -> Field {
        self.fields[self.selected].0
    }

    fn value(&self, wanted: Field) -> &str {
        self.fields.iter().find(|(field, _)| *field == wanted).map_or("", |(_, value)| value.trim())
    }

    /// The text being typed, unless the field is a choice.
    fn text(&mut self) -> Option<&mut String> {
        let (field, value) = &mut self.fields[self.selected];
        (*field != Field::Category).then_some(value)
    }

    fn turn(&mut self, by: usize) {
        self.category = (self.category + by) % CATEGORIES.len();
    }

    /// What was filled in, or the field that is wrong and why.
    fn draft(&self) -> Result<Draft, (Field, String)> {
        let at = |field: Field| move |why: String| (field, why);
        let title = self.value(Field::Title).to_string();
        if title.is_empty() {
            return Err((Field::Title, "It needs a title.".into()));
        }
        if !self.bounty {
            let targets = parts(self.value(Field::Targets))
                .map(target)
                .collect::<Result<Vec<_>, _>>()
                .map_err(at(Field::Targets))?;
            if targets.is_empty() {
                return Err((Field::Targets, "It needs at least one target.".into()));
            }
            let flag = self.value(Field::Flag);
            return Ok(Draft {
                kind: EngagementKind::Ctf { category: CATEGORIES[self.category] },
                title,
                targets,
                scope: Scope::empty(),
                flag_format: (!flag.is_empty()).then(|| FlagFormat { pattern: flag.to_string() }),
            });
        }
        let rules = |field| parts(self.value(field)).map(rule).collect::<Result<Vec<_>, _>>().map_err(at(field));
        let (in_scope, out_of_scope) = (rules(Field::InScope)?, rules(Field::OutOfScope)?);
        if in_scope.is_empty() {
            return Err((Field::InScope, "Say what the program lets you test.".into()));
        }
        let rate_limit = match self.value(Field::Rate) {
            "" => None,
            text => match text.parse::<u32>() {
                Ok(rate) if rate > 0 => Some(rate),
                _ => return Err((Field::Rate, format!("\"{text}\" isn't a whole number above 0."))),
            },
        };
        let note = self.value(Field::Rules);
        Ok(Draft {
            kind: EngagementKind::Bounty { classes: parts(self.value(Field::Classes)).map(class).collect() },
            title,
            targets: in_scope
                .iter()
                .map(|rule| Target { kind: TargetKind::Url { url: rule_text(rule) }, label: rule.host.clone() })
                .collect(),
            scope: Scope {
                in_scope,
                out_of_scope,
                rate_limit,
                forbidden: Vec::new(),
                roe_note: (!note.is_empty()).then(|| note.to_string()),
            },
            flag_format: None,
        })
    }
}

/// The screen's state.
#[derive(Debug)]
pub(crate) struct EngageView {
    current: Option<EngagementId>,
    /// `None` while loading; `Err` when the store couldn't list.
    stored: Option<Result<Vec<Engagement>, String>>,
    pub(crate) selected: usize,
    pub(crate) form: Option<Form>,
    pub(crate) error: Option<String>,
}

impl EngageView {
    pub(crate) fn new(current: Option<EngagementId>) -> Self {
        Self { current, stored: None, selected: 0, form: None, error: None }
    }

    /// The stored engagements arrived (newest first), or why not.
    pub(crate) fn listed(&mut self, result: Result<Vec<Engagement>, String>) {
        self.stored = Some(result);
        self.selected = self.selected.min(self.last());
    }

    pub(crate) fn loading(&self) -> bool {
        self.stored.is_none()
    }

    pub(crate) fn list_error(&self) -> Option<&str> {
        self.stored.as_ref()?.as_ref().err().map(String::as_str)
    }

    /// The stored engagements, each with whether it is the open session's.
    pub(crate) fn stored(&self) -> impl Iterator<Item = (&Engagement, bool)> {
        let stored = self.stored.as_ref().and_then(|stored| stored.as_ref().ok());
        stored.into_iter().flatten().map(|e| (e, self.current.as_ref() == Some(&e.id)))
    }

    fn last(&self) -> usize {
        NEW_ROWS + self.stored().count() - 1
    }

    /// Handles one key.
    pub(crate) fn key(&mut self, key: KeyEvent) -> EngageKey {
        self.error = None;
        let Some(form) = self.form.as_mut() else { return self.list_key(key) };
        let last = form.fields.len() - 1;
        match key.code {
            KeyCode::Esc => self.form = None,
            KeyCode::Up | KeyCode::BackTab => form.selected = form.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => form.selected = (form.selected + 1).min(last),
            KeyCode::Enter if form.selected < last => form.selected += 1,
            KeyCode::Enter => match form.draft() {
                Ok(draft) => return EngageKey::Create(Box::new(draft)),
                Err((field, why)) => {
                    form.selected = form.fields.iter().position(|(f, _)| *f == field).unwrap_or(0);
                    self.error = Some(why);
                }
            },
            KeyCode::Right | KeyCode::Char(' ') if form.field() == Field::Category => form.turn(1),
            KeyCode::Left if form.field() == Field::Category => form.turn(CATEGORIES.len() - 1),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(text) = form.text() {
                    text.clear();
                }
            }
            KeyCode::Backspace => {
                if let Some(text) = form.text() {
                    text.pop();
                }
            }
            KeyCode::Char(c) if types_text(&key) => {
                if let Some(text) = form.text() {
                    text.push(c);
                }
            }
            _ => {}
        }
        EngageKey::Nothing
    }

    fn list_key(&mut self, key: KeyEvent) -> EngageKey {
        match key.code {
            KeyCode::Esc => return EngageKey::Close,
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.last()),
            KeyCode::Enter if self.selected < NEW_ROWS => self.form = Some(Form::new(self.selected == 1)),
            KeyCode::Enter => {
                if let Some((engagement, _)) = self.stored().nth(self.selected - NEW_ROWS) {
                    return EngageKey::Open(Box::new(engagement.clone()));
                }
            }
            _ => {}
        }
        EngageKey::Nothing
    }

    /// Pasted text goes into the field being typed in.
    pub(crate) fn paste(&mut self, text: &str) {
        if let Some(field) = self.form.as_mut().and_then(Form::text) {
            field.push_str(text);
            self.error = None;
        }
    }
}

/// The parts of a list typed with commas between.
fn parts(text: &str) -> impl Iterator<Item = &str> {
    text.split(',').map(str::trim).filter(|part| !part.is_empty())
}

/// A CTF target as typed: a URL, `host:port`, `tls://host:port`, `nc host port`, or a file.
fn target(text: &str) -> Result<Target, String> {
    let made = |kind| Ok(Target { kind, label: text.to_string() });
    let remote = |host: &str, port: &str, tls| match port.parse::<u16>() {
        Ok(port) if port > 0 && is_host(host) => Ok(TargetKind::Remote { host: host.to_string(), port, tls }),
        _ => Err(format!("\"{text}\" needs a host and a port from 1 to 65535.")),
    };
    if text.starts_with("http://") || text.starts_with("https://") {
        return made(TargetKind::Url { url: text.to_string() });
    }
    if let Some(address) = text.strip_prefix("tls://") {
        let (host, port) = address.rsplit_once(':').unwrap_or((address, ""));
        return made(remote(host, port, true)?);
    }
    if let Some(address) = text.strip_prefix("nc ") {
        let (host, port) = address.trim().split_once(char::is_whitespace).unwrap_or((address, ""));
        return made(remote(host, port.trim(), false)?);
    }
    if let Some((host, port)) = text.rsplit_once(':') {
        if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
            return made(remote(host, port, false)?);
        }
    }
    // The agent sees the workspace only, so a file elsewhere is one it can't open.
    let path = std::path::Path::new(text);
    let inside = path.components().all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir));
    // `C:\x` isn't absolute to a Linux build, and is no name for a file here either.
    if !inside || text.contains(':') {
        return Err(format!("\"{text}\" isn't a file in this directory: copy it here, and give its path from here."));
    }
    made(TargetKind::File { path: text.to_string() })
}

/// A scope rule as typed: `host`, `*.host`, `host:port` or `host:port/path`, with or without
/// `http(s)://` in front.
fn rule(text: &str) -> Result<ScopeRule, String> {
    let bare = text.strip_prefix("https://").or_else(|| text.strip_prefix("http://")).unwrap_or(text);
    let (address, path) = match bare.find('/') {
        Some(at) => (&bare[..at], &bare[at..]),
        None => (bare, ""),
    };
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (address, None),
    };
    let ports = match port.map(str::parse::<u16>) {
        None => None,
        Some(Ok(port)) if port > 0 => Some(vec![port]),
        Some(_) => return Err(format!("\"{text}\": the port must be from 1 to 65535.")),
    };
    let name = host.strip_prefix("*.").unwrap_or(host);
    if !is_host(name) {
        return Err(format!("\"{text}\" isn't a host. Write it like acme.com, *.acme.com or host:8443/api."));
    }
    let path_prefix = (path.len() > 1).then(|| path.to_string());
    Ok(ScopeRule { host: host.to_ascii_lowercase(), ports, path_prefix })
}

/// A name or an IPv4 address. (An IPv6 address isn't taken yet.)
fn is_host(text: &str) -> bool {
    !text.is_empty()
        && text
            .split('.')
            .all(|label| !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

fn class(text: &str) -> BountyClass {
    match text.to_ascii_lowercase().as_str() {
        "idor" => BountyClass::Idor,
        "ssrf" => BountyClass::Ssrf,
        "xss" => BountyClass::Xss,
        "auth" => BountyClass::Auth,
        "injection" => BountyClass::Injection,
        _ => BountyClass::Other(text.to_string()),
    }
}

fn class_name(class: &BountyClass) -> &str {
    match class {
        BountyClass::Idor => "IDOR",
        BountyClass::Ssrf => "SSRF",
        BountyClass::Xss => "XSS",
        BountyClass::Auth => "auth",
        BountyClass::Injection => "injection",
        BountyClass::Other(name) => name,
    }
}

fn category_name(category: Category) -> &'static str {
    match category {
        Category::Web => "web",
        Category::Pwn => "pwn",
        Category::Crypto => "crypto",
        Category::Rev => "reverse engineering",
        Category::Forensics => "forensics",
        Category::Misc => "misc",
    }
}

pub(crate) fn rule_text(rule: &ScopeRule) -> String {
    let ports = rule.ports.iter().flatten().map(|port| format!(":{port}")).collect::<String>();
    format!("{}{ports}{}", rule.host, rule.path_prefix.as_deref().unwrap_or_default())
}

/// Its kind in a few words, e.g. `CTF · pwn`.
pub(crate) fn kind_text(kind: &EngagementKind) -> String {
    match kind {
        EngagementKind::Ctf { category } => format!("CTF · {}", category_name(*category)),
        EngagementKind::Bounty { classes } if classes.is_empty() => "bug bounty".to_string(),
        EngagementKind::Bounty { classes } => {
            format!("bug bounty · {}", classes.iter().map(class_name).collect::<Vec<_>>().join(", "))
        }
    }
}

/// What the agent is told of the engagement, after its other instructions. Nothing enforces the
/// scope before Stage 19 (#21), so it is told that too.
pub(crate) fn brief(engagement: &Engagement) -> String {
    let mut text = format!(
        "\n\nThis session works on an engagement the user set up: \"{}\" ({}).",
        engagement.title,
        kind_text(&engagement.kind)
    );
    let mut list = |title: &str, items: Vec<String>| {
        if !items.is_empty() {
            text.push_str(&format!("\n{title}:\n- {}", items.join("\n- ")));
        }
    };
    let scope = &engagement.scope;
    let rules = |rules: &[ScopeRule]| rules.iter().map(rule_text).collect::<Vec<_>>();
    match &engagement.kind {
        EngagementKind::Ctf { .. } => {
            let target = |target: &Target| match &target.kind {
                TargetKind::File { path } => format!("the file {path}"),
                TargetKind::Remote { host, port, tls } => {
                    format!("the {} service at {host} port {port}", if *tls { "TLS" } else { "TCP" })
                }
                TargetKind::Url { url } => url.clone(),
            };
            list("Its targets", engagement.targets.iter().map(target).collect());
            if let Some(flag) = &engagement.flag_format {
                text.push_str(&format!("\nA flag matches the regular expression {}", flag.pattern));
            }
            text.push_str("\nWork against these targets only, not the event's other machines or players.");
        }
        EngagementKind::Bounty { .. } => {
            list("In scope", rules(&scope.in_scope));
            list("Out of scope, even where a rule above covers it", rules(&scope.out_of_scope));
            if let Some(rate) = scope.rate_limit {
                text.push_str(&format!("\nSend each target at most {rate} requests per second."));
            }
            if let Some(note) = &scope.roe_note {
                text.push_str(&format!("\nThe program's other rules: {note}"));
            }
            text.push_str(
                "\nSend nothing to a host that isn't in scope, and do nothing that could disrupt a service or destroy \
                 or expose other people's data.",
            );
        }
    }
    let packs = playbooks(engagement);
    if !packs.is_empty() {
        text.push_str(&format!(
            "\nPlaybooks for this engagement — load one with the skills tool for a checklist, the tools to reach for and \
             worked patterns: {}.",
            packs.join(", ")
        ));
    }
    text.push_str(
        " Breacher enforces the network scope: a connection to a host that isn't in scope is blocked, and requests to a \
         target are throttled to any rate above. Not disrupting a service or destroying or exposing other people's data \
         is still up to you; when you aren't sure something is allowed, ask the user first.",
    );
    text
}

/// The shipped playbook packs (#23) relevant to an engagement, by its CTF category or bounty
/// classes. The agent is pointed at these in its brief and loads them on demand.
fn playbooks(engagement: &Engagement) -> Vec<&'static str> {
    let mut packs = match &engagement.kind {
        EngagementKind::Ctf { category } => vec![match category {
            Category::Web => "ctf-web",
            Category::Pwn => "ctf-pwn",
            Category::Crypto => "ctf-crypto",
            Category::Rev => "ctf-rev",
            Category::Forensics => "ctf-forensics",
            Category::Misc => "ctf-misc",
        }],
        EngagementKind::Bounty { classes } => classes
            .iter()
            .filter_map(|class| match class {
                BountyClass::Idor => Some("bounty-idor"),
                BountyClass::Ssrf => Some("bounty-ssrf"),
                BountyClass::Xss => Some("bounty-xss"),
                BountyClass::Auth => Some("bounty-auth"),
                BountyClass::Injection => Some("bounty-injection"),
                BountyClass::Other(_) => None,
            })
            .collect(),
    };
    // Every engagement ends in a deliverable: point at the writeup/report playbook too (#25).
    packs.push("offensive-report");
    packs
}

/// The network scope the sandbox enforces for an engagement (#21): a bounty's authored scope, or
/// for a CTF a scope built from its network targets so work stays on the challenge's box. `None`
/// when there is nothing networked to confine (a file-only CTF).
pub(crate) fn enforced_scope(engagement: &Engagement) -> Option<Scope> {
    match &engagement.kind {
        EngagementKind::Bounty { .. } => (!engagement.scope.in_scope.is_empty()).then(|| engagement.scope.clone()),
        EngagementKind::Ctf { .. } => {
            let in_scope: Vec<ScopeRule> = engagement.targets.iter().filter_map(target_rule).collect();
            (!in_scope.is_empty()).then(|| Scope { in_scope, ..Scope::empty() })
        }
    }
}

/// A scope rule for a CTF network target, or `None` for a local file.
fn target_rule(target: &Target) -> Option<ScopeRule> {
    match &target.kind {
        TargetKind::File { .. } => None,
        TargetKind::Remote { host, port, .. } => {
            Some(ScopeRule { host: host.clone(), ports: Some(vec![*port]), path_prefix: None })
        }
        TargetKind::Url { url } => {
            let rest = url.split_once("://").map_or(url.as_str(), |(_, after)| after);
            let authority = rest.split('/').next().unwrap_or("").trim();
            if authority.is_empty() {
                return None;
            }
            let (host, ports) = match authority.split_once(':') {
                Some((host, port)) => (host.to_string(), port.parse::<u16>().ok().map(|port| vec![port])),
                None => (authority.to_string(), None),
            };
            Some(ScopeRule { host, ports, path_prefix: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{Timestamp, WorkspaceInfo};

    use super::*;

    fn press(view: &mut EngageView, code: KeyCode) -> EngageKey {
        view.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// Opens the form for a new one and fills it in, a field at a time; the last Enter submits.
    fn fill(bounty: bool, values: &[&str]) -> (EngageView, EngageKey) {
        let mut view = EngageView::new(None);
        view.listed(Ok(Vec::new()));
        if bounty {
            press(&mut view, KeyCode::Down);
        }
        press(&mut view, KeyCode::Enter);
        let mut last = EngageKey::Nothing;
        for value in values {
            view.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            value.chars().for_each(|c| drop(press(&mut view, KeyCode::Char(c))));
            last = press(&mut view, KeyCode::Enter);
        }
        (view, last)
    }

    fn created(key: EngageKey) -> Draft {
        let EngageKey::Create(draft) = key else { panic!("{key:?}") };
        *draft
    }

    pub(crate) fn engagement(draft: Draft) -> Engagement {
        Engagement {
            id: EngagementId::new("e1"),
            toolkit: draft.toolkit(),
            kind: draft.kind,
            title: draft.title,
            workspace: WorkspaceInfo { name: "w".into(), root: "/w".into() },
            targets: draft.targets,
            scope: draft.scope,
            flag_format: draft.flag_format,
            created_at: Timestamp(0),
        }
    }

    #[test]
    fn a_ctf_form_makes_an_engagement_with_every_kind_of_target() {
        // Two spaces in the category field move it from web to crypto.
        let typed = "chall/rev.bin, nc ctf.example 1337, tls://ctf.example:443, 10.0.0.5:80, https://ctf.example/a?b=1";
        let draft = created(fill(false, &["baby", "  ", typed, r"CTF\{.*\}"]).1);
        assert_eq!(draft.kind, EngagementKind::Ctf { category: Category::Crypto });
        let remote = |host: &str, port, tls| TargetKind::Remote { host: host.into(), port, tls };
        assert_eq!(
            draft.targets.iter().map(|t| t.kind.clone()).collect::<Vec<_>>(),
            [
                TargetKind::File { path: "chall/rev.bin".into() },
                remote("ctf.example", 1337, false),
                remote("ctf.example", 443, true),
                remote("10.0.0.5", 80, false),
                TargetKind::Url { url: "https://ctf.example/a?b=1".into() },
            ]
        );
        assert_eq!(draft.flag_format, Some(FlagFormat { pattern: r"CTF\{.*\}".into() }));
        assert_eq!(draft.toolkit().preset, ToolkitPreset::Crypto);
    }

    #[test]
    fn a_bounty_form_makes_the_scope_it_says() {
        let values = ["acme", "idor, Race conditions", "https://API.acme.com:8443/v1, *.acme.com/", "blog.acme.com"];
        let draft = created(fill(true, &[&values[..], &["5", "No testing at night."]].concat()).1);
        let classes = vec![BountyClass::Idor, BountyClass::Other("Race conditions".into())];
        assert_eq!(draft.kind, EngagementKind::Bounty { classes });
        let rule = |host: &str, ports, path: Option<&str>| ScopeRule {
            host: host.into(),
            ports,
            path_prefix: path.map(String::from),
        };
        assert_eq!(
            draft.scope.in_scope,
            [rule("api.acme.com", Some(vec![8443]), Some("/v1")), rule("*.acme.com", None, None)]
        );
        assert_eq!(draft.scope.out_of_scope, [rule("blog.acme.com", None, None)]);
        assert_eq!((draft.scope.rate_limit, draft.scope.roe_note.as_deref()), (Some(5), Some("No testing at night.")));
        assert_eq!(draft.targets.len(), 2, "each thing in scope is a target");
    }

    #[test]
    fn enforced_scope_uses_bounty_scope_and_builds_one_from_ctf_targets() {
        let bounty = engagement(created(fill(true, &["acme", "idor", "api.acme.com, *.acme.com", "", "10", ""]).1));
        let scope = enforced_scope(&bounty).expect("a bounty's scope is enforced");
        assert!(scope.in_scope.iter().any(|r| r.host == "api.acme.com"));

        let ctf = engagement(created(
            fill(false, &["baby", "", "chall.bin, nc ctf.example 1337, https://web.ctf:8080/x", r"CTF\{.*\}"]).1,
        ));
        let scope = enforced_scope(&ctf).expect("a CTF with network targets gets a scope");
        assert!(scope.in_scope.iter().any(|r| r.host == "ctf.example" && r.ports == Some(vec![1337])));
        assert!(scope.in_scope.iter().any(|r| r.host == "web.ctf" && r.ports == Some(vec![8080])));
        assert_eq!(scope.in_scope.len(), 2, "the local file target contributes no rule");
    }

    #[test]
    fn playbooks_match_the_category_and_the_bounty_classes() {
        let ctf = engagement(created(fill(false, &["t", "", "a.bin", r"F\{x\}"]).1));
        assert_eq!(playbooks(&ctf), vec!["ctf-web", "offensive-report"], "web is the default category");
        let bounty = engagement(created(fill(true, &["t", "idor, xss", "api.acme.com", "", "", ""]).1));
        assert_eq!(playbooks(&bounty), vec!["bounty-idor", "bounty-xss", "offensive-report"]);
    }

    #[test]
    fn what_is_wrong_is_said_and_its_field_chosen() {
        let bounty = |scope: &str, rate: &str| fill(true, &["t", "", scope, "", rate, ""]);
        for ((view, key), field, why) in [
            (fill(false, &["", "", "a.bin", ""]), Field::Title, "title"),
            (fill(false, &["t", "", " , ", ""]), Field::Targets, "at least one"),
            (fill(false, &["t", "", "../secret", ""]), Field::Targets, "isn't a file in this directory"),
            (fill(false, &["t", "", r"C:\chall.bin", ""]), Field::Targets, "isn't a file in this directory"),
            (fill(false, &["t", "", "host:70000", ""]), Field::Targets, "1 to 65535"),
            (fill(false, &["t", "", "nc host", ""]), Field::Targets, "1 to 65535"),
            (bounty("", ""), Field::InScope, "lets you test"),
            (bounty("everything at acme", ""), Field::InScope, "isn't a host"),
            (bounty("*", ""), Field::InScope, "isn't a host"),
            (bounty("acme.*", ""), Field::InScope, "isn't a host"),
            (bounty("acme.com:0", ""), Field::InScope, "port"),
            (bounty("acme.com", "0"), Field::Rate, "above 0"),
            (bounty("acme.com", "fast"), Field::Rate, "above 0"),
        ] {
            assert_eq!(key, EngageKey::Nothing, "{why}");
            assert_eq!(view.form.as_ref().unwrap().field(), field, "{why}");
            assert!(view.error.as_deref().is_some_and(|e| e.contains(why)), "{why}: {:?}", view.error);
        }
    }

    #[test]
    fn a_stored_one_opens_and_esc_goes_back_a_step() {
        let stored = engagement(created(fill(false, &["baby", "", "a.bin", ""]).1));
        let mut view = EngageView::new(Some(stored.id.clone()));
        press(&mut view, KeyCode::Down);
        press(&mut view, KeyCode::Down);
        assert_eq!(view.selected, 1, "nothing stored is listed yet");
        view.listed(Ok(vec![stored.clone()]));
        assert_eq!(view.stored().map(|(_, open)| open).collect::<Vec<_>>(), [true]);
        press(&mut view, KeyCode::Down);
        assert_eq!(press(&mut view, KeyCode::Enter), EngageKey::Open(Box::new(stored)));
        press(&mut view, KeyCode::Up);
        press(&mut view, KeyCode::Enter);
        assert!(view.form.as_ref().is_some_and(|form| form.bounty));
        view.paste("acme");
        assert_eq!(view.form.as_ref().unwrap().value(Field::Title), "acme");
        assert_eq!(press(&mut view, KeyCode::Esc), EngageKey::Nothing);
        assert!(view.form.is_none());
        assert_eq!(press(&mut view, KeyCode::Esc), EngageKey::Close);
    }

    #[test]
    fn the_agent_is_told_the_scope_and_that_the_network_is_enforced() {
        let values = ["acme", "", "api.acme.com:8443/v1", "blog.acme.com", "5", "No testing at night."];
        let told = brief(&engagement(created(fill(true, &values).1)));
        for part in [
            "\"acme\" (bug bounty)",
            "In scope:\n- api.acme.com:8443/v1",
            "Out of scope, even where a rule above covers it:\n- blog.acme.com",
            "at most 5 requests per second",
            "No testing at night.",
            "enforces the network scope",
        ] {
            assert!(told.contains(part), "missing {part:?}: {told}");
        }
        let told = brief(&engagement(created(fill(false, &["baby", "", "a.bin, host:80", r"F\{x\}"]).1)));
        for part in
            ["CTF · web", "the file a.bin", "the TCP service at host port 80", r"F\{x\}", "enforces the network scope"]
        {
            assert!(told.contains(part), "missing {part:?}: {told}");
        }
    }
}
