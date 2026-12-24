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
