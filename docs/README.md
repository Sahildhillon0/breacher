# Breacher user guide

Breacher runs an AI coding agent inside a sandbox, and you drive and watch it from a terminal UI.
Every action it wants to take goes through a policy you control: it follows the rules in your `AGENTS.md` and `policy.toml`, asks when the mode or a rule says so, and stops at the budgets you set.
Each session is saved, and you can replay it or export it as a tamper-evident audit log.

## Pages

- [Quick start](quick-start.md): install what Breacher needs, run it, and give it a first task.
- [Accounts and providers](accounts-and-providers.md): Claude, Gemini, OpenAI, Mistral, Groq, OpenCode Go, OpenRouter, local models and cloud accounts.
- [Modes and approvals](modes-and-approvals.md): Ask, Plan, Auto and LOCKED, plus undo and secret redaction.
- [Policy and budgets](policy-and-budgets.md): the `breacher-policy` block, protected paths, denied tools and spending limits.
- [Audit and replay](audit-and-replay.md): replay a session, export it, and verify the export.
- [Editor (ACP)](editor-acp.md): drive Breacher from an editor that speaks the Agent Client Protocol.
- [CI and the GitHub Action](ci-and-github-action.md): run Breacher headless with `breacher run --ci`.
- [Agent memory](agent-memory.md): the notes the agent keeps for itself, where they live and how to read, undo or turn them off.

## More

- [Project README](../README.md): status, modules and building from source.
- [Contributing](../CONTRIBUTING.md): how to work on Breacher itself.
