//! Plan mode (#2, D-083, D-084) on the controller's side, apart from the loop: which actions
//! investigation allows, what a plan must be before it is shown, what an approved plan may
//! differ in, and when a step stops the run.

use breacher_contracts::{
    Action, ActionId, ActionRequest, KnowledgeAction, Outcome, Plan, PlanStep, SandboxActionKind, ToolSpec,
};

/// The sandbox actions investigation may use: they read, and change nothing.
pub(crate) const READ_ONLY: [SandboxActionKind; 9] = [
    SandboxActionKind::ReadFile,
    SandboxActionKind::ListDir,
    SandboxActionKind::JobStatus,
    SandboxActionKind::JobOutput,
    SandboxActionKind::Diagnostics,
    SandboxActionKind::Definition,
    SandboxActionKind::References,
    SandboxActionKind::Hover,
    SandboxActionKind::RepoMap,
];

/// Told when the agent tries anything else while planning.
pub(crate) const PLAN_IT: &str = "refused while planning: only reading is allowed until a plan is approved. Put \
     edits and commands in a plan with propose_plan";

/// Whether `action` only reads. A knowledge call reads only when its tool says it changes
/// nothing; an unknown tool counts as changing things.
pub(crate) fn reads_only(action: &Action, tools: &[ToolSpec]) -> bool {
    match action {
        Action::Sandbox { action } => READ_ONLY.contains(&action.kind()),
        Action::Knowledge { action: KnowledgeAction::Call { source, tool, .. } } => {
            tools.iter().any(|spec| &spec.source == source && &spec.name == tool && !spec.mutating)
        }
        Action::Knowledge { action: KnowledgeAction::Record { .. } } | Action::Unavailable { .. } => false,
        // A worker writes only in its own worktree, never in this workspace, and one started while
        // planning only reads (`Controller::bound_by`).
        Action::Subagent { .. } => true,
    }
}

/// Why a plan can't be shown as it is, apart from what needs the gate or the sandbox: no steps,
/// more than `max` steps, an empty or repeated id, an empty command.
pub(crate) fn shape(plan: &Plan, max: u32) -> Vec<String> {
    let mut reasons = Vec::new();
    if plan.steps.is_empty() {
        reasons.push("the plan has no steps".to_string());
    }
    if plan.steps.len() > max as usize {
        reasons.push(format!("the plan has {} steps; at most {max} fit in a turn", plan.steps.len()));
    }
    let mut seen: Vec<&str> = Vec::new();
    for step in &plan.steps {
        let id = step.id();
        if id.trim().is_empty() {
            reasons.push("a step has no id".to_string());
        } else if seen.contains(&id) {
            reasons.push(format!("step `{id}`: the id is used twice"));
        }
        seen.push(id);
        if let PlanStep::Exec { command, .. } = step {
            if command.trim().is_empty() {
                reasons.push(format!("step `{id}`: the command is empty"));
            }
        }
    }
    reasons
}

/// What the user changed in a plan they approved.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Changes {
    /// Steps taken out.
    pub(crate) removed: Vec<String>,
    /// Commands edited: step, the command proposed, the command approved.
    pub(crate) edited: Vec<(String, String, String)>,
}

impl Changes {
    /// For the agent, after its plan was approved with changes; empty when there were none.
    pub(crate) fn note(&self) -> String {
        let mut parts = Vec::new();
        if !self.removed.is_empty() {
            parts.push(format!("removed step(s) {}", self.removed.join(", ")));
        }
        for (id, before, after) in &self.edited {
            parts.push(format!("changed the command of step {id} from `{before}` to `{after}`"));
        }
        if parts.is_empty() {
            return String::new();
        }
        format!(
            "The user approved your plan with changes: {}. Steps that depended on a removed one are yours to \
             re-plan.",
            parts.join("; ")
        )
    }
}

/// Checks that `approved` is `proposed` with steps removed and commands edited, and nothing
/// else: the same steps in the same order, each patch unchanged, each command step unchanged
/// but for its command. The approval port is the harness's, but what it returns still decides
/// what runs, so it is checked like any input.
pub(crate) fn approved_changes(proposed: &Plan, approved: &Plan) -> Result<Changes, String> {
    if approved.steps.is_empty() {
        return Err("the approved plan has no steps".into());
    }
    let mut changes = Changes::default();
    let mut next = 0;
    for step in &approved.steps {
        let Some(offset) = proposed.steps[next..].iter().position(|p| p.id() == step.id()) else {
            return Err(format!("step `{}` wasn't in the proposed plan, or is out of order", step.id()));
        };
        changes.removed.extend(proposed.steps[next..next + offset].iter().map(|p| p.id().to_string()));
        let original = &proposed.steps[next + offset];
        next += offset + 1;
        match (original, step) {
            (a @ PlanStep::Patch { .. }, b) if a == b => {}
            (PlanStep::Patch { .. }, _) => return Err(format!("step `{}`: a patch can't be changed", step.id())),
            (
                PlanStep::Exec { command: before, cwd: c1, timeout_ms: t1, expect_failure: f1, .. },
                PlanStep::Exec { command: after, cwd: c2, timeout_ms: t2, expect_failure: f2, .. },
            ) if c1 == c2 && t1 == t2 && f1 == f2 => {
                if before != after {
                    changes.edited.push((step.id().to_string(), before.clone(), after.clone()));
                }
            }
            _ => return Err(format!("step `{}`: only a command's text can be changed", step.id())),
        }
    }
    changes.removed.extend(proposed.steps[next..].iter().map(|p| p.id().to_string()));
    Ok(changes)
}

/// The action request a step runs as: an id of its own in the session (`ids` names the plan:
/// `plan3`), so it reads in the history like any action of the agent's.
pub(crate) fn request(ids: &str, step: &PlanStep) -> ActionRequest {
    ActionRequest {
        id: ActionId::new(format!("{ids}-{}", step.id())),
        action: step.action(),
        reason: match step {
            PlanStep::Patch { expect, .. } | PlanStep::Exec { expect, .. } => expect.clone(),
        },
    }
}

/// The number of the plan that action `id` was a step of, as [`request`] names them.
pub(crate) fn number(id: &ActionId) -> Option<u64> {
    let (number, _) = id.as_str().strip_prefix("plan")?.split_once('-')?;
    number.parse::<u32>().ok().map(u64::from)
}

/// Why `step` stops the run, from its result: a patch that didn't apply (a stale hash among
/// others), a command that failed unless it was expected to, a refusal.
pub(crate) fn stops(step: &PlanStep, outcome: &Outcome) -> Option<String> {
    match (step, outcome) {
        (_, Outcome::Denied { reason }) => Some(format!("it was refused: {reason}")),
        (PlanStep::Patch { .. }, Outcome::Patched { .. }) => None,
        (PlanStep::Patch { path, .. }, Outcome::Failed { message }) => {
            Some(format!("the edit of `{path}` didn't apply: {message}"))
        }
        (PlanStep::Exec { expect_failure: true, .. }, Outcome::Exec { .. }) => None,
        (PlanStep::Exec { .. }, Outcome::Exec { exit_code: Some(0), .. }) => None,
        (PlanStep::Exec { command, .. }, Outcome::Exec { exit_code, .. }) => Some(match exit_code {
            Some(code) => format!("`{command}` exited with {code}"),
            None => format!("`{command}` was killed before it exited"),
        }),
        (PlanStep::Exec { command, .. }, Outcome::Failed { message }) => Some(format!("`{command}` failed: {message}")),
        (_, other) => Some(format!("unexpected result: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use breacher_contracts::{Edit, SandboxAction, SourceId};

    use super::*;

    fn exec_failing(id: &str, command: &str, expect_failure: bool) -> PlanStep {
        PlanStep::Exec {
            id: id.into(),
            command: command.into(),
            cwd: None,
            timeout_ms: None,
            expect: None,
            expect_failure,
        }
    }

    fn exec(id: &str, command: &str) -> PlanStep {
        exec_failing(id, command, false)
    }

    fn patch_hashed(id: &str, hash: &str) -> PlanStep {
        PlanStep::Patch {
            id: id.into(),
            path: "a.rs".into(),
            edits: vec![Edit { search: "a".into(), replace: "b".into() }],
            expected_hash: hash.into(),
            expect: None,
        }
    }

    fn patch(id: &str) -> PlanStep {
        patch_hashed(id, "h")
    }

    fn plan(steps: Vec<PlanStep>) -> Plan {
        Plan { summary: "s".into(), steps }
    }

    #[test]
    fn investigation_reads_only_and_knowledge_by_its_spec() {
        let read = Action::Sandbox { action: SandboxAction::ReadFile { path: "a".into() } };
        let exec = Action::Sandbox {
            action: SandboxAction::Exec { command: "ls".into(), cwd: None, timeout_ms: None, background: false },
        };
        let spec = |name: &str, mutating| ToolSpec {
            source: SourceId::new("notes"),
            name: name.into(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            mutating,
        };
        let tools = [spec("search", false), spec("write", true)];
        let call = |tool: &str| Action::Knowledge {
            action: KnowledgeAction::Call {
                source: SourceId::new("notes"),
                tool: tool.into(),
                args: serde_json::json!({}),
            },
        };
        assert!(reads_only(&read, &tools));
        let lsp = Action::Sandbox { action: SandboxAction::Diagnostics { paths: vec!["a.rs".into()] } };
        assert!(reads_only(&lsp, &tools), "the language server only reads (#8)");
        let map = Action::Sandbox { action: SandboxAction::RepoMap { budget: 1024, exclude: Vec::new() } };
        assert!(reads_only(&map, &tools), "the repo map only reads (#8)");
        assert!(!reads_only(&exec, &tools), "commands aren't investigation (D-083)");
        assert!(reads_only(&call("search"), &tools));
        assert!(!reads_only(&call("write"), &tools), "a mutating tool");
        assert!(!reads_only(&call("unknown"), &tools), "unknown counts as mutating");
    }

    #[test]
    fn a_plan_must_have_unique_ids_and_fit_the_budget() {
        assert!(shape(&plan(vec![exec("s1", "ls"), patch("s2")]), 10).is_empty());
        let reasons = shape(&plan(vec![exec("s1", "ls"), exec("s1", " "), exec("", "x")]), 2);
        assert_eq!(reasons.len(), 4, "{reasons:?}");
        assert!(reasons[0].contains("at most 2"));
    }

    #[test]
    fn an_approved_plan_may_only_lose_steps_and_change_commands() {
        let proposed = plan(vec![patch("s1"), exec("s2", "cargo test"), exec("s3", "cargo fmt")]);
        let same = approved_changes(&proposed, &proposed).unwrap();
        assert_eq!(same, Changes::default());
        assert_eq!(same.note(), "");
        let edited = plan(vec![patch("s1"), exec("s3", "cargo fmt --check")]);
        let changes = approved_changes(&proposed, &edited).unwrap();
        assert_eq!(changes.removed, ["s2"]);
        assert_eq!(changes.edited, [("s3".into(), "cargo fmt".into(), "cargo fmt --check".into())]);
        assert!(changes.note().contains("removed step(s) s2"));
        for (bad, why) in [
            (plan(vec![exec("s9", "x")]), "wasn't in the proposed plan"),
            (plan(vec![exec("s3", "x"), exec("s2", "y")]), "out of order"),
            (plan(vec![patch_hashed("s1", "other")]), "can't be changed"),
            (plan(vec![exec_failing("s2", "cargo test", true)]), "only a command's text"),
            (plan(vec![]), "no steps"),
        ] {
            assert!(approved_changes(&proposed, &bad).unwrap_err().contains(why), "{bad:?}");
        }
    }

    #[test]
    fn a_step_stops_the_run_when_it_fails_unless_expected() {
        let ok = Outcome::Exec { exit_code: Some(0), stdout: String::new(), stderr: String::new() };
        let failed = Outcome::Exec { exit_code: Some(1), stdout: String::new(), stderr: String::new() };
        assert_eq!(stops(&exec("s1", "t"), &ok), None);
        assert!(stops(&exec("s1", "t"), &failed).unwrap().contains("exited with 1"));
        let expected = exec_failing("s1", "t", true);
        assert_eq!(stops(&expected, &failed), None);
        let stale = Outcome::Failed { message: "the file changed: its hash is now ab".into() };
        assert!(stops(&patch("s2"), &stale).unwrap().contains("hash is now ab"));
        assert!(stops(&patch("s2"), &Outcome::Denied { reason: "protected".into() }).unwrap().contains("refused"));
    }
}
