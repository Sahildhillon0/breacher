//! The evidence screen (`/evidence`, Stage 21, #24/#25), the flag submission (`/submit`) and the
//! PoC capture (`/poc`): what the agent found and proved for the current engagement, surfaced and
//! acted on from the TUI.
//!
//!  - `/evidence` reads the engagement's evidence set through the [`Store`](breacher_contracts::Store)
//!    and lists it read-only (flags, pocs, notes, findings, artifacts), each with its time.
//!  - `/submit` reads the evidence set, finds the recognised [`Flag`](breacher_contracts::EvidenceKind::Flag)
//!    item(s) and shows them to copy; if `BREACHER_FLAG_SUBMIT_URL` is set it also POSTs the flag
//!    there (form field `flag`) and shows the response status. Full CTF-platform auto-submit is a
//!    configured CTFd MCP, not built here.
//!  - `/poc` captures the latest intercepted web request(s) from the sandbox, builds a re-runnable
//!    [`Poc`] (a `curl` command and a short python `requests` script) and records it as evidence.
//!
//! The view/command state lives here; the async Store and sandbox I/O is done in `tui.rs` and the
//! result comes back as a [`UiEvent`](crate::ports::UiEvent).

use breacher_contracts::{EvidenceItem, EvidenceKind, HttpExchange, Poc};

/// The evidence screen's state (`/evidence`): whether it is open, how far it is scrolled, the last
/// loaded set and why a load failed.
#[derive(Debug, Default)]
pub(crate) struct EvidenceView {
    pub(crate) open: bool,
    /// Rows scrolled down (`pgup`/`pgdn`), when the set is too long for the screen.
    pub(crate) scroll: usize,
    /// The engagement's evidence set, oldest first, from the last load.
    pub(crate) items: Vec<EvidenceItem>,
    /// Why the evidence couldn't be read, if the last load failed.
    pub(crate) error: Option<String>,
    /// Whether a load has come back at least once (so "none captured" reads right before one has).
    pub(crate) loaded: bool,
}

impl EvidenceView {
    /// Opens the view afresh, before a load is asked for.
    pub(crate) fn open(&mut self) {
        self.open = true;
        self.scroll = 0;
        self.error = None;
        self.loaded = false;
        self.items.clear();
    }
}

/// The flag-submission state (`/submit`): the recognised flags, what came back from POSTing them,
/// and why a load or submit failed.
#[derive(Debug, Default)]
pub(crate) struct SubmitView {
    pub(crate) open: bool,
    /// Rows scrolled down (`pgup`/`pgdn`), when the flags are too long for the screen.
    pub(crate) scroll: usize,
    /// The recognised flags from the evidence set, in order.
    pub(crate) flags: Vec<String>,
    /// What came back from POSTing to `BREACHER_FLAG_SUBMIT_URL`, when it is set.
    pub(crate) posted: Option<String>,
    /// Why the evidence couldn't be read or the flag couldn't be submitted.
    pub(crate) error: Option<String>,
    /// Whether a load has come back at least once.
    pub(crate) loaded: bool,
}

impl SubmitView {
    /// Opens the view afresh, before the evidence is read.
    pub(crate) fn open(&mut self) {
        self.open = true;
        self.scroll = 0;
        self.flags.clear();
        self.posted = None;
        self.error = None;
        self.loaded = false;
    }

    /// Whether the engagement counts as solved: at least one flag was recognised.
    pub(crate) fn solved(&self) -> bool {
        !self.flags.is_empty()
    }
}

/// What came back from a `/submit`: the recognised flags and, if `BREACHER_FLAG_SUBMIT_URL` is set,
/// what POSTing the first one said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubmitReport {
    /// The recognised flags, in order.
    pub(crate) flags: Vec<String>,
    /// What POSTing the flag said (its status line), or `None` when no submit URL is set.
    pub(crate) posted: Option<String>,
}

/// A one-line label for an evidence item's content, for the list. The caller adds the time.
pub(crate) fn item_summary(kind: &EvidenceKind) -> String {
    match kind {
        EvidenceKind::Flag { value } => format!("flag      {value}"),
        EvidenceKind::Finding { class, severity, .. } => format!("finding   {class} ({severity:?})"),
        EvidenceKind::Poc { poc } => format!("poc       {}", poc.summary),
        EvidenceKind::Note { text } => format!("note      {}", first_line(text)),
        EvidenceKind::Artifact { label, .. } => format!("artifact  {label}"),
    }
}

/// The recognised flags in an evidence set, in order.
pub(crate) fn flags(items: &[EvidenceItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            EvidenceKind::Flag { value } => Some(value.clone()),
            _ => None,
        })
        .collect()
}

/// How many of the most recent captured exchanges a PoC keeps.
const POC_REQUESTS: usize = 3;

/// Builds a re-runnable PoC from the captured web exchanges (newest last): the most recent few, with
/// a `curl` command and a short python (`requests`) script that reproduce them. `None` when there is
/// nothing captured to build from.
pub(crate) fn build_poc(exchanges: &[HttpExchange]) -> Option<Poc> {
    if exchanges.is_empty() {
        return None;
    }
    let start = exchanges.len().saturating_sub(POC_REQUESTS);
    let taken = exchanges[start..].to_vec();
    let last = taken.last().expect("taken is non-empty: exchanges is non-empty");
    let summary = format!("{} {} → {}", last.method, last.url, last.status);
    let script = scripts(&taken);
    Some(Poc { summary, requests: taken, script })
}

/// Both reproductions, one after the other: the `curl` command(s) then the python script.
fn scripts(exchanges: &[HttpExchange]) -> String {
    let mut out = String::from("# curl\n");
    for exchange in exchanges {
        out.push_str(&curl_command(exchange));
        out.push('\n');
    }
    out.push_str("\n# python (requests)\n");
    out.push_str(&python_script(exchanges));
    out
}

/// A `curl` command that reproduces one exchange.
pub(crate) fn curl_command(exchange: &HttpExchange) -> String {
    let mut parts = vec![format!("curl -sS -X {}", shell_quote(&exchange.method))];
    for (name, value) in &exchange.request_headers {
        parts.push(format!("-H {}", shell_quote(&format!("{name}: {value}"))));
    }
    if !exchange.request_body.is_empty() {
        parts.push(format!("--data-binary {}", shell_quote(&body_text(&exchange.request_body))));
    }
    parts.push(shell_quote(&exchange.url));
    parts.join(" ")
}

/// A short python (`requests`) script that reproduces the exchanges in order.
pub(crate) fn python_script(exchanges: &[HttpExchange]) -> String {
    let mut out = String::from("import requests\n\n");
    for (i, exchange) in exchanges.iter().enumerate() {
        out.push_str(&format!("headers = {}\n", py_headers(&exchange.request_headers)));
        let data = if exchange.request_body.is_empty() {
            String::new()
        } else {
            format!(", data={}", py_bytes(&exchange.request_body))
        };
        out.push_str(&format!(
            "r{i} = requests.request({}, {}, headers=headers{data})\n",
            py_str(&exchange.method),
            py_str(&exchange.url),
        ));
        out.push_str(&format!("print(r{i}.status_code)\nprint(r{i}.text)\n\n"));
    }
    out
}

/// The first non-empty line of a text, for a one-line summary.
fn first_line(text: &str) -> String {
    text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("").to_string()
}

/// A request/response body as text, lossily (web bodies are usually text; binary bytes become `�`).
fn body_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Wraps a value in single quotes for a POSIX shell, escaping any single quotes.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// A python string literal for a value.
fn py_str(value: &str) -> String {
    let escaped =
        value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t");
    format!("\"{escaped}\"")
}

/// A python `bytes` expression for a body.
fn py_bytes(bytes: &[u8]) -> String {
    format!("{}.encode()", py_str(&body_text(bytes)))
}

/// A python dict literal for the request headers.
fn py_headers(headers: &[(String, String)]) -> String {
    if headers.is_empty() {
        return "{}".to_string();
    }
    let rows: Vec<String> =
        headers.iter().map(|(name, value)| format!("    {}: {},", py_str(name), py_str(value))).collect();
    format!("{{\n{}\n}}", rows.join("\n"))
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{EngagementId, EvidenceId, ExchangeId, FindingSeverity, Poc, Timestamp};

    use super::*;

    fn item(kind: EvidenceKind) -> EvidenceItem {
        EvidenceItem { id: EvidenceId::new("ev1"), engagement: EngagementId::new("e1"), kind, at: Timestamp(0) }
    }

    fn exchange(method: &str, url: &str, status: u16) -> HttpExchange {
        HttpExchange {
            id: ExchangeId::new("x1"),
            method: method.into(),
            url: url.into(),
            request_headers: vec![("Host".into(), "a.com".into())],
            request_body: Vec::new(),
            status,
            response_headers: Vec::new(),
            response_body: Vec::new(),
            at: Timestamp(0),
        }
    }

    #[test]
    fn each_kind_has_a_one_line_summary() {
        assert_eq!(item_summary(&EvidenceKind::Flag { value: "flag{x}".into() }), "flag      flag{x}");
        assert_eq!(item_summary(&EvidenceKind::Note { text: "first\nsecond".into() }), "note      first");
        assert_eq!(item_summary(&EvidenceKind::Artifact { label: "dump".into(), body: "…".into() }), "artifact  dump");
        let poc = Poc { summary: "SQLi".into(), requests: Vec::new(), script: String::new() };
        assert_eq!(item_summary(&EvidenceKind::Poc { poc }), "poc       SQLi");
        let finding = EvidenceKind::Finding {
            class: "XSS".into(),
            severity: FindingSeverity::High,
            cvss: None,
            summary: String::new(),
            steps: String::new(),
            remediation: String::new(),
            poc: Poc { summary: String::new(), requests: Vec::new(), script: String::new() },
        };
        assert_eq!(item_summary(&finding), "finding   XSS (High)");
    }

    #[test]
    fn flags_keeps_only_flag_items_in_order() {
        let items = vec![
            item(EvidenceKind::Note { text: "n".into() }),
            item(EvidenceKind::Flag { value: "flag{a}".into() }),
            item(EvidenceKind::Flag { value: "flag{b}".into() }),
        ];
        assert_eq!(flags(&items), vec!["flag{a}".to_string(), "flag{b}".to_string()]);
        assert!(flags(&[]).is_empty());
    }

    #[test]
    fn a_solved_submit_has_flags() {
        let mut view = SubmitView::default();
        assert!(!view.solved());
        view.flags.push("flag{a}".into());
        assert!(view.solved());
    }

    #[test]
    fn building_a_poc_keeps_the_most_recent_requests_with_both_scripts() {
        assert!(build_poc(&[]).is_none(), "nothing captured: no PoC");
        let many: Vec<HttpExchange> = (0..5).map(|i| exchange("GET", &format!("https://a.com/{i}"), 200)).collect();
        let poc = build_poc(&many).expect("a PoC from captured requests");
        assert_eq!(poc.requests.len(), POC_REQUESTS, "only the most recent are kept");
        assert_eq!(poc.requests.last().unwrap().url, "https://a.com/4", "the newest is last");
        assert_eq!(poc.summary, "GET https://a.com/4 → 200");
        assert!(poc.script.contains("curl -sS -X 'GET'"), "the curl reproduction is there");
        assert!(poc.script.contains("import requests"), "the python reproduction is there");
    }

    #[test]
    fn a_curl_command_quotes_and_carries_the_body() {
        let mut ex = exchange("POST", "https://a.com/login", 200);
        ex.request_body = b"user=admin&pw=o'brien".to_vec();
        let command = curl_command(&ex);
        assert!(command.contains("-X 'POST'"));
        assert!(command.contains("-H 'Host: a.com'"));
        assert!(command.contains(r"--data-binary 'user=admin&pw=o'\''brien'"), "the quote in the body is escaped");
        assert!(command.ends_with("'https://a.com/login'"));
    }

    #[test]
    fn the_python_script_escapes_strings_and_handles_no_headers() {
        let mut ex = exchange("GET", "https://a.com/\"q\"", 200);
        ex.request_headers.clear();
        let script = python_script(&[ex]);
        assert!(script.contains("headers = {}"), "no headers: an empty dict");
        assert!(script.contains(r#"requests.request("GET", "https://a.com/\"q\"", headers=headers)"#));
    }
}
