//! An engagement's evidence set (Stage 21, #24/#25): what the agent found and proved, collected as
//! it works and turned into the deliverable — a CTF writeup or a bounty report. Stored in the db
//! beside the audit log, and scrubbed of the user's own secrets before export.

use serde::{Deserialize, Serialize};

use crate::{EngagementId, EvidenceId, HttpExchange, Timestamp};

/// How serious a bounty finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    /// Informational, no real security impact.
    Info,
    /// Low severity.
    Low,
    /// Medium severity.
    Medium,
    /// High severity.
    High,
    /// Critical severity.
    Critical,
}

/// A re-runnable proof for a bounty finding (#24): the request(s) that trigger it, replayable through
/// the scope-checked intercepting proxy, and an equivalent standalone script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Poc {
    /// A one-line description of what it proves.
    pub summary: String,
    /// The proving request(s), in order; replayable via the proxy.
    #[serde(default)]
    pub requests: Vec<HttpExchange>,
    /// A standalone script (curl or python) that reproduces it.
    #[serde(default)]
    pub script: String,
}

/// One item in an engagement's evidence set (#24/#25).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvidenceKind {
    /// A recognised CTF flag.
    Flag {
        /// The flag text, as matched by the engagement's [`FlagFormat`](crate::FlagFormat).
        value: String,
    },
    /// A proven bounty finding, with its re-runnable PoC.
    Finding {
        /// The bug class or a short label.
        class: String,
        /// How serious it is.
        severity: FindingSeverity,
        /// A CVSS vector string, if estimated.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cvss: Option<String>,
        /// What it is and the impact.
        summary: String,
        /// Steps to reproduce.
        steps: String,
        /// Suggested remediation.
        remediation: String,
        /// The re-runnable proof.
        poc: Poc,
    },
    /// A standalone re-runnable proof (#24), before it is written up as a full finding.
    Poc {
        /// The proof.
        poc: Poc,
    },
    /// A free-text note the agent kept for the writeup.
    Note {
        /// The note.
        text: String,
    },
    /// A captured artifact kept for the writeup: tool output, a request/response, or a payload.
    Artifact {
        /// A short label.
        label: String,
        /// The content.
        body: String,
    },
}

/// One stored evidence item, with its id and time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceItem {
    /// Assigned by the [`Store`](crate::Store).
    pub id: EvidenceId,
    /// The engagement it belongs to.
    pub engagement: EngagementId,
    /// What it is.
    pub kind: EvidenceKind,
    /// When it was captured.
    pub at: Timestamp,
}

/// Input for [`Store::append_evidence`](crate::Store::append_evidence): everything but the id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewEvidence {
    /// The engagement it belongs to.
    pub engagement: EngagementId,
    /// What it is.
    pub kind: EvidenceKind,
}
