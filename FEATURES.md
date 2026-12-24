# Features

What Breacher can do, and what is still to come. New features are added here as they land.

Breacher is an offensive-security fork of the Nixxa harness, aimed at **solving CTF challenges and
finding bugs in authorized bug-bounty programs**. Everything under "Done" is the inherited harness
foundation (a sandboxed, human-in-the-loop agent); the offensive capabilities that make it a
CTF/bounty tool are under "Later" (Stages 18–21, ARCHITECTURE.md §12). Use it only where you are
authorized — CTFs you are playing, and programs whose scope and rules of engagement permit it.

## Done

- **Sandboxed agent** (`sandbox/`): every command runs isolated. Linux uses bubblewrap + Landlock +
  seccomp; macOS and Windows use Docker Desktop or Podman, and Windows also has an AppContainer
  fallback. Launch choices: an empty sandbox, this directory, or this directory inside the sandbox
  (real files or a copy).
- **Terminal UI** (`harness/`): a single column like Claude Code's: the transcript, each action as a
  one-line entry (`ctrl+o` shows its output), the message box, and a status line with isolation,
  mode, working directory, account and model, sources and budget.
- **Engagements**: `/engage` sets up a CTF challenge (files, a service, a URL, the flag's format) or an
  authorized bug-bounty target (its scope, rate and rules), or goes on with a stored one, in a session of
  its own that `--continue` and `ctrl+s` bring back. The agent is told the scope; Breacher **doesn't
  enforce it yet** (Stage 19).
- **Session pane**: `ctrl+l` opens a left pane with the session's title, its context (tokens,
  used, cached), its skills and its MCP servers.
- **Modes**: Ask, Plan, Auto and LOCKED, cycled with `m` (`shift-tab` switches Ask/Auto). Sessions
  start in Auto; `default_mode = "ask"` in `config.toml` changes that.
- **Plan mode and the verify loop**: the agent proposes a whole plan, you approve, trim or edit it,
  and the project's checks run afterwards with the failures sent back to it.
- **Providers and accounts** (`brain/`, `accounts/`): Anthropic, Google Gemini, OpenAI, Mistral,
  Groq, OpenRouter, OpenCode Go, any OpenAI-compatible server and local models (LM Studio, Ollama).
  Many accounts per provider, switching mid-session, cloud accounts (Bedrock, Vertex AI, Azure /
  Microsoft Foundry), sign-in where the provider allows it, and per-account usage. Secrets stay in
  the OS keychain.
- **Sessions** (`db/`): SQLite history, `--continue`, `ctrl-s` to list and search sessions, and
  replay (`ctrl-v`).
- **Network allowlist**: network off by default, presets (crates.io, npm, PyPI, GitHub) or your own
  hosts, through a logging host-side proxy. `ctrl+n`.
- **Inside terminal**: `ctrl+t` opens a shell where the agent works (full screen since Stage 16).
- **Background jobs**: long commands run as jobs (up to 4, 30 minutes by default), with the agent
  told when one finishes.
- **Safe edits**: patches against the version the agent read, checkpoints before every edit and
  command, and `/undo` (`ctrl-z`).
- **Secret redaction**: secrets sent to the model become placeholders like
  `‹secret:aws-access-key#3f2a›`.
- **Project policy**: a repository's `AGENTS.md`, with an optional `breacher-policy` block
  (`protect`, `deny_tools`, `never_send`, budgets) and `ctrl+p` to review changes to it.
- **Budgets**: steps, tokens, minutes and cost per session and per account, with no defaults.
- **Code intelligence**: language-server diagnostics after each edit, a repo map at the start of
  each session, CodeGraph for call paths and Context7 for library docs.
- **Knowledge sources**: claude-mem, your Obsidian vault, CodeGraph and Context7, primed at the
  start of a session and written back at the end; `ctrl-k` shows each one and turns it on or off.
- **Extensibility**: your own MCP servers, skills (`SKILL.md`) and slash commands.
- **Parallel and background agents**: tabs (`ctrl+g`, `ctrl+w`, `ctrl+1…9`), git worktrees with a
  merge review (`ctrl-r`), and a detachable background service (`--serve`, `--attach`, `--stop`).
- **Audit and export**: hash-chained JSONL audit plus Markdown and HTML (`ctrl-e`, `/export`,
  `breacher --export`) and `breacher --verify`.
- **Editor and CI**: an Agent Client Protocol agent (`breacher acp`) and headless CI mode
  (`breacher run --ci --task …`) wrapped as a GitHub Action.
- **Agent memory**: the agent's own notes kept as layered git repositories (user and project).
- **`/mcp` panel**: lists the session's MCP servers with their status, filters by name, turns one
  on or off for the session, and shows where each runs; adding one is still `config.toml`. Connect,
  disconnect, retry and sign-in wait on a lifecycle API in the MCP client.
- **Thinking line**: while the model reasons, a `+ Thinking… 12s` line with moving dots and the
  seconds so far, expandable with `ctrl+x` or a click to show the reasoning as it streams (from the
  providers that send it: Anthropic's thinking summaries, OpenAI-compatible `reasoning` deltas). A
  model that sends none, or only encrypted reasoning, is said to. Gemini's thought summaries stay
  hidden.

## In progress

- **Agent swarming**: one task spread across a swarm of subagents that run in parallel - a lead
  agent splits the work, hands out pieces, and workers run in their own sessions (each in its own
  worktree), with results coming back to the lead for review and merge. The
  first slice is in: the `spawn_agent` tool, workers in their own sandboxed worktrees, up to four
  at once, their answers as observations. Still to come: workers shown live (a tab or a tree),
  and their cost counted per swarm.
- **Live provider checks**: the full checklist against the real APIs (Stage 3).
- **macOS and Windows sandboxes**: the backends exist but are unverified on real machines (Stage 16).
- **Cloud provider routes**: not yet run against the real clouds (issues #37, #38, #39).
- **Config UX, packaging and `v0.1.0`** (Stage 17).

## Known issues

Tracked in [ISSUES.md](ISSUES.md).

## Later

- **Select and copy inside Breacher**: mouse reporting is on (D-195), so the terminal's own selection needs shift held; a drag inside Breacher should select text itself (highlighted), and on release put it in the user's clipboard (OSC 52 where the terminal takes it, else the platform's clipboard command), with the whole screen selectable from any pane.
- **Browser use**: a tool that drives a real browser inside the sandbox (Chromium first, over the
  Chrome DevTools Protocol): open a page, read it, click, type, screenshot, so the agent can check a
  site or a web UI instead of only fetching text. The network allowlist still decides which hosts it
  can reach.
- **Built-in mouse and keyboard MCP**: a prebuilt MCP server shipped with Breacher that gives the agent
  mouse and keyboard control (move, click, type, hotkeys, screen capture) for desktop apps and
  anything without a CLI. Off unless enabled, and subject to the project policy like any tool.
### Offensive security (CTF + bug bounty)

The offensive build-out, planned as Stages 18–21 (ARCHITECTURE.md §12, capabilities #19–#25):

- **Offensive toolkit in the sandbox** (Stage 18): pwntools, gdb/pwndbg, radare2 / Ghidra headless,
  binwalk, john/hashcat, ffuf, nmap, sqlmap and an HTTP proxy, confined like everything else.
- **Scope guard / rules of engagement** (Stage 19): a session-locked allowlist of in-scope targets,
  rate limits and forbidden payloads that can be tightened but never loosened mid-session.
- **Remote target connections** (Stage 19): interactive tubes (`nc` / pwntools `remote`) and an
  intercepting proxy, logged and scope-checked.
- **Category playbooks** (Stage 20): skill packs for web, pwn, crypto, rev, forensics and misc, and
  for bounty classes (IDOR, SSRF, XSS, auth, injection).
- **Flag & PoC verification** (Stage 21): recognise and optionally submit flags; build and re-run a
  minimal reproducible PoC.
- **Evidence capture & reports** (Stage 21): collect artifacts and emit a CTF writeup or a bounty
  report (impact, CVSS, repro, remediation).
