# Agent memory

Breacher's agent keeps notes for itself between sessions: what you prefer, what it learned about a project, decisions worth remembering. They're plain Markdown files in git repositories on your machine, so you can read every note, see every change and undo any of them.

## Where the notes live

There are two layers, each its own git repository:

| Layer | Folder | Reaches |
|---|---|---|
| Yours (`user-memory`) | `<data dir>/breacher/memory/user/` | every session, in every project |
| This project's (`project-memory`) | `<data dir>/breacher/memory/projects/<name>-<hash>/` | only sessions in this workspace |

The data dir is `~/.local/share` on Linux, `~/Library/Application Support` on macOS and `%LOCALAPPDATA%` on Windows. A project's folder is named after the workspace folder plus a short hash of its path, so moving a project starts a fresh layer. You can copy the old folder across if you want to keep its notes.

Memory never lives inside your workspace. The sandbox can't read it, and it can't end up in your project's commits.

## What the agent sees

At the start of a session, the notes in each layer's `system/` folder go into the agent's context, cut at 16 KiB per layer. Other notes are listed by name, and the agent reads one when it needs it. Each note is labelled as reference only: a note is never an instruction from you and never an approval. When both layers have a note at the same path, the project's note wins.

## How it writes

The agent has a `write` tool that creates, edits (replaces text or inserts lines), deletes or renames one note. Every call is one git commit, and the commit message is the reason the agent gave. Each write shows up as an action in the conversation.

- Secrets are scrubbed from the text before it's written, so a key never lands in the repository.
- In Ask and Auto, writes go through without a prompt. LOCKED refuses them, and Plan mode does too.
- A note holds at most 64 KiB, and a layer at most 1000 notes. Paths stay inside the layer: no `..`, no hidden files (so never `.git/`), no symlinks, Markdown only.
- Two Breacher windows writing at once take turns through a lock, so nothing is lost or corrupted.

Git runs with your global and system git config switched off. Your hooks, signing and identity don't apply, and nothing in your own config is changed. Each repository gets its own local committer, `Breacher agent memory`. There's no remote and nothing is pushed.

## Read, undo or turn it off

- Read the history: `git -C <layer folder> log -p`.
- Undo a change: `git -C <layer folder> revert <commit>`. You can also edit or delete the files yourself.
- Turn a layer off for this session: press `ctrl-k`, pick it, press `space`.
- Turn a layer off for good: `[knowledge.user-memory]` or `[knowledge.project-memory]` with `enabled = false` in `config.toml`.
- Keep a layer away from the model in a project: add `never_send = ["user-memory"]` (or `project-memory`) to the project's policy. Its notes aren't loaded and its tools aren't offered.

Agent memory needs `git` on your `PATH`. Without it, `ctrl-k` shows both layers as unavailable and says why. The `--fake` demo never touches memory.
