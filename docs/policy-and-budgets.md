# Policy and budgets

Rules come from two places:

- **`AGENTS.md`** in the repository: prose for the agent, plus one fenced `breacher-policy` TOML block that Breacher enforces.
- **Your `policy.toml`**: the same keys, except `network`. It lives in your config directory: `~/.config/breacher/policy.toml` on Linux (or `$XDG_CONFIG_HOME/breacher/policy.toml`), `~/Library/Application Support/breacher/policy.toml` on macOS, `%APPDATA%\breacher\policy.toml` on Windows.

Press `ctrl-p` to see every rule in force and where it came from.

## Example AGENTS.md

````markdown
# Project rules

Use tabs. Run the tests before saying you're done.

```breacher-policy
protect = ["migrations/**"]
never_send = ["vault"]
deny_tools = ["github.*"]
deny_commands = ["git push"]
checks = ["cargo test"]

[budgets]
steps_per_turn = 40
tokens_per_session = 2000000
minutes_per_session = 60
cost_per_session_usd = 2.50
cost_per_account_usd = 10
```
````

## Keys

| Key | Effect |
|---|---|
| `protect` | Globs, relative to the file's directory. Edits there are refused before you're asked; in the sandbox the folders are mounted read-only |
| `ask_read` | Reading these paths asks |
| `deny_commands` | Commands that are refused |
| `ask_commands` | Commands that always ask |
| `checks` | Commands run after a turn that changed files; failures go back to the agent |
| `network` | Hosts to allow. From a project, only a request you see in `ctrl-n`. Not allowed in `policy.toml` |
| `never_send` | Source ids (such as `vault`) to silence: its tools aren't offered, its primer isn't sent, its calls are refused |
| `deny_tools` | Tool names or patterns (such as `github.*`) to refuse |
| `[budgets]` | See below |

Any other key is an error. Errors are shown, and while one stands every action asks, even in Auto.

## Layering

The strictest rule wins. Every rule from every file applies, and budgets take the lowest value. A repository can only make Breacher stricter: it can't turn the network on, raise a budget, turn on Auto or drop a rule from your `policy.toml`. Nested `AGENTS.md` files are read too (up to 32, 8 levels deep), and their paths are relative to their own directory. `CLAUDE.md` and `.cursorrules` are not read.

## Budgets

Budgets have **no defaults**. Only what you set limits a run. They're checked between actions, and at the limit the agent stops cleanly.

| Key | Limit |
|---|---|
| `steps_per_turn` | Actions in one turn |
| `tokens_per_session` | Tokens in one session |
| `minutes_per_session` | Wall-clock minutes in one session |
| `cost_per_session_usd` | US dollars in one session, whole or fractional, more than 0 |
| `cost_per_account_usd` | US dollars across all of an account's sessions |

In CI, budgets are mandatory and can also come from flags (`--steps`, `--tokens`, `--minutes`, `--cost-usd`). See [CI and the GitHub Action](ci-and-github-action.md).
