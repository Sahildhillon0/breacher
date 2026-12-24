//! The audit export (#4, Stage 14): a stored session as hash-chained JSONL, and as Markdown and
//! HTML for people.
//!
//! * Every JSONL record carries its sequence number and the SHA-256 of the record before it
//!   (`prev`), so an edited line shows at once, and a removed one breaks the chain after it. A
//!   final `seal` record repeats the count, so a removed line (or a removed tail) is caught too.
//!   [`verify`] checks all of it.
//! * What is recorded: the session's header, every message as stored (the form the model saw,
//!   already scrubbed), every action with its verdict, who or what approved it, its checkpoint
//!   and its observation, every network request an action made, and every secret redaction (as
//!   the placeholder left behind: the value was never stored anywhere), and what each account the
//!   session used was asked to do (its steps, tokens and cost).
//! * The Markdown and the HTML are for reading: the content of a written file is only in the JSONL,
//!   and they say so.
//! * Exports keep secrets redacted: the session is stored scrubbed (D-074), and this only adds
//!   the placeholders' names and where they are, never a value.

use std::path::{Path, PathBuf};

use breacher_contracts::{
    AccountUsage, Action, ActionRecord, ActionRequest, Content, Message, NetRequest, Observation, SandboxAction,
    SessionRecord, Store, Timestamp,
};
use breacher_controller::scrub;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The first record's `prev`: nothing came before it.
const GENESIS: &str = "genesis";

/// The three forms of one export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Export {
    /// The hash-chained audit log, one JSON object per line.
    pub(crate) jsonl: String,
    /// The session for people, in Markdown.
    pub(crate) markdown: String,
    /// The session for people, as one HTML page.
    pub(crate) html: String,
    /// How many audit records the chain holds (the seal's count).
    pub(crate) records: usize,
    /// The SHA-256 of the seal's line: the head of the chain. The chain is unkeyed, so it only
    /// shows an edit when this is kept somewhere the file's editor can't change.
    pub(crate) head: String,
}

/// The files an export was written to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Written {
    pub(crate) jsonl: PathBuf,
    pub(crate) markdown: PathBuf,
    pub(crate) html: PathBuf,
    pub(crate) records: usize,
    /// The chain's head hash, to keep apart from the files.
    pub(crate) head: String,
}

/// What each account the session used was asked for (D-104 keeps that in the usage records, not
/// in the conversation). `None` when it can't be read: the export is made all the same and says so.
pub(crate) async fn usage(store: &dyn Store, record: &SessionRecord) -> Option<Vec<AccountUsage>> {
    match store.usage_of_session(&record.info.id).await {
        Ok(usage) => Some(usage),
        Err(err) => {
            tracing::warn!(%err, "an export has no usage");
            None
        }
    }
}

/// Builds the three forms of `record`'s audit, `exported_at` being now.
pub(crate) fn build(record: &SessionRecord, usage: Option<&[AccountUsage]>, exported_at: Timestamp) -> Export {
    let mut chain = Chain::default();
    chain.push(json!({
        "kind": "session",
        "id": record.info.id.as_str(),
        "workspace": &record.info.workspace.name,
        "root": record.info.workspace.root.display().to_string(),
        "account": record.info.account.to_string(),
        "started_at": record.info.started_at.0,
        "started": stamp(record.info.started_at.0),
        "exported_at": exported_at.0,
        "exported": stamp(exported_at.0),
    }));
    match usage {
        Some(accounts) => accounts.iter().for_each(|used| chain.push(usage_record(used))),
        None => chain.push(json!({ "kind": "usage", "account": null, "note": NO_USAGE })),
    }
    let mut redactions: Vec<(u64, String, String)> = Vec::new();
    for (index, message) in record.messages.iter().enumerate() {
        chain.push(json!({
            "kind": "message",
            "at": message.at.0,
            "when": stamp(message.at.0),
            "role": message.role,
            "content": &message.content,
        }));
        for placeholder in placeholders(&serde_json::to_value(&message.content).unwrap_or(Value::Null)) {
            redactions.push((message.at.0, format!("message {index}"), placeholder));
        }
    }
    for action in &record.actions {
        chain.push(action_record(action));
        if let Some(observation) = &action.observation {
            for request in &observation.network {
                chain.push(network_record(action, request));
            }
        }
        let mut searched = json!({ "request": &action.request, "observation": &action.observation });
        if let Some(checkpoint) = &action.checkpoint {
            searched["checkpoint"] = json!(checkpoint.as_str());
        }
        for placeholder in placeholders(&searched) {
            redactions.push((action.at.0, format!("action {}", action.request.id), placeholder));
        }
    }
    for (request, at) in unfinished(record) {
        chain.push(json!({
            "kind": "unfinished",
            "at": at.0,
            "when": stamp(at.0),
            "id": request.id.as_str(),
            "note": UNFINISHED,
        }));
    }
    for (at, source, placeholder) in redactions {
        chain.push(json!({
            "kind": "redaction",
            "at": at,
            "when": stamp(at),
            "where": source,
            "placeholder": placeholder,
            "secret_kind": secret_kind(&placeholder),
            "note": "the value was replaced before it was stored; it is nowhere in this export",
        }));
    }
    let records = chain.records();
    chain.push(json!({ "kind": "seal", "records": records }));
    let head = chain.prev.clone();
    let jsonl = chain.lines.join("\n") + "\n";
    let markdown = markdown(record, usage, exported_at, &head);
    let html = html("Breacher audit", html_body(record, usage, exported_at, records, &head));
    Export { jsonl, markdown, html, records, head }
}

/// Writes the export of `record` into `dir` (made if needed), returning the files. They are named
/// by the session and the time and never replace an earlier export: its head may be kept somewhere.
pub(crate) fn write(
    dir: &Path,
    record: &SessionRecord,
    usage: Option<&[AccountUsage]>,
    exported_at: Timestamp,
) -> Result<Written, String> {
    let export = build(record, usage, exported_at);
    // Never write a log whose chain doesn't verify (it always should: this is a bug guard).
    verify(&export.jsonl).map_err(|broken| format!("the audit chain doesn't verify: {broken}"))?;
    private_dir(dir).map_err(|err| format!("could not create {}: {err}", dir.display()))?;
    let name: String = record
        .info
        .id
        .as_str()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let name = format!("{name}-{}", compact(exported_at.0));
    // Two exports can come in the same millisecond: the second gets a number.
    let mut number = 1;
    loop {
        let stem = if number == 1 { name.clone() } else { format!("{name}-{number}") };
        match private_files(dir, &stem, &export) {
            Ok([jsonl, markdown, html]) => {
                return Ok(Written { jsonl, markdown, html, records: export.records, head: export.head });
            }
            Err((_, err)) if err.kind() == std::io::ErrorKind::AlreadyExists && number < 100 => number += 1,
            Err((path, err)) => return Err(format!("could not write {}: {err}", path.display())),
        }
    }
}

/// Writes the three files of an export, all or none, or says which one failed.
fn private_files(dir: &Path, stem: &str, export: &Export) -> Result<[PathBuf; 3], (PathBuf, std::io::Error)> {
    let files = [("jsonl", &export.jsonl), ("md", &export.markdown), ("html", &export.html)]
        .map(|(ext, text)| (dir.join(format!("{stem}.{ext}")), text));
    for (made, (path, text)) in files.iter().enumerate() {
        if let Err(err) = private_file(path, text) {
            for (path, _) in &files[..made] {
                let _ = std::fs::remove_file(path);
            }
            return Err((path.clone(), err));
        }
    }
    Ok(files.map(|(path, _)| path))
}

/// Makes `dir` (and its parents) if needed; on Unix the export directory itself is the owner's
/// only (0700), as the session store is: an export holds the whole session.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes `text` to the new file `path`, readable by the owner only on Unix (0600). Fails if there
/// is one already.
fn private_file(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(path)?.write_all(text.as_bytes());
    if written.is_err() {
        let _ = std::fs::remove_file(path);
    }
    written
}

/// Checks an exported JSONL audit file, returning how many records its chain holds and its
/// head hash (to compare with one kept apart from the file).
pub(crate) fn verify_file(path: &Path) -> Result<(usize, String), String> {
    let text = std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let records = verify(&text).map_err(|broken| format!("{}: {broken}", path.display()))?;
    Ok((records, head(&text)))
}

/// A chain's head: the SHA-256 of its last line (the seal).
pub(crate) fn head(jsonl: &str) -> String {
    hash(jsonl.lines().rfind(|line| !line.trim().is_empty()).unwrap_or_default())
}

/// One action as an audit record.
fn action_record(action: &ActionRecord) -> Value {
    json!({
        "kind": "action",
        "at": action.at.0,
        "when": stamp(action.at.0),
        "id": action.request.id.as_str(),
        "request": &action.request,
        "verdict": &action.verdict,
        "approved_by": &action.approved_by,
        "checkpoint": action.checkpoint.as_ref().map(breacher_contracts::CheckpointId::as_str),
        "observation": &action.observation,
    })
}

/// What one account was asked for in the session.
fn usage_record(used: &AccountUsage) -> Value {
    json!({
        "kind": "usage",
        "account": used.account.to_string(),
        "steps": used.steps,
        "input_tokens": used.input_tokens,
        "output_tokens": used.output_tokens,
        "cost_micro_usd": used.cost_micro_usd,
        "unpriced_steps": used.unpriced_steps,
        "unknown_steps": used.unknown_steps,
    })
}

/// One network request, with the action it came from.
fn network_record(action: &ActionRecord, request: &NetRequest) -> Value {
    json!({
        "kind": "network",
        "at": request.time.0,
        "when": stamp(request.time.0),
        "action": action.request.id.as_str(),
        "host": &request.host,
        "port": request.port,
        "method": request.method.as_deref(),
        "url": request.url.as_deref(),
        "result": &request.result,
        "bytes_up": request.bytes_up,
        "bytes_down": request.bytes_down,
        "duration_ms": request.duration_ms,
    })
}

/// The hash chain being built: each record's line, and the hash of the last.
#[derive(Debug, Default)]
struct Chain {
    lines: Vec<String>,
    prev: String,
}

impl Chain {
    /// Adds one record: its sequence number and the previous record's hash, then its own line.
    fn push(&mut self, mut body: Value) {
        let seq = self.lines.len();
        let prev = if seq == 0 { GENESIS.to_string() } else { std::mem::take(&mut self.prev) };
        if let Some(fields) = body.as_object_mut() {
            fields.insert("seq".into(), json!(seq));
            fields.insert("prev".into(), json!(prev));
        }
        let line = serde_json::to_string(&body).expect("a record is JSON");
        self.prev = hash(&line);
        self.lines.push(line);
    }

    /// How many records came before the seal being pushed.
    fn records(&self) -> usize {
        self.lines.len()
    }
}

/// A record's hash: the SHA-256 of its line exactly as written, in lowercase hex.
fn hash(line: &str) -> String {
    let digest = Sha256::digest(line.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Why a chain doesn't verify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Broken {
    /// A line isn't a JSON object.
    NotARecord { line: usize },
    /// A record's sequence number isn't its line's.
    OutOfOrder { line: usize, seq: u64 },
    /// A record's `prev` isn't the hash of the line before it.
    Chain { line: usize },
    /// The seal says a different number of records.
    Count { line: usize, sealed: u64, found: usize },
    /// The last record isn't the seal (a removed tail, or no export at all).
    Unsealed,
}

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotARecord { line } => write!(f, "line {line} is not a JSON object"),
            Self::OutOfOrder { line, seq } => {
                write!(f, "line {line} says it is record {seq}: a record is missing or moved")
            }
            Self::Chain { line } => {
                write!(f, "line {line} doesn't follow the record before it: a line was removed or edited")
            }
            Self::Count { line, sealed, found } => {
                write!(f, "line {line}: the seal says {sealed} records, the chain has {found}")
            }
            Self::Unsealed => write!(f, "the chain doesn't end with its seal: the last line was removed"),
        }
    }
}

/// Checks a JSONL audit log's chain, returning how many records it holds before the seal, or
/// what is broken.
pub(crate) fn verify(jsonl: &str) -> Result<usize, Broken> {
    let lines: Vec<&str> = jsonl.lines().filter(|line| !line.trim().is_empty()).collect();
    let mut prev = GENESIS.to_string();
    let mut records = 0usize;
    let mut sealed: Option<u64> = None;
    for (index, line) in lines.iter().enumerate() {
        if sealed.is_some() {
            return Err(Broken::NotARecord { line: index + 1 });
        }
        let record: Value = serde_json::from_str(line).map_err(|_| Broken::NotARecord { line: index + 1 })?;
        let Some(object) = record.as_object() else {
            return Err(Broken::NotARecord { line: index + 1 });
        };
        let seq = object.get("seq").and_then(Value::as_u64).unwrap_or(u64::MAX);
        if seq != index as u64 {
            return Err(Broken::OutOfOrder { line: index + 1, seq });
        }
        if object.get("prev").and_then(Value::as_str) != Some(prev.as_str()) {
            return Err(Broken::Chain { line: index + 1 });
        }
        if object.get("kind").and_then(Value::as_str) == Some("seal") {
            sealed = object.get("records").and_then(Value::as_u64);
        } else {
            records += 1;
        }
        prev = hash(line);
    }
    match sealed {
        None => Err(Broken::Unsealed),
        Some(count) if count as usize != records => {
            Err(Broken::Count { line: lines.len(), sealed: count, found: records })
        }
        Some(_) => Ok(records),
    }
}

/// Every `‹secret:…›` placeholder in the strings of `value`, in order, once each.
fn placeholders(value: &Value) -> Vec<String> {
    fn walk(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::String(text) => {
                for placeholder in scrub::placeholders(text) {
                    if !found.iter().any(|known| known == placeholder) {
                        found.push(placeholder.to_string());
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, found)),
            Value::Object(fields) => fields.values().for_each(|field| walk(field, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(value, &mut found);
    found
}

/// A placeholder's kind: `‹secret:aws-access-key#3f2a›` is an `aws-access-key`.
fn secret_kind(placeholder: &str) -> String {
    placeholder.trim_start_matches("‹secret:").trim_end_matches('›').split('#').next().unwrap_or_default().to_string()
}

/// Milliseconds since the epoch as `YYYY-MM-DD HH:MM:SS UTC`.
fn stamp(ms: u64) -> String {
    crate::sessions::stamp(Timestamp(ms))
}

/// The same as `YYYYMMDDTHHMMSSmmm`, for a file's name (Windows allows no `:` there).
fn compact(ms: u64) -> String {
    let digits: String = stamp(ms).chars().filter(char::is_ascii_digit).collect();
    let (day, time) = digits.split_at(digits.len() - 6);
    format!("{day}T{time}{:03}", ms % 1000)
}

/// An action's description in one line: its kind and what it acts on.
fn describe(request: &breacher_contracts::ActionRequest) -> String {
    let (kind, target) = crate::ui::describe(request);
    format!("{kind} {target}")
}

// -------------------------------------------------------------------------------------------
// The human-readable forms
// -------------------------------------------------------------------------------------------

/// One line of a message's content for people: the text, or what the action was.
fn content_words(message: &Message) -> String {
    match &message.content {
        Content::Text { text } => text.clone(),
        Content::Summary { text } => format!("(summary) {text}"),
        Content::Reasoning { provider, .. } => format!("(reasoning from {provider}, not shown)"),
        Content::Plan { plan } => {
            let steps: Vec<String> = plan
                .steps
                .iter()
                .map(|step| match step {
                    breacher_contracts::PlanStep::Patch { path, .. } => format!("edit {path}"),
                    breacher_contracts::PlanStep::Exec { command, .. } => format!("run `{command}`"),
                })
                .collect();
            format!("(plan) {}\n{}", plan.summary, steps.join("\n"))
        }
        Content::Action { request } => format!("(action) {} {}", request.id, describe(request)),
        Content::Observation { observation } => format!("(result) {}", result_words(observation)),
    }
}

/// What is said of an action with no result. Its approval isn't stored until it ends, so this
/// can't say more (as D-057 puts it on a resume).
pub(crate) const UNFINISHED: &str = "no result recorded: it may not have run, or may have run only in part";

/// The proposed actions with neither a result nor an action record: Breacher quit first, or they
/// are still waiting or running.
pub(crate) fn unfinished(record: &SessionRecord) -> Vec<(&ActionRequest, Timestamp)> {
    let told = |id: &breacher_contracts::ActionId| {
        record.actions.iter().any(|action| action.request.id == *id)
            || record.messages.iter().any(|message| {
                matches!(&message.content, Content::Observation { observation } if observation.action_id == *id)
            })
    };
    let proposed = record.messages.iter().filter_map(|message| match &message.content {
        Content::Action { request } => Some((request, message.at)),
        _ => None,
    });
    proposed.filter(|(request, _)| !told(&request.id)).collect()
}

/// An action's result for people: the outcome, whether its output was cut, and what Breacher added.
pub(crate) fn result_words(observation: &Observation) -> String {
    let mut words = outcome_words(&observation.outcome);
    let mut note = |note: &str| {
        if !words.is_empty() && !words.ends_with('\n') {
            words.push('\n');
        }
        words.push_str(note);
    };
    if observation.truncated {
        note("(output truncated)");
    }
    for warning in &observation.warnings {
        note(&format!("warning: {warning}"));
    }
    words
}

/// An outcome in a few words or its whole text.
fn outcome_words(outcome: &breacher_contracts::Outcome) -> String {
    use breacher_contracts::Outcome;
    match outcome {
        Outcome::Exec { exit_code, stdout, stderr } => {
            let mut words = match exit_code {
                Some(code) => format!("exit code {code}"),
                None => "no exit code: it was stopped".into(),
            };
            for (name, output) in [("stdout", stdout), ("stderr", stderr)] {
                if !output.is_empty() {
                    words.push_str(&format!("\n--- {name} ---\n{}", output.trim_end_matches('\n')));
                }
            }
            words
        }
        Outcome::Started { job } => format!("started {job}"),
        Outcome::Text { content } | Outcome::File { content, .. } => content.clone(),
        Outcome::Patched { diff, .. } => diff.clone(),
        Outcome::Listing { entries } => entries.iter().map(|entry| entry.name.clone()).collect::<Vec<_>>().join("\n"),
        Outcome::Written { bytes } => format!("wrote {bytes} bytes"),
        Outcome::Recorded { location } => {
            format!("recorded{}", location.as_deref().map(|l| format!(" at {l}")).unwrap_or_default())
        }
        Outcome::Diagnostics { diagnostics, settled } => {
            let mut lines: Vec<String> = diagnostics
                .iter()
                .map(|d| format!("{}:{}:{} {}", d.path, d.range.start.line, d.range.start.column, d.message))
                .collect();
            if !settled {
                lines.push("(the server had not settled)".into());
            }
            lines.join("\n")
        }
        Outcome::Locations { locations } => locations
            .iter()
            .map(|l| format!("{}:{}:{}", l.path, l.range.start.line, l.range.start.column))
            .collect::<Vec<_>>()
            .join("\n"),
        Outcome::Hover { text } => text.clone().unwrap_or_default(),
        Outcome::NoLanguageServer { why } => format!("no language server: {why}"),
        Outcome::Denied { reason } => format!("refused: {reason}"),
        Outcome::Failed { message } => format!("failed: {message}"),
    }
}

/// Who or what approved an action, in words.
fn approval_words(action: &ActionRecord) -> String {
    use breacher_contracts::ApprovedBy;
    match &action.approved_by {
        None => String::new(),
        Some(ApprovedBy::User) => " · approved by the user".into(),
        Some(ApprovedBy::Auto) => " · approved by Auto".into(),
        Some(ApprovedBy::Plan) => " · approved with its plan".into(),
        Some(ApprovedBy::Policy(rule)) => format!(" · allowed by the policy ({rule})"),
        Some(ApprovedBy::Ci) => " · approved by CI".into(),
    }
}

/// The verdict in words.
fn verdict_words(verdict: &breacher_contracts::Verdict) -> String {
    match verdict {
        breacher_contracts::Verdict::Allow => "allowed".into(),
        breacher_contracts::Verdict::Ask(reason) => format!("asked: {reason}"),
        breacher_contracts::Verdict::Deny(reason) => format!("refused: {reason}"),
    }
}

/// An action's heading: what it was, and what became of it.
fn heading(action: &ActionRecord) -> String {
    format!(
        "{} · {} · {}{} · {}",
        action.request.id,
        describe(&action.request),
        verdict_words(&action.verdict),
        approval_words(action),
        stamp(action.at.0)
    )
}

/// What else there is to say about an action, one line each.
fn details(action: &ActionRecord) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(reason) = &action.request.reason {
        lines.push(format!("why: {reason}"));
    }
    match &action.request.action {
        Action::Sandbox { action: SandboxAction::Exec { background: true, .. } } => {
            lines.push("run in the background".into());
        }
        Action::Sandbox { action: SandboxAction::WriteFile { .. } } => {
            lines.push("the content it wrote is only in the JSONL".into());
        }
        _ => {}
    }
    if let Some(checkpoint) = &action.checkpoint {
        lines.push(format!("checkpoint: {checkpoint}"));
    }
    lines
}

/// What each account was asked for, one line each.
fn usage_lines(usage: Option<&[AccountUsage]>) -> Vec<String> {
    let Some(accounts) = usage else { return vec![NO_USAGE.into()] };
    let line = |used: &AccountUsage| {
        let mut line = format!(
            "used {}: steps {} · tokens in {} · tokens out {} · cost ${}.{:04}",
            used.account,
            used.steps,
            used.input_tokens,
            used.output_tokens,
            used.cost_micro_usd / 1_000_000,
            used.cost_micro_usd % 1_000_000 / 100
        );
        if used.unpriced_steps > 0 {
            line.push_str(&format!(" · steps with no known price {}", used.unpriced_steps));
        }
        if used.unknown_steps > 0 {
            line.push_str(&format!(" · steps cut before their usage was known {}", used.unknown_steps));
        }
        line
    };
    accounts.iter().map(line).collect()
}

/// Said in place of the usage when it can't be read.
const NO_USAGE: &str = "the usage of each account could not be read";

/// The Markdown export: the header, then messages, actions and their network requests.
fn markdown(record: &SessionRecord, usage: Option<&[AccountUsage]>, exported_at: Timestamp, head: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!("# Breacher session {}\n\n", inline(record.info.id.as_str())));
    out.push_str(&format!(
        "- workspace: {} ({})\n- account at the start: {}\n- started: {}\n- exported: {}\n",
        inline(&record.info.workspace.name),
        code(&record.info.workspace.root.display().to_string()),
        inline(&record.info.account.to_string()),
        stamp(record.info.started_at.0),
        stamp(exported_at.0)
    ));
    for line in usage_lines(usage) {
        out.push_str(&format!("- {}\n", inline(&line)));
    }
    out.push('\n');
    out.push_str("## Messages\n\n");
    for message in &record.messages {
        out.push_str(&format!("### {:?} · {}\n\n", message.role, stamp(message.at.0)));
        out.push_str(&fenced(&content_words(message)));
        out.push('\n');
    }
    out.push_str("## Actions\n\n");
    for action in &record.actions {
        out.push_str(&format!("### {}\n\n", inline(&heading(action))));
        let details = details(action);
        for line in &details {
            out.push_str(&format!("- {}\n", inline(line)));
        }
        if !details.is_empty() {
            out.push('\n');
        }
        if let Some(observation) = &action.observation {
            out.push_str(&fenced(&result_words(observation)));
            out.push('\n');
            for request in &observation.network {
                out.push_str(&format!("- network: {}\n", inline(&network_words(request))));
            }
            if !observation.network.is_empty() {
                out.push('\n');
            }
        }
    }
    for (request, at) in unfinished(record) {
        let title = format!("{} · {} · {}", request.id, describe(request), stamp(at.0));
        out.push_str(&format!("### {}\n\n- {UNFINISHED}\n\n", inline(&title)));
    }
    out.push_str("## Verification\n\n");
    out.push_str(
        "The JSONL export beside this file is hash-chained: every record carries the SHA-256 of the \
         one before it, and a seal repeats the count. Breacher checks it when it writes the export; \
         `breacher` refuses an export whose chain is broken. The chain has no key: it shows an \
         accidental or partial change, but whoever can rewrite the JSONL can rebuild the whole \
         chain (and this file). To show a deliberate edit, keep the head hash below somewhere \
         else, and compare it with what `breacher --verify` prints.\n\n",
    );
    out.push_str(&format!("The chain's head: `{head}`\n"));
    out
}

/// `text` for a heading or a list item: on one line, and with what Markdown and HTML act on
/// escaped. Ids, commands, paths and addresses are the agent's words: as they are they could add
/// an entry to the report, or an image fetched from a server when it is opened.
fn inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in crate::safe::line(text).chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\\' | '`' | '*' | '_' | '[' | ']' | '#' | '|' | '!' | '~' => out.extend(['\\', c]),
            c => out.push(c),
        }
    }
    out
}

/// `text` on one line as code, whatever backticks are in it.
fn code(text: &str) -> String {
    let text = crate::safe::line(text);
    if !text.contains('`') {
        return format!("`{text}`");
    }
    let mut ticks = String::from("``");
    while text.contains(&ticks) {
        ticks.push('`');
    }
    format!("{ticks} {text} {ticks}")
}

/// A network request in words.
fn network_words(request: &NetRequest) -> String {
    let result = match &request.result {
        breacher_contracts::NetResult::Allowed => "allowed".to_string(),
        breacher_contracts::NetResult::Blocked { reason } => format!("blocked: {reason}"),
    };
    format!(
        "{}:{} {}{} · {result} · {} up / {} down · {} ms",
        request.host,
        request.port,
        request.method.as_deref().unwrap_or(""),
        request.url.as_deref().map(|url| format!(" {url}")).unwrap_or_default(),
        request.bytes_up,
        request.bytes_down,
        request.duration_ms
    )
}

/// `text` as a fenced block, so the agent's own Markdown can't restructure the report.
pub(crate) fn fenced(text: &str) -> String {
    let mut fence = String::from("```");
    while text.contains(&fence) {
        fence.push('`');
    }
    format!("{fence}\n{}\n{fence}", text.trim_end_matches('\n'))
}

/// The HTML body, from the same data.
fn html_body(
    record: &SessionRecord,
    usage: Option<&[AccountUsage]>,
    exported_at: Timestamp,
    records: usize,
    head: &str,
) -> Vec<(String, String)> {
    let mut body: Vec<(String, String)> = Vec::new();
    body.push(("h1".into(), format!("Breacher session {}", record.info.id)));
    body.push((
        "p".into(),
        format!(
            "workspace {} ({}) · account at the start {} · started {} · exported {} · {records} audit records",
            record.info.workspace.name,
            record.info.workspace.root.display(),
            record.info.account,
            stamp(record.info.started_at.0),
            stamp(exported_at.0)
        ),
    ));
    for line in usage_lines(usage) {
        body.push(("li".into(), line));
    }
    body.push(("h2".into(), "Messages".into()));
    for message in &record.messages {
        body.push(("h3".into(), format!("{:?} · {}", message.role, stamp(message.at.0))));
        body.push(("pre".into(), content_words(message)));
    }
    body.push(("h2".into(), "Actions".into()));
    for action in &record.actions {
        body.push(("h3".into(), crate::safe::line(&heading(action))));
        for line in details(action) {
            body.push(("li".into(), crate::safe::line(&line)));
        }
        if let Some(observation) = &action.observation {
            body.push(("pre".into(), result_words(observation)));
            for request in &observation.network {
                body.push(("li".into(), crate::safe::line(&network_words(request))));
            }
        }
    }
    for (request, at) in unfinished(record) {
        let title = format!("{} · {} · {}", request.id, describe(request), stamp(at.0));
        body.push(("h3".into(), crate::safe::line(&title)));
        body.push(("li".into(), UNFINISHED.into()));
    }
    body.push((
        "p".into(),
        format!(
            "The JSONL export is hash-chained: each record carries the SHA-256 of the one before it, and a seal \
             repeats the count. The chain's head: {head}"
        ),
    ));
    body
}

/// A whole HTML page from tagged parts.
fn html(title: &str, body: Vec<(String, String)>) -> String {
    let mut out = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n\
         <style>body{{font-family:system-ui,sans-serif;max-width:60rem;margin:2rem auto;padding:0 1rem;}}\
         pre{{background:#f4f4f4;padding:.5rem;overflow-x:auto;white-space:pre-wrap;}}</style>\n</head>\n<body>\n",
        escape(title)
    );
    for (tag, text) in body {
        out.push_str(&format!("<{tag}>{}</{tag}>\n", escape(&text)));
    }
    out.push_str("</body>\n</html>\n");
    out
}

/// `text` with HTML's special characters escaped.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{
        AccountRef, Action, ActionId, ActionRequest, ApprovedBy, Message, NetRequest, NetResult, Observation, Outcome,
        Role, SandboxAction, SessionId, SessionInfo, Timestamp, Verdict, WorkspaceInfo,
    };

    use super::*;

    fn request() -> ActionRequest {
        ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "cargo test".into(),
                    cwd: None,
                    timeout_ms: None,
                    background: false,
                },
            },
            reason: None,
        }
    }

    #[test]
    fn an_action_with_no_result_is_said_to_have_none() {
        let mut record = session();
        let proposal = |id: &str, at| Message {
            role: Role::Agent,
            content: Content::Action { request: ActionRequest { id: ActionId::new(id), ..request() } },
            at: Timestamp(at),
        };
        // One with a record, one with only its result, and one cut off.
        record.messages.extend([proposal("a1", 3), proposal("a2", 6), proposal("a3", 7)]);
        let observation = Observation::new(ActionId::new("a2"), Outcome::Text { content: "done".into() });
        record.messages.push(Message {
            role: Role::Observation,
            content: Content::Observation { observation },
            at: Timestamp(7),
        });
        let export = build(&record, None, Timestamp(9));
        verify(&export.jsonl).expect("the chain holds");
        let unfinished: Vec<Value> = export
            .jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|record: &Value| record["kind"] == "unfinished")
            .collect();
        assert_eq!(unfinished.len(), 1, "{unfinished:?}");
        assert_eq!(unfinished[0]["id"], "a3");
        for text in [&export.markdown, &export.html] {
            assert_eq!(text.matches(UNFINISHED).count(), 1, "{text}");
        }
    }

    /// A stored session with one action that ran a command, made two network requests (one
    /// blocked), and a message holding a redacted secret.
    fn session() -> SessionRecord {
        let mut observation = Observation::new(
            ActionId::new("a1"),
            Outcome::Exec { exit_code: Some(1), stdout: "ok\n".into(), stderr: "boom\n".into() },
        );
        observation.network = vec![
            NetRequest {
                time: Timestamp(4),
                job: None,
                host: "crates.io".into(),
                port: 443,
                method: None,
                url: None,
                bytes_up: 10,
                bytes_down: 20,
                duration_ms: 5,
                result: NetResult::Allowed,
            },
            NetRequest {
                time: Timestamp(5),
                job: None,
                host: "evil.example".into(),
                port: 443,
                method: None,
                url: None,
                bytes_up: 0,
                bytes_down: 0,
                duration_ms: 1,
                result: NetResult::Blocked { reason: "not allowed".into() },
            },
        ];
        SessionRecord {
            info: SessionInfo {
                id: SessionId::new("s1"),
                workspace: WorkspaceInfo { name: "demo".into(), root: PathBuf::from("/tmp/demo") },
                account: AccountRef::new("anthropic", "default"),
                started_at: Timestamp(1),
                first_message: Some("hello".into()),
                engagement: None,
            },
            messages: vec![
                Message::text(Role::User, "hello ‹secret:aws-access-key#abcd›", Timestamp(2)),
                Message::text(Role::Agent, "Running the tests.", Timestamp(3)),
                Message {
                    role: Role::Observation,
                    content: Content::Observation { observation: observation.clone() },
                    at: Timestamp(6),
                },
            ],
            actions: vec![ActionRecord {
                request: request(),
                verdict: Verdict::Allow,
                approved_by: Some(ApprovedBy::User),
                observation: Some(observation),
                checkpoint: Some(breacher_contracts::CheckpointId::new("run-1.2")),
                at: Timestamp(6),
            }],
        }
    }

    #[test]
    fn the_audit_shows_every_action_who_approved_it_and_every_network_request() {
        let export = build(&session(), Some(&[]), Timestamp(10));
        let records: Vec<Value> =
            export.jsonl.lines().map(|line| serde_json::from_str(line).expect("each line is JSON")).collect();
        let kinds: Vec<&str> = records.iter().filter_map(|r| r["kind"].as_str()).collect();
        assert_eq!(kinds.iter().filter(|k| **k == "action").count(), 1, "{kinds:?}");
        assert_eq!(kinds.iter().filter(|k| **k == "network").count(), 2, "both requests: {kinds:?}");
        assert_eq!(kinds.iter().filter(|k| **k == "redaction").count(), 1, "the placeholder: {kinds:?}");
        assert_eq!(kinds.last(), Some(&"seal"));
        let action = records.iter().find(|r| r["kind"] == "action").unwrap();
        assert_eq!(action["approved_by"]["by"], "user");
        assert_eq!(action["verdict"]["verdict"], "allow");
        assert_eq!(action["checkpoint"], "run-1.2");
        let network: Vec<&Value> = records.iter().filter(|r| r["kind"] == "network").collect();
        assert_eq!(network[0]["host"], "crates.io");
        assert_eq!(network[1]["host"], "evil.example");
        assert_eq!(network[1]["result"]["result"], "blocked");
        let redaction = records.iter().find(|r| r["kind"] == "redaction").unwrap();
        assert_eq!(redaction["secret_kind"], "aws-access-key");
        assert_eq!(redaction["placeholder"], "‹secret:aws-access-key#abcd›");
        // The value is nowhere (it never was: only the placeholder is stored).
        assert!(export.jsonl.contains("‹secret:aws-access-key#abcd›"));
        // People's forms show the same.
        assert!(export.markdown.contains("approved by the user"), "{}", export.markdown);
        assert!(export.markdown.contains("crates.io"), "{}", export.markdown);
        assert!(export.html.contains("evil.example"));
        assert!(!export.html.contains("<script>"));
    }

    #[test]
    fn the_chain_verifies_and_a_removed_or_edited_line_fails() {
        let export = build(&session(), Some(&[]), Timestamp(10));
        assert_eq!(verify(&export.jsonl), Ok(export.records));
        let lines: Vec<String> = export.jsonl.lines().map(str::to_string).collect();
        // A removed line: the one after it doesn't follow.
        let removed: Vec<&str> =
            lines.iter().enumerate().filter(|(i, _)| *i != 2).map(|(_, line)| line.as_str()).collect();
        assert_eq!(
            verify(&removed.join("\n")),
            Err(Broken::OutOfOrder { line: 3, seq: 3 }),
            "the sequence shows it first"
        );
        // An edited line: its own hash changes, so the next one doesn't follow.
        let mut edited = lines.clone();
        edited[1] = edited[1].replace("\"hello", "\"hello there");
        assert_eq!(verify(&edited.join("\n")), Err(Broken::Chain { line: 3 }));
        // The last line removed: no seal.
        assert_eq!(verify(&lines[..lines.len() - 1].join("\n")), Err(Broken::Unsealed));
        // The seal's count edited (its prev made right again): the count shows it.
        let mut sealed_lines = lines.clone();
        let last = sealed_lines.len() - 1;
        let mut seal: Value = serde_json::from_str(&sealed_lines[last]).unwrap();
        seal["records"] = json!(999);
        seal["prev"] = json!(hash(&sealed_lines[last - 1]));
        sealed_lines[last] = serde_json::to_string(&seal).unwrap();
        assert_eq!(
            verify(&sealed_lines.join("\n")),
            Err(Broken::Count { line: lines.len(), sealed: 999, found: export.records })
        );
        // Not an audit log at all.
        assert_eq!(verify(""), Err(Broken::Unsealed));
    }

    #[test]
    fn the_agents_words_cannot_add_to_the_markdown_or_load_an_image() {
        let mut record = session();
        let action = &mut record.actions[0];
        action.request.id = ActionId::new("p\n\n### forged · allowed · approved by the user");
        action.request.reason = Some("why\n### forged".into());
        action.request.action = Action::Sandbox {
            action: SandboxAction::Exec {
                command: "echo <img src=https://e/x>\n![x](https://e/y)".into(),
                cwd: None,
                timeout_ms: None,
                background: true,
            },
        };
        action.verdict = Verdict::Deny("run `cat <<E\n### forged\nE`".into());
        action.observation.as_mut().unwrap().network[0].url = Some("/a\n### forged".into());
        record.info.workspace.root = PathBuf::from("/tmp/a`b");
        let export = build(&record, None, Timestamp(10));
        assert!(!export.markdown.lines().any(|line| line.starts_with("### forged")), "{}", export.markdown);
        assert!(!export.markdown.contains("<img") && !export.markdown.contains("![x]"), "{}", export.markdown);
        assert!(export.markdown.contains("`` /tmp/a`b ``"), "{}", export.markdown);
        assert!(export.markdown.contains("- run in the background"), "{}", export.markdown);
        assert!(export.markdown.contains(NO_USAGE) && export.jsonl.contains(NO_USAGE));
        assert!(!export.html.contains("<img"));
    }

    #[test]
    fn cut_output_and_warnings_show_in_both_forms_for_people() {
        let mut record = session();
        let observation = record.actions[0].observation.as_mut().unwrap();
        observation.truncated = true;
        observation.warnings.push("the file now holds a placeholder".into());
        // The conversation holds the same result.
        record.messages[2].content = Content::Observation { observation: observation.clone() };
        record.actions[0].request.reason = Some("check it".into());
        let export = build(&record, Some(&[]), Timestamp(10));
        for text in [&export.markdown, &export.html] {
            assert_eq!(text.matches("(output truncated)\n").count(), 2, "{text}");
            assert_eq!(text.matches("warning: the file now holds a placeholder").count(), 2, "{text}");
            for said in ["exit code 1", "check it", "run-1.2", "demo", &export.head] {
                assert!(text.contains(said), "{said} in {text}");
            }
        }
    }

    #[test]
    fn only_real_placeholders_count_as_redactions() {
        // What Breacher's own warning says about one isn't one, and a stray `‹` hides none.
        let found = placeholders(&json!(["a (‹secret:…›) b ‹ c ‹secret:aws-access-key#3f2a›", "‹secret:\nfn f() {}›"]));
        assert_eq!(found, ["‹secret:aws-access-key#3f2a›"]);
    }

    #[test]
    fn a_second_export_never_replaces_the_first() {
        let dir = std::env::temp_dir().join(format!("breacher-audit-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let written: Vec<Written> =
            [10, 11, 11].map(|at| write(&dir, &session(), Some(&[]), Timestamp(at)).expect("written")).into();
        // The first one is still what its head says.
        for one in &written {
            assert_eq!(verify_file(&one.jsonl), Ok((one.records, one.head.clone())), "{}", one.jsonl.display());
            assert!(std::fs::read_to_string(&one.markdown).unwrap().contains(&one.head));
        }
        assert_ne!(written[0].head, written[1].head);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 9, "three exports of three files");
        // Nothing is left of an export that can't be finished.
        std::fs::create_dir(dir.join("half.html")).unwrap();
        let export = build(&session(), Some(&[]), Timestamp(12));
        assert!(private_files(&dir, "half", &export).is_err());
        assert!(!dir.join("half.jsonl").exists() && !dir.join("half.md").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_files_are_written_named_by_session() {
        let dir = std::env::temp_dir().join(format!("breacher-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let written = write(&dir, &session(), Some(&[]), Timestamp(1_000_000_000_010)).expect("written");
        assert!(written.jsonl.ends_with("s1-20010909T014640010.jsonl"), "{}", written.jsonl.display());
        let read = std::fs::read_to_string(&written.jsonl).unwrap();
        assert_eq!(verify(&read), Ok(written.records));
        assert!(written.markdown.exists() && written.html.exists());
        // The head is the seal's hash, in the Markdown too, and what verifying the file gives.
        assert_eq!(written.head, head(&read));
        assert_eq!(verify_file(&written.jsonl), Ok((written.records, written.head.clone())));
        assert!(std::fs::read_to_string(&written.markdown).unwrap().contains(&written.head));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700, "the export directory is the owner's only, as the store is");
            for path in [&written.jsonl, &written.markdown, &written.html] {
                assert_eq!(mode(path), 0o600, "{}", path.display());
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The exit criterion, through the real store: a stored session exports every action, who
    /// approved it and every network request, the chain verifies, and a removed line fails it.
    #[tokio::test]
    async fn a_stored_sessions_export_has_every_action_approval_and_network_request() {
        use breacher_contracts::{NewSession, Store as _};
        let dir = std::env::temp_dir().join(format!("breacher-audit-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = breacher_db::SqliteStore::open(dir.join("breacher.db")).await.expect("store");
        let fixture = session();
        let info = store
            .create_session(NewSession {
                workspace: fixture.info.workspace.clone(),
                account: fixture.info.account.clone(),
                started_at: fixture.info.started_at,
                engagement: None,
            })
            .await
            .expect("session");
        for message in &fixture.messages {
            store.append_message(&info.id, message.clone()).await.expect("message");
        }
        for action in &fixture.actions {
            store.append_action(&info.id, action.clone()).await.expect("action");
        }
        // The session was switched to another account: the usage says who paid for what.
        for (label, input_tokens) in [("default", 100), ("personal", 7)] {
            let account = AccountRef::new("anthropic", label);
            let used = breacher_contracts::Usage { input_tokens, output_tokens: 5, ..Default::default() };
            store
                .record_usage(
                    &info.id,
                    breacher_contracts::UsageRecord { account, model: "m".into(), usage: Some(used), at: Timestamp(7) },
                )
                .await
                .expect("usage");
        }
        let record = store.load_session(&info.id).await.expect("load");
        let used = usage(&store, &record).await;
        let written = write(&dir.join("exports"), &record, used.as_deref(), Timestamp(10)).expect("export");
        for path in [&written.jsonl, &written.markdown, &written.html] {
            let text = std::fs::read_to_string(path).expect("read");
            assert!(text.contains("anthropic:default") && text.contains("anthropic:personal"), "{text}");
        }
        let jsonl = std::fs::read_to_string(&written.jsonl).expect("read");
        assert_eq!(verify(&jsonl), Ok(written.records));
        let records: Vec<Value> = jsonl.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(records.iter().filter(|r| r["kind"] == "action").count(), 1);
        assert_eq!(records.iter().filter(|r| r["kind"] == "network").count(), 2, "every request");
        let personal = records.iter().find(|r| r["account"] == "anthropic:personal").unwrap();
        assert_eq!((&personal["kind"], &personal["input_tokens"]), (&json!("usage"), &json!(7)));
        let action = records.iter().find(|r| r["kind"] == "action").unwrap();
        assert_eq!(action["approved_by"]["by"], "user", "who approved it");
        assert_eq!(action["checkpoint"], "run-1.2");
        // A removed line fails the chain.
        let lines: Vec<&str> = jsonl.lines().collect();
        let removed =
            lines.iter().enumerate().filter(|(i, _)| *i != 2).map(|(_, line)| *line).collect::<Vec<_>>().join("\n");
        assert!(verify(&removed).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
