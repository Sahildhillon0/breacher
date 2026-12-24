//! Trusted CI options can pre-authorize file work, never commands or a mandatory prompt.

use std::path::Path;

use breacher_contracts::{
    Action, ActionRequest, ApprovalPort, ApprovedBy, Asking, Budgets, Decision, Plan, PlanVerdict, ProjectPolicy,
    SandboxAction, Secret, Verdict, async_trait,
};

use super::Run;
use crate::policy::{Sources, user_file};

pub(crate) fn parse(mut args: impl Iterator<Item = String>) -> Result<Run, String> {
    let mut ci = false;
    let mut fake = false;
    let mut task = None;
    let mut provider = None;
    let mut events = None;
    let mut output = None;
    let mut edits = false;
    let mut budgets = String::new();
    while let Some(flag) = args.next() {
        let mut value = || args.next().filter(|v| !v.starts_with("--")).ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--ci" => ci = true,
            "--fake" => fake = true,
            "--allow-edits" => edits = true,
            "--provider" if provider.is_none() => {
                let id = value()?;
                if !crate::settings::ENV_VARS.iter().any(|(name, _)| *name == id) {
                    return Err("--provider must be anthropic, gemini, openai, mistral or groq".into());
                }
                provider = Some(id);
            }
            "--task" if task.is_none() => task = Some(Secret::new(value()?)),
            "--events" if events.is_none() => events = Some(value()?.into()),
            "--output" if output.is_none() => output = Some(value()?.into()),
            "--steps" | "--tokens" | "--minutes" | "--cost-usd" => {
                let key = match flag.as_str() {
                    "--steps" => "steps_per_turn",
                    "--tokens" => "tokens_per_session",
                    "--minutes" => "minutes_per_session",
                    _ => "cost_per_session_usd",
                };
                let number = value()?;
                if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                    return Err(format!("{flag} requires a positive number"));
                }
                budgets.push_str(&format!("{key} = {number}\n"));
            }
            _ => return Err("unknown or repeated run argument (see breacher --help)".into()),
        }
    }
    if !ci {
        return Err("run requires --ci".into());
    }
    Ok(Run {
        fake,
        provider,
        task: task.ok_or("run --ci requires --task <text|file>")?,
        events,
        output: output.unwrap_or_else(|| ".breacher-ci".into()),
        edits,
        budgets,
    })
}

impl Run {
    pub(super) fn policy(&self, root: &Path) -> Result<ProjectPolicy, String> {
        self.layer(Sources::read(Some(root), user_file().as_deref()))
    }

    fn layer(&self, mut sources: Sources) -> Result<ProjectPolicy, String> {
        if !sources.notes.is_empty() {
            return Err("incomplete AGENTS.md search; refusing unattended work".into());
        }
        // Use the normal Stage 14 parser for units, positivity, duplicates and strictest-wins.
        let extra = format!(
            "```breacher-policy\nprotect = [\"**/.git\", \".github\", \"**/.gitattributes\", \"**/.gitmodules\"]\n\
             ask_read = [\"**/.git\"]\n[budgets]\n{}```",
            self.budgets
        );
        sources.project.push(("CI".into(), Ok(extra)));
        let policy = sources.policy();
        if policy.is_broken() {
            return Err("invalid CI budget or policy; check positive limits, AGENTS.md and policy.toml".into());
        }
        if policy.budgets == Budgets::default() {
            return Err("CI requires a budget: set --steps, --tokens, --minutes, --cost-usd or [budgets]".into());
        }
        Ok(policy)
    }
}

pub(super) struct Approvals {
    pub(super) edits: bool,
}

#[async_trait]
impl ApprovalPort for Approvals {
    async fn ask(&self, request: &ActionRequest, _: &str, asking: Asking) -> Verdict {
        if self.edits
            && asking == Asking::ByMode
            && matches!(
                &request.action,
                Action::Sandbox {
                    action: SandboxAction::ReadFile { .. }
                        | SandboxAction::ListDir { .. }
                        | SandboxAction::WriteFile { .. }
                        | SandboxAction::Patch { .. }
                }
            )
        {
            return Verdict::Allow;
        }
        Verdict::Deny("CI policy: no human is available to approve this action".into())
    }

    async fn decide(&self, request: &ActionRequest, reason: &str, asking: Asking) -> Decision {
        Decision { verdict: self.ask(request, reason, asking).await, by: Some(ApprovedBy::Ci) }
    }

    async fn ask_plan(&self, _: &Plan) -> PlanVerdict {
        PlanVerdict::Rejected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_metadata_is_protected_at_every_depth_without_blocking_ordinary_files() {
        let run = parse(["--ci", "--task", "edit", "--steps", "2"].into_iter().map(String::from)).unwrap();
        let policy = run.layer(Sources::default()).unwrap();
        for prefix in ["", "sub/", "sub/vendor/"] {
            for file in [".gitattributes", ".gitmodules", ".git/config"] {
                let path = format!("{prefix}{file}");
                assert!(policy.protecting(&path).is_some(), "{path}");
            }
            assert!(policy.protecting(&format!("{prefix}.gitmodules.example")).is_none());
        }
    }

    #[tokio::test]
    async fn only_explicit_file_authority_answers_a_mode_question_never_a_mandatory_one() {
        let request = ActionRequest {
            id: breacher_contracts::ActionId::new("a1"),
            action: Action::Sandbox { action: SandboxAction::WriteFile { path: "doc".into(), content: "x".into() } },
            reason: None,
        };
        let default = Approvals { edits: false };
        let enabled = Approvals { edits: true };
        assert!(matches!(default.ask(&request, "", Asking::ByMode).await, Verdict::Deny(_)));
        assert_eq!(enabled.ask(&request, "", Asking::ByMode).await, Verdict::Allow);
        assert_eq!(enabled.decide(&request, "", Asking::ByMode).await.by, Some(ApprovedBy::Ci), "for the audit");
        assert!(matches!(enabled.ask(&request, "", Asking::Always).await, Verdict::Deny(_)));
    }
}
