//! The evidence report (`/report`, Stage 21, #25): an engagement's evidence set turned into a
//! deliverable for people — a CTF writeup or a bounty report, in Markdown.
//!
//! [`build`] is a pure function from an [`Engagement`] and its [`EvidenceItem`]s to one Markdown
//! string, so it is unit-testable; the file-writing lives in the `/report` command handler
//! (`tui.rs`), which writes it under [`paths::reports_dir`](crate::paths::reports_dir).
//!
//! The report is a **local draft**: the evidence is the agent's own words (notes, findings, PoC
//! scripts), so, like the audit export, every heading and list item is escaped and every block of
//! the agent's text is fenced ([`crate::audit::fenced`]) — its Markdown can't restructure the
//! report or load a remote image. The user reviews it before sharing it.

use breacher_contracts::{
    BountyClass, Category, Engagement, EngagementKind, EvidenceItem, EvidenceKind, FindingSeverity, Poc, Scope, Target,
    TargetKind, Timestamp,
};

/// Builds the Markdown report for `engagement` from its evidence set `items` (oldest first),
/// `generated_at` being now. A CTF engagement gets a writeup; a bounty engagement gets a findings
/// report. Pure: no I/O, so the caller writes the string to a file.
pub(crate) fn build(engagement: &Engagement, items: &[EvidenceItem], generated_at: Timestamp) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", inline(&engagement.title)));
    out.push_str(&format!("- generated: {}\n", stamp(generated_at)));
    out.push_str(&format!("- created: {}\n\n", stamp(engagement.created_at)));
    match &engagement.kind {
        EngagementKind::Ctf { category } => ctf_writeup(&mut out, engagement, *category, items),
        EngagementKind::Bounty { classes } => bounty_report(&mut out, engagement, classes, items),
    }
    footer(&mut out);
    out
}

/// A CTF writeup: the challenge framing, the targets, the recognised flag(s), the approach (from
/// the notes and artifacts, in order) and any PoCs.
fn ctf_writeup(out: &mut String, engagement: &Engagement, category: Category, items: &[EvidenceItem]) {
    out.push_str("## Challenge\n\n");
    out.push_str(&format!("- kind: CTF ({})\n", category_word(category)));
    if let Some(flag) = &engagement.flag_format {
        out.push_str(&format!("- flag format: {}\n", code(&flag.pattern)));
    }
    out.push('\n');
    targets(out, &engagement.targets);

    out.push_str("## Flag\n\n");
    let flags = of_flags(items);
    if flags.is_empty() {
        out.push_str("No flag was recognised yet.\n\n");
    } else {
        for flag in &flags {
            out.push_str(&format!("- {}\n", code(flag)));
        }
        out.push('\n');
    }

    out.push_str("## Approach\n\n");
    let steps = notes_and_artifacts(items);
    if steps.is_empty() {
        out.push_str("No notes were kept. Use `/note <text>` while you work to record the approach.\n\n");
    } else {
        for (label, body) in steps {
            if let Some(label) = label {
                out.push_str(&format!("### {}\n\n", inline(&label)));
            }
            out.push_str(&crate::audit::fenced(&body));
            out.push_str("\n\n");
        }
    }

    pocs(out, items);
}

/// A bounty report: the scope summary, then one section per proven finding, then the rest of the
/// evidence (notes, artifacts, standalone PoCs and any flags) as supporting material.
fn bounty_report(out: &mut String, engagement: &Engagement, classes: &[BountyClass], items: &[EvidenceItem]) {
    out.push_str("## Summary\n\n");
    out.push_str(&format!("- kind: bug bounty\n- classes in view: {}\n", class_words(classes)));
    out.push('\n');
    out.push_str("### Scope\n\n");
    scope(out, &engagement.scope);
    targets(out, &engagement.targets);

    out.push_str("## Findings\n\n");
    let findings = of_findings(items);
    if findings.is_empty() {
        out.push_str("No findings were written up yet.\n\n");
    } else {
        for (n, finding) in findings.iter().enumerate() {
            finding_section(out, n + 1, finding);
        }
    }

    out.push_str("## Supporting evidence\n\n");
    let steps = notes_and_artifacts(items);
    let standalone = of_pocs(items);
    let flags = of_flags(items);
    if steps.is_empty() && standalone.is_empty() && flags.is_empty() {
        out.push_str("None beyond the findings above.\n\n");
    }
    for (label, body) in steps {
        if let Some(label) = label {
            out.push_str(&format!("### {}\n\n", inline(&label)));
        }
        out.push_str(&crate::audit::fenced(&body));
        out.push_str("\n\n");
    }
    for poc in standalone {
        out.push_str("### Proof of concept\n\n");
        poc_block(out, &poc);
    }
    if !flags.is_empty() {
        out.push_str("### Flags\n\n");
        for flag in &flags {
            out.push_str(&format!("- {}\n", code(flag)));
        }
        out.push('\n');
    }
}

/// One finding's section: the class, severity, estimated CVSS vector (if any), the impact/summary,
/// the steps to reproduce, the PoC's script and the remediation.
fn finding_section(out: &mut String, n: usize, finding: &Finding) {
    out.push_str(&format!("### {n}. {} ({})\n\n", inline(&finding.class), severity_word(finding.severity)));
    if let Some(cvss) = &finding.cvss {
        out.push_str(&format!("- estimated CVSS v3.1: {}\n\n", code(cvss)));
    }
    out.push_str("**Summary and impact**\n\n");
    out.push_str(&block(&finding.summary, "No summary was written."));
    out.push_str("**Steps to reproduce**\n\n");
    out.push_str(&block(&finding.steps, "No steps were written."));
    out.push_str("**Proof of concept**\n\n");
    poc_block(out, &finding.poc);
    out.push_str("**Remediation**\n\n");
    out.push_str(&block(&finding.remediation, "No remediation was suggested."));
}

/// A PoC as a section's body: its summary, then its re-runnable script, then how many replayable
/// requests it carries.
fn poc_block(out: &mut String, poc: &Poc) {
    if !poc.summary.trim().is_empty() {
        out.push_str(&format!("{}\n\n", inline(&poc.summary)));
    }
    if !poc.script.trim().is_empty() {
        out.push_str(&crate::audit::fenced(&poc.script));
        out.push_str("\n\n");
    }
    if !poc.requests.is_empty() {
        let n = poc.requests.len();
        out.push_str(&format!(
            "_{n} replayable request{} captured; replay through the scope-checked proxy._\n\n",
            if n == 1 { "" } else { "s" }
        ));
    }
}

/// The PoC evidence (standalone and findings') listed under its own heading.
fn pocs(out: &mut String, items: &[EvidenceItem]) {
    let standalone = of_pocs(items);
    if standalone.is_empty() {
        return;
    }
    out.push_str("## Proofs of concept\n\n");
    for poc in standalone {
        poc_block(out, &poc);
    }
}

/// The targets as a list, or a line when there are none.
fn targets(out: &mut String, targets: &[Target]) {
    out.push_str("### Targets\n\n");
    if targets.is_empty() {
        out.push_str("None recorded.\n\n");
        return;
    }
    for target in targets {
        out.push_str(&format!("- {} — {}\n", inline(&target.label), inline(&target_words(&target.kind))));
    }
    out.push('\n');
}

/// The scope as in/out-of-scope lists.
fn scope(out: &mut String, scope: &Scope) {
    let rule = |r: &breacher_contracts::ScopeRule| {
        let ports = r.ports.as_ref().map(|p| format!(":{p:?}")).unwrap_or_default();
        let path = r.path_prefix.clone().unwrap_or_default();
        format!("{}{ports}{path}", r.host)
    };
    out.push_str("In scope:\n\n");
    if scope.in_scope.is_empty() {
        out.push_str("- none listed\n");
    } else {
        for r in &scope.in_scope {
            out.push_str(&format!("- {}\n", code(&rule(r))));
        }
    }
    out.push('\n');
    if !scope.out_of_scope.is_empty() {
        out.push_str("Out of scope:\n\n");
        for r in &scope.out_of_scope {
            out.push_str(&format!("- {}\n", code(&rule(r))));
        }
        out.push('\n');
    }
    if let Some(rate) = scope.rate_limit {
        out.push_str(&format!("Rate limit: {rate} requests per second per target.\n\n"));
    }
}

/// The closing note: this is a local draft to review before it is shared.
fn footer(out: &mut String) {
    out.push_str("---\n\n");
    out.push_str(
        "_This is a local draft built from the engagement's evidence set. The agent's own text is \
         fenced so it can't restructure the report. Review it — check the claims, the impact and the \
         scope — before you share it with anyone._\n",
    );
}

/// A finding's fields, pulled out of the evidence set for the report.
struct Finding {
    class: String,
    severity: FindingSeverity,
    cvss: Option<String>,
    summary: String,
    steps: String,
    remediation: String,
    poc: Poc,
}

/// The findings in the evidence set, in order.
fn of_findings(items: &[EvidenceItem]) -> Vec<Finding> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            EvidenceKind::Finding { class, severity, cvss, summary, steps, remediation, poc } => Some(Finding {
                class: class.clone(),
                severity: *severity,
                cvss: cvss.clone(),
                summary: summary.clone(),
                steps: steps.clone(),
                remediation: remediation.clone(),
                poc: poc.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// The standalone PoCs in the evidence set, in order.
fn of_pocs(items: &[EvidenceItem]) -> Vec<Poc> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            EvidenceKind::Poc { poc } => Some(poc.clone()),
            _ => None,
        })
        .collect()
}

/// The recognised flags in the evidence set, in order.
fn of_flags(items: &[EvidenceItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            EvidenceKind::Flag { value } => Some(value.clone()),
            _ => None,
        })
        .collect()
}

/// The notes and artifacts in order, as (optional heading, body): a note has no heading, an
/// artifact's label is its heading.
fn notes_and_artifacts(items: &[EvidenceItem]) -> Vec<(Option<String>, String)> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            EvidenceKind::Note { text } => Some((None, text.clone())),
            EvidenceKind::Artifact { label, body } => Some((Some(label.clone()), body.clone())),
            _ => None,
        })
        .collect()
}

/// A field as a fenced block, or a stand-in line when it is empty.
fn block(text: &str, empty: &str) -> String {
    if text.trim().is_empty() { format!("{empty}\n\n") } else { format!("{}\n\n", crate::audit::fenced(text)) }
}

/// A target's address in words, as the engagement brief describes it.
fn target_words(kind: &TargetKind) -> String {
    match kind {
        TargetKind::File { path } => format!("file {path}"),
        TargetKind::Remote { host, port, tls } => {
            format!("{} service at {host} port {port}", if *tls { "TLS" } else { "TCP" })
        }
        TargetKind::Url { url } => url.clone(),
    }
}

/// A CTF category in a word.
fn category_word(category: Category) -> &'static str {
    match category {
        Category::Web => "web",
        Category::Pwn => "pwn",
        Category::Crypto => "crypto",
        Category::Rev => "reverse engineering",
        Category::Forensics => "forensics",
        Category::Misc => "misc",
    }
}

/// The bounty classes in view, comma-separated.
fn class_words(classes: &[BountyClass]) -> String {
    if classes.is_empty() {
        return "none named".into();
    }
    classes
        .iter()
        .map(|class| match class {
            BountyClass::Idor => "IDOR / broken access control".to_string(),
            BountyClass::Ssrf => "SSRF".to_string(),
            BountyClass::Xss => "XSS".to_string(),
            BountyClass::Auth => "auth / session".to_string(),
            BountyClass::Injection => "injection".to_string(),
            BountyClass::Other(name) => name.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A finding severity in a word.
fn severity_word(severity: FindingSeverity) -> &'static str {
    match severity {
        FindingSeverity::Info => "Info",
        FindingSeverity::Low => "Low",
        FindingSeverity::Medium => "Medium",
        FindingSeverity::High => "High",
        FindingSeverity::Critical => "Critical",
    }
}

/// Milliseconds since the epoch as a readable UTC time.
fn stamp(at: Timestamp) -> String {
    crate::sessions::stamp(at)
}

/// `text` for a heading or a list item: on one line, with what Markdown and HTML act on escaped, so
/// the agent's own words can't add to the report or load a remote image (as in the audit export).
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

#[cfg(test)]
mod tests {
    use breacher_contracts::{
        EngagementId, EvidenceId, FlagFormat, HttpExchange, ScopeRule, ToolkitProfile, WorkspaceInfo,
    };

    use super::*;

    fn item(kind: EvidenceKind) -> EvidenceItem {
        EvidenceItem { id: EvidenceId::new("ev"), engagement: EngagementId::new("e1"), kind, at: Timestamp(0) }
    }

    fn engagement(kind: EngagementKind, title: &str) -> Engagement {
        Engagement {
            id: EngagementId::new("e1"),
            kind,
            title: title.into(),
            workspace: WorkspaceInfo { name: "w".into(), root: std::path::PathBuf::from("/tmp/w") },
            targets: vec![Target {
                kind: TargetKind::Url { url: "https://acme.com".into() },
                label: "main site".into(),
            }],
            scope: Scope {
                in_scope: vec![ScopeRule { host: "acme.com".into(), ports: None, path_prefix: None }],
                ..Scope::empty()
            },
            toolkit: ToolkitProfile::default(),
            flag_format: None,
            created_at: Timestamp(0),
        }
    }

    fn poc() -> Poc {
        Poc {
            summary: "login bypass".into(),
            requests: vec![HttpExchange {
                id: breacher_contracts::ExchangeId::new("x1"),
                method: "POST".into(),
                url: "https://acme.com/login".into(),
                request_headers: Vec::new(),
                request_body: Vec::new(),
                status: 200,
                response_headers: Vec::new(),
                response_body: Vec::new(),
                at: Timestamp(0),
            }],
            script: "curl -sS https://acme.com/login".into(),
        }
    }

    #[test]
    fn a_ctf_writeup_has_the_challenge_the_flag_and_the_approach() {
        let mut ctf = engagement(EngagementKind::Ctf { category: Category::Web }, "picoCTF: baby-web");
        ctf.flag_format = Some(FlagFormat { pattern: r"flag\{.*\}".into() });
        let items = vec![
            item(EvidenceKind::Note { text: "found a SQLi in the login form".into() }),
            item(EvidenceKind::Artifact { label: "sqlmap output".into(), body: "available databases [2]".into() }),
            item(EvidenceKind::Flag { value: "flag{sqli_wins}".into() }),
            item(EvidenceKind::Poc { poc: poc() }),
        ];
        let md = build(&ctf, &items, Timestamp(0));
        assert!(md.contains("# picoCTF: baby-web"), "{md}");
        assert!(md.contains("## Challenge"), "{md}");
        assert!(md.contains("kind: CTF (web)"), "{md}");
        assert!(md.contains("## Flag"), "{md}");
        assert!(md.contains("flag{sqli_wins}"), "{md}");
        assert!(md.contains("## Approach"), "{md}");
        assert!(md.contains("found a SQLi in the login form"), "{md}");
        assert!(md.contains("sqlmap output"), "{md}");
        assert!(md.contains("## Proofs of concept"), "{md}");
        assert!(md.contains("login bypass"), "{md}");
        assert!(md.contains("local draft"), "the footer: {md}");
        // No bounty sections in a CTF writeup.
        assert!(!md.contains("## Findings"), "{md}");
    }

    #[test]
    fn a_bounty_report_has_a_finding_section_per_finding_then_supporting_evidence() {
        let bounty = engagement(
            EngagementKind::Bounty { classes: vec![BountyClass::Idor, BountyClass::Xss] },
            "acme.com bounty",
        );
        let items = vec![
            item(EvidenceKind::Finding {
                class: "IDOR on /api/users".into(),
                severity: FindingSeverity::High,
                cvss: Some("CVSS:3.1/AV:N/AC:L/PR:L/UI:N/S:U/C:H/I:N/A:N".into()),
                summary: "any user can read another user's record".into(),
                steps: "1. log in\n2. GET /api/users/1234".into(),
                remediation: "check the object owner".into(),
                poc: poc(),
            }),
            item(EvidenceKind::Note { text: "the id is sequential".into() }),
            item(EvidenceKind::Flag { value: "n/a".into() }),
        ];
        let md = build(&bounty, &items, Timestamp(0));
        assert!(md.contains("# acme.com bounty"), "{md}");
        assert!(md.contains("## Summary"), "{md}");
        assert!(md.contains("classes in view: IDOR / broken access control, XSS"), "{md}");
        assert!(md.contains("### Scope"), "{md}");
        assert!(md.contains("acme.com"), "{md}");
        assert!(md.contains("## Findings"), "{md}");
        assert!(md.contains("1. IDOR on /api/users (High)"), "{md}");
        assert!(md.contains("estimated CVSS v3.1"), "{md}");
        assert!(md.contains("AV:N/AC:L"), "{md}");
        assert!(md.contains("Steps to reproduce"), "{md}");
        assert!(md.contains("GET /api/users/1234"), "{md}");
        assert!(md.contains("Remediation"), "{md}");
        assert!(md.contains("check the object owner"), "{md}");
        assert!(md.contains("## Supporting evidence"), "{md}");
        assert!(md.contains("the id is sequential"), "{md}");
        assert!(md.contains("local draft"), "{md}");
        // No CTF-only section.
        assert!(!md.contains("## Challenge"), "{md}");
    }

    #[test]
    fn an_empty_evidence_set_still_builds_a_sound_report() {
        let ctf = engagement(EngagementKind::Ctf { category: Category::Pwn }, "empty");
        let md = build(&ctf, &[], Timestamp(0));
        assert!(md.contains("No flag was recognised yet."), "{md}");
        assert!(md.contains("No notes were kept."), "{md}");
        let bounty = engagement(EngagementKind::Bounty { classes: Vec::new() }, "empty bounty");
        let md = build(&bounty, &[], Timestamp(0));
        assert!(md.contains("No findings were written up yet."), "{md}");
        assert!(md.contains("None beyond the findings above."), "{md}");
    }

    #[test]
    fn the_agents_words_cannot_restructure_the_report_or_load_an_image() {
        // Inline fields (title, target label) are escaped; a multi-line value can't inject a heading
        // or an image reference. Body fields (notes) are fenced, which makes their Markdown inert.
        let mut ctf = engagement(EngagementKind::Ctf { category: Category::Web }, "t\n## Forged\n![x](https://e/y)");
        ctf.targets[0].label = "![x](https://e/y)".into();
        let items = vec![item(EvidenceKind::Note { text: "ok\n```\nbreakout\n```\n## heading".into() })];
        let md = build(&ctf, &items, Timestamp(0));
        // Escaped inline fields: a newline becomes a visible stand-in, so no injected heading starts
        // a line and the image marker is backslash-escaped, never a live `![x](…)`.
        assert!(!md.lines().any(|line| line.starts_with("## Forged")), "a forged heading starts a line: {md}");
        assert!(!md.contains("![x](https://e/y)"), "the image reference must be escaped: {md}");
        assert!(md.contains(r"\!\[x\]"), "the inline fields are escaped: {md}");
        // A note whose own text holds a fence is wrapped in a longer fence, so it can't break out.
        assert!(md.contains("````"), "the note's fence is widened past its own backticks: {md}");
    }
}
