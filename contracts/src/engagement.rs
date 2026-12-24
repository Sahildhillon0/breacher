//! The [`Engagement`] contract (Stage 18, #19 and #20): one CTF challenge or one authorized
//! bounty target, the toolkit it uses, and the scope it is confined to.
//!
//! Stage 18 defines and stores these types and provisions the toolkit. The [`Scope`] is captured
//! at intake here; the sandbox begins *enforcing* it in Stage 19 (#21). Nothing in this module
//! reaches a target — it describes the engagement.

use serde::{Deserialize, Serialize};

use crate::{EngagementId, Timestamp, ToolId, WorkspaceInfo};

/// One CTF challenge or one authorized bounty target the agent is working.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Engagement {
    /// Assigned by the [`Store`](crate::Store).
    pub id: EngagementId,
    /// CTF or bounty, with the kind-specific framing.
    pub kind: EngagementKind,
    /// A short human title, e.g. "picoCTF: baby-rev" or "acme.com bounty".
    pub title: String,
    /// Where the engagement's files live; reuses the session workspace model.
    pub workspace: WorkspaceInfo,
    /// What the agent works against. At least one.
    pub targets: Vec<Target>,
    /// In/out-of-scope rules and rules of engagement. Captured now; enforced in Stage 19 (#21).
    pub scope: Scope,
    /// Which tools to provision for this engagement (#20).
    pub toolkit: ToolkitProfile,
    /// How a flag looks, for Stage 21's verifier. `None` for a bounty engagement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag_format: Option<FlagFormat>,
    /// When the engagement was created.
    pub created_at: Timestamp,
}

/// CTF and bounty are co-equal workflows; the kind decides the intake fields and the default
/// toolkit and playbooks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EngagementKind {
    /// A Capture-the-Flag challenge of one category.
    Ctf {
        /// The challenge category.
        category: Category,
    },
    /// An authorized bug-bounty target, with the vulnerability classes in view.
    Bounty {
        /// The vulnerability classes the hunt is looking for.
        classes: Vec<BountyClass>,
    },
}

/// A CTF challenge category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Web exploitation.
    Web,
    /// Binary exploitation (pwn).
    Pwn,
    /// Cryptography.
    Crypto,
    /// Reverse engineering.
    Rev,
    /// Forensics.
    Forensics,
    /// Anything else (OSINT, misc).
    Misc,
}

/// A bug-bounty vulnerability class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BountyClass {
    /// Insecure direct object reference / broken access control.
    Idor,
    /// Server-side request forgery.
    Ssrf,
    /// Cross-site scripting.
    Xss,
    /// Authentication or session flaws.
    Auth,
    /// Injection (SQL, command, template, ...).
    Injection,
    /// Any other class, named.
    Other(String),
}

/// One thing the engagement works against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// What kind of target, with its address.
    pub kind: TargetKind,
    /// A short label for the UI and reports.
    pub label: String,
}

/// What a [`Target`] points at. Shared by CTF and bounty engagements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TargetKind {
    /// A downloaded challenge file or binary, by path relative to the workspace.
    File {
        /// Path to the file, relative to the engagement's workspace.
        path: String,
    },
    /// A raw TCP service, as `nc host port` reaches.
    Remote {
        /// The host to connect to.
        host: String,
        /// The TCP port.
        port: u16,
        /// Whether the service speaks TLS.
        tls: bool,
    },
    /// A web target: a URL, or an in-scope host/path prefix.
    Url {
        /// The URL or host/path prefix.
        url: String,
    },
}

/// What is in and out of scope, plus the rules of engagement. **Stored** in Stage 18; the sandbox
/// begins **enforcing** it in Stage 19 (#21), where this type likely moves into or extends the
/// policy layer. It is recorded at intake so "authorized targets only" is enforceable, not a note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    /// Targets the engagement is allowed to touch.
    pub in_scope: Vec<ScopeRule>,
    /// Targets explicitly out of bounds, which win over `in_scope`.
    #[serde(default)]
    pub out_of_scope: Vec<ScopeRule>,
    /// Maximum requests per second per target, if the program sets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<u32>,
    /// Payload classes the engagement forbids, e.g. "dos", "destructive".
    #[serde(default)]
    pub forbidden: Vec<String>,
    /// Free-text rules of engagement, shown to the agent and kept with the engagement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roe_note: Option<String>,
}

impl Scope {
    /// An empty scope: nothing allowed, nothing forbidden by name. The intake fills it in.
    pub fn empty() -> Self {
        Self { in_scope: Vec::new(), out_of_scope: Vec::new(), rate_limit: None, forbidden: Vec::new(), roe_note: None }
    }

    /// How a connection to `host`:`port` (with an optional URL `path`) checks against the scope
    /// (#21). An `out_of_scope` rule wins over `in_scope`; a target matching neither is `Unlisted`,
    /// which the sandbox refuses unless the user overrides it for that one action.
    pub fn decide(&self, host: &str, port: u16, path: Option<&str>) -> ScopeDecision {
        if self.out_of_scope.iter().any(|rule| rule.matches(host, port, path)) {
            ScopeDecision::OutOfScope
        } else if self.in_scope.iter().any(|rule| rule.matches(host, port, path)) {
            ScopeDecision::InScope
        } else {
            ScopeDecision::Unlisted
        }
    }
}

/// How a target checks against a [`Scope`] (#21).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeDecision {
    /// Matches an in-scope rule and no out-of-scope rule: allowed.
    InScope,
    /// Matches an out-of-scope rule: refused, and not overridable (it was listed as off-limits).
    OutOfScope,
    /// Matches no rule: refused, but the user may override it for that one action.
    Unlisted,
}

/// A host/port/path-prefix matcher. Starts simple; Stage 19 (#21) refines wildcards and paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeRule {
    /// The host or host pattern, e.g. `acme.com` or `*.acme.com`.
    pub host: String,
    /// The allowed ports; `None` means any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<u16>>,
    /// A URL path prefix the rule is limited to, for web targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
}

impl ScopeRule {
    /// Whether this rule covers `host`:`port` — and `path`, for a rule limited to a web path. A
    /// rule with a `path_prefix` never matches a connection that has no path (a raw TCP target).
    pub fn matches(&self, host: &str, port: u16, path: Option<&str>) -> bool {
        host_matches(&self.host, host)
            && self.ports.as_ref().is_none_or(|ports| ports.contains(&port))
            && match (&self.path_prefix, path) {
                // A `..` segment could normalise past the prefix on the server, so a path that has
                // one never matches a path-limited rule (it falls out of scope rather than in).
                (Some(prefix), Some(p)) => !has_dotdot(p) && p.starts_with(prefix.as_str()),
                (Some(_), None) => false,
                (None, _) => true,
            }
    }
}

/// Matches a host against a rule's host pattern: a single leading `*.` wildcard (`*.acme.com`
/// covers `acme.com` and any subdomain), otherwise exact. Case is ignored.
/// Whether a URL path has a `..` segment, which a server might normalise past a scope prefix.
fn has_dotdot(path: &str) -> bool {
    path.split(['/', '\\']).any(|segment| segment == "..")
}

fn host_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    match pattern.strip_prefix("*.") {
        Some(base) => host == base || host.ends_with(&format!(".{base}")),
        None => host == pattern,
    }
}

/// How a CTF flag looks, so Stage 21 (#24) can recognise one, e.g. the regex `flag\{.*\}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlagFormat {
    /// A regular expression matching a flag.
    pub pattern: String,
}

/// The tools provisioned for an engagement (#20): a preset chosen by category, with per-engagement
/// additions and removals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolkitProfile {
    /// The starting set of tools.
    pub preset: ToolkitPreset,
    /// Tools to add beyond the preset.
    #[serde(default)]
    pub add: Vec<ToolId>,
    /// Tools from the preset to leave out.
    #[serde(default)]
    pub remove: Vec<ToolId>,
}

impl ToolkitProfile {
    /// Just the preset, with no changes.
    pub fn preset(preset: ToolkitPreset) -> Self {
        Self { preset, add: Vec::new(), remove: Vec::new() }
    }
}

impl Default for ToolkitProfile {
    fn default() -> Self {
        Self::preset(ToolkitPreset::Minimal)
    }
}

/// A named starting set of offensive tools (#20). What each preset contains is decided by the
/// sandbox when it provisions the toolkit; the profile only names the set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolkitPreset {
    /// Web tooling (an HTTP client, a proxy, ffuf, sqlmap).
    Web,
    /// Binary-exploitation tooling (pwntools, gdb, a disassembler).
    Pwn,
    /// Cryptography tooling.
    Crypto,
    /// Reverse-engineering tooling (radare2, Ghidra headless).
    Rev,
    /// Forensics tooling (binwalk, carving, hashing).
    Forensics,
    /// Bug-bounty recon and web tooling (nmap, ffuf, a proxy).
    Bounty,
    /// The smallest useful set; the default.
    #[default]
    Minimal,
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    fn rule(host: &str) -> ScopeRule {
        ScopeRule { host: host.into(), ports: None, path_prefix: None }
    }

    #[test]
    fn exact_and_wildcard_hosts_match() {
        assert!(rule("acme.com").matches("acme.com", 443, None));
        assert!(!rule("acme.com").matches("evil.com", 443, None));
        let wild = rule("*.acme.com");
        assert!(wild.matches("api.acme.com", 443, None));
        assert!(wild.matches("acme.com", 443, None), "apex counts");
        assert!(!wild.matches("acme.com.evil.com", 443, None));
        assert!(rule("ACME.com").matches("acme.COM", 80, None), "case-insensitive");
    }

    #[test]
    fn ports_and_paths_narrow_a_rule() {
        let r = ScopeRule { host: "acme.com".into(), ports: Some(vec![80, 443]), path_prefix: None };
        assert!(r.matches("acme.com", 443, None));
        assert!(!r.matches("acme.com", 8080, None));
        let web = ScopeRule { host: "acme.com".into(), ports: None, path_prefix: Some("/api/".into()) };
        assert!(web.matches("acme.com", 443, Some("/api/users")));
        assert!(!web.matches("acme.com", 443, Some("/admin")));
        assert!(!web.matches("acme.com", 443, None), "a path rule doesn't cover a raw TCP target");
    }

    #[test]
    fn a_path_with_dotdot_does_not_match_a_path_prefix_rule() {
        let web = ScopeRule { host: "acme.com".into(), ports: None, path_prefix: Some("/api/".into()) };
        assert!(web.matches("acme.com", 443, Some("/api/users")));
        assert!(!web.matches("acme.com", 443, Some("/api/../admin")), "a traversal path must not match in scope");
    }

    #[test]
    fn out_of_scope_wins_and_unlisted_is_separate() {
        let scope =
            Scope { in_scope: vec![rule("*.acme.com")], out_of_scope: vec![rule("admin.acme.com")], ..Scope::empty() };
        assert_eq!(scope.decide("api.acme.com", 443, None), ScopeDecision::InScope);
        assert_eq!(scope.decide("admin.acme.com", 443, None), ScopeDecision::OutOfScope);
        assert_eq!(scope.decide("other.com", 443, None), ScopeDecision::Unlisted);
    }
}
