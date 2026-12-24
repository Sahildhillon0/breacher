# Breacher

> A sandboxed, terminal-native offensive-security agent for CTF challenges and bug-bounty
> hunting, built from swappable blackbox modules.

Breacher is an offensive-security fork of the [Nixxa](https://github.com/Sahildhillon0/nixxa-harness)
harness. It keeps Nixxa's architecture — an AI agent driven and watched from a TUI, with every
part contained in a sandbox — and aims it at **solving Capture-the-Flag challenges and finding
bugs in authorized bug-bounty programs**. You open an **engagement** (one CTF challenge or one
bounty target), Breacher loads the matching playbooks, works with an offensive toolkit confined
to the sandbox, stays inside a **scope guard it cannot loosen mid-session**, verifies the flag or
builds a reproducible PoC, and writes up the result. See `ARCHITECTURE.md` §12 and Stages 18–21
for how this is built.

> **Use it only where you are authorized:** CTF challenges you are playing, and bug-bounty
> programs whose scope and rules of engagement permit your testing. The scope guard enforces
> that; Breacher is not built to evade defenses on systems you do not have permission to test.

Breacher runs an AI agent **inside a sandbox** and lets you drive and watch it from a **TUI**.
Every part of the system is a sealed module behind a contract: the brain that thinks, the
controller that decides, the sandbox that acts, the db that remembers, the knowledge layer
that connects to your memory, notes, code index and docs, the accounts module that holds your
logins and API keys, and the harness you look at.
Replace one, and the rest never notice.

> **Status: Stage 3 — Real brain (in progress).** `cargo run -p breacher-harness` talks to Claude (`claude-sonnet-5-5` by default) with streaming and
> tool use, or to a **local model** (LM Studio / Ollama, through their OpenAI-compatible
> endpoint), or to **OpenRouter** or **Anthropic** after signing in through the browser, all chosen on the setup
> screen. Keys stay in the OS keychain, never in a file. A live conversation against the Anthropic
> API has passed; the full live checklist is still pending.
>
> **Stage 4 — Real sandbox (Linux): done.** Every launch asks where the agent works: an **empty
> sandbox**, **this directory** (your real files, no isolation), or **this directory inside the
> sandbox**, either your real files or a copy. The sandbox is bubblewrap + Landlock + seccomp:
> commands can't reach anything outside the workspace, and only the sandbox's own localhost
> works. In Ask every action asks first; `shift-tab` switches to **Auto**, where the agent works
> without asking (since Stage 16, sessions start in Auto). `--fake` runs the scripted Stage 2 agent offline.
>
> **Stage 5 — Real memory: done.** Sessions are saved as you go, in SQLite. `breacher --continue`
> picks up the latest session for this directory; `ctrl-s` lists every session and searches
> their transcripts. Knowledge is still a fake.
>
> **Stage 6 — Working in the sandbox: done.** The agent can run long builds and test
> suites as **background jobs** (up to 4 at once, 30 min each by default) and check on them while
> it works; each job is its own process tree, so ending one never touches another. The network
> is **off** until you allow it: `ctrl+n` lets you allow crates.io, npm, PyPI or GitHub (or your
> own hosts), or open it; every request is logged, and the status bar always shows `net: …`.
> **`ctrl+t` opens a terminal** in the same place as the agent, for you: the agent can't see it or
> reach it, and it survives everything the agent runs. When a background job the agent started
> finishes, the agent is told, and if it was waiting it carries on by itself; if you're away, a
> desktop notification and the bell say so.
>
> **Stage 9 — Accounts, providers and local-model profiles: done.** Many accounts per provider,
> Gemini, OpenAI, Mistral, Groq and any OpenAI-compatible server, switching accounts in a
> session, per-account cost, local-model profiles, and cloud accounts (Amazon Bedrock, Google
> Vertex AI, Azure / Microsoft Foundry) through your own `aws`, `gcloud` or `az` sign-in. The
> cloud routes haven't been run against the real clouds yet: issues #37, #38 and #39 ask for
> it.
>
> **Stage 10 — Code intelligence: done.** The agent gets **language-server diagnostics** after
> every edit, so it fixes a compiler error without running a build; each session starts with a
> **repo map** of the workspace; in an indexed repo, "who calls this" goes through **CodeGraph**;
> and a library's current docs come from **Context7**. Language servers run inside the sandbox;
> CodeGraph and Context7 run on the host.
>
> **Stages 11 and 12 — Knowledge and extensibility: done.** claude-mem and your **Obsidian
> vault** are real sources, primed at a session's start and written back when it ends, beside
> CodeGraph and Context7. **`ctrl-k`** is the knowledge panel: each source's status, where it
> lives, and on/off for the session (`[knowledge.<id>]` in `config.toml` sets a default or a
> path). User-added **MCP servers** (`[mcp.<name>]`) run on the host, or for stdio ones inside
> the sandbox; **skills** (`SKILL.md` folders) and **slash commands** (Markdown templates)
> extend the agent per user or project.
>
> **Stage 13 — Parallel and background agents: done.** Tabs (`ctrl+g`, `ctrl+w`, `ctrl+1…9`) run
> several sessions at once, each in its own sandbox; "Sandbox in a new worktree" gives an agent
> its own git worktree on its own branch, and `ctrl-r` reviews, merges or removes them. A session
> can also outlive the TUI: `breacher --serve` runs the engine as a background service,
> `breacher --attach` joins it (starting it if needed), `ctrl-q` detaches, and `breacher --stop` ends it.
>
> **Stage 16 — Every OS, agent memory and a new UI: in progress (PR A done).** The screen is one
> column like Claude Code's: the transcript with each action as a one-line entry (`ctrl+o` shows
> its output under it), the message box, and one status line with the isolation, the mode, the
> account and model, the sources and the budget. `ctrl+t` opens a full-screen terminal. Sessions
> start in **Auto** everywhere; `default_mode = "ask"` in `config.toml` puts Ask back. Reading a
> secrets file still asks. The macOS and Windows sandboxes and agent memory are still to come.
>
> **Stage 15 — Editor and CI: done.** `breacher acp` runs Breacher as an Agent Client Protocol agent
> over stdio, so an ACP editor drives a session: approvals arrive as the editor's permission
> requests, changes as diffs, and the editor never writes (the sandbox does). `breacher run --ci
> --task <text|file>` runs headless with no human: anything policy doesn't allow is denied,
> budgets are mandatory, and it writes JSONL events, a verified audit file, a patch and a
> summary. `action.yml` wraps it as a GitHub Action (see `docs/examples/breacher.yml`).
>
> **Stage 14 — Policy, replay and audit: done.** `m` cycles Ask → Plan → Auto → **LOCKED**
> (talk and read only: writes, exec and mutating knowledge tools are denied without asking).
> `AGENTS.md` (or your `policy.toml`) can silence a source (`never_send = ["vault"]`: its tools
> aren't offered, its primer isn't sent, its calls are refused) or one tool (`deny_tools =
> ["github.*"]`), and set budgets (steps, tokens, minutes, cost per session and per account)
> with **no defaults**: only what you configure limits a run, checked between actions, and at the
> limit the agent stops cleanly. `ctrl-s` → `ctrl-v` replays a stored session read-only;
> `ctrl-e` (or `/export`, or `breacher --export <session>`) writes a hash-chained JSONL audit plus
> Markdown and HTML, and `breacher --verify <file>` checks the chain.
>
> **Stage 8 — Plan mode and the verify loop: done.** `shift-tab` now cycles Ask → **Plan**
> → Auto. In Plan the agent only reads, then proposes the whole change as one **plan**: each edit
> as its diff, each command as its text. You approve it once, take steps out, edit a command, or
> say what should change; the approved steps run without further prompts, and a step whose file
> changed meanwhile stops the run. After a turn that changed files, the project's **checks**
> (`cargo test`, `npm test`… or the ones in `AGENTS.md`) run, once you've confirmed them for the
> project, and failures go back to the agent to fix, within a budget.
>
> **Stage 7 — Safe edits: done.** The agent edits files with **patches** against the
> version it read: an edit made on a stale read fails instead of overwriting newer changes. Before every
> edit and command, and at the start of every turn, Breacher takes a **checkpoint** of the
> workspace; **`/undo`** (or `ctrl-z`) shows what going back would change, and restores it, also
> after a command like `rm -rf` changed files. Checkpoints live outside the workspace and are
> removed when Breacher quits. **Secrets** in anything headed for the model (your message, file
> reads, command and job output, notes) are replaced by placeholders such as
> `‹secret:aws-access-key#3f2a›`, and what's saved is the redacted form; you see each one, and
> can send one of your own as it is, explicitly. Reading `.env` and the like asks even in Auto.
> A repository's **`AGENTS.md`** gives the agent the project's rules in words, and a
> ` ```breacher-policy ` block of rules Breacher enforces: `protect = ["migrations/**"]` refuses any
> edit there before you're even asked, and in the sandbox mounts the folder read-only so no
> command (`rm -rf`, `mv`) can change it either. A repository can only make Breacher stricter: it
> can't turn the network on (the hosts it asks for are a request you see in `ctrl+n`), raise a
> budget, turn on Auto or drop a rule from your own `policy.toml`. If the agent edits `AGENTS.md`,
> nothing changes until you accept it in `ctrl+p`, which shows every rule and where it came from.

---

## Modules

| Folder | Module | One-line job | Knows about |
|---|---|---|---|
| `contracts/` | Contracts | Shared types, traits and events. No logic. | nothing |
| `brain/` | Brain | Turns context into *intents* (talk, act, done) via an LLM. Never executes anything. | `contracts` |
| `controller/` | Controller | Runs the agent loop: asks the brain, checks policy, routes actions to the sandbox or knowledge, records to the db. | `contracts` |
| `sandbox/` | Sandbox | Executes actions in isolation and returns observations. The only place commands run. | `contracts` |
| `db/` | DB | Persists Breacher's own sessions, transcripts and action logs. | `contracts` |
| `knowledge/` | Knowledge | Connects to external memory and context: claude-mem, Obsidian vault, CodeGraph, Context7. | `contracts` |
| `accounts/` | Accounts | Holds every account and API key (any provider, any integration, many per provider) in the OS keychain and hands out credentials on request. | `contracts` |
| `harness/` | Harness | The TUI and the composition root: wires concrete modules together and renders events. | everything (wiring only) |

The rule that makes this work: **modules talk only through `contracts/`**. No module imports
a sibling. Want a new LLM provider? Touch `brain/`. Postgres instead of SQLite? Touch `db/`.
Notion instead of Obsidian? Touch `knowledge/`. New way to sign in? Touch `accounts/`. Details in [ARCHITECTURE.md](ARCHITECTURE.md).

```
breacher-harness/
├── contracts/     # the language every module speaks
├── brain/         # thinks
├── controller/    # decides
├── sandbox/       # acts (isolated)
├── db/            # remembers (Breacher's own sessions)
├── knowledge/     # connects (claude-mem, Obsidian, CodeGraph, Context7)
├── accounts/      # holds logins + API keys (OS keychain)
├── harness/       # shows + wires (TUI binary)
├── README.md
├── ARCHITECTURE.md
├── DESIGN.md
└── AGENT.md
```

## Built-in integrations

On by default, auto-detected, on Linux, macOS and Windows. If one is missing, Breacher says so in
the status bar and carries on without it.

| Integration | What the agent gets | How Breacher reaches it | Stage |
|---|---|---|---|
| **claude-mem** | Long-term memory shared with Claude Code: search past observations, timelines, session summaries; Breacher sessions are written back | claude-mem's local worker service and MCP search server | 11 |
| **Obsidian vault** | Your notes as context: search, read, follow `[[links]]`; a session note written at the end of each session | Directly on the vault's Markdown files; vault found via Obsidian's own vault registry. Obsidian doesn't need to be running | 11 |
| **CodeGraph** | Semantic code navigation of the workspace: symbols, source, call paths | CodeGraph MCP server / CLI, run against the workspace, only when a `.codegraph/` index exists | 10 |
| **Context7** | Current, version-specific library documentation | Context7 MCP server | 10 |

## Accounts

Bring any account you have. Every model provider and every integration that needs a credential
goes through one place, and you can keep several accounts per provider (e.g. *work* and
*personal*) and switch between them per session.

| Kind | Examples | How you add it |
|---|---|---|
| API key | Anthropic, OpenAI, Google Gemini, OpenRouter, Mistral, Groq, OpenCode Go, Context7, any OpenAI-compatible endpoint | paste the key (masked), Breacher validates it with a cheap test call |
| Cloud account | Claude on Amazon Bedrock; Gemini or Claude on Google Vertex AI; OpenAI models or Claude on Azure / Microsoft Foundry | name your AWS profile, gcloud configuration or Entra tenant; Breacher asks the cloud's own CLI (`aws`, `gcloud`, `az`) for short-lived credentials and never stores them |
| Sign-in (OAuth) | OpenRouter; Anthropic (a Claude subscription or Console account) | browser login; subscription tokens refreshed and revoked automatically |
| Local | Ollama, LM Studio, llama.cpp server | base URL, no secret |
| Environment | `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENAI_API_KEY`, `MISTRAL_API_KEY`, `GROQ_API_KEY`, `CONTEXT7_API_KEY` (Context7's key, not a model's) | picked up automatically as a read-only account |

**Model providers so far:** Anthropic (Messages API), Google Gemini (its native API), OpenAI
(the Responses API), Mistral, Groq, OpenRouter, OpenCode Go, any OpenAI-compatible server you name, and local
servers (LM Studio, Ollama). Each is set up from the setup screen (`/connect`, then `a`): key, then
a model from the provider's own list.

**Accounts (`/connect`):** every account with its model and what it has used across sessions (a
cost Breacher can't know, such as an interrupted step's, shows as `+?`, never as zero). `enter`
switches the open session to another account, even another provider, and the conversation goes
on; `d` makes one the default; `p` pins one to the directory you're in, so sessions started there
use it (pins are kept in Breacher's data folder, never in the project, so nothing the agent writes
can choose who pays); `r` renames; `x` removes.

Secrets live in the OS keychain (Linux Secret Service, macOS Keychain, Windows Credential
Manager), never in plain-text config, never in logs, never in the sandbox, never in the model's
context.

> **Note on subscription logins:** signing in with a consumer subscription (e.g. a Claude
> Pro/Max plan) is only offered where the provider officially permits third-party apps to use
> it. Anthropic currently does not allow third-party products to offer claude.ai login without
> its approval, so for Anthropic models Breacher uses API keys (Anthropic Console) or cloud
> accounts. Each provider's sign-in options are checked against its terms when its adapter is
> built.

## Roadmap

Breacher is built in stages. Each stage ends with something that runs, and has explicit exit
criteria (see [ARCHITECTURE.md § Stages](ARCHITECTURE.md#stages)).

| Stage | Name | Delivers | Status |
|---|---|---|---|
| 0 | Foundations | Repo, docs, folder skeleton | done |
| 1 | Contracts | Cargo workspace, shared types/traits/events, CI on Linux/macOS/Windows, boundary checks | done |
| 2 | Walking skeleton | TUI + minimal controller loop with fake brain, sandbox, store and knowledge | done |
| 3 | Real brain | First LLM provider, streaming, context-window management; first API key stored in the OS keychain | **in progress** (basic Anthropic live check passed; full checklist pending) |
| 4 | Real sandbox | Out-of-process isolated sandbox on Linux (bubblewrap + Landlock + seccomp) | done |
| 5 | Real memory | SQLite store, session resume, transcript search | done |
| 6 | Working in the sandbox | **Network allowlist** through a logging host-side proxy (crates.io, npm, PyPI…, or open), the **`ctrl+t` terminal**, background jobs and notifications | **done** |
| 7 | Safe edits | **Patch** action and **undo** (checkpoints), **secret redaction**, the **`AGENTS.md`** project policy | **done** |
| 8 | Plan mode & verify loop | Approve a whole **plan** (dry run) instead of each step; the **test/lint loop** within a budget | **done** |
| 9 | Accounts & providers | All major providers, multiple accounts per provider, cloud accounts, sign-in where permitted, account switcher, per-account usage, **local-model profiles** | done |
| 10 | Code intelligence | **LSP diagnostics**, a **repo map**, **CodeGraph** + **Context7** | done |
| 11 | Knowledge — personal | MCP client, **Obsidian vault** + **claude-mem**, cross-OS discovery, session write-back | done |
| 12 | Extensibility | User-added **MCP servers** (host or sandbox), **skills**, **slash commands**, the **`ctrl-k` knowledge panel** and per-source config | done |
| 13 | Parallel & background agents | Tabs, **git worktrees** each in its own sandbox with a merge review, **background sessions** in a detachable service | done |
| 14 | Policy, replay & audit | LOCKED mode, per-source rules, budgets, **session replay**, **audit export** | **done** |
| 15 | Editor & CI | **Agent Client Protocol** for editors, **GitHub Action / CI mode** | **done** |
| 16 | Every OS, agent memory and a new UI | Sandbox backends for macOS and Windows; the agent's own notes as layered git repositories (user and project, done in PR B); a single-column UI like Claude Code's, with Auto as the default mode | in progress (PR A: the UI and Auto, done; PR B: agent memory, done) |
| 17 | Hardening & release | Config UX, packaging, `v0.1.0` | in progress |
| 18 | Engagements & offensive toolkit | Open a CTF challenge or a bounty target as an **engagement**; an **offensive toolkit** (pwntools, gdb, radare2/Ghidra, nmap, ffuf, sqlmap, hashcat, HTTP proxy) inside the sandbox | planned |
| 19 | Scope guard & target connections | A **session-locked scope / rules of engagement** (can't be loosened mid-session), rate limits, forbidden payloads; scope-checked tubes and an intercepting proxy | planned |
| 20 | Category playbooks | Skill packs for web, pwn, crypto, rev, forensics, misc, and bounty classes (IDOR, SSRF, XSS, auth, injection) | planned |
| 21 | Verification, evidence & reports | **Flag/PoC verification**, evidence capture, and a **CTF writeup / bounty report** generator | planned |

> Stages 18–21 are the offensive-security build-out (ARCHITECTURE.md §12, capabilities #19–#25).

## Installing

**macOS and Linux** (Linux needs glibc 2.35 or later: Ubuntu 22.04, Debian 12, Fedora 36 and
newer; on Alpine or an older distribution, build from source)

```sh
curl -fsSL https://github.com/Sahildhillon0/breacher-harness/releases/latest/download/install.sh | sh
```

**Windows** (PowerShell)

```powershell
irm https://github.com/Sahildhillon0/breacher-harness/releases/latest/download/install.ps1 | iex
```

**With Rust:** `cargo install --locked --git https://github.com/Sahildhillon0/breacher-harness breacher-harness`. This builds `breacher` only. Add `breacher-sandbox` the same way for the Linux sandbox daemon.

Homebrew, Scoop and winget packages are built by the release workflow and will be listed here
once they're published (see [RELEASING.md](RELEASING.md)).

The scripts check the download against the release's `SHA256SUMS`. They install into
`~/.local/bin`, or `%LOCALAPPDATA%\Programs\breacher` on Windows (added to your `PATH`).

Then run `breacher doctor` to check the setup, and `breacher` in a project folder.

**What each OS still needs for the sandbox:**
- **Linux:** `bubblewrap`.
- **macOS:** Docker Desktop or Podman, with `debian:bookworm-slim` pulled.
- **Windows:** nothing; it uses the AppContainer, or Docker/Podman if they're there.

**Updating:** run `breacher update`. It installs the latest release over your copy, checked
against its `SHA256SUMS`. If a package manager or cargo installed Breacher, it tells you that
tool's command instead. Running the install script again does the same job.

Once a day Breacher asks GitHub whether there's a newer release. When there is, the status line
shows `⬆ <version> available`, and the conversation says how to update. The request carries
nothing about you or your projects, but GitHub sees your IP address. (The background service,
`breacher --serve`, checks too.) To turn it off, set
`BREACHER_NO_UPDATE_CHECK=1`, or put `update_check = false` in `config.toml`. `breacher doctor` also
says whether you're up to date.

The binaries aren't signed yet. A macOS archive downloaded in a browser needs
`xattr -d com.apple.quarantine breacher` before its first start. On Windows, SmartScreen may warn
the first time; choose More info, then Run anyway.

## Building

```sh
cargo build --workspace                 # also builds the sandbox daemon, breacher-sandboxd
cargo run -p breacher-harness              # the TUI with Claude (asks for an API key the first time)
cargo run -p breacher-harness -- --continue  # resume the latest session for this directory
cargo run -p breacher-harness -- --fake    # the scripted Stage 2 agent: no key, no network, no history
cargo run -p breacher-harness -- doctor    # check this machine's setup and say what to fix
cargo test --workspace --all-features   # includes the conformance suites
./scripts/check-deps.sh                 # the dependency rule (needs jq)
```

Requires Rust 1.85+ (edition 2024).

**The sandbox (Linux):** needs `bwrap` (`pacman -S bubblewrap`, `apt install bubblewrap`) and
the `breacher-sandboxd` daemon, found next to the `breacher` binary or on `PATH`. `cargo run -p
breacher-harness` alone doesn't build the daemon; run `cargo build -p breacher-sandbox --bin
breacher-sandboxd` (or `cargo build --workspace`) once. Without them, the sandboxed choices are shown
as unavailable, with the reason. Without `bwrap`, a podman or docker container can stand in
(weaker: the engine is trusted too): build `scripts/build-static-daemon.sh`, put
`target/static/breacher-sandboxd-static` beside `breacher`, and have `debian:bookworm-slim` pulled.
On macOS and Windows the sandboxed choices use Docker Desktop or Podman the same way, with no
network (UNVERIFIED on real machines so far): see [Quick start](docs/quick-start.md#macos-and-windows-docker-desktop-or-podman).
Without an engine, Windows falls back to running commands in an AppContainer (no network; the
terminal is `cmd.exe` in it), weaker than the container and shown as `appcontainer`.

**Keys worth knowing:** `shift-tab` switches between Ask (every action asks first) and Auto (no
prompts); `/connect` accounts, `/model` model; `ctrl-c` interrupts (twice: quit).

## Setting up a model

With nothing set up yet, Breacher opens a setup screen with two choices. Type `/connect`, then press `a`, to
come back to it later.

1. **Anthropic API key (Claude).** Paste a key from the
   [Anthropic Console](https://console.anthropic.com). It's masked, and only the last four
   characters are ever shown. Breacher checks it with Anthropic (a free call) and saves it in your OS
   keychain (Secret Service on Linux, Keychain on macOS, Credential Manager on Windows) as
   `anthropic:default`, never in a file. Or set `ANTHROPIC_API_KEY=…`: it's used as a read-only
   `anthropic:env` account and never saved.
2. **Local model.** Start LM Studio's server (`http://localhost:1234/v1`) or Ollama
   (`http://localhost:11434/v1`) with a model loaded, and give Breacher the URL. It lists the
   server's chat models; pick one that can call tools (e.g. gpt-oss, qwen3, llama3.1+).
   Breacher checks the server offers it and saves the server as `local:default`. Nothing leaves your
   machine, and it costs nothing.

3. **Sign in with OpenRouter.** First Breacher shows what leaves your machine, and you confirm it:
   everything in the conversation (workspace files the agent reads, notes, memory) goes to
   OpenRouter and the model's host, and free models may log or train on prompts, so don't use it
   with private code. Then your browser opens OpenRouter's sign-in page; if it can't, Breacher shows
   the address to copy. Approve it, and OpenRouter gives Breacher a key of your own (OAuth PKCE,
   through a one-time listener on this machine). Pick a model that can use tools (free ones are
   marked), and the key is saved in the OS keychain as `openrouter:default`. Usage is billed to
   your OpenRouter account. Breacher can't revoke the key for you: delete it in your OpenRouter key
   settings when you're done.

4. **Sign in with Anthropic.** Choose a Claude subscription (Pro/Max) or an Anthropic Console
   account. Your browser opens Anthropic's sign-in page; approve it, copy the code it shows, and
   paste it back into Breacher. A subscription is saved as `anthropic:claude`, with its access token
   renewed in the keychain; a Console sign-in creates an API key, saved as `anthropic:console`.
   Your use of a Claude plan is between you and Anthropic.

Breacher starts with whichever account you set up last, and remembers it across restarts. Setting up
another one switches to it right away, in a new session.

Other settings: `BREACHER_MODEL` (the Claude model; default `claude-sonnet-5-5`), `BREACHER_EFFORT`
(`low`…`max`, Claude), `BREACHER_LOG` (log level), `BREACHER_NOTIFY` (`desktop`, `bell` or `off`: what
happens when a job or turn finishes while you're away), `NO_COLOR`. See `breacher --help`. Logs go to
`<data dir>/breacher/logs/` and contain metadata only, never your key or messages.

## The network

In the sandbox the network starts **off**. Press `ctrl+n` to change it for this run:

- `1` Off, `2` Allow, `3` Open (press `3` twice; it opens every public host).
- In Allow, `space` turns a preset on or off (crates.io, npm, PyPI, GitHub), `a` adds your own
  host (`example.com`, `*.example.com`, an IP, with `:port` if not 443 or 80), `d` removes one.
- The panel lists recent requests, allowed and blocked; the status bar shows `net: off`,
  `net: N domains` or `net: OPEN`.

Everything goes through a proxy on your machine: HTTPS is checked against the host it claims,
names are resolved on your machine, and local and private addresses (your router, your own
services) are never reachable, whatever you allow. The agent is told the policy and why a request
was blocked, but can't change it. In **This directory** the network isn't restricted at all.

## The terminal

Press `ctrl+t` for a shell where the agent works: inside the sandbox (with the same files,
limits and network policy as the agent's commands), or your own shell in **This directory**. It
fills the screen; `ctrl+]` then `ctrl+t` brings the transcript back, and the shell keeps
running.

- While you type in it, every key goes to the shell (`ctrl+c` too). `ctrl+]` leaves it.
- Then: `i` to type again, arrows or pgup/pgdn to scroll back, `s` to share lines with the agent:
  it picks your last command and its output, the arrows adjust it, and `enter` puts it in your
  message, where you can edit it before sending. Nothing from the terminal reaches the agent
  otherwise.
- The agent's commands can't read or type into it, and its output is drawn through a terminal
  emulator, so nothing it prints can change your real terminal.

## Your history

Every session is saved as it goes (messages, actions and their results; never keys) in one
SQLite file, readable only by you on Linux and macOS:

| OS | File |
|---|---|
| Linux | `$XDG_DATA_HOME/breacher/breacher.db`, else `~/.local/share/breacher/breacher.db` |
| macOS | `~/Library/Application Support/breacher/breacher.db` |
| Windows | `%LOCALAPPDATA%\breacher\breacher.db` |

- `breacher --continue` resumes the latest conversation started in the current directory (sessions
  where nothing was said are skipped).
- `ctrl-s` lists every session (this directory's first); type to search, `enter` to resume.
- A resumed session runs in the place you choose at that launch; the agent is told the
  workspace may have changed.
- `--fake` never reads or writes your history. If the file can't be opened, Breacher says why,
  runs without history, and leaves the file alone.
- **To delete your history,** quit Breacher and delete `breacher.db` and, if present, `breacher.db-wal`
  and `breacher.db-shm` next to it. A new, empty history starts on the next launch.

## Documents

- [ARCHITECTURE.md](ARCHITECTURE.md) — modules, contracts, data flow, integrations, process model, stages
- [DESIGN.md](DESIGN.md) — principles, TUI design, interaction model, decision log
- [AGENT.md](AGENT.md) — rules for AI agents (and humans) working in this repo

## Planned stack

Rust (Cargo workspace, one crate per module) · [ratatui](https://ratatui.rs) + crossterm ·
tokio · SQLite · MCP (stdio + HTTP) · OS keychain (`keyring`) · Linux sandbox: bubblewrap / Landlock / seccomp.
Targets Linux, macOS and Windows.

## License

[MIT](LICENSE). Contributions are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md).
