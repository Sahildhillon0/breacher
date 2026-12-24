//! Plan mode (#2): a plan the agent proposes and the user approves as a whole, and how a plan
//! run and a run of the project's checks (#7) end.

use serde::{Deserialize, Serialize};

use crate::{Action, Edit, SandboxAction};

/// One step of a plan: a patch (shown as its diff) or a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanStep {
    /// Apply a patch against a file's hash ([`SandboxAction::Patch`]).
    Patch {
        /// Stable id, unique in the plan.
        id: String,
        /// Workspace-relative path.
        path: String,
        /// Edits, applied in order.
        edits: Vec<Edit>,
        /// The file's hash as the agent last read it.
        expected_hash: String,
        /// What the step is for, or what it should change.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<String>,
    },
    /// Run a command in the foreground ([`SandboxAction::Exec`]).
    Exec {
        /// Stable id, unique in the plan.
        id: String,
        /// The command line.
        command: String,
        /// Working directory, workspace-relative.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Requested time limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        /// What the step should show (a test passing, a build succeeding).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<String>,
        /// Whether a non-zero exit is expected, so it doesn't stop the run (a test that should
        /// fail before a fix).
        #[serde(default)]
        expect_failure: bool,
    },
}

impl PlanStep {
    /// The stable id.
    pub fn id(&self) -> &str {
        match self {
            Self::Patch { id, .. } | Self::Exec { id, .. } => id,
        }
    }

    /// The action this step runs.
    pub fn action(&self) -> Action {
        let action = match self {
            Self::Patch { path, edits, expected_hash, .. } => {
                SandboxAction::Patch { path: path.clone(), edits: edits.clone(), expected_hash: expected_hash.clone() }
            }
            Self::Exec { command, cwd, timeout_ms, .. } => SandboxAction::Exec {
                command: command.clone(),
                cwd: cwd.clone(),
                timeout_ms: *timeout_ms,
                background: false,
            },
        };
        Action::Sandbox { action }
    }
}

/// A plan: a summary and ordered steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// Short summary.
    pub summary: String,
    /// Ordered steps.
    pub steps: Vec<PlanStep>,
}

impl Plan {
    /// The step with `id`.
    pub fn step(&self, id: &str) -> Option<&PlanStep> {
        self.steps.iter().find(|step| step.id() == id)
    }
}

/// The user's answer to a plan.
///
/// Contract: an approved plan is the proposed one with steps removed and, for commands, the
/// command text edited; nothing else. The controller checks that, and gates every step again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", content = "plan", rename_all = "snake_case")]
pub enum PlanVerdict {
    /// Run this plan.
    Approved(Plan),
    /// Don't run it; the turn ends.
    Rejected,
    /// Don't run it; plan again with this feedback.
    Feedback(String),
}

/// How a plan ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PlanOutcome {
    /// Every approved step ran as expected.
    Finished,
    /// A step stopped the run (a stale hash, a failed command, a refusal), so the rest didn't
    /// run.
    Stopped {
        /// The step.
        step: String,
        /// Why, in words.
        why: String,
    },
    /// Checked before it was shown, and couldn't run: it went back to the agent.
    Invalid {
        /// Each reason, naming its step.
        reasons: Vec<String>,
    },
    /// The user rejected it.
    Rejected,
    /// The user asked for another plan.
    Feedback,
    /// The user interrupted it, between steps or during one.
    Interrupted,
}

/// How a run of the project's checks ended (#7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ChecksOutcome {
    /// Every check passed.
    Green,
    /// Some still fail, and the loop stopped.
    StillFailing {
        /// The failing checks' commands.
        failing: Vec<String>,
        /// Why the loop stopped: the budget spent, the user wrote or interrupted the checks, the
        /// agent gave up.
        why: String,
    },
    /// Some failed, and the agent gets a turn to fix them.
    Fixing {
        /// The failing checks' commands.
        failing: Vec<String>,
        /// Fix turns left in this loop, this one included.
        left: u32,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ApprovalMode;

    #[test]
    fn steps_become_the_actions_they_run() {
        let exec = PlanStep::Exec {
            id: "s1".into(),
            command: "cargo test".into(),
            cwd: None,
            timeout_ms: Some(1_000),
            expect: None,
            expect_failure: false,
        };
        assert_eq!(
            exec.action(),
            Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "cargo test".into(),
                    cwd: None,
                    timeout_ms: Some(1_000),
                    background: false
                }
            }
        );
        let plan = Plan { summary: "s".into(), steps: vec![exec] };
        assert!(plan.step("s1").is_some() && plan.step("s2").is_none());
    }

    #[test]
    fn plans_and_the_new_mode_round_trip_and_old_modes_still_read() {
        let step = r#"{"kind":"exec","id":"s1","command":"ls"}"#;
        let parsed: PlanStep = serde_json::from_str(step).unwrap();
        assert!(matches!(parsed, PlanStep::Exec { expect_failure: false, cwd: None, .. }));
        let verdict = PlanVerdict::Approved(Plan { summary: "x".into(), steps: vec![parsed] });
        let json = serde_json::to_string(&verdict).unwrap();
        assert_eq!(serde_json::from_str::<PlanVerdict>(&json).unwrap(), verdict);
        assert_eq!(serde_json::to_string(&ApprovalMode::Plan).unwrap(), "\"plan\"");
        for (text, mode) in
            [("\"ask\"", ApprovalMode::Ask), ("\"auto\"", ApprovalMode::Auto), ("\"locked\"", ApprovalMode::Locked)]
        {
            assert_eq!(serde_json::from_str::<ApprovalMode>(text).unwrap(), mode, "stored before Stage 8");
        }
    }
}
