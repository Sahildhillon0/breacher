# AGENT.md

Instructions for AI coding agents (and humans) working in this repository. Read this before
changing anything.

## What this repo is

Breacher is a sandboxed TUI harness for an AI agent, written in Rust and built from blackbox
modules: `contracts`, `brain`, `controller`, `sandbox`, `db`, `knowledge`, `accounts`, `harness`. It
ships with built-in integrations for claude-mem, Obsidian, CodeGraph and Context7, and targets
Linux, macOS and Windows. See
[README.md](README.md) for the overview, [ARCHITECTURE.md](ARCHITECTURE.md) for structure,
[DESIGN.md](DESIGN.md) for intent.

Breacher is an **offensive-security fork of the Nixxa harness**: the same foundation, aimed at
**solving CTF challenges and finding bugs in authorized bug-bounty programs** (CTF and bounty
co-equal). The offensive capabilities (#19–#25) and the stages that ship them (18–21) are in
ARCHITECTURE.md §12; they fit inside the existing modules, so the dependency rule and the blackbox
boundaries below are unchanged. The scope guard (#21) is a hard trust boundary: Breacher is only
for targets you are authorized to test, and is not built to evade defenses elsewhere.

## Current stage

**Stage 16 in progress: PR A done (D-163 to D-165).**
- One column like Claude Code: the transcript with each action as a one-line entry, `ctrl+o`
  shows or folds its output (the chosen entry, else the latest), the input, and one status line
  (isolation, mode, account and model, sources, budget, badge). The Activity and Detail panes are
  gone; `ctrl+t` is a full-screen terminal.
- Sessions start in Auto in every place, This directory included; `default_mode` in
  `config.toml` (`auto`, `ask`, `plan`) changes it, and the controller is told the same mode
  first. Secret-file reads and `ask_commands` still ask in Auto.
- Still planned in Stage 16: macOS and Windows sandbox backends.

**Stage 16 PR B, agent memory: done.** The `memory` adapter in `knowledge` (D-166 to
D-168): `user-memory` and `project-memory`, git repositories under `<data dir>/breacher/memory/`,
`system/` notes in the primer, a `write` tool whose every call is one commit, git isolated from the
user's config, a lock per layer. The controller's `own_sources` makes those writes free and scrubbed.

**Stage 16 PR F, the container sandbox on macOS and Windows (D-178 to D-180).** The daemon
client (`bwrap.rs`, `protocol.rs`) and the harness's sandboxed places build on every OS and use
the container there; `container::translate` maps host paths for the engine's VM (UNC refused),
the daemon is checked against the engine's architecture (`BREACHER_CONTAINER_DAEMON`,
`scripts/build-static-daemon-in-container.sh`), and `proxy_off.rs` keeps the network off. Pure
functions tested on Linux; cross-checked with clippy for `aarch64-apple-darwin` and
`x86_64-pc-windows-gnu`; UNVERIFIED on real macOS and Windows.

**Stage 16 PR E, the container fallback sandbox (D-175 to D-177).** `sandbox/src/container.rs`
plans a podman or docker run of a static `breacher-sandboxd` (engine detection, `run` arguments,
mount specs, the static-daemon check, a reaper); `BwrapSandbox::in_container` starts it with the
existing client. The harness uses it on Linux only when `bwrap` is missing, and labels it
`container (<engine>)`. Tests: `sandbox/tests/container.rs` (conformance and each guarantee) with
`BREACHER_CONTAINER_DAEMON` and `BREACHER_CONTAINER_IMAGE`. Not yet on macOS and Windows.

**Stage 16 PR D, the Windows sandbox: built, and checked by hand on Windows 11** (D-172 to D-174, PR G D-182 to D-184).
`WindowsSandbox`, used only on Windows when no container engine works (the container wins):
an AppContainer with no capabilities and a Job Object per command; files through
`HostSandbox` after `winplan.rs`'s path checks; jobs and checkpoints carried; the `ctrl+t` terminal on a ConPTY in the container (D-183); no
services, LSP or network allowlist. `unsafe_code` is now `deny`, allowed only in
`sandbox/src/windows/container.rs`. Its conformance and isolation tests run (and pass) only on the
`windows-latest` CI job. Commands get only the system's environment variables.

**Stage 15, editor and CI: done.**
- `breacher acp` (D-155 to D-157): Breacher as an ACP agent over stdio JSON-RPC. Prompts become turns,
  events become session updates (messages, tool calls with diffs, plans), approvals become the
  editor's permission requests; the editor's session settings pick the account, model and mode.
  The editor never writes: all writes stay in the sandbox.
- `breacher run --ci` and the GitHub Action (D-158 to D-160): headless, JSONL events, approvals only
  from policy (anything that would ask is denied), budgets mandatory, a verified audit export, a
  patch and a summary; `action.yml` runs it under bubblewrap and refuses fork code.

**Stage 10 — Code intelligence: done (PR #44 merged).** Four PRs, each merged before the next: A, LSP
(diagnostics, definition, references and hover as sandbox actions); B, the repo map; C, the
knowledge MCP client and CodeGraph; D, Context7.
- PR A, LSP (merged, PR #41): the position convention (D-119); language servers inside the sandbox,
  started on first need (D-120); which server answers a file, and a missing one an answer
  (D-121); queries free in every mode, asking where a read would (D-122); an edit's new errors
  told once and joining the verify loop (D-123); the four tools (D-124); when diagnostics
  count as settled (D-125); diagnostics filed by path (D-126).
- PR B, the repo map (merged, PR #42): tree-sitter grammars and their cost (D-127); ranking and the
  budget (D-128); which files, and a cache by content (D-129); a message in the conversation,
  refreshed after a large change (D-130).
- PR C, the MCP client and CodeGraph (merged, PR #43): a source only for an indexed workspace, indexed by
  the user's `/index` (D-131); knowledge calls and records need no approval, answers capped (D-132); the private
  MCP client (D-133); knowledge sets used as one (D-134).
- PR D, Context7 (merged, PR #44): asked only a library's name, id, topic and language, and its key an
  account's (D-135).

**Stage 14, policy, replay and audit: done.**
- LOCKED mode: `m` cycles it; the controller denies every write or exec and every mutating
  knowledge tool without asking, reads still go by the gate.
- Per-source and per-tool rules (D-152): `never_send` (a source's tools aren't offered, its
  primer isn't sent, its calls are refused) and `deny_tools`, in the layered policy, shown in
  `ctrl+p` and `ctrl-k`.
- Budgets, only configured, no defaults (D-153): steps, tokens, minutes and cost per session,
  cost per account from the store, checked between steps; the controller's built-in step cap is
  gone.
- Replay and the audit export (D-154): read-only replay from `ctrl-s` (`ctrl-v`), hash-chained
  JSONL plus Markdown and HTML (`ctrl-e`, `/export`, `breacher --export`), and `breacher --verify`.

**Stage 13, parallel and background agents: done.**
- Done (D-149): tabs (`ctrl+g` new, `ctrl+w` close, `ctrl+1`…`ctrl+9`, `ctrl+pgup`/`ctrl+pgdn`),
  each a whole Breacher with its own app, workplace and sandbox, terminal and controller, sharing
  the store, accounts, config and notifier.
- Done (D-150): "Sandbox in a new worktree" as the place (a git worktree on a `breacher/work-N`
  branch under the data directory, sandboxed, its root the tab's workspace), and the `ctrl-r`
  review (diffstat, checks, the whole diff, merge with commit-then-merge and conflict abort,
  remove).
- Done (D-151): background sessions (#9): `breacher --serve` hosts the engine on a Unix socket
  (`<data dir>/breacher/serve.sock`, 0700 directory, 0600 socket) with a virtual screen;
  `breacher --attach` is a TUI client (starting the service if needed), plain `breacher` joins a
  running one, `ctrl-q` detaches, and `breacher --stop` ends it.

**Stage 12, extensibility (MCP servers, skills, slash commands): done**, and with it Stage 11
(the knowledge panel was its last piece).
- D-142 to D-146: slash commands (built-ins and user/project Markdown templates, `$ARGUMENTS`,
  a project command approved once per session); skills (`SKILL.md` folders from the user, the
  project and `.claude/skills`, listed in the instructions and loaded through the `skills`
  source, a project's approved with `/skills` first, its file shown); user-added MCP servers
  from `config.toml` (credentials from accounts, tools through the gate, mutating unless marked
  read-only and asking in Ask mode, a failed one rested); the input's command/file popup and
  grey completion text.
- D-147: a sandbox service (`Sandbox::start_service`, a supervised program over a byte
  stream), and a stdio MCP server set to `run = "sandbox"` runs inside the sandbox through it.
- D-148: the `ctrl-k` knowledge panel (status, where each source lives, on/off for the
  session) and `[knowledge.<id>]` in `config.toml` (`enabled`, `path` for mem and vault).

**After Stage 10:** Anthropic sign-in (a Claude subscription or a Console-created API key) was added at the user's request, superseding D-091 (D-136).

**Stage 9 — Accounts, providers and local-model profiles: done (PR #40 merged).** Four PRs, each
merged before the next: A, the accounts core (many accounts per provider, the encrypted-file fallback,
renewing and revoking tokens); B, the providers (Gemini first, then OpenAI, Mistral, Groq and any
OpenAI-compatible server); C1, the accounts screen, switching and per-account cost; C2,
local-model profiles; D, the cloud routes (Bedrock, Vertex AI, Azure).
- PR A, the accounts core (merged, #33): `Credentials::rename`, `remove` → `Revocation`, refresh
  tokens kept out of `get`; the registry sharded per provider within Windows' limit, migrated
  from Stage 3, locked across instances (D-088); renewing and revoking tokens through a
  `TokenIssuer` (D-089); the encrypted-file fallback and its setup step (D-090); subscription
  sign-in checked per provider, none built (D-091 to D-097).
- PR B, the providers (merged, #34): no redirects and no keys over plain http in the transport
  (D-098); Gemini through its native API, with thought signatures (D-099); OpenAI through the
  Responses API (D-100); Mistral, Groq and custom servers with their quirks (D-101); setup entries
  and env accounts for each (D-102).
- PR C1, accounts (merged, #35): usage kept per account, an interrupted step's as unknown, never
  zero (D-103); switching accounts within a session (D-104); pins outside the workspace (D-105);
  the accounts screen, `/connect` (D-106); a tool call that can't run goes back to the model
  (D-107); tool-call ids every provider takes back (D-108); the Stage 9 exit test.
- PR C2, local-model profiles (merged, #36): the context the server has loaded (D-109); profiles
  and presets, `e` on the accounts screen (D-110); prompted tool calls (D-111); local steps cost
  nothing (D-112); keychain writes read back (D-113).
- PR D, the cloud routes (merged, #40): cloud accounts keep a profile's name, credentials from
  the cloud's own CLI in memory only (D-114); Claude on Bedrock, Gemini and Claude on Vertex AI,
  OpenAI models and Claude on Azure / Foundry (D-115). Not run live: issues #37, #38, #39.

**Stage 8 — Plan mode and the verify loop: done (PR #31).** Stage 7 is done.

**Stage 8:** plan mode, where the agent only reads until it proposes one plan, checked before it
is shown, approved once (whole, with steps removed or commands edited) and run as ordinary
actions (D-083, D-084); the project's checks, run only once the user confirms them, after a turn
that changed files, with fix turns within a budget shared with wake-ups (D-085, D-086); the plan
view and the loop in the harness (D-087).

**Stage 7:**
- PR A, patches and undo: `SandboxAction::Patch` against the file's SHA-256 (the `edit_file`
  tool), all edits or none, never through a link, in every backend (D-070); checkpoints in a
  content-addressed store on the host, outside the workspace, with a cap, a fixed list of build
  directories left out and nothing followed (D-071); the controller takes one before every
  file-changing action and every turn, and runs `Command::Undo` between turns (D-072); `/undo`
  and `ctrl-z` show the diff and restore (D-073).
- PR B, secret redaction: the controller's scrubber at every way into the agent's context and
  the session's record, with keyed placeholders (D-074); fingerprints of the keys Breacher holds
  from `accounts` (D-075); cuts to fit the sandbox's caps that never split a token; reading
  `.env` and the like asks even in Auto (D-076); the message's secrets shown before sending,
  `alt+1`…`alt+9` to send one as it is, and a warning per redaction (D-077).
- PR C, the `AGENTS.md` policy: the fenced `breacher-policy` block of `AGENTS.md`, read on the
  host as untrusted input (never through a link, capped, sanitised; a broken block makes every
  action ask) and its prose given to the agent as labelled project rules (D-078); layered with
  the user's `policy.toml` so the strictest wins, a changed file waiting for the user (D-079);
  the gate refusing writes to protected paths and refused commands before any approval, and
  `Sandbox::protect` mounting protected paths and their parents read-only (D-080); the `ctrl+p`
  view (D-081).

**Stage 6 — Working in the sandbox: done.** Stage 3's full Anthropic live checklist is still
pending (a basic live conversation passed). The roadmap was re-planned on 2026-11-23 (D-060):
see ARCHITECTURE.md §11 for where each new capability lives and the Stages section for the order.

**Stage 6 so far:**
- PR A, the job model and background jobs: the daemon tracks each job as its own process tree
  under a subreaper supervisor (D-061, replacing D-043's sweep); protocol v3 with overlapping
  requests and pushed events (D-062); background jobs in every backend, with `JobLimits`
  (D-063).
- PR B, the network allowlist: a host-side proxy per sandbox (CONNECT with an SNI check, plain
  HTTP, host-side DNS, private addresses refused; D-064), `ctrl+n` settings with presets, the
  status bar and the policy in the agent's instructions (D-065).
- PR C, the terminal: `Sandbox::open_terminal`, a PTY job in the daemon that the agent can't see
  or reach (a second Landlock layer for every agent command), the user's shell in This
  directory, protocol v4 with flow control (D-066); the `ctrl+t` pane through a VT100 emulator,
  `ctrl+]` to leave, sharing chosen lines into the message input (D-067).
- PR D, job results and wake-ups: the controller tells the agent when its own background jobs
  end (once, between steps) and starts a turn when it was waiting on them, three in a row at most
  (D-068); the harness shows job ends and wake-ups, counts finishes on a badge, and rings the bell
  and sends a desktop notification when the user is away (`BREACHER_NOTIFY`, D-069).

**Stage 5 — Real memory, done:**
- `SqliteStore` in `db/` (rusqlite bundled, WAL, forward-only migrations, FTS5 search;
  D-053 to D-055); `Content::Summary` and `SessionInfo.first_message` in contracts (D-056);
- `Controller::resume_session` (D-057);
- in the harness: history at `<data dir>/breacher/breacher.db`, `MemoryStore` with `--fake` or with a
  visible note when the file can't be opened (D-058), the `ctrl-s` session list and `--continue`
  (D-059).

**Stage 4 — Real sandbox (Linux): done.**

**Stage 3 — Real brain (in progress).**
- **Done so far:**
  - Claude (`AnthropicBrain`) with keys in the OS keychain (`KeychainCredentials`);
  - the OpenAI-compatible provider for local models (`OpenAiCompatBrain`, `Credential::Local`
    accounts);
  - setup in the harness, either (1) an Anthropic API key or (2) a local model; the wiring picks
    the brain from the start account's provider; `--fake` runs the scripted brain;
  - option (3), signing in with OpenRouter (OAuth PKCE, `accounts/src/methods/`), the first
    sign-in method.
- **Pending:** the full Anthropic live checklist. A basic live conversation (`claude-sonnet-5-5`)
  passed; the tool loop, interrupt, long answer, resume and the ignored `live_conformance` /
  `live_tool_loop` tests haven't been run.


**Stage 4 — Real sandbox (Linux), done:**
- `BwrapSandbox` and `breacher-sandboxd` (bubblewrap namespaces, Landlock, seccomp, rlimits, cgroup
  scope) in `sandbox/`, with escape tests (D-040 to D-046);
- every launch asks where the agent works: an empty sandbox, this directory (`HostSandbox`, not
  isolated), or this directory in the sandbox, as the real files or a copy (D-047, D-048), with
  the workspace guard (D-049); unavailable choices say why, with no fallback (D-051);
- Ask/Auto approval modes on `shift-tab`, in the harness (D-052).

Knowledge is real since Stage 11: the fake stays only for `--fake` and tests.
Do not implement module behaviour until its stage starts. The stage table in README.md is the source of truth for what is in scope.

---

## Golden rules

1. **One module per change.** A normal change touches exactly one module folder. If it needs
   two, you are changing a contract — stop and handle it as a contract change (below).
2. **Modules import only `contracts`.** Never depend on a sibling crate. `harness` is the only
   crate allowed to depend on the others, and only to construct and wire them.
3. **Do not build ahead of the stage.** If the current stage doesn't call for it, don't add it
   — not even "just the interface". Note the idea under Open questions in DESIGN.md instead.
4. **Keep the public surface tiny.** A module exports its contract implementation and a
   constructor. Everything else is `pub(crate)` or private.
5. **Secrets go through `accounts` only.** Never read an API key from anywhere else, never
   pass one to `sandbox`, never log it, store it in the db/vault/claude-mem, or put it in the
   model's context. Use the `Credential` type, which redacts itself.
6. **Brain output is untrusted.** Never execute anything the brain proposes without it going
   through the controller's policy gate.
7. **Modules don't read config.** Only `harness` reads files and env; it passes each module a
   typed config struct.
8. **Knowledge stays on the host.** Never mount the vault or claude-mem data into the sandbox,
   never let sandboxed code reach a knowledge source, and treat everything retrieved from one
   as untrusted data.
9. **Every path is cross-platform.** No hard-coded `/`, `~`, or Linux-only locations. Use the
   module's platform-paths helper, and add the macOS and Windows case whenever you add a
   Linux one.
10. **Never use a real vault, memory database or real credentials in tests.** Use fixtures and
    the in-memory credentials fake.
11. **Respect provider terms.** Don't add a sign-in method (especially subscription logins)
    unless the provider officially allows third-party apps to use it; record the decision in
    DESIGN.md §5.
12. **Docs move with code.** Contract change → update ARCHITECTURE.md §3. UX change → update
   DESIGN.md §4. New decision → add a row to DESIGN.md §5. Stage complete → update README.md.

## Where things go

| If you are working on… | It lives in |
|---|---|
| A type or trait more than one module needs | `contracts/` |
| An LLM provider, prompts, token counting, context trimming | `brain/` |
| The agent loop, policy, approvals logic, budgets | `controller/` |
| Isolation, executing actions, resource limits | `sandbox/` |
| Schema, migrations, persistence of Breacher's own sessions | `db/` |
| claude-mem, Obsidian, CodeGraph, Context7, any new external source, the MCP client | `knowledge/` (one folder per source under `sources/`) |
| Accounts, API keys, sign-in flows, keychain storage, token refresh | `accounts/` |
| TUI widgets, layout, keybindings, config loading, wiring | `harness/` |

Not sure? It probably belongs in the module whose README says it *owns* that concern. If none
does, ask before creating a new module.

## Contract changes

A change to `contracts/` can ripple through every module, so:

1. Make the contract change on its own, first, in its own commit.
2. Update ARCHITECTURE.md §3 in the same commit.
3. Update each affected implementation in follow-up commits, one module per commit.
4. All conformance tests must pass for every implementation before merging.

## Workflow

1. Check the current stage and its exit criteria (ARCHITECTURE.md § Stages).
2. Read the README.md inside the module you're about to change.
3. Make the change inside that module.
4. Test that module alone: `cargo test -p breacher-<module> --all-features`. Every trait
   implementation must have a test that runs its suite from `breacher_contracts::conformance`.
5. Run the full gate (what CI runs on Linux, macOS and Windows):
   `cargo fmt --all --check && cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo test --workspace --all-features && ./scripts/check-deps.sh`
6. Update docs per rule 12.

## Commits

- Conventional commits scoped by module: `feat(brain): stream tool calls`,
  `fix(sandbox): enforce output cap`, `docs(architecture): …`, `chore(contracts): …`.
- One module per commit wherever possible.
- No AI co-author or "generated by" trailers in commit messages.

## Never

- Import a sibling module.
- Weaken sandbox isolation to make something "work".
- Print to stdout/stderr from library crates (the TUI owns the terminal; use `tracing`).
- Commit secrets, `.env` files, or session databases.
