# Run Breacher in CI and GitHub Actions

`breacher run --ci` runs one unattended turn: no TUI, no history, no personal knowledge, no questions. It works in the sandbox, then writes an event log, a verifiable audit log, a patch and a summary. The composite GitHub Action wraps it and opens a pull request with the patch.

## Quick run

From the root of a clean Git checkout, with `breacher-sandboxd` next to `breacher` and bubblewrap installed (Linux):

```sh
export GEMINI_API_KEY=...        # from your secret store, never in the task
export BREACHER_MODEL=<model id>
breacher run --ci --task 'Fix the spelling in the guide' --steps 12 --allow-edits \
  --output ../results --events ../results/events.jsonl
breacher --verify ../results/audit.jsonl
```

To try it without a key, network or edits, add `--fake`. That uses a scripted brain and a fake sandbox on any OS:

```sh
breacher run --ci --fake --task 'demo' --steps 3 --output /tmp/breacher-demo
```

## Flags

```
breacher run --ci --task <text|file> [--fake] [--events <file>] [--output <dir>]
          [--provider anthropic|gemini|openai|mistral|groq]
          [--steps N] [--tokens N] [--minutes N] [--cost-usd N] [--allow-edits]
```

| Flag | Meaning |
|---|---|
| `--ci` | Required. |
| `--task <text\|file>` | Required. If the value names an existing regular file, Breacher reads it as UTF-8. Otherwise the value itself is the task. Links, directories and empty tasks are refused. |
| `--fake` | Scripted brain and fake sandbox. No key, no network, no changes to your workspace. |
| `--events <file>` | Write the JSONL event stream to this new file. Without it, events go to stdout. |
| `--output <dir>` | Where `audit.jsonl`, `changes.patch` and `summary.md` go. Defaults to `.breacher-ci`. |
| `--provider <id>` | Which provider key to use when more than one is set. |
| `--steps N` | Maximum think steps for the turn. |
| `--tokens N` | Session token limit. |
| `--minutes N` | Session time limit in minutes. |
| `--cost-usd N` | Session cost limit in US dollars. Fractions are allowed. |
| `--allow-edits` | Pre-authorize ordinary file operations (see below). |

You can give each flag only once. Output files are created fresh, so a run fails if they already exist. Put `--output` and `--events` **outside** the checkout, in new paths.

## A budget is mandatory

No one is watching a CI run, so something has to stop it. Set at least one positive `--steps`, `--tokens`, `--minutes` or `--cost-usd`, or a `[budgets]` entry in `AGENTS.md` or `policy.toml`. If several limits apply, the strictest one wins. Without a budget the run exits with code 2 before anything starts.

Limits are checked between steps, not in the middle of a request. Some costs are unknown and count only as a minimum, so if you set a cost limit, add a step limit too. See [policy-and-budgets.md](policy-and-budgets.md).

## Approvals in CI

No one can answer a prompt, so **anything that would ask is denied** and recorded in the audit.

- `--allow-edits` switches the run to Auto and pre-authorizes ordinary file operations: **reads**, directory listings, writes and patches. Without it, even reading a file that needs approval is denied.
- Mandatory prompts (things your policy always asks about), plans and shell commands stay denied, even with `--allow-edits`. Breacher tells the model to stick to file tools.
- CI also protects `.git`, `.gitattributes` and `.gitmodules` at every depth and `.github` at the checkout root, on top of your project's own rules. If the sandbox can't fully protect them, the run fails.
- Nothing runs on the host. If the sandbox isn't available, the run fails.

See [modes-and-approvals.md](modes-and-approvals.md).

## Provider keys and model

Put the key in the environment, never in the task:

`ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENAI_API_KEY`, `MISTRAL_API_KEY`, `GROQ_API_KEY`

Here's how the provider gets picked:

- If exactly one key is set, Breacher uses that provider.
- If several keys are set, you have to choose one with `--provider anthropic|gemini|openai|mistral|groq`. Otherwise it's an error.
- With no key at all, it's an error (exit 1).
- `BREACHER_MODEL` is required for every provider except Anthropic, which defaults to `claude-sonnet-5-5`. `BREACHER_EFFORT` only applies to Claude.

CI never opens the model picker and never saves a model choice. `GOOGLE_API_KEY` isn't read.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | The turn completed. Some individual actions may still have been denied. |
| 1 | Missing or ambiguous key, or a failure in the provider, sandbox or output. |
| 2 | Invalid invocation, task or policy, or no budget. |
| 3 | Stopped at a budget. Artifacts are still written. |

## Outputs

| File | Contents |
|---|---|
| events (`--events` or stdout) | One JSON event per line, with secrets scrubbed. Streaming text fragments are left out. Each complete message is included. |
| `audit.jsonl` | Hash-chained audit log. Check it with `breacher --verify <dir>/audit.jsonl`. A removed or edited line will show up. |
| `changes.patch` | Git diff against `HEAD`, including binary changes and new files that aren't ignored. Existing changes are included too, so start from a clean checkout. |
| `summary.md` | The result (completed, stopped at budget, failed), the action and denial counts, the patch size and redactions, and the audit's record count and SHA-256 head. |

If the scan finds a possible secret, the summary reports failure, the run exits 1 and the Action publishes no patch. Text-only patches keep redacted placeholders. When a patch includes binary changes, Breacher scans the unencoded diff and leaves the entire patch file empty on a match. The scan cannot reliably detect secrets encoded inside a file.

Treat every artifact as private. Store the audit head from the summary somewhere separate so you can check the log later. See [audit-and-replay.md](audit-and-replay.md).

## GitHub Action

The repository has a composite action (`action.yml`) that does all of this on a GitHub-hosted Linux runner:

1. It refuses anything but a trusted manual run (see Security rules).
2. It builds `breacher` and `breacher-sandboxd` outside the checkout.
3. It runs `breacher run --ci --allow-edits` with your budget.
4. It verifies `audit.jsonl`, adds `summary.md` to the job summary, and uploads the audit as an artifact, including after a budget stop.
5. If the run exited 0 and the patch isn't empty, it pushes a `breacher/<run id>-<attempt>` branch, opens a pull request that links to the audit, and comments the summary. Failures, budget stops and empty patches open no pull request.

### Inputs

| Input | Required | Meaning |
|---|---|---|
| `task` | yes | Literal task text from a trusted maintainer |
| `steps` | yes | Maximum think steps (a positive integer) |
| `tokens` | no | Session token limit |
| `minutes` | no | Session time limit in minutes |
| `cost-usd` | no | Session cost limit in USD |
| `anthropic-key` | no | Anthropic API key from a secret |
| `gemini-key` | no | Gemini API key from a secret |
| `openai-key` | no | OpenAI API key from a secret |
| `mistral-key` | no | Mistral API key from a secret |
| `groq-key` | no | Groq API key from a secret |
| `model` | no | Sets `BREACHER_MODEL`. Required for every provider except Anthropic. |
| `token` | yes | Workflow token with contents and pull-requests write |

Pass exactly **one** provider key input. The action has no `--provider` input, so two keys make the run fail.

### Workflow

Save this as `.github/workflows/breacher.yml`. Then add a `GEMINI_API_KEY` repository secret and a `BREACHER_MODEL` repository variable. If you use another provider, swap the key input.

```yaml
name: Breacher task
on:
  workflow_dispatch:
    inputs:
      task:
        description: Trusted task text
        required: true
        type: string
      steps:
        description: Maximum think steps
        required: true
        type: number
permissions: {}
jobs:
  propose:
    if: github.ref == format('refs/heads/{0}', github.event.repository.default_branch)
    runs-on: ubuntu-24.04
    timeout-minutes: 45
    permissions:
      contents: write
      pull-requests: write
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          persist-credentials: false
      - name: Prepare bubblewrap on an ephemeral Ubuntu runner
        run: |
          sudo apt-get update
          sudo apt-get install -y bubblewrap
          sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
      # Pin the action to a full commit SHA you have reviewed.
      - uses: Sahildhillon0/breacher-harness@<reviewed full SHA>
        with:
          task: ${{ inputs.task }}
          steps: ${{ inputs.steps }}
          # Pass only one provider's secret.
          gemini-key: ${{ secrets.GEMINI_API_KEY }}
          model: ${{ vars.BREACHER_MODEL }}
          token: ${{ github.token }}
```

Inside the Breacher repository itself, `uses: ./` works instead of the pinned reference.

Run it from **Actions > Breacher task > Run workflow** on the default branch.

### Security rules

- **Trusted manual dispatch on the default branch only.** The action accepts only `workflow_dispatch` events where the ref is the default branch and the checkout is exactly the dispatched commit, with no extra files. Anything else fails.
- **Fork pull requests are refused.** `pull_request` and `pull_request_target` events are rejected before anything else runs.
- **Never use `pull_request_target` with fork code**, and never load the action (`./`) from a fork's head. The guard can't protect a workflow or local action an attacker controls.
- **Only trusted people should write the task.** It's literal text that a maintainer typed, not issue or PR content.
- **Keys stay in secrets and outside the sandbox.** Pass them as action inputs. The sandbox never gets them, and the task never contains them. Pass `token` as an input, not as a job-wide environment variable, and keep `persist-credentials: false` on checkout.
- Don't run generated code with secrets available.

### Permissions and runner

- The job needs `contents: write` (to push the branch) and `pull-requests: write` (to open the PR and comment). Keep the workflow default at `permissions: {}`.
- Under **Settings > Actions > General**, turn on **Allow GitHub Actions to create and approve pull requests**.
- Use a fresh, ephemeral Linux runner with Rust, Git, `gh`, bubblewrap and unprivileged user namespaces. The example installs bubblewrap and turns on user namespaces for Ubuntu 24.04. The action fails on non-Linux runners.

### Known limits

- **The action hasn't been run on GitHub yet.** It's been checked locally, but not end to end on a GitHub runner. Expect to debug your first run.
- **No plan approval flow.** Breacher doesn't post a plan for a maintainer to answer with `/approve`. Plans are always rejected in CI.
- **`--minutes` may not cut off a stalled provider call (unconfirmed).** Limits are checked between steps, so a request that hangs might run past the time limit. Keep the job's `timeout-minutes` as a hard stop.
- One turn per run. Shell commands can't run, so the agent can't run tests or builds.
