# Modes and approvals

The mode decides when Breacher asks before the agent acts. The status line at the bottom shows the current one.

Every session starts in **Auto**, in every workplace, **This directory** included. There the status line also shows `host ○ NOT ISOLATED`: commands run on your machine with no sandbox. To start in Ask (or Plan) instead, put this in `config.toml` (`~/.config/breacher/config.toml` on Linux):

```toml
default_mode = "ask"   # or "auto" or "plan"
```

LOCKED can't be a starting mode. If Breacher can't use the value, or can't read the file, sessions start in Ask and it tells you why. In an editor (ACP) the editor picks the mode, and CI never asks.

- `shift-tab` cycles **Ask**, **Plan**, **Auto**. In This directory, switching into Auto by hand takes a second press within 5 seconds.
- `m` (when you're not typing) cycles **Ask**, **Plan**, **Auto**, **LOCKED**.

## The modes

| Mode | What happens |
|---|---|
| Ask | Every edit and command shows a prompt first. `y` allows, `n` or `esc` refuses |
| Plan | The agent only reads, then proposes the whole change as one plan: each edit as a diff, each command as its text. Approve it once, take steps out, edit a command, or say what should change. Approved steps run without more prompts. A step whose file changed meanwhile stops the run |
| Auto | The agent works without asking, except for the cases below |
| LOCKED | Talk and read only. Writes, commands and knowledge tools that change things are denied without asking |

Auto is safest in an isolated sandbox. On Linux that's bubblewrap; without it, podman or docker can isolate the agent instead (see [Quick start](quick-start.md#no-bubblewrap-use-podman-or-docker)). On macOS and Windows, Docker Desktop or Podman does it, with the network kept off (see [Quick start](quick-start.md#macos-and-windows-docker-desktop-or-podman); not yet tested on real machines). Check the status line: it should end in `● isolated`.

## What still asks in Auto

- Reading `.env` and similar secret files.
- Commands your policy lists under `ask_commands`.
- Every action, while your policy has a problem (bad TOML, an unknown key, an unclosed block). Fix it and check with `ctrl-p`.
- Changes the agent made to `AGENTS.md`: they don't take effect until you accept them in `ctrl-p`.

## What never asks, it's refused

- Edits to a path under `protect` in your policy. In the sandbox those folders are also mounted read-only, so `rm -rf` or `mv` can't touch them either.
- Tools and sources your policy blocks with `deny_tools` or `never_send`.
- Anything in LOCKED mode that writes or runs.

See [Policy and budgets](policy-and-budgets.md). In CI there's no one to ask, so anything policy doesn't allow is denied: see [CI and the GitHub Action](ci-and-github-action.md). In an editor, prompts arrive as the editor's permission requests: see [Editor (ACP)](editor-acp.md).

## Undo and checkpoints

Before every edit and command, and at the start of every turn, Breacher takes a checkpoint of the workspace.

- `ctrl-z` or `/undo` shows what going back would change, then restores it. This works after a command like `rm -rf`, too.
- Checkpoints live outside the workspace and are removed when Breacher quits.

Edits are patches against the version the agent read. If the file changed since, the edit fails instead of overwriting newer work.

## Secret redaction

Secrets in anything headed for the model (your message, file reads, command and job output, notes) are replaced by placeholders such as `‹secret:aws-access-key#3f2a›`. You see each one. What's saved is the redacted form, so history and audit exports never hold the value. You can explicitly send one of your own secrets as it is.
