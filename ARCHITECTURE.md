# Architecture

This document describes how Breacher is put together: the modules, the contracts between them,
how data flows, how the built-in integrations plug in, where the trust boundaries are, and the
order in which it gets built.

**Breacher is an offensive-security fork of the Nixxa harness: the same sandboxed,
module-swappable agent, aimed at Capture-the-Flag challenges and bug-bounty hunting.** The
foundation is unchanged — a brain that thinks, a controller that decides and enforces policy, a
sandbox that contains everything the agent does, a db that remembers, knowledge sources, and the
accounts module for keys. On top of it Breacher adds an **engagement** (one CTF challenge or one
bounty target), an **offensive toolkit** inside the sandbox, **category playbooks**, a **scope
guard** that cannot be loosened mid-session, and **flag/PoC verification** with evidence capture
and report generation. CTF and bug-bounty are co-equal workflows. These are the §11 capabilities
#19–#25 and Stages 18–21; the dependency rule and the module boundaries do not change, so this
work lives inside the existing modules exactly like every other capability.

> The contracts in §3 are implemented in `contracts/src/` (Stage 1). The Rust doc comments there
> are the authoritative API; this document is the overview.

---

## 1. The core idea: blackbox modules

Breacher is eight folders. Seven do work; one (`contracts/`) defines how they talk.

```
                        ┌──────────────────────────┐
                        │         harness          │  TUI + composition root
                        │  (wires everything up)   │
                        └─────────────┬────────────┘
                                      │ events ▲  │ user input / approvals
                                      ▼        │  ▼
                        ┌──────────────────────────┐
                        │        controller        │  agent loop + policy + routing
                        └──┬───────┬───────┬────┬──┘
                 Brain     │       │       │    │  Knowledge
                 trait     ▼       │       │    ▼  trait
                   ┌────────────┐  │       │  ┌──────────────────────────────┐
                   │   brain    │  │       │  │          knowledge           │
                   └────────────┘  │       │  │ claude-mem · Obsidian vault  │
                         Sandbox   │       │  │ CodeGraph  · Context7        │
                         trait     ▼       ▼  └──────────────────────────────┘
                     ┌──────────────┐  ┌────────────┐
                     │   sandbox    │  │     db     │  Store trait
                     │  (isolated)  │  └────────────┘
                     └──────────────┘

          ┌────────────────────────────────────────────┐
          │ accounts  (Credentials trait)               │  OS keychain; handed by the
          │ consumed by brain + knowledge, managed      │  harness to brain and knowledge,
          │ through the harness UI. Never the sandbox.  │  never to the sandbox
          └────────────────────────────────────────────┘

             every arrow is a type or trait defined in  contracts/
```

### The dependency rule

1. `contracts` depends on nothing in the workspace.
2. `brain`, `controller`, `sandbox`, `db`, `knowledge`, `accounts` depend **only** on `contracts`.
3. `harness` depends on all of them, and is the **only** place concrete implementations are
   chosen and plugged together (the composition root).
4. No module imports a sibling. Ever. If two modules need to share something, it goes into
   `contracts`.

The controller does not know *which* brain, sandbox, store or knowledge sources it has — it
receives trait objects from the harness. That is what makes every module swappable.

This rule is enforced mechanically from Stage 1 (a CI check over `cargo metadata` that fails
if any crate depends on a sibling other than `contracts`).

---

## 2. Modules

Each module is one Cargo crate in its own folder. Its public surface is: the contract trait
implementation, a constructor that takes a config struct, and nothing else. Everything
internal is `pub(crate)`.

### `contracts/` — the shared language
- **Owns:** domain types, the module traits, the event enum, the error enums, the
  conformance test suites every implementation must pass.
- **Does not own:** any logic, I/O, or dependencies beyond serde-level basics.
- **Changing it** is a deliberate act: it is the only change that can ripple into other modules.

### `brain/` — thinks
- **Job:** given a `Context` (conversation, available tools, primer, system instructions),
  produce a stream of `BrainEvent`s ending in an `Intent`.
- **Owns:** LLM provider adapters (`brain/providers/*`), prompt assembly, tool-schema
  rendering, token counting, context-window trimming/summarisation, streaming.
- **Does not own:** executing anything, deciding whether an action is allowed, storage.
- **Pure-ish:** the brain has network access to its provider and nothing else.
- **Cloud routes (Stage 9, D-115):** Claude on Bedrock (SigV4, the AWS event stream), Gemini and
  Claude on Vertex AI, OpenAI models and Claude on Azure / Foundry: routes of the existing
  brains, with the account's cloud session from `Credentials::get`.
- **Local models (Stage 9, D-109 to D-111):** the context the server has loaded, read before
  each step; a profile per account (sampling, tool-call mode, reasoning effort, presets);
  prompted tool calls for models without tool calling.
- **Planned (§11):** a plan step in the loop (`Intent::Plan`, #2).

### `controller/` — decides
- **Job:** run the agent loop. It is the only orchestrator.
- **Owns:** the loop state machine, the policy gate (allow / ask / deny), **routing** (sandbox
  actions → `Sandbox`, knowledge actions → `Knowledge`), session primer and write-back,
  budgets (steps, tokens, time, money), interrupts, retries.
- **Does not own:** how thinking, execution, storage, knowledge lookup or rendering work.
- **Planned (§11):**
  - plan mode (#2);
  - secret redaction of everything entering the brain's context (#3);
  - enforcing the project policy file (#5);
  - the test/lint loop (#7);
  - waking on background-task results (#9);
  - several controllers side by side for parallel agents (#6).

### `sandbox/` — acts
- **Job:** execute a `SandboxAction` in isolation and return an `Observation`.
- **Owns:** the isolation mechanism (one backend per OS), the workspace mount, resource limits,
  network policy, built-in actions (exec, read file, write file, list dir, …), output capture
  and truncation.
- **Does not own:** deciding what to run. It enforces its own hard limits and does not trust
  the controller to have been strict enough.
- **Planned (§11):**
  - the host-side egress proxy behind the network allowlist (#1; done, D-064);
  - PTY sessions for the user's terminal (#16; done, D-066);
  - background jobs (#9; done, D-061 to D-063) and long-running services (language servers,
    sandboxed MCP servers);
  - workspace checkpoints and the `Patch` action behind undo (#15);
  - LSP queries and the repo map as built-in actions (#8);
  - read-only mounts for paths the project policy protects (#5).

### `db/` — remembers (Breacher's own records)
- **Job:** persist and retrieve Breacher sessions.
- **Owns:** schema, migrations, the storage engine, transcript and action-log storage, search.
- **Does not own:** external memory systems (that is `knowledge`), deciding what is worth
  remembering, how it is shown.
- **Planned (§11):** audit records (who or what approved each action, network requests,
  redactions, checkpoints), replay, and a hash-chained JSONL export (#4).

### `knowledge/` — connects
- **Job:** give the agent access to memory and context that lives *outside* Breacher, and write
  back to it.
- **Owns:** one adapter per source (`knowledge/sources/{claude_mem,obsidian,codegraph,context7}`),
  a private MCP client (stdio + HTTP), cross-OS discovery of each source, health checks,
  result shaping and truncation.
- **Does not own:** deciding when to query or write (controller), Breacher's own transcripts (db).
- **Runs on the host, never in the sandbox** (a user's MCP server it talks to may run in the
  sandbox, D-147). Details in §5.
- **Done (§11, #10):** user-added MCP servers and skills as sources, and the set the knowledge
  panel turns sources on and off in (D-143, D-144, D-148).

### `accounts/` — holds the keys
- **Job:** store every account and credential the user adds, for any model provider or
  integration, and hand out a valid credential when asked.
- **Owns:** the account registry (provider, label, auth method, default flag), secret storage in
  the OS keychain, sign-in flows (browser PKCE / device code) where a provider permits them,
  token refresh, key validation, env-var accounts, redaction helpers.
- **Does not own:** calling the provider's model API (brain), deciding which account a
  session uses (controller/harness), any UI (harness).
- **Never** gives a credential to the sandbox, and never returns one in a form that could land
  in a log or the model's context. Details in §6.

### `harness/` — shows and wires
- **Job:** be the program the user runs.
- **Owns:** the `main` binary, config loading, the ratatui TUI, input handling, approval
  prompts, rendering the event stream, choosing and constructing concrete modules.
- **Does not own:** any agent logic. If the harness contains an `if` about what the agent
  should do, it belongs in the controller.
- **Planned (§11):**
  - the ctrl+t terminal pane (#16; done, D-067);
  - slash commands (#10);
  - network settings (#1; done, D-065);
  - several sessions in tabs, git worktrees and the merge review (#6);
  - notifications (#9; done, D-069);
  - reading `AGENTS.md` and handing its rules to the controller (#5);
  - two more frontends, `breacher acp` (#11) and `breacher run --ci` (#12), each implementing
    `ApprovalPort` + `EventSink`.

---

## 3. Contracts

### Core types

| Type | Meaning |
|---|---|
| `SessionId`, `TurnId`, `ActionId` | Opaque identifiers |
| `Message` | A conversation entry: role (user / agent / system / observation) + content |
| `Context` | Everything the brain needs for one think step: account, instructions, primer, messages, available sandbox action kinds, knowledge tool specs, limits |
| `Content` | What a `Message` carries: text, a proposed `ActionRequest`, an `Observation`, `Reasoning` (opaque provider data such as a signed thinking block) — so the brain can rebuild tool-call history exactly — or `Summary` (a turn's `Done` summary: stored, never sent back to the brain or shown, D-056) |
| `Intent` | What the brain wants: `Say(text)`, `Act(Action)`, `Done(summary)` |
| `Action` | `Sandbox(SandboxAction)` or `Knowledge(KnowledgeAction)` — the controller routes on this |
| `SandboxAction` | `Exec` (foreground or background), `ReadFile`, `WriteFile`, `Patch` (search/replace edits against the file's hash), `ListDir`, `JobStatus`, `JobOutput`, `JobStop`, … |
| `KnowledgeAction` | `Call { source, tool, args }` (a source's tool; its `ToolSpec.mutating` says whether it writes) or `Record { source, entry }` (structured write-back) |
| `ToolSpec` | A knowledge tool: source, name, description, JSON-Schema input, `mutating` flag |
| `Primer` | Context gathered at session start from knowledge sources (recent memory, project note) |
| `AccountRef` | Which account to use: provider id + account label (e.g. `anthropic:work`). Not a secret |
| `Credential` | A secret wrapper (`ApiKey`, `BearerToken`, `CloudProfile`, `None`) whose `Debug`/`Display` print `***`; zeroised on drop |
| `Observation` | A result: output, error, timing, truncation flag, source, and Breacher's warnings about it. A file read is `Outcome::File { content, hash }`; a patch is `Outcome::Patched { diff, hash }` |
| `CheckpointId`, `WorkspaceDiff` | A workspace checkpoint (for undo), and what changed between two states: per path, what was there before and after (`File { size, mode, hash }`, `Dir`, `Symlink { target }`) and a unified diff for text |
| `Verdict` | The policy gate's answer: `Allow`, `Ask(reason)`, `Deny(reason)` |
| `Asking` | Whether the approval mode may answer for the human (`ByMode`), or the human is asked even in Auto (`Always`) |
| `SecretFingerprints` | Salted fingerprints of the secrets Breacher holds, built by `accounts`; `find(text)` gives where one occurs, exactly. Holds no secret |
| `RedactionSource` | Where a redacted secret came from: the user's message, a terminal share, a file read or edit, command or job output, a job note, a network URL, a knowledge result, a notice, resumed history |
| `Event` | Everything the harness can render: tokens, intent proposed, approval needed, action started/finished, knowledge source status, budget update, error, a background job finished, a wake-up, a checkpoint taken (or not), a restore, a secret redacted, turn done |

### Traits

| Trait | Implemented by | Core operations |
|---|---|---|
| `Brain` | `brain` | think(context) → stream of brain events; describe() |
| `Sandbox` | `sandbox` | execute(action) → observation; capabilities(); health(); reset(); set_network(policy); subscribe() → `SandboxEvent`s (job finished, network request); open_terminal(size) → `OpenTerminal` (the user's `ctrl+t` shell); start_service(spec) → `OpenService` (a long-lived program, D-147); checkpoint() → `CheckpointId`; restore(id) → what it undid; diff(from, to or now) → `WorkspaceDiff` |
| `Terminal` | `sandbox` | write(input); resize(size); close(). Dropping it closes the terminal |
| `Service` | `sandbox` | write(bytes); close(). Dropping it closes the service |
| `Store` | `db` | create/load session; append message; append action record; list sessions (each with its first user message); search transcripts |
| `Credentials` | `accounts` | list(provider) → accounts; get(account_ref) → `Credential` (renewed if needed, never expired, never its refresh token); add / rename / remove (→ `Revocation`) / set_default / validate / sign_in(provider, method); fingerprints() → `SecretFingerprints` of every secret held |
| `Knowledge` | `knowledge` | sources() → status of each; tools() → tool specs of ready sources; primer(workspace) → `Primer`; call(id, source, tool, args) → observation; record(id, source, entry) → observation |
| `ApprovalPort` | `harness` | ask the human about an action (`Asking::Always`: even in Auto) → `Verdict` |
| `EventSink` | `harness` | receive `Event`s from the controller |

The controller consumes `Brain`, `Sandbox`, `Store`, `Knowledge`, `ApprovalPort` and
`EventSink`. `Credentials` is consumed by `brain` and `knowledge` (each gets it from the
harness at construction and asks for a credential per request, so refresh and account
switching just work) and managed by the harness's accounts screen. The controller only ever
sees `AccountRef`s, never secrets.

### Conventions (pinned in Stage 1)
- **Errors vs. outcomes:** a trait error means the infrastructure failed. An action that ran but
  did not succeed (non-zero exit, missing file, path outside the workspace, denied) is an
  `Observation` with `Outcome::Failed` / `Outcome::Denied`, because the agent must see it.
- **Cancellation:** dropping a returned future or stream cancels the operation.
- **Async traits** use `async-trait` so every module can be held as `Arc<dyn Trait>`.
- **Secrets:** `Secret` and `Credential` are not serialisable and redact themselves in `Debug`,
  so a credential cannot reach the db, an event or a log by accident.
- **Wire format:** all other types are serde-serialisable with stable, tagged, snake_case JSON.
- **Reasoning:** a brain may emit `BrainEvent::Reasoning { provider, data }`. The controller
  records it, in stream order and unannounced, as `Content::Reasoning`, and the brain gets it back
  in later contexts. Only the brain of that provider reads it; nothing shows it. It exists
  because some providers require their signed reasoning blocks to be sent back unchanged.
- **Ids:** `ActionId` is assigned by the brain (usually the provider's tool-call id);
  `SessionId` by the store; `TurnId` by the controller.

### Errors
Each trait has its own error enum in `contracts` (e.g. `BrainError::RateLimited`,
`SandboxError::Timeout`, `KnowledgeError::SourceUnavailable`, `CredentialsError::Expired`). Modules map internal errors
into these; internal error types never leak across a boundary.

### Conformance tests
`contracts` ships a test suite per trait behind the `conformance` feature
(`breacher_contracts::conformance::{store,sandbox,knowledge,credentials,brain}::run`). Any
implementation (real or fake) must pass it. The contracts crate's own tests prove each suite
is satisfiable (in-memory reference implementations pass) and has teeth (deliberately broken
ones fail).

The sandbox suite checks, besides the basics: unsupported kinds error, ids are echoed, paths
that escape the workspace never succeed, `reset` keeps the workspace, an isolated backend that
supports `Exec` really runs `echo`, and dropping an in-flight `execute` doesn't wedge the
backend (the next call works). For a backend with a terminal: input echoes, `stty size` reports
the size before and after a resize, the terminal outlives a command and a background job,
`close`, a dropped handle and `reset` each end it (`Closed`, then the end of the stream), and a
closed terminal refuses input; without one, `open_terminal` is `Unsupported`.
For a backend with services: what is written comes back as output, `close` ends it
(`Closed`, then the end of the stream), a closed service refuses input, a missing program
ends or fails at once rather than hanging, `reset` ends it, and it outlives the agent's
commands; without them, `start_service` is `Unsupported`.
For files and patches: a read carries the SHA-256 of the file's bytes; a patch applies, fails on
no match or several matches (saying which edit), fails on a stale hash with the current one,
applies all its edits or none, and refuses a missing file and a symlink. For checkpoints: a
checkpoint, then writes, patches and (with a POSIX shell) `rm`, `mv`, `mkdir`, `chmod` and `ln`,
each shown by `diff`; `restore` brings back contents, deleted files, symlinks and mode bits and
removes what was created since; an older checkpoint restores after a newer one; unknown ids are
`NoCheckpoint`; without checkpoints all three are `Unsupported`.

### Contract changes made in Stage 6
- **Background jobs (#9):** `Exec { background }` → `Outcome::Started { job: JobId }`; the
  `JobStatus`, `JobOutput` and `JobStop` actions; `Sandbox::subscribe()` → a stream of
  `SandboxEvent` (`JobFinished`, and `NetRequest` for the network log); `SandboxCapabilities.jobs`
  (D-061 to D-063).
- **Job results and wake-ups (#9):** `SandboxEvent::JobFinished.status`, how the job ended in the
  sandbox's own words (serde default, for events recorded before); `Event::JobFinished { job,
  command, exit_code, duration_ms, status }` for each of the session's own jobs; `Event::WakeUp {
  turn, jobs }` before a turn the controller starts itself because jobs the agent was waiting on
  ended (D-068).
- **Network allowlist (#1):** `NetworkPolicy { Off, Allow(Vec<DomainRule>), Open }`,
  `Sandbox::set_network(policy)`, `SandboxCapabilities.network: NetworkAccess` (the policy, or
  `Unrestricted` for a backend that isn't isolated), `Observation.network: Vec<NetRequest>`, and
  `SandboxEvent::NetRequest` (D-064, D-065).
- **Terminal (#16):** `Sandbox::open_terminal(TerminalSize)` → `OpenTerminal { terminal, events }`:
  a `Terminal` handle (`write`, `resize`, `close`; dropping it closes the terminal) and a stream
  of `TerminalEvent::Output(bytes)`, then one `TerminalEvent::Closed { reason }`.
  `SandboxCapabilities.terminal` says whether a backend has one; without it `open_terminal` is
  `Unsupported`, with the reason. The terminal is the user's, not a job of the agent's: it isn't
  in the job table, sends no `JobFinished`, outlives the agent's commands, and ends with
  `close`, a dropped handle or `reset` (D-066).

### Contract changes made in Stage 7
- **Patches and undo (#15):** `SandboxAction::Patch { path, edits: Vec<Edit { search, replace }>,
  expected_hash }` (each search matches exactly once, a stale hash fails with the current one and
  changes nothing, all edits or none) → `Outcome::Patched { diff, hash }`; `ReadFile` →
  `Outcome::File { content, hash }` (lowercase hex SHA-256 of the raw bytes);
  `SandboxAction::changes_files()`. `Sandbox::checkpoint()` → `CheckpointId`,
  `Sandbox::restore(&id)` → `WorkspaceDiff` (what it undid), `Sandbox::diff(&from, to)` (`None` =
  now), `SandboxCapabilities.checkpoints`, `SandboxError::NoCheckpoint`, and
  `SandboxError::LimitExceeded` past the store's cap. `ActionRecord.checkpoint` (the checkpoint
  taken just before the action; serde default). Events: `Checkpoint { turn, checkpoint, before }`
  (`before` = the action, `None` = the start of the turn), `NotUndoable { turn, before, reason }`,
  and `Restored { checkpoint, undone }` (D-070 to D-073).
- **Secret redaction (#3):** `Event::SecretRedacted { turn, kind, source: RedactionSource,
  placeholder, sent }` (never the value; the placeholder's tag is a keyed hash);
  `Credentials::fingerprints()` → `SecretFingerprints` (salted SHA-256 plus a keyed rolling hash
  per secret, a random salt per run; `find(text)` is a Rabin–Karp scan confirmed by the salted
  hash; the algorithm lives with the type so the side that builds and the side that matches
  hash alike); `ApprovalPort::ask(request, reason, Asking)`, where `Asking::Always` asks even in
  Auto; `Observation.warnings` (serde default), what Breacher adds about a result. The credentials
  suite checks that every key held is found exactly, that nothing of it shows in `Debug`, and
  that a replaced or removed key is no longer found (D-074 to D-077).
- **The project policy (#5):** `ProjectPolicy` (`protect`, `ask_read`, `deny_commands`,
  `ask_commands`, `checks`, `network`, `Budgets`, the `ProjectProse` of each `AGENTS.md`, and
  `PolicyProblem`s), every `Rule` with its `RuleSource` (file, line, `RuleOrigin::User` or
  `Project`), in `ControllerConfig.policy`; the glob matching (`glob_matches`, `glob_covers`) and
  `command_matches` live with the type, so the gate, the sandbox and the harness agree.
  `Sandbox::protect(rules)` → `Protection { how: ProtectionKind, kept, unmatched, gaps }`
  (default `Unsupported`): protected paths can't be changed by file actions, nor by commands
  when the backend mounts them read-only, and a restore leaves them. `RedactionSource::ProjectRules`.
  The sandbox suite checks a protected file against writes and patches however its path is
  spelt, commands on a mounting backend, a restore, and clearing the rules (D-078 to D-081).

### Contract changes made in Stage 8
- **Plan mode (#2):** `ApprovalMode::Plan`; `Context.planning` (serde default), which tells the
  brain to offer `propose_plan` (only then); `Intent::Plan { plan }` and `Content::Plan { plan }`,
  `Intent::InvalidPlan { why }` (a plan the brain couldn't read, sent back to the agent)
  (sent back as the agent's own words); `Plan { summary, steps }`, `PlanStep::Patch { id, path,
  edits, expected_hash, expect }` and `PlanStep::Exec { id, command, cwd, timeout_ms, expect,
  expect_failure }` with `PlanStep::action()`; `ApprovalPort::ask_plan(&Plan)` → `PlanVerdict::
  Approved(Plan) | Rejected | Feedback(String)` (an approved plan may only drop steps and edit
  commands); events `PlanProposed { turn, plan }`, `PlanStepStarted { turn, step }`, `PlanEnded {
  turn, outcome: PlanOutcome }`. The brain suite now checks that a brain acts only with what was
  offered and plans only while planning, with two buggy fakes it catches (D-083, D-084).
- **The verify loop (#7):** `Event::CheckRun { turn, command, exit_code, duration_ms, output }`,
  `Event::ChecksEnded { turn, outcome: ChecksOutcome::Green | Fixing | StillFailing }`,
  `RedactionSource::CheckOutput { command }` (D-085, D-086).

### Contract changes made in Stage 9
- **Accounts (PR A):** `Credentials::rename(account, label)` (keeps the credential, method and
  default; a taken label is `Invalid`); `Credentials::remove` returns a `Revocation`
  (`NotApplicable` for keys the user made, `Revoked`, `Unsupported { what_to_do }`, `Failed {
  why }`; the account is removed either way); `Credential::BearerToken` gains `refresh:
  Option<Secret>`, given to `add` by a sign-in flow and never handed out by `get`;
  `CredentialsError::RefreshFailed { account, why }` (and `Expired` now says to sign in again).
  `get` never hands out an expired token and never answers with another account. The suite
  checks rename, revocation, that `get` strips the refresh token and refuses an expired one, and
  that both tokens are fingerprinted, with three buggy fakes it catches.
- **Accounts (PR C1):** `Store::record_usage(session, UsageRecord)` and
  `Store::usage_by_account() -> Vec<AccountUsage>` (D-103): a step's `usage: None` is unknown,
  and the totals keep unpriced and unknown steps apart from the cost; the suite checks the totals
  across sessions and catches a store that counts an unknown cost as zero. `Event::UsageUnknown
  { account }`; `Event::AccountChanged` carries the new `BrainInfo` (its model and context window)
  and is emitted on a switch (D-104). `Action::Unavailable { tool, input, why }`: a tool call that
  can't run, refused by the gate with its reason (D-107).
- **Accounts (PR D):** `Credential::CloudSession(CloudSession)`: a cloud account's short-lived
  credentials (`Aws { access_key_id, secret_access_key, session_token, expires_at }` or
  `Bearer { token, expires_at }`), what `get` hands out for a `CloudProfile` (never the profile
  reference; `RefreshFailed` when there is none); `add` refuses it, so it is never stored (D-114).
  The suite checks both, with two buggy fakes it catches.

### Contract changes made in Stage 10
- **Language servers (PR A, #8):** `SandboxAction::{Diagnostics { paths }, Definition { path,
  position }, References { path, position, include_declaration }, Hover { path, position }}`, their
  `SandboxActionKind`s (`SandboxActionKind::LSP` lists the four; `is_lsp`) and
  `SandboxCapabilities::lsp`: a backend lists all four kinds when it runs language servers, none
  otherwise (then `execute` is `Unsupported` with the reason). They are read-only. Answers:
  `Outcome::Diagnostics { diagnostics, settled }` (`settled: false` when the server hadn't
  settled in time: a clean file then proves nothing), `Outcome::Locations { locations }` and
  `Outcome::Hover { text }`, with `Diagnostic { path, range, severity, message, code }`,
  `Location { path, range }`, `Range`, `Severity`. A file with no server to ask (its type is
  not handled, the server isn't installed, the project lacks the file it needs, it keeps dying)
  is `Outcome::NoLanguageServer { why }`, not an error of the action; bad paths and positions are
  `Failed`. **Positions (D-119):** `Position { line, column }`,
  1-based line, 1-based column counted in Unicode scalar values, in the file as `ReadFile` returns
  it; paths are workspace-relative with `/`; line or column 0 is refused; the sandbox converts to
  and from the server's UTF-16 offsets at its edge, so no caller sees UTF-16. The suite checks
  that the kinds are listed together exactly when `lsp` is set, that bad paths and positions
  are refused, and that a query never changes or adds a file, with three buggy fakes it catches.

- **The repo map (PR B, #8):** `SandboxAction::RepoMap { budget, exclude }` and
  `SandboxActionKind::RepoMap`, listed by every backend that can build one (no capability flag:
  the list of kinds says). Read-only; the answer is `Outcome::Text`, one block per file, the most
  important first, never over `budget` tokens (four bytes to a token) and cut between lines.
  `exclude` is workspace-relative globs left out however they rank (the controller fills it, in every
  map, from the policy's ask-first paths and the files that usually hold secrets). A budget of 0 is `Failed`; Rust files are always outlined; the
  same workspace and arguments give the same map. The suite checks all of that, and that a map
  changes nothing, with three buggy fakes it catches. `REPO_MAP_BUDGET` (1024 tokens) is the
  budget of a map nobody sized: the agent's `repo_map` tool without one, and a session's start.

- **Indexing a source (PR C, #8):** `Knowledge::index(source, workspace)` builds the index a
  source keeps of a workspace (CodeGraph's `.codegraph/`) and answers with a line saying what it
  did. It is for the user's own command only, never an agent tool. The default is for sources
  that keep none: `Unsupported` for a known source, `SourceUnavailable` for an unknown one, which
  is what the suite checks (it never indexes a real source).

### Contract changes made in Stage 12
- **Services (D-147):** `Sandbox::start_service(ServiceSpec) → OpenService { service, events }`:
  a `Service` handle (`write`, `close`; dropping it closes it) and a stream of
  `ServiceEvent::Output(bytes)`, then one `ServiceEvent::Closed { reason }`;
  `SandboxCapabilities.services` says whether a backend has them (without it `start_service` is
  `Unsupported`, with the reason). `ServiceSpec { program, args, env }` is what to run: a
  program (never a shell line), its arguments, and environment variables added to the
  backend's own scrubbed environment. Its `Debug` names the variables and shows no values,
  since they may hold credentials. The service runs where the agent's commands run, isn't a
  job of the agent's, and ends with `close`, a dropped handle or `reset`; several run at once.
  The suite checks a service echoes what it is given, ends on close, refuses input once
  closed, ends on reset, outlives a command, and that a missing program ends or fails at once
  rather than hanging. The protocol between `BwrapSandbox` and
  `breacher-sandboxd` is version 8 (`ServiceOpen`/`ServiceInput`/`ServiceClose`, output frames
  with credit-based flow control, like the terminal's).

### Contract changes made in Stage 14
- **Per-source and per-tool policy (D-152):** `ProjectPolicy.never_send` and
  `ProjectPolicy.deny_tools` (each a `Rule`, serde default), with `never_sending(source)` and
  `denying_tool(source, tool)`: source ids and `source.tool` names matched with the same glob
  matcher as paths. A never-sent source's tools are not offered, its primer is not sent, and its
  calls and records are refused; a denied tool's calls are refused.
- **Budgets with no defaults (D-153):** `Budgets.cost_per_session` and `Budgets.cost_per_account`
  (`Limit<u64>` in millionths of a US dollar, serde default), and `BudgetLeft` (what is left of
  `steps`, `tokens`, `minutes`, the session's cost and the account's, plus `cost_unknown`),
  sent as `Event::Budget { left }` at a session's start and after each step.
- **Approval provenance (D-154):** `ActionRecord.approved_by: Option<ApprovedBy>` (serde
  default; `User`, `Auto`, `Plan`, `Policy(String)`, `Ci`), which the audit export records. The
  store conformance suite round-trips it.

### Contract changes made in Stage 18
- **Engagements (D-206):** `Engagement` (one CTF challenge or authorized bounty target) with its
  `EngagementKind`, `Target`s, `Scope`, `ToolkitProfile` and `FlagFormat`; `EngagementId` and
  `ToolId`. The scope is stored only: nothing enforces it before Stage 19 (#21).
- **`Store`:** `create_engagement`, `load_engagement`, `list_engagements` (newest first) and
  `update_engagement`, with defaults for a store that keeps none, and
  `StoreError::EngagementNotFound`. `NewSession.engagement` and `SessionInfo.engagement`
  (`Option<EngagementId>`, serde default) say which one a session works on, for its whole life; a
  session for an engagement the store doesn't have is refused. The conformance suite checks both.
- **`SandboxCapabilities.toolkit: Vec<ToolId>`** (serde default): the offensive tools a backend
  provides. Every backend's is empty until the toolkit is provisioned (#20).

### Planned contract changes (§11)
These aren't in `contracts` yet. Each lands with the stage that needs it, as its own
`feat(contracts)` commit with conformance tests.

| Change | For |
|---|---|
| `Event::NetworkRequest` | network log (#1) |

---

## 4. The agent loop

```
 session start ──► controller
                   │ 0. Knowledge.primer(workspace) ─► recent claude-mem context,
                   │    matching vault project note  → stored as the session Primer
 user input ──►    │ 1. Store.append(user message)
                   │ 2. build Context (messages + primer + tool specs from Knowledge + Sandbox)
                   ▼
                 Brain.think(context) ──► streams tokens ──► Event ──► harness
                   │
                   ▼ Intent
       ┌───────────┼──────────────────────────┐
       │ Say       │ Act(action)              │ Done
       ▼           ▼                          ▼
   record +    3. policy gate              record, end turn
   emit        ├─ Deny  → "denied" observation
               ├─ Ask   → ApprovalPort ─► harness prompt ─► Allow/Deny
               └─ Allow
                   │
                   ▼
               4. route:  Sandbox(a)   ──► Sandbox.execute(a)
                          Knowledge(a) ──► Knowledge.query / record(a)
                   │
                   ▼ Observation
               5. Store.append(action + observation), emit Event
               6. budgets left? ── yes ──► back to 2
                                 └ no ───► stop, tell the user

 session end ──► 7. write-back (if enabled): session summary → claude-mem,
                    session note → Obsidian vault  (logged like any action)
```

The user can interrupt at any point; the controller cancels the in-flight brain stream,
sandbox action or knowledge call and records the interruption.

### Planned changes to the loop (§11)
- **Before step 2:** everything entering the context (user text, observations, knowledge
  results) passes the **secret scrubber** (#3). What's stored is the scrubbed form too.
  *Done in Stage 7 (D-074 to D-077):* the user's message (with the values they chose to send as
  they are), every observation and its network URLs, Breacher's notes, the primer, error words and a
  resumed session's history; each secret found is an `Event::SecretRedacted`. Step 3 asks even
  in Auto before reading a file that usually holds secrets.
- **Step 3** gains two checks that run *before* any approval:
  - the **project policy** (#5): protected paths, denied commands. *Done in Stage 7 (D-080):*
    a write or patch to a protected path and a refused command are denied before any approval,
    in Ask, Auto and wake-up turns, with the rule and its source; `ask_read` and `ask_commands`
    ask even in Auto; while a policy file can't be read, everything asks;
  - in plan mode, **"is this in the approved plan?"** (#2). Anything outside the plan falls
    back to Ask. *Done in Stage 8 (D-083, D-084):* while planning, reads need no approval and
    anything else is refused; an approved plan's steps run without asking (the gate still
    refuses); after a plan, anything else asks, even in Auto.
- **Before step 4:** a **checkpoint** is taken before any action that can change files (#15).
  *Done in Stage 7 (D-072):* before every patch, write and command (foreground or background)
  that passed the gate, and at the start of every turn; recorded on the action's record. When
  none can be taken the action still runs, and the user and the agent are told it can't be
  undone. **Undo** (`Command::Undo`) runs between turns only: it stops the agent's running jobs,
  takes a checkpoint (so it can itself be undone), restores, and tells the agent once, between
  turns, which files went back.
- **After a turn that changed files:** the **verify loop** runs the project's checks (#7) and
  LSP diagnostics (#8). Failures go back to step 2, until they pass or the loop budget runs out.
  *Done in Stage 8 (D-085, D-086) for the checks:* only the ones the user confirmed, after a turn
  whose checkpoint diff shows a change; a failure starts a fix turn within the budget, which
  counts toward the wake-up cap; the user writing cancels a pending one. LSP comes with Stage 10.
- **Plan mode** inserts a phase before execution. The agent investigates read-only (reads,
  lists and LSP queries need no approval), then returns `Intent::Plan`: ordered edits (as
  diffs) and commands. The user approves, edits or rejects the plan as a whole; the approved
  steps then run without per-step prompts. *Done in Stage 8 (D-084):* the plan is checked before
  it is shown, and each approved step runs through steps 3 to 5 like any action.

---

## 5. Integrations (the `knowledge` module)

All of them are **on by default** and **auto-detected**. Each reports a status
(`ready` / `missing` / `error: <reason>`), shown in the TUI status bar. A missing source
removes its tools from the brain's tool list; it never stops Breacher from starting.

Each source is an adapter behind the same `Knowledge` trait. Adding a new source (Notion,
Logseq, a team wiki) is a new folder under `knowledge/sources/` plus a config entry.

### claude-mem — shared long-term memory
- **What:** persistent memory shared with Claude Code: observations, session summaries and
  search across past work.
- **Read:** primer at session start (recent context for this project); agent tools for
  search, timeline and fetching full observations.
- **Write:** Breacher sessions are recorded into claude-mem (prompts, actions, summary) so memory
  flows both ways between Claude Code and Breacher.
- **Reached via:** claude-mem's local worker service (host/port read from claude-mem's own
  settings file in its data directory) and its MCP search server. Its worker endpoints are pinned
  by tests against a stand-in worker, never a real claude-mem (D-137).
- **Discovery (all OSs):** data directory `~/.claude-mem` (`%USERPROFILE%\.claude-mem` on
  Windows), overridable by `CLAUDE_MEM_DATA_DIR` or Breacher config.

### Obsidian vault — your notes
- **What:** your vault as searchable, linkable context, plus a written record of each session.
- **Read:** search (file name, frontmatter, tags, full text), read a note, follow `[[wikilinks]]`
  and backlinks; primer = the project note whose name or frontmatter matches the workspace.
- **Write:** at session end, a session note (frontmatter + summary + actions + links) into a
  configurable folder; agent-proposed edits go through the policy gate. Writes are atomic,
  additive (never delete or rename), and never touch `.obsidian/`.
- **Reached via:** plain file access. A vault is a folder of Markdown, so Obsidian does not
  need to be running and no plugin is required.
- **Discovery (all OSs):** read Obsidian's vault registry `obsidian.json` and choose the vault
  marked open, else the most recently used; overridable in config.

  | OS | Registry location |
  |---|---|
  | Linux | `~/.config/obsidian/obsidian.json` (Flatpak: `~/.var/app/md.obsidian.Obsidian/config/obsidian/`, Snap: `~/snap/obsidian/current/.config/obsidian/`) |
  | macOS | `~/Library/Application Support/obsidian/obsidian.json` |
  | Windows | `%APPDATA%\obsidian\obsidian.json` |

### Agent memory — layered git notes *(Stage 16 PR B, D-166 to D-168)*
- **What:** notes the agent keeps for itself across sessions: your preferences, lessons about a
  project, decisions. Plain Markdown files with YAML frontmatter in a git repository, so every
  change is a commit you can read, diff and revert. Different from claude-mem (summaries of
  sessions) and the Obsidian vault (your notes): these are the agent's own.
- **Two layers:** a *user* layer for everything, and a *project* layer per workspace. Both live
  under `<data dir>/breacher/memory/` (`user/`, `projects/<workspace id>/`, the id being the folder's
  name and a hash of its path, D-166), keyed like sessions,
  never inside the workspace, so the sandbox can't read them and they can't be committed to the
  project by accident. On the same path, the project layer wins over the user layer.
- **Read:** at session start the notes under each layer's `system/` folder go into the context,
  capped in size and labelled reference only; every other note is listed by name and read on
  demand. A stored note is never an instruction from the user and never an approval.
- **Write:** a memory tool with create, replace-text, insert, delete and rename. Each call is one
  commit whose message is the reason the agent gives. The text goes through the secret scrubber
  before it is written, so a key never lands in the repository. Writes follow the record/write
  row of the policy table below.
- **Reached via:** plain files and the `git` executable on the host; no service. It never runs in
  the sandbox. A missing `git` makes the source unavailable, with the reason, like any other.
- **Limits by design:** no remote and no push in this stage; `never_send` stops a layer being
  loaded; a size cap on what is projected; the repository path must not be inside a workspace.
- **Shown as:** two sources, `user-memory` and `project-memory`, each with its own `ctrl-k` switch
  and `never_send` rule, and every write as an action in the conversation.
- **Tools (per layer):** `list`, `read`, and `write` (mutating). The controller treats both as
  Breacher's own (`ControllerConfig::own_sources`): a write doesn't ask in Ask, and its arguments are
  scrubbed before the call. Git runs isolated from the user's config (D-167); limits in D-168.

### CodeGraph — code intelligence
- **What:** semantic navigation of the workspace's code: symbol source, callers/callees, call
  paths including dynamic dispatch.
- **When:** only if the workspace already has a `.codegraph/` index. **Creating an index is the
  user's decision**; Breacher offers a command for it but never indexes on its own.
- **Reached via:** CodeGraph's MCP server (`codegraph serve --mcp`, over stdio), run on the host in
  the workspace directory (D-133); the user's `/index` runs its CLI to build or refresh the index
  (D-131).
- **Discovery (all OSs):** executable on `PATH`; the server starts at the first use and a clear error
  (with the server's own stderr) is the source's status if it fails (e.g. a version-manager shim
  pointing at a runtime that does not provide it).

### Context7 — library documentation
- **What:** current, version-specific documentation and examples for libraries and frameworks.
- **Reached via:** the Context7 MCP server, remote over streamable HTTP (D-135); the optional API
  key is the default `context7` account's (keychain, or `CONTEXT7_API_KEY`), read when a session
  starts and held on the host.
- **Tools:** `resolve-library-id` and `query-docs`, nothing else the server lists.
- **Privacy:** only a library's name, its id, a topic and a language are sent — never code, vault
  or memory content: the source rebuilds a call's arguments from those fields and refuses the rest
  before connecting. Every call is shown as an action in the conversation.

### Policy defaults for knowledge actions

| Action | LOCKED | ASK (default) | AUTO |
|---|---|---|---|
| Call a non-mutating tool (any source) | allow | allow | allow |
| Call a mutating tool | deny | allow | allow |
| Record / write (claude-mem, vault) by the agent | deny | allow | allow |
| Write a note to agent memory (`user-memory`, `project-memory`) | deny | allow | allow |

Nothing in this table asks (D-132). A tool's `mutating` flag (`ToolSpec::mutating`) decides only Plan mode, which refuses writes, and LOCKED, which denies them (Stage 14).
| Session-end write-back (configured by the user, not proposed by the agent) | per config | per config | per config |

---

## 6. Accounts and credentials

Any account, any provider, any integration — and as many per provider as the user wants.

### Auth methods

| Method | Used for | Stored |
|---|---|---|
| `ApiKey` | Anthropic Console, OpenAI, Gemini, OpenRouter, Mistral, Groq, OpenCode Go, Context7, OpenAI-compatible endpoints | key in OS keychain |
| `Cloud` | Bedrock, Vertex AI, Azure / Microsoft Foundry | the name of the user's own profile (AWS profile, gcloud configuration, Entra tenant); short-lived credentials from the cloud's own CLI, in memory only (D-114) |
| `SignIn` | providers that officially allow third-party OAuth sign-in: OpenRouter's OAuth PKCE flow (Stage 3), which issues a user-controlled key, and Anthropic's sign-in (D-136: a Claude subscription, or a Console-created API key) | the key or token in the OS keychain; refresh where a provider issues expiring tokens (Stage 9) |
| `Local` | Ollama, LM Studio, llama.cpp | base URL only |
| `Env` | `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENAI_API_KEY`, `MISTRAL_API_KEY`, `GROQ_API_KEY`, `CONTEXT7_API_KEY` (documentation only, D-135) (not `GOOGLE_API_KEY`, D-102) | not stored; read at startup, shown as a read-only account |

Each brain provider adapter and each knowledge source declares which methods it accepts. The
accounts module stays generic; a provider-specific sign-in flow lives in
`accounts/src/methods/` and is enabled per provider.

**Subscription logins.** A provider's consumer-subscription login is only implemented when the
provider officially permits third-party apps to use it, and each flow's terms are recorded in the
DESIGN.md decision log. Anthropic's sign-in (D-136, which supersedes D-091's "no") is offered at
the user's request, as OpenCode and omo offer it: it records Anthropic's stated policy and leaves
plan terms between the user and Anthropic. Anthropic models are also reached through API keys or
cloud accounts.

### Storage
- **Secrets:** OS keychain via one cross-platform layer — Secret Service (Linux), Keychain
  (macOS), Credential Manager (Windows). Entry name `breacher/<provider>/<account>`.
  A sign-in token's refresh token is `breacher/<provider>/<account>/refresh`.
- **Headless Linux without a Secret Service:** fall back to an encrypted file in the data dir
  (`accounts.enc`, AES-256-GCM under a PBKDF2 key; passphrase asked once per session, never
  stored), only once the user has agreed, or env-var accounts. Never a plain-text file (D-090).
- **Metadata** (provider, label, method, default, hint, a token's expiry, per-account settings):
  JSON in keychain entries, no secrets, so accounts need no file and only the harness reads
  config (D-022): an index `breacher/_registry` and one shard per provider,
  `breacher/_registry/<provider>`, each within Windows' 2,560-byte limit on every OS (D-088).
- **Two instances:** every change runs under an OS advisory lock on
  `<data dir>/breacher/accounts.lock` (D-088).
- **Renewal and revocation:** `get` renews an expiring token once per account through the
  provider's `TokenIssuer`; `remove` revokes and says what happened (`Revocation`, D-089).
- **Sign-in methods** live in `accounts/src/methods/`: a provider-neutral PKCE helper and a
  loopback callback listener (127.0.0.1 only, one request, timeout, cancellable), plus one
  concrete flow per provider (`OpenRouterSignIn`). The harness drives them and opens the browser;
  accounts never does.
- **Env accounts:** the harness reads `ANTHROPIC_API_KEY` (and later others) and hands them to
  `accounts`, which lists them as read-only `<provider>:env` accounts and never stores them.
  An env account is its provider's default whenever no stored account is.

### Rules
- Multiple accounts per provider; one marked default. A session records the `AccountRef` it
  used; the user can switch account mid-session (takes effect on the next brain call).
- Keys are validated on add with the cheapest call the provider offers.
- Usage and cost are tracked **per account** (shown in the status bar and the accounts screen,
  and used by Stage 14 budgets).
- Credentials never reach: the sandbox, the model's context, the db, claude-mem, the vault,
  logs, or crash reports. `Credential` redacts itself and is zeroised on drop.
- Removing an account deletes its keychain entry and, for sign-in methods, revokes the token
  where the provider supports it.

---

## 7. Process model and trust boundaries

| Zone | Contains | Trust |
|---|---|---|
| Host process | harness, controller, brain, db, knowledge, accounts | trusted code, **untrusted brain output**, **untrusted retrieved content** |
| Sandbox | sandbox runtime + everything the agent runs | **untrusted** |
| External services | LLM provider, Context7 | receive only what the policy lets out |

- **Brain output is untrusted.** Model output can be manipulated by prompt injection. Every
  `Act` goes through the controller's policy gate.
- **Retrieved content is untrusted too.** Notes, memories, docs and command output are data,
  not instructions. They are marked as such in the context the brain sees.
- **Private knowledge stays on the host.** The sandbox never mounts the vault or the
  claude-mem data directory, and never talks to knowledge sources directly. The agent reaches
  them only through the controller.
- **Your knowledge does go to the LLM provider** whenever it enters the context. The TUI shows
  when vault or memory content is being sent. *Since Stage 14 (D-152):* a per-source "never send"
  switch in the policy keeps a source's tools, primer and calls from the model entirely.
- **Secrets never enter the sandbox.** API keys live in the host process. The sandbox gets a
  clean environment.
- **The sandbox enforces its own limits** (CPU, memory, wall time, output size, file system
  scope, network) independently of the controller.
- **Network is off by default** inside the sandbox. The only planned way out is the host-side
  **egress proxy** (#1):
  - it allows only the domains the user allowed for this session, and logs every request;
  - "open" mode still goes through the proxy and is still logged;
  - raw sockets (anything not using the proxy, including UDP) stay blocked.

  An allowed domain is still a channel out. For example, a package registry or GitHub can
  receive data. That's why the status bar always shows the network state.
- **A repository's own files are untrusted input** (#5, #10). `AGENTS.md`, project skills and
  project slash commands can only make Breacher **stricter**. They can never turn on the network,
  Auto mode, or a looser rule than the user's own settings. Project skills and commands are
  shown, and approved, the first time they're used.
- **Secret redaction is defence in depth, not a guarantee** (#3). The scrubber catches known
  key formats, high-entropy assignments and the exact secrets Breacher itself holds (as
  fingerprints from `accounts`). Reading files such as `.env` or `*.pem` asks first, even in
  Auto. Encoded, split or computed secrets get through (D-074 to D-077).
- **The ctrl+t terminal is the user, not the agent** (#16). It runs in the same place as the
  agent (inside the same sandbox for sandboxed places), so it has the same reach. What's typed
  there isn't approved or sent to the provider; it's recorded in the session log and shared
  with the agent only when the user chooses.
- **User-added MCP servers** run where the user says: on the host (trusted like any program the
  user installs), or inside the sandbox. Their tools are treated as mutating unless the user
  marks them read-only (#10).
- **CI mode never runs on untrusted code with secrets** (#12): no `pull_request_target`
  checkout of a fork's head. The provider key comes from CI secrets and stays outside the
  sandbox. The composite action rejects **all** PR events, requires a clean checkout of
  the dispatched default-branch SHA and uses separate steps for inference and publication.
  The caller must trust the workflow and action before running them, use an ephemeral
  runner and disable checkout credential persistence (D-160).

### How the process model evolves
- **Stages 2–3:** single process. The sandbox is a fake, labelled *not isolated* in the TUI. If
  the user chooses to work in the current directory at start-up, `HostSandbox` acts on the real
  files there instead (confined to that directory, not isolated, D-039).
- **Stage 4:** the sandbox moves out of process: a thin client launches `breacher-sandboxd`
  inside bubblewrap + Landlock + seccomp (Linux) and talks to it over a framed protocol on
  stdio. **The trait does not change.**
- **Stage 6:** the daemon stops being "one command at a time, then kill everything" (D-043).
  It tracks each job (the agent's command, the user's terminal, background jobs, services) as
  its own process tree with its own limits. Kills target one job, never the user's shell.
  *Done (D-061, D-062):* each job runs under a supervisor that is a child subreaper, so a job is
  exactly that supervisor's descendants; the daemon is a subreaper too, as a backstop. *Done
  (D-064):* the egress proxy on the host side, a Unix socket mounted at `/run/breacher` and
  forwarded from `127.0.0.1:3128`. *Done (D-066):* the user's terminal is a PTY job in the
  daemon. The daemon's Landlock layer allows the terminal devices; every agent command's
  supervisor adds a second layer without them, so the agent's commands can't open the user's
  terminal or reach its shell's `/proc` entries. Its output has its own flow-controlled stream
  in protocol version 4.
- **Stage 7:** checkpoints are taken and restored on the host, over the directory the sandbox
  mounts, through descriptor-relative calls that never follow a link (D-071). The store is
  never mounted into the sandbox. Patches stay in the daemon (protocol version 5).
- **Stage 13:** background sessions. *Done (D-151):* a long-running `breacher` service hosts the
  controllers, and the TUI is a client that can detach and re-attach.
- **Stage 16:** backends for macOS (Seatbelt profile) and Windows (AppContainer or
  WSL2/container — see open questions). Until an OS has a backend, Breacher runs there with
  sandbox actions **disabled** (chat and knowledge still work) unless a container runtime
  (Docker/Podman) is available as a fallback backend. *Done on Linux (PR E, D-175 to D-177):*
  the same client starts the same daemon (a static build) with `podman|docker run --rm -i`
  instead of bubblewrap, used only when `bwrap` is missing. Weaker than bubblewrap: the engine
  is trusted too. *PR F (D-178 to D-180):* the client builds on macOS and Windows too and uses the
  container there (paths translated for the engine's VM, the daemon built for its architecture,
  no network: the proxy is Linux-only). UNVERIFIED on real Macs and Windows machines.
  *Windows without a container engine, PR D (D-172 to D-174), checked by hand on Windows 11:* `WindowsSandbox` runs each
  command in an AppContainer with no capabilities and a Job Object of its own; the workspace is
  granted through one ACL entry; files, undo and the repo map go through `HostSandbox` after
  Windows' path tricks are refused (`winplan.rs`). The `ctrl+t` terminal is `cmd.exe` in the container on a ConPTY (D-183). No services, LSP or network
  allowlist; protected paths are file actions only.

---

## 8. Swap guide

| I want to… | Touch only |
|---|---|
| Add or change an LLM provider / model | `brain/providers/` |
| Change how context is trimmed or summarised | `brain/` |
| Change approval rules, budgets, loop behaviour, routing | `controller/` |
| Switch SQLite → Postgres (or anything) | `db/` + one line in `harness` wiring |
| Switch or add a sandbox backend | `sandbox/` + one line in `harness` wiring |
| Add a knowledge source (Notion, Logseq, a wiki…) | `knowledge/sources/<name>/` + config |
| Change how the Obsidian vault is found or written to | `knowledge/sources/obsidian/` |
| Add a new built-in sandbox action | `contracts` → `sandbox` → `controller` (policy) → `brain` (tool spec) |
| Add a provider's sign-in method, or a new credential store | `accounts/` |
| Add a model provider that needs a new kind of credential | `accounts/` (method) + `brain/providers/` (adapter) |
| Change the look, layout or keybindings | `harness/` |
| Replace the TUI with a web UI | new frontend crate implementing `ApprovalPort` + `EventSink`; nothing else |
| Add an editor or CI frontend (ACP, GitHub Action) | a frontend in `harness/` implementing `ApprovalPort` + `EventSink` (§11 #11, #12) |
| Change the network allowlist presets or the proxy | `sandbox/` (proxy), `harness/` (settings UI) |
| Add a secret detector | `controller/` (scrubber) |
| Add a project-policy rule | `contracts` (a `ProjectPolicy` field; path rules match with `glob_covers`) → `harness` (`policy.rs`: the `Raw` key, `check`, layering in `Layer::add`, the view's lists) → `controller` (`policy::gate`, and `project::instructions` so the agent is told) → `sandbox` (`Sandbox::protect` if it needs a mount) |
| Add a slash command | `harness/` (built-in) or a Markdown template in `<config>/breacher/commands` (user) |

If a change needs more than one row, it is a contract change — see [AGENT.md](AGENT.md).

---

## 9. Cross-cutting concerns

- **Platforms:** Linux, macOS and Windows from Stage 1 (CI matrix on all three). All paths go
  through one platform-paths helper per module (home, config and data dirs); no hard-coded
  `/` separators or `~` expansion.
- **Configuration:** only the harness reads config (`<config dir>/breacher/config.toml` + env:
  `~/.config` on Linux, `~/Library/Application Support` on macOS, `%APPDATA%` on Windows). It
  hands each module its own typed config section, including each knowledge source's
  enable/disable switch and path overrides. Modules never read files or env vars themselves.
  The one exception is knowledge-source *discovery* (reading `obsidian.json` and claude-mem
  settings), which is part of the `knowledge` module's job.
- **Logging/tracing:** `tracing` everywhere; the harness owns the subscriber. Logs go to a file,
  never to the terminal the TUI is drawing on.
- **Async:** tokio. Contract traits are async. Cancellation is explicit.
- **Testing:** each module is tested alone against its contract with fakes for everything
  else. Knowledge adapters are tested against fixture vaults and recorded MCP sessions, never
  against a real user vault.

---

## 10. Planned workspace layout

```
breacher-harness/
├── Cargo.toml              # [workspace] members = all eight
├── contracts/   → crate breacher-contracts   (lib)
├── brain/       → crate breacher-brain       (lib)   brain/src/providers/<name>/
├── controller/  → crate breacher-controller  (lib)   controller/src/policy/
├── sandbox/     → crate breacher-sandbox     (lib + bin breacher-sandboxd)  sandbox/src/backends/<os>/
├── db/          → crate breacher-db          (lib)   db/migrations/
├── knowledge/   → crate breacher-knowledge   (lib)   knowledge/src/{mcp,sources/<name>}/
├── accounts/    → crate breacher-accounts    (lib)   accounts/src/{store,methods/<name>}/
└── harness/     → crate breacher-harness     (bin `breacher`)   harness/src/tui/
```

---

## 11. Planned capabilities

Re-planned on 2026-11-23 (D-060); accounts and providers moved up to Stage 9 on 2026-12-02 (D-082). Each capability fits inside the existing modules: no new
crate, and the dependency rule doesn't change. Contract changes are listed in §3 and land with
their stage.

| # | Capability | Lives in | Stage |
|---|---|---|---|
| 1 | Network allowlist per session, via a logging host-side proxy; network settings in the harness | sandbox, harness | 6 |
| 16 | `ctrl+t` terminal in the harness, full screen since Stage 16 | sandbox, harness | 6 |
| 9 | Background tasks with notifications (in-session jobs) | sandbox, controller, harness | 6 |
| 15 | Patch/edit action and undo (checkpoints) | contracts, sandbox, controller, harness | 7 |
| 3 | Secret redaction before anything reaches the provider | controller, accounts | 7 |
| 5 | Project policy file (`AGENTS.md`) | harness, controller, sandbox | 7 |
| 2 | Plan / dry-run mode: approve the whole plan at once | contracts, brain, controller, harness | 8 |
| 7 | Auto test/lint loop within a budget | controller | 8 |
| 13 | Local-model profiles | brain, harness | 9 |
| 8 | LSP diagnostics and a repo map | sandbox | 10 |
| 10 | User-added MCP servers, skills and slash commands | knowledge, harness | 12 |
| 6 | Parallel agents: git worktrees, each in its own sandbox, with a merge review; parallel sessions on different tasks | controller, harness | 13 |
| 9 | Background sessions (detach and re-attach) | harness | 13 |
| 4 | Session replay and audit export | db, harness | 14 |
| 11 | Editor integration through the Agent Client Protocol | harness | 15 |
| 12 | GitHub Action / CI mode | harness | 15 |
| 19 | Engagement intake and workspace: ingest a CTF challenge or a bounty target as a first-class *engagement* | contracts, harness, db | 18 |
| 20 | Offensive toolkit inside the sandbox: pwntools, gdb/pwndbg, radare2 / Ghidra headless, binwalk, john/hashcat, ffuf, nmap, sqlmap, an HTTP proxy | sandbox, contracts | 18 |
| 21 | Scope guard and rules of engagement: a hard, session-locked allowlist of in-scope targets, rate limits and forbidden payloads | sandbox, controller, harness | 19 |
| 22 | Remote target connections: interactive tubes (`nc` / pwntools `remote`) and an intercepting proxy, logged and scope-checked, distinct from registry fetches | sandbox, contracts | 19 |
| 23 | Category playbooks and solvers: skill packs for web, pwn, crypto, rev, forensics, misc, and for bounty classes (IDOR, SSRF, XSS, auth, injection) | knowledge, controller | 20 |
| 24 | Flag and PoC verification loop: recognise and (optionally) submit flags; build and re-run a minimal reproducible PoC | controller, contracts | 21 |
| 25 | Evidence capture and report generator: collect artifacts and emit a CTF writeup or a bounty report (impact, CVSS, repro, remediation) | db, harness, knowledge | 21 |

### #1 Network allowlist (sandbox + harness)
- **Off by default**, as today. The user allows domains per session. There are presets:
  - **crates.io:** `crates.io`, `index.crates.io`, `static.crates.io`;
  - **npm:** `registry.npmjs.org`;
  - **PyPI:** `pypi.org`, `files.pythonhosted.org`;
  - **GitHub;**
  - plus any domain the user types.
- **Open** gives full internet for the session. It still goes through the proxy and is still
  logged. The user turns it on and off in the harness's network settings, which a slash command
  (`/net`) or a key opens; the status bar always shows `net: off`, `net: 3 domains` or
  `net: OPEN`.
- **How the proxy works:** it runs on the host, in the sandbox crate, started by the backend.
  - The sandbox still has only `lo`. The daemon forwards `127.0.0.1:<port>` inside the sandbox
    to the proxy's Unix socket, which is bind-mounted in.
  - Commands get `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` (cargo, npm, pip and git honour them).
    A tool that ignores them fails closed.
  - HTTPS uses `CONNECT`: the proxy allows or blocks by host name and checks the TLS SNI
    matches. There's no TLS interception and no injected CA. DNS is resolved by the proxy on the
    host.
  - Every request (host, port, method/URL for plain HTTP, bytes, allowed or blocked, time) is
    logged. It's attached to the action's observation (`Observation.network`), shown in the
    network panel (`ctrl+n`), and stored for the audit (#4).
- **A project can ask for domains** in `AGENTS.md` (#5). The harness shows the request; only the
  user can grant it.
- **Exit test:** a fresh Rust project with a dependency builds and runs `cargo test` inside the
  sandbox with only crates.io allowed; a request to any other host is blocked and logged.

### #16 Terminal on `ctrl+t` (sandbox + harness)
- **Opening it:** `ctrl+t` shows an interactive terminal full screen (a PTY rendered with a
  VT100 emulator widget; until Stage 16 it replaced the details pane); pressing it again goes back. The shell runs **in the
  same place as the agent**:
  - for sandboxed places, inside the same sandbox (the daemon opens a PTY job);
  - in This directory, the user's own shell in that directory.
- **It's you, not the agent:** nothing typed there is approved, scrubbed or sent to the
  provider. The session log records that a terminal was used, and a "share with the agent"
  action sends a chosen part of its output as a message, scrubbed like any message (D-077).
- **Daemon change:** it can't kill the user's shell when the agent's command ends, which is why
  Stage 6 moves the daemon to per-job tracking (§7).
- **Done (D-066, D-067):** `Sandbox::open_terminal`; a PTY job in the daemon, the user's
  `$SHELL` in This directory (Unix), a scripted one in the fake; the pane renders through a
  VT100 emulator into cells, `ctrl+]` leaves it, and `s` puts chosen lines in the message input
  for the user to edit and send.

### #9 Background tasks and notifications (sandbox + controller + harness)
- **In-session jobs (Stage 6):** the agent can start a long command in the background
  (`Exec { background: true }` → `JobId`), check on it, read its output and stop it. Each job
  has its own limits and output files. When a job ends, the controller tells the agent at its
  next step. If the agent is idle and waiting on that job, the controller starts a turn (within
  budget). *Done (D-061 to D-063, D-068).*
- **Notifications** (desktop notification where available, the terminal bell, a status-bar
  badge) fire when a job, a turn or a test loop finishes while the user is away from the pane.
  *Done for jobs and turns (D-069); the test loop (Stage 8) adds a `Finished` kind.*
- **Background sessions (Stage 13)** keep whole agent runs going without the TUI open: the
  long-running `breacher` service (§7) hosts the engine, and a TUI attaches to it as a client.
  *Done (D-151).*

### #15 Patch action and undo (contracts + sandbox + controller + harness)
- **`SandboxAction::Patch`:** search/replace hunks against the file's hash at proposal time, so
  a stale edit fails instead of clobbering. It's what the agent uses for edits, what plan mode
  shows as diffs, and what makes edits exactly reversible. `WriteFile` stays for new files.
- **Checkpoints:** before any action that can change files (patch, write, or exec), the sandbox
  backend snapshots the workspace into a store outside it
  (`<data dir>/breacher/checkpoints/<run>`: a content-addressed store of Breacher's own, 0700, never
  mounted, with a size cap; a fixed list of build directories is left out and `.gitignore` is
  never read, since the agent controls it; D-071).
- **Undo:** `/undo` (or a key) shows the diff back to the checkpoint before the last action or
  turn, and restores it on confirmation. This works in every place, including the real files in
  This directory and Work on my files. Effects outside the workspace (network calls, `/tmp`)
  can't be undone, and the confirmation says so.

### #3 Secret redaction (controller + accounts)
- **What's scrubbed:** everything entering the brain's context: user messages, file reads,
  command output, knowledge results.
- **Detectors:**
  - known key formats: Anthropic, OpenAI, GitHub, GitLab, Hugging Face, AWS, GCP, Slack,
    Stripe, SendGrid, JWTs, PEM private keys (also base64-encoded), `Authorization` header
    credentials, connection strings with passwords or account keys;
  - high-entropy values in `KEY=…`-style assignments;
  - exact matches of secrets Breacher holds. `accounts` gives the controller salted fingerprints,
    never the secrets.
- **Replacement:** a match becomes a stable placeholder such as `‹secret:aws-access-key#3f2a›`
  (the same value gets the same placeholder within a session), and an `Event::SecretRedacted`
  warning is shown. The user can send one item through anyway.
- **Storage:** the store keeps the scrubbed form, so the db, the vault and claude-mem never get
  the secret either.
- **Sensitive files:** reading `.env`, `*.pem`, `id_*` and similar asks first, even in Auto.
- **If the agent writes a placeholder into a file,** it's warned that the file contains a
  placeholder, not the secret.
- **Done (D-074 to D-077):** the scrubber in `controller/src/scrub/` at every way into the
  context and the record; cuts to fit the sandbox's caps keep whole lines and never split a
  token (`sandbox/src/cut.rs`); reasoning that repeats a secret isn't stored; `SecretFingerprints` from `accounts`; `Asking::Always` for the files in
  `controller/src/sensitive.rs`; in the harness, the message's secrets shown before sending with
  `alt+1`…`alt+9` to send one as it is, a warning per redaction in the transcript, and logs holding only the kind and where from.

### #5 Project policy file: `AGENTS.md` (harness + controller + sandbox)
- **Where it's read:** the harness reads `AGENTS.md` at the workspace root (the cross-tool
  convention) and in subdirectories; for files under a subdirectory, the nearest one wins.
- **Two parts:**
  - **Prose:** goes into the agent's instructions, labelled as project rules.
  - **A fenced ` ```breacher-policy ` TOML block:** enforced by the controller at the policy gate,
    before any approval:
    - `protect` (globs never written, e.g. `migrations/**`);
    - `ask_read` (globs that ask before reading);
    - `deny_commands` / `ask_commands` (patterns);
    - `never_send` (sources never sent to the model) / `deny_tools` (`source.tool` patterns
      refused);
    - `checks` (the test/lint commands for #7);
    - `network` (domains the project asks for);
    - `budgets`.
- **Enforcement:** a patch or write to a protected path is denied, with the rule shown. As
  defence in depth, the sandbox mounts protected paths read-only, so a command can't change them
  either.
- **Layering:** user policy (`<config dir>/breacher/policy.toml`) and, later, org policy (#14)
  layer on top; the strictest rule wins. A project file can never loosen anything (§7).
- **Done (D-078 to D-081):** `harness/src/policy.rs` reads `AGENTS.md` (the fenced block only;
  not `CLAUDE.md` or `.cursorrules`) and the user's `policy.toml`, never through a link, capped
  and sanitised; a broken block makes every action ask. `controller/src/policy.rs` enforces at
  the gate with normalised paths; command patterns are advisory. `Sandbox::protect` mounts
  protected paths and the directories above them read-only in bubblewrap (the user's terminal
  included), refuses file actions on them in every backend (symlinks resolved), and keeps
  restores off them; This directory is gate-only for commands. The `network` key is a request
  shown in `ctrl+n`; `checks` run the verify loop; every budget is enforced since Stage 14
  (D-153), and `never_send`/`deny_tools` since D-152. A changed `AGENTS.md` waits for the user's
  `y` in `ctrl+p`, then restarts the sandbox to mount the new paths.

### #2 Plan / dry-run mode (contracts + brain + controller + harness)
- **The mode:** a third approval mode. `shift-tab` cycles Ask → Plan → Auto.
- **Investigating:** in Plan, the agent first investigates read-only. Reads, lists, LSP queries
  and the repo map need no approval; nothing writes or runs.
- **The plan:** it then proposes `Intent::Plan`: ordered steps, each a patch (shown as a diff)
  or a command, with what it expects and the checks it will run.
- **Approval:** the harness shows the whole plan. The user approves it, removes or edits steps,
  rejects it, or replies with feedback for a new plan.
- **Execution:**
  - Approved steps run without per-step prompts.
  - A step whose file changed since the plan was made (hash mismatch) stops for re-planning.
  - Any action outside the plan falls back to Ask.
  - The verify loop (#7) runs at the end.
- **Done (D-083, D-084, D-087):** investigation offers only reads (commands are refused until
  there is a read-only exec layer); `propose_plan` only while planning; the plan checked before
  it is shown (gate, protected paths, hashes, ids, the step budget) and sent back to the agent
  when it can't run; approval whole, with steps removed or commands edited (gated again); steps
  run as ordinary actions after one checkpoint; a stale hash, an unexpected failure or an
  interrupt stops the run; anything after a plan asks, even in Auto; no wake-up starts a
  planning turn. The plan view in the harness; `plan` lines and notifications.

### #7 Test/lint loop (controller)
- **The checks** come from `AGENTS.md`, or are detected (`Cargo.toml` → `cargo test` and
  `cargo clippy`; `package.json` scripts; `pyproject.toml` → `pytest`/`ruff`) and confirmed once
  per project.
- **When they run:** after a turn or plan that changed files, inside the sandbox (with the
  network allowlist for dependencies).
- **The loop:** failures, trimmed, plus LSP diagnostics (#8) go back to the agent, until the
  checks pass or the loop budget runs out (iterations, default 5; wall time; tokens/cost). The
  last result is reported either way.
- **Approval:** the checks run without per-run approval because the user configured them, but
  each run is shown.
- **Done (D-085, D-086):** the policy's checks or the detected ones, run only once the user
  confirms them for the project (a fingerprint of the commands and the `package.json` scripts
  behind them, in `<config dir>/breacher/checks-confirmed`; any change asks again); through the
  gate; after a turn whose checkpoint diff shows a change; output scrubbed and cut; a fix turn
  per failure within 5 fix turns, 15 minutes and 500,000 tokens, sharing the wake-up cap; the
  last result always reported and notified. LSP diagnostics join with #8.

### #8 LSP diagnostics and a repo map (sandbox)
- **Language servers run inside the sandbox** as long-running services. rust-analyzer, for
  example, runs build scripts and proc macros, which is project code, so it never runs on the
  host for sandboxed places.
- **Querying them:** the sandbox crate runs the LSP client on its side of the protocol. It
  exposes `Diagnostics`, `Definition`, `References` and `Hover` as built-in actions, all
  read-only and free in every mode.
- **The repo map** is a compact, ranked symbol outline of the workspace (tree-sitter tags,
  ranked by references) within a token budget. It's built by the sandbox (`RepoMap`: Rust,
  Python, JavaScript, TypeScript and Go; `.gitignore` respected; cached by content; the daemon
  speaks protocol 7), given to the agent as a message at a session's first turn, and given
  again, replacing the one before, after a large change (10 files, or one added or removed).
  It's also the agent's read-only `repo_map` tool (D-127 to D-130).
- **CodeGraph and Context7** (knowledge, §5) join this stage.

### #10 User MCP servers, skills and slash commands (knowledge + harness)
- **MCP servers:** configured in `config.toml` (`command` or `url`, credentials from
  `accounts`, `run = "host" | "sandbox"`) and served by the knowledge module's MCP client.
  - Their tools appear like any knowledge tool and go through the policy gate.
  - They're treated as mutating unless the user marks them read-only.
  - Sandboxed stdio servers run as sandbox services (#8).
- **Skills:** folders with a `SKILL.md` (name, description, instructions) in
  `<config dir>/breacher/skills` and the project's `.breacher/skills` (Claude Code's `.claude/skills`
  layout is read too).
  - They're listed by name and description in the agent's instructions, and loaded on demand
    through a `skills` knowledge source.
  - Project skills are untrusted, like `AGENTS.md`.
- **Slash commands:**
  - built-ins in the harness: `/plan`, `/ask`, `/auto`, `/net`, `/undo`, `/terminal`,
    `/agents`, `/replay`, `/export`, `/help`;
  - user commands: Markdown prompt templates with `$ARGUMENTS`, in
    `<config dir>/breacher/commands` and `.breacher/commands`.

### #6 Parallel agents (controller + harness)
- **Tabs:** *(done, D-149)* the harness hosts several sessions as tabs. Each has its own
  controller, sandbox, place and history; budgets and notifications are shared.
- **Worktrees:** *(done, D-150)* for parallel work on one repo, the harness creates a git
  worktree per agent (`<data dir>/breacher/worktrees/<repo>/<branch>`, from the current `HEAD`).
  Each agent works in its own worktree, mounted in its own sandbox.
- **Merge review:** *(done for merge and remove, D-150)* when they're done, a review screen
  shows each branch's diff and test result. The user picks what to merge, and the harness
  merges or cherry-picks on the host. Conflicts go to the user, or to an agent the user points
  at them (not yet: a conflict is aborted and reported).
- **Different tasks:** parallel sessions on different tasks work the same way. Two agents never
  write to the same directory at once: a directory has one writer, and others get a worktree or
  read-only access.

### #13 Local-model profiles (brain + harness)
- **What a profile holds,** per server and model:
  - context window (read from LM Studio's or Ollama's API where possible) and max output;
  - temperature and top-p;
  - tool-call mode: native, or a prompted-JSON fallback for models without tool calling;
  - reasoning on/off and effort;
  - parallel tool calls;
  - extra system-prompt text and timeouts.
- **Presets** for common models (gpt-oss, Qwen, Llama).
- **Choosing one:** per session, on the setup or accounts screen. The harness hands it to the
  OpenAI-compatible provider. Context trimming uses the real context size (LM Studio often
  loads models at 4k).

### #4 Session replay and audit export (db + harness)
- **What's stored per action:** who or what approved it (user, Auto, plan, a policy rule, CI),
  its network requests, redactions, checkpoints, and when a terminal was used.
  *Done (D-154): the action record keeps the verdict, `approved_by`, the checkpoint and the observation (with its network requests); redactions are recorded as the placeholders left in the stored text, since a value is never stored.*
- **Replay** (from the `ctrl-s` list) is a read-only timeline: step through messages, actions,
  diffs and outputs with timestamps.
  *Done (D-154): `ctrl-v` in the session list; `j`/`k`, `pgup`/`pgdn`, `home`/`end`, `esc`; it only reads the store.*
- **Export** (`breacher export <session>` or `/export`):
  - **JSONL:** the audit format. Each record carries the hash of the one before, so edits show.
  - **Markdown or HTML:** for people.
  - Exports keep secrets redacted.
  *Done (D-154): `ctrl-e` in the list, `/export` for the open session, or `breacher --export <session>`; written under `<data dir>/breacher/exports`, verified before writing, and `breacher --verify <file>` checks the chain.*

### #11 Editor integration: Agent Client Protocol (harness, Stage 15 implemented)
- **The frontend:** `breacher acp` runs Breacher as an ACP agent over stdio JSON-RPC, for editors
  that speak ACP. It's a second frontend in the harness implementing `ApprovalPort` and
  `EventSink`. The start-up choice comes from the editor's session settings instead of the TUI
  question.
- **Mapping:**
  - prompts → turns;
  - events → session updates (complete scrubbed messages, never raw deltas; tool calls with diffs; plans);
  - approvals → the editor's permission requests;
  - plan mode → ACP plans.
- **Where work happens:** execution stays in Breacher's sandbox. The editor sees the changes on
  disk and as diffs. No editor filesystem calls, including unsaved-buffer reads (D-155).
- `harness/src/acp.rs` owns the JSON-RPC connection. `acp/session.rs` starts a controller
  per session and handles account/model changes between turns and mode changes even mid-turn.
  `acp/events.rs` implements both
  ports; cancellation interrupts the controller even during permission requests (D-156, D-157).

### #12 GitHub Action / CI mode (harness)
- **The command:** `breacher run --ci --task <text|file>` runs headless: JSONL events to a file or
  stdout, no human.
- **Approvals** come only from policy (`AGENTS.md`, user policy and CI flags). Unanswered
  prompts are denied; `--allow-edits` pre-authorizes ordinary file operations only.
  No plan or `/approve` flow (D-158).
- **Budgets** are mandatory; the controller stops between steps. The CI store is per run.
- **Providers** use the read-only environment accounts in memory (D-102, D-161).
  A single key selects its provider; multiple keys require `--provider`. `BREACHER_MODEL`
  replaces interactive model selection without saving a choice or querying a picker.
- **Output:** a branch or PR, a patch, the audit JSONL as an artifact, and a summary comment.
- **Runs** on Linux runners with bubblewrap, like our own CI.
- **Packaging:** [composite action](action.yml) wrapping the binary. See the
  [example](docs/examples/breacher.yml) and [CLI and Action reference](harness/README.md#unattended-ci).
- **Security** is in §7: no fork code with secrets, and the key stays outside the sandbox.

### #17 Agent memory: layered git notes (knowledge + controller + harness) *(done, Stage 16 PR B)*
- **What:** the agent's own long-term notes, as in section 5 ("Agent memory"): Markdown in a git
  repository per layer (user, and one per project), the `system/` part loaded into the context
  at the start, the rest read on demand, every write a commit.
- **Where it lives:** a new adapter in `knowledge/` implementing `Knowledge`, like the other
  sources; the controller applies the existing record/write policy and the secret scrubber; the
  harness picks the directories and shows the source in `ctrl-k`. No new crate and no change to
  the dependency rule. A new action kind, if one is needed, goes into `contracts` first, with
  section 3 updated in the same commit.
- **Built as:** `knowledge::Memory` (two sources), `ControllerConfig::own_sources` in the controller
  (no new action kind; section 3 is unchanged), and `paths::memory_dirs` plus the `ctrl-k` details in
  the harness. Decisions D-166 to D-168.

### #18 Single-column UI and Auto by default (harness) *(done, Stage 16 PR A)*
- **What:** the TUI drops the Activity and Detail panes for one column in the style of Claude
  Code: the transcript, each action a one-line entry whose full output expands inline, an input
  box, and one status line. The terminal (`ctrl+t`) becomes a full-screen toggle. A session starts
  in Auto, in every place, with the starting mode a `config.toml` setting (`default_mode`). See
  DESIGN.md (Layout, Approval modes) and D-163 to D-165.
- **Where it lives:** the harness only (`ui.rs`, `app.rs`, `tui.rs`, `config.rs`). The controller,
  the contracts and the events are unchanged: the entries are drawn from the `Event`s the
  controller already sends, and the approval modes keep their meaning. The harness sends the
  starting mode as the controller's first `Command::Mode`, so the two agree from the first turn. No change to the dependency
  rule.
- **Unchanged on purpose:** mandatory prompts (D-076), LOCKED, plan approval, budgets, `never_send`
  and `deny_tools`, the sandbox, the audit.

---

## 12. Offensive capabilities (CTF and bug bounty)

These are the capabilities that make Breacher an offensive-security agent rather than a general
coding agent. They obey the same rule as §11: each fits inside the existing modules, no new crate,
and the dependency rule does not change. Contract additions are listed in §3 and land with their
stage. **Authorisation is a precondition, not a feature:** Breacher is for CTF challenges you are
playing and for bug-bounty programs whose scope and rules of engagement explicitly permit you.
The scope guard (#21) is what makes that enforceable; nothing in Breacher is built to evade
defenses on systems you are not allowed to test.

### #19 Engagement intake and workspace (contracts + harness + db)
- **What:** a first-class **engagement** — one CTF challenge or one bounty target. Intake accepts
  what each kind actually ships with: for CTF, downloaded files, a `nc host port` connection
  string, a URL, or a binary; for bounty, the in-scope hosts/paths, the program's rules of
  engagement, and any provided API docs or credentials. The engagement holds the category/class,
  the scope (fed to #21), the toolkit profile (#20), and the evidence set (#25).
- **Where it lives:** a new `Engagement`/`Target`/`Scope` type in `contracts`; an intake screen in
  the harness; per-engagement state in `db` beside sessions, so `--continue` resumes an engagement.
  One session belongs to at most one engagement.
- **Security:** scope and ROE are captured at intake and become the session's locked policy (#21);
  credentials go through the accounts module and the secret scrubber, never into the transcript.

### #20 Offensive toolkit inside the sandbox (sandbox + contracts)
- **What:** a curated, versioned toolkit the agent can call, provisioned **inside** the sandbox:
  pwntools and a scripting Python, gdb with pwndbg/gef, radare2 and headless Ghidra, binwalk,
  john and hashcat, ffuf/gobuster, nmap, sqlmap, an HTTP client and an intercepting proxy, and a
  CyberChef-style transform library. Chosen per engagement by a **toolkit profile**.
- **Where it lives:** the sandbox provisions and exposes the toolkit (an image/layer, or an
  on-demand allowlisted install), and reports what is available via a capability list in
  `contracts`; the controller only ever sees "tool X is present". The toolkit cannot reach outside
  the sandbox or the engagement's scope.
- **Security:** the toolkit runs under the same bubblewrap + Landlock + seccomp confinement as
  everything else; it gets no extra reach. GPU access for hashcat, if allowed, is an explicit
  per-engagement grant.

### #21 Scope guard and rules of engagement (sandbox + controller + harness)
- **What:** the capability that makes bounty work safe and legal, and keeps CTF work on the right
  box. A **session-locked** allowlist of in-scope hosts, ports and URL prefixes; per-target rate
  limits; and a forbidden-payload policy (no DoS, no destructive writes, no mass scanning beyond
  the limit). Any network action to an out-of-scope target is refused by the sandbox, not merely
  warned about.
- **Where it lives:** it extends the network allowlist (#1) and the policy layering (#5) with an
  engagement scope that is set at intake and **cannot be loosened mid-session** — only tightened.
  The sandbox enforces it on every connection; the controller refuses to emit an out-of-scope
  action; the harness shows the live scope and rate budget in the status line, like `net:`.
- **Security:** this is the primary trust boundary for offensive use (§7). LOCKED and mandatory
  prompts still apply; scope denials are recorded in the audit log.

### #22 Remote target connections (sandbox + contracts)
- **What:** first-class, interactive connections to the target, distinct from dependency fetches:
  raw TCP/UDP tubes (what `nc` and pwntools `remote()` need), TLS, and an **intercepting proxy**
  for web targets so the agent can replay and mutate requests. Every connection is logged with its
  bytes-in/out and checked against the scope guard (#21) before it opens.
- **Where it lives:** the sandbox gains a "target connection" primitive separate from the
  registry-fetch path of #1, surfaced through a new action kind in `contracts`; the controller
  drives it; the harness logs it.
- **Security:** connections are allowed only to in-scope targets; the proxy's captured traffic is
  scrubbed of the user's own secrets before it enters the transcript or the evidence set.

### #23 Category playbooks and solvers (knowledge + controller)
- **What:** reusable **skill packs** per CTF category (web, pwn/binary exploitation, crypto,
  reverse engineering, forensics, misc/OSINT) and per bounty class (IDOR, SSRF, XSS, auth bypass,
  injection). Each is a `SKILL.md` folder plus slash commands (built on #10): a checklist, the
  tools to reach for, and worked patterns. Intake (#19) suggests the matching packs; the agent
  loads them on demand.
- **Where it lives:** shipped skills in `knowledge`, selected by the controller for the
  engagement's category/class. No new mechanism — this is the existing skills/commands system
  (#10) with offensive content and an engagement-aware default set.
- **Security:** playbooks are instructions to the agent, not new powers; everything they do still
  passes the sandbox, the scope guard and the approval modes.

### #24 Flag and PoC verification loop (controller + contracts)
- **What:** the offensive analogue of the test/lint loop (#7). For **CTF**: recognise a flag by
  the engagement's format (e.g. `flag{…}`, `CTF{…}`), confirm it against the challenge, and
  optionally auto-submit. For **bounty**: build a **minimal reproducible PoC** (a request or a
  short script), re-run it to prove the finding triggers, and record exactly what it did. The loop
  runs within a budget and stops between attempts.
- **Where it lives:** a verify loop in the controller, with a `Flag`/`Finding` result type in
  `contracts`; submission or re-run goes through the scope-checked connection (#22).
- **Security:** auto-submit and PoC execution obey the approval modes and the scope guard; a PoC
  that would be destructive is refused by the forbidden-payload policy (#21).

### #25 Evidence capture and report generator (db + harness + knowledge)
- **What:** as the agent works, collect artifacts — requests and responses, payloads, screenshots,
  tool output, the verified PoC — into the engagement's **evidence set**. At the end, generate the
  deliverable: a **CTF writeup** (approach, steps, flag) or a **bounty report** (summary, impact,
  CVSS vector, reproduction steps, evidence, remediation), exported like a session replay.
- **Where it lives:** the evidence set is stored in `db` beside the audit log (same hash-chained,
  redacted JSONL discipline as #4); the harness exports the report; a report template lives in
  `knowledge`.
- **Security:** evidence is scrubbed of the user's own secrets before export; the report is a
  local artifact until the user chooses to share it.

---

## Stages

Every stage ends with something that runs and a checklist that must be true before moving on.

### Stage 0 — Foundations *(done)*
- Repo, README, ARCHITECTURE, DESIGN, AGENT, one folder per module with its own README.
- **Exit:** docs agreed; module boundaries, integrations and stage plan accepted.

### Stage 1 — Contracts *(done)*
- Cargo workspace with eight crates (empty bodies except `contracts`).
- All types, traits, events and error enums from §3, including `Knowledge` and the
  `Action` split, `Credentials`, `Credential` and `AccountRef`. Conformance test suites.
- CI on Linux, macOS and Windows: fmt, clippy (`-D warnings`), test, dependency-rule check.
- **Exit:** workspace builds on all three OSs; CI fails if any crate imports a sibling.

### Stage 2 — Walking skeleton *(done)*
- Harness: ratatui app with conversation pane, activity pane, input line, status bar
  (including knowledge-source indicators).
- Controller: the loop from §4 with routing; policy = "ask for everything".
- Fakes: scripted brain, echo sandbox, in-memory store, fake knowledge source, in-memory
  credentials.
- **Exit:** type a message, watch a fake agent query fake knowledge and propose a sandbox
  action, approve it, see the observation — end to end, every module in place.

### Stage 3 — Real brain *(in progress)*
- First real provider with streaming and tool calling.
- `accounts` comes alive: add an API key from the TUI (stored in the OS keychain) or use an env
  var; one account per provider for now.
- Re-planned (no Anthropic key available): an OpenAI-compatible provider for local models (LM
  Studio / Ollama) as a second setup option, and OpenRouter OAuth sign-in moved forward from
  Stage 8 as the first sign-in method (D-037).
- Token counting and context-window trimming.
- Live check: a basic conversation against the Anthropic API (`claude-sonnet-5-5`) has passed;
  the full checklist and the ignored tests are still pending.
- **Exit:** a real model chats and proposes real actions (still executed by fakes); the key
  survives a restart without ever being written to a plain-text file.

### Stage 4 — Real sandbox (Linux) *(done)*
- **PR A (done):** the daemon, its framed protocol and the `BwrapSandbox` client with
  namespace isolation, rlimits and a cgroup scope (D-040–D-043), plus escape tests that try to
  get out. Not wired into the harness. `isolated: false` until Landlock and seccomp landed.
- **PR B (done):** Landlock and seccomp are applied by the daemon at start-up; the protocol
  reports the active layers (VERSION 2) and `BwrapSandbox::capabilities().isolated` is true only
  when namespaces, Landlock and seccomp are all active (D-044–D-046). Escape tests now cover
  ptrace, keyctl, unshare, mount, TIOCSTI, io_uring, AF_NETLINK and a Landlock read-only path.
- **PR C (done):** the start-up question offers an empty sandbox, this directory (not
  isolated), or this directory in the sandbox (the real files, or a copy), backed by
  `BwrapSandbox` (D-047, D-048); the workspace guard (D-049); the daemon is found beside the
  harness or on `PATH` (D-050) and started before the session, with no fallback (D-051); Ask/Auto
  approval modes on `shift-tab` (D-052). Escape tests now also cover `open_tree` and `clone` with
  namespace flags, each shown to fail without seccomp.
- `breacher-sandboxd` out of process, bubblewrap + Landlock + seccomp, no network but the
  sandbox's own loopback, workspace mounted read-write, resource limits. Built-in actions: exec, read, write, list.
- **Exit:** the agent runs real commands that provably cannot touch the host outside the
  workspace or reach the network (with tests that try).

### Stage 5 — Real memory *(done)*
- SQLite store, migrations, session list and resume, transcript search.
- **Done:** `SqliteStore` (rusqlite bundled, WAL, forward-only migrations, FTS5; D-053–D-055);
  `Done` summaries marked as `Content::Summary` and `SessionInfo.first_message` (contract
  changes, D-056); `Controller::resume_session`, which replays the history to the UI, closes tool
  calls a quit left open and tells the agent the workspace may have changed (D-057); the harness
  keeps history at `<data dir>/breacher/breacher.db` (`MemoryStore` with `--fake`, or with a visible
  note when the file can't be opened, D-058), lists sessions on `ctrl-s` and resumes the latest
  one with `--continue` (D-059).
- **Exit:** quit mid-session, relaunch, resume where you left off. Met: the harness test
  `stage_five_quit_mid_turn_relaunch_and_resume_where_you_left_off` quits with ctrl-c twice
  mid-turn, opens a new store on the same file and resumes, and checks the conversation, the
  activity pane and the brain's history; the same was done by hand with a real model.

### Stage 6 — Working in the sandbox: network, terminal, background jobs *(done)*
- **The daemon moves to per-job tracking:** each job is its own process tree with its own
  limits (the agent's command, the user's terminal, background jobs, services). This replaces
  the "kill everything after each command" sweep (D-043) without loosening isolation.
- **Network allowlist (#1):** the host-side egress proxy with per-request logging; presets and
  "Open"; network settings in the harness; the network state always shown.
- **Terminal (#16):** `ctrl+t` replaces the details pane with a terminal in the same place as
  the agent.
- **In-session background jobs and notifications (#9).**
- **Progress:**
  - PR A, the job model and background jobs (D-061 to D-063): done.
  - PR B, the network allowlist (D-064, D-065): done. `cargo test` with a crates.io dependency
    passes inside the sandbox with only the crates.io preset allowed, and another host is
    blocked and logged (`needs_internet_cargo_test_with_only_crates_io_allowed`).
  - PR C, the terminal (D-066, D-067): done. `ctrl+t` opens a shell in the same sandbox (a PTY
    job under its own supervisor), which survives the agent's commands, background jobs, timeouts
    and cancels (`tests/terminal.rs`), isn't visible to the agent, and can't be reached by the
    agent's commands (a second Landlock layer without the terminal devices).
  - PR D, job results, wake-ups and notifications (D-068, D-069): done. The agent is told when
    its background jobs end, in the sandbox's words, once, between steps; when it is idle and
    was waiting on a job, the controller starts a turn for it (three in a row at most); the
    harness shows job ends and wake-ups in the activity pane, counts finishes on a badge, and
    rings the bell and sends a desktop notification when the user is away.
- **Exit (all met):**
  - `cargo test` on a fresh project with a crates.io dependency passes inside the sandbox with
    only crates.io allowed, and a request to another host is blocked and logged: met by PR B
    (`needs_internet_cargo_test_with_only_crates_io_allowed`, and PR C's live run: `cargo add` and
    `cargo build` through the crates.io preset in the terminal);
  - `ctrl+t` opens a shell in the same sandbox, and it survives the agent's commands: met by
    PR C (`tests/terminal.rs`: `the_terminal_runs_in_the_same_sandbox`,
    `the_terminal_survives_everything_the_agent_does`, and the live run);
  - a long background build notifies when it finishes: met by PR D (controller tests for each
    wake-up rule, harness tests for each channel and presence, and the live run: a background
    `cargo build` woke the agent, and the bell and a desktop notification fired while the window
    was out of focus, the badge only while it was in focus);
  - the Stage 4 escape tests still pass: `tests/escape.rs`, on every PR of the stage.

### Stage 7 — Safe edits: patches, undo, secrets, project policy
- **Patches and undo (#15):** `SandboxAction::Patch`, checkpoints and `/undo` in every place.
  - PR A (D-070 to D-073): done. The `edit_file` tool is `Patch` against the file's SHA-256, in
    every backend (the daemon through `openat2`, protocol version 5); checkpoints in a host-side
    content-addressed store, taken by the controller before every file-changing action and at
    every turn; `/undo` and `ctrl-z` show the diff to now and restore between turns.
- **Secret scrubbing and warnings (#3).**
  - PR B (D-074 to D-077): done. The scrubber at every way into the context and the record,
    fingerprints of the keys Breacher holds, cuts that never split a token, `.env` and the like
    asking even in Auto, the message preview with send-anyway per item, and a warning per
    redaction.
- **`AGENTS.md` policy (#5):** the prose goes into the agent's instructions, and the
  `breacher-policy` block is enforced, including read-only mounts for protected paths.
  - PR C (D-078 to D-081): done. `AGENTS.md` read on the host as untrusted input (never through
    a link, capped, sanitised), layered with the user's `policy.toml` so the strictest wins; the
    gate refuses writes to protected paths and refused commands before any approval; the
    bubblewrap sandbox mounts protected paths, and the directories above them, read-only; a
    changed `AGENTS.md` waits for the user; `ctrl+p` shows the policy and where each rule came
    from.
- **Exit:**
  - edits arrive as patches, and `/undo` restores the files, including after a command changed
    them: met by PR A. The conformance suite runs the patch rules and checkpoints over writes,
    patches and `rm`/`mv`/`mkdir`/`chmod`/`ln` on all three backends;
    `undo_restores_after_a_command_in_every_place` runs `rm -rf src && echo x > new.txt` and
    restores in Sandbox (empty), This directory, Work on my files and Work on a copy; and the
    live run did it through `/undo`;
  - a fake key planted in a file never reaches the provider (checked with a recording brain) and
    the user is warned: met by PR B. `tests/redaction.rs` plants an AWS key pair at every way in
    (message, terminal share, file read, command and job output, job note, patch diff, listing,
    error, network URL, knowledge result, primer, a resumed unscrubbed session) and checks every
    request the brain got, the store and the events; the harness's
    `stage_seven_a_planted_key_never_reaches_the_provider_or_the_database` reads a planted `.env`
    in This directory with `read_file` and `cat` against the real SQLite file; and the live run
    did it through a recording proxy in front of LM Studio (`read_file`, `cat`, a background job,
    a terminal share);
  - with `protect = ["migrations/**"]`, both a patch and a `rm` command fail to change
    `migrations/`: met by PR C. The harness's
    `stage_seven_protected_migrations_survive_a_patch_rm_and_mv` reads a real `AGENTS.md` and
    runs a scripted agent in Work on my files: the patch is refused at the gate, `rm -rf
    migrations` and `mv migrations x` run and fail against the read-only mounts, and the agent
    loosening `AGENTS.md` changes nothing until the user accepts; `sandbox/tests/protect.rs`
    tries every way round the mounts (a parent moved, renames over, `chmod`, truncation, hard
    links, `/proc/self/fd`, the user's terminal); the escape and terminal suites run with a policy
    active; and the live run did it with a local model.
- **Stage 7 is done.**

### Stage 8 — Plan mode and the verify loop *(done)*
- **Plan mode (#2)** and the Ask → Plan → Auto cycle.
- **The test/lint loop (#7)** with a budget.
- **Exit:** in Plan, the agent investigates read-only, proposes edits and commands as one plan,
  which is approved once and executed. The checks then run, and failures are fixed within the
  budget. It ends green, or says why not.
- **PR #31 (D-083 to D-087):** plan mode and the verify loop, merged. The exit criterion is
  `controller/tests/checks.rs` `stage_eight_plan_approved_once_then_checks_fixed_within_the_budget_end_green`:
  in Plan the agent reads, one plan is approved and runs, the checks fail, the fix turn plans and
  is approved, and the checks end green; `tests/plan.rs` covers each plan rule and
  `tests/checks.rs` each loop rule, with break-to-fail for every one.

### Stage 9 — Accounts, providers and local-model profiles *(done)*
- Provider adapters: Anthropic, OpenAI, Google Gemini, OpenRouter, Mistral, Groq, any
  OpenAI-compatible endpoint, local (Ollama / LM Studio), and cloud routes (Bedrock, Vertex
  AI, Azure / Microsoft Foundry).
- Multiple accounts per provider, default account, per-session and mid-session switching.
- Sign-in (OAuth) flows for providers whose terms allow third-party apps; each recorded in the
  decision log. (OpenRouter's arrived early, in Stage 3.)
- Encrypted-file fallback for headless Linux; token refresh and revocation.
- Accounts screen in the TUI; per-account usage and cost.
- Local-model profiles and presets (#13).
- **Exit:** add two accounts for one provider and one for another, switch between them in a
  single session, restart, and everything is still there — on Linux, macOS and Windows — with
  a test proving no secret appears in logs, the db, or the model's context. A local model runs
  with its profile's real context size.
- **Four PRs, each merged before the next:**
  - **PR A, the accounts core (D-088 to D-097):** many accounts per provider, `rename`, a
    registry sharded per provider within Windows' entry limit and migrated from Stage 3, an OS
    lock against two instances, renewing (once per account) and revoking sign-in tokens, the
    encrypted-file fallback with its setup step. Subscription sign-in was checked per provider:
    nothing Breacher can build now.
    Merged (PR #33).
  - **PR B, the providers (D-098 to D-102):** the transport follows no redirect and sends no key
    over plain http except to this machine, for every provider; Gemini through its native API
    with thought signatures sent back on their parts; OpenAI through the Responses API with
    encrypted reasoning carried between steps; Mistral, Groq and any OpenAI-compatible server
    through Chat Completions with their quirks in one place; price tables; env accounts and a
    setup entry for each. Merged (PR #34).
  - **PR C1, accounts (D-103 to D-108):** the accounts screen; switching accounts and providers
    within a session; pinning an account to a workspace (outside it); usage kept per account in
    the store, an interrupted step's as unknown, never zero; the exit-criterion test (three
    accounts, one session, a restart, no key in the logs, the db or the model's requests); and a
    tool call that can't run going back to the model instead of ending the turn; tool-call ids
    made to fit every provider after a switch (D-108). Merged (PR #35).
  - **PR C2, local-model profiles (#13, D-109 to D-113):** the context a local server has the
    model loaded with, read before each step, and the answer capped at half of it; a profile per
    local account (`e` on the accounts screen) with presets for gpt-oss, Qwen and Llama; prompted
    tool calls for models without tool calling; a local step costs nothing, even cut short; and
    every keychain write read back, after one was found lost. Merged (PR #36).
  - **PR D, the cloud routes (D-114, D-115):** cloud accounts keep a profile's name and get
    short-lived credentials from the cloud's own CLI (`aws`, `gcloud`, `az`), in memory only;
    Claude on Bedrock (SigV4, the AWS event stream), Gemini and Claude on Vertex AI, OpenAI
    models and Claude on Azure / Microsoft Foundry; a setup form per cloud. **Not run live**
    (no account at hand): issues #37 (Bedrock), #38 (Vertex AI), #39 (Azure) ask for it. Gaps:
    Bedrock API keys and non-Claude models, Foundry's non-OpenAI models, Azure API keys, model
    listing. Merged (PR #40).

### Stage 10 — Code intelligence *(done)*
- **LSP (#8):** language servers as sandbox services; diagnostics, definition, references and
  hover as actions.
- **The repo map (#8):** the sandbox's `RepoMap`, given to the agent at a session's start and
  after a large change, and as its `repo_map` tool.
- **CodeGraph** (detect `.codegraph/`, its tools, a user-triggered indexing command) and
  **Context7** (resolve-library and query-docs, optional API key from `accounts`).
- **Exit:**
  - after an edit, the agent sees and fixes a compiler diagnostic without running a build;
  - a session starts with a repo map;
  - in an indexed repo, "who calls X" goes through CodeGraph;
  - a named library's docs come from Context7.

### Stage 11 — Knowledge: personal (Obsidian + claude-mem) *(done)*
- `knowledge` crate with its MCP client (stdio + HTTP) and source-status reporting.
- Obsidian: cross-OS vault discovery, search/read/links, project-note primer, session-note
  write-back.
- claude-mem: discovery, primer, search/timeline/get tools, session write-back.
- Done so far (D-137 to D-141): claude-mem at its worker (`search`, `timeline`,
  `get_observations`; the recent-context primer; a session saved at `/api/memory/save`), the
  vault (cross-OS discovery, `search`/`read`/`links`, the project-note primer, the session
  note), both in real sessions in place of the fake, and the session written back when the TUI
  quits. The `ctrl-k` knowledge panel and per-source config (enable/disable, path overrides)
  came with Stage 12 (D-148), so the stage is closed.
- **Exit:** on a fresh machine with Obsidian and claude-mem installed, Breacher finds both with
  zero config on Linux, macOS and Windows; a session starts primed with memory and the
  project note, and ends with a note in the vault and a session in claude-mem that Claude
  Code can then find. With neither installed, Breacher starts normally and says so.

### Stage 12 — Extensibility: MCP servers, skills, slash commands *(done)*
- User-added MCP servers (#10), on the host or in the sandbox.
- Skills (user and project).
- Built-in and user slash commands.
- Done (D-142 to D-148): slash commands in the harness (the built-ins whose features
  exist, and Markdown templates from the user's and the project's folders, expanded with
  `$ARGUMENTS`, a project's approved once per session); skills (`SKILL.md` folders from the
  user's, the project's and `.claude/skills`, listed in the instructions and loaded through the
  `skills` source, a project's approved with `/skills` first); user-added MCP servers from
  `config.toml` with credentials from accounts, their tools through the gate and mutating
  unless marked read-only (a mutating one asks in Ask mode, D-145) — on the host (stdio or
  HTTP), or inside the sandbox for a stdio server set to `run = "sandbox"`, through the
  sandbox service (D-147); the `ctrl-k` knowledge panel and `[knowledge.<id>]` settings
  (D-148), which also close Stage 11's remainder; and the input's suggestions (D-146).
- **Exit:**
  - a user-added stdio MCP server's tool is called through the policy gate;
  - a skill is loaded on demand;
  - a user command expands its template;
  - a project skill asks before its first use.

### Stage 13 — Parallel and background agents *(done)*
- **Tabs:** several sessions at once. *(Done, D-149.)*
- **Worktrees:** one per agent, each in its own sandbox, with the merge review screen (#6).
  *(Done, D-150: the review merges or removes; conflicts are aborted and reported.)*
- **Background sessions:** the long-running `breacher` service, a detachable TUI, and
  notifications (#9). *(Done, D-151: `breacher --serve` hosts the engine on a Unix socket,
  `breacher --attach` joins it (starting one if needed), plain `breacher` joins a running one,
  `ctrl-q` detaches, and `breacher --stop` ends it.)*
- **Exit:**
  - two agents work on two branches of one repo at once, each in its own sandbox;
  - the user reviews both diffs and merges one;
  - a session keeps running after the TUI quits, and re-attaches.

### Stage 14 — Policy, replay and audit *(done)*
- Approval modes (adds LOCKED), per-action and per-source rules (including "never send this
  source to the provider"), budgets (steps, tokens, time, cost — per session and per account),
  interrupt, user and project policy layering.
- Session replay and the audit export (JSONL hash chain, Markdown/HTML) (#4).
- **Done:** LOCKED mode (`m` cycles it; the controller denies writes, execs and mutating knowledge tools without asking, reads still by the gate); `never_send` and `deny_tools` in the layered policy, enforced at the gate and by leaving a source's tools and primer out (D-152); budgets with no defaults, checked between steps (D-153); the read-only replay from `ctrl-s` and the hash-chained audit export with its verify (D-154).
- **Exit:** the agent runs unattended within a budget and stops cleanly at the limit, and the
  session's exported audit log shows every action, who approved it, and every network request.
  *(The tests `controller/tests/budget.rs` and `harness/src/audit.rs`'s stored-session export cover both.)*

### Stage 15 — Editor and CI
- `breacher acp` (#11) and `breacher run --ci` plus the GitHub Action (#12).
- **Exit:**
  - an ACP-capable editor drives a session, with approvals and diffs shown in the editor
    (protocol covered by the in-memory editor in `harness/src/acp/tests.rs`);
  - a GitHub Action run takes a task, works in the sandbox under policy and a budget, and opens
    a PR with the audit log attached.

### Stage 16 — Every OS, agent memory and a new UI
- Sandbox backends for macOS and Windows, and a container fallback backend. Each carries the
  Stage 6 capabilities: proxy, PTY, jobs. *PR E, the container fallback (D-175 to D-177):*
  built and passing the conformance suite on Linux with podman and docker. *PR F (D-178 to
  D-180):* offered on macOS and Windows through Docker Desktop or Podman, network off;
  cross-checked with clippy for both targets, UNVERIFIED on real hardware.
  - PR D, Windows (D-172 to D-174): built, the fallback when no container engine works; checked by hand on Windows 11. Jobs and checkpoints
    carried; no proxy (no network capability instead); the ConPTY terminal since D-183 (#22 closed). *PR G (D-182 to D-184), its suites run on a real Windows 11 machine, and checked there by hand:* This directory's commands, jobs, services and language servers in a Job Object each; the `ctrl+t` terminal on a ConPTY in This directory and the AppContainer; background sessions over a named pipe.
- Agent memory (#17): layered git notes, user and project, as the `knowledge` adapter in section 5.
  Built in PR B (D-166 to D-168).
- The single-column UI and Auto as the default mode (#18). **Done in PR A.**
- **Exit:** the Stage 4 and 6 tests pass on all three OSs (or sandbox actions are clearly
  disabled where no backend is available); the agent keeps a note in a layer in one session,
  finds it in the next, the commit shows in `git log` of that layer, a secret in the text is
  scrubbed before it is written, and LOCKED refuses the write; and the screen has one column
  with each action as an expandable entry in the transcript, a new session starts in Auto, the
  setting puts it back to Ask, and a secrets-file read still asks in Auto.

### Stage 17 — Hardening & release
- Config UX, packaging (Linux, macOS, Windows), docs site, first release. *PR A (D-186):* `breacher doctor`. *PR B (D-187):* the release workflow, install scripts, Homebrew, Scoop and winget manifests, and version 0.1.0.
- **Exit:** `v0.1.0` tagged and installable on all three OSs.

### Stage 18 — Engagements and the offensive toolkit
- The offensive foundation. *PR A:* the `Engagement`/`Target`/`Scope` contract types, the intake
  screen, and per-engagement state in `db` so `--continue` resumes an engagement (#19). *PR B:* the
  offensive toolkit inside the sandbox and the toolkit profile that selects it per engagement (#20).
- **Exit:** a CTF challenge or a bounty target can be opened as an engagement; the agent can list
  and run the toolkit entirely inside the sandbox; the toolkit reaches nothing outside it.

### Stage 19 — Scope guard and target connections
- Safe-by-default offensive networking. *PR A:* the session-locked scope, rate limits and
  forbidden-payload policy, enforced by the sandbox and surfaced in the status line (#21). *PR B:*
  interactive tubes and the intercepting proxy as scope-checked target connections (#22).
- **Exit:** every target connection is checked against the engagement scope and refused when
  out of scope; the scope can be tightened but not loosened mid-session; denials are audited.

### Stage 20 — Category playbooks and solvers
- The knowledge that turns the toolkit into solutions. Skill packs and slash commands for the CTF
  categories (web, pwn, crypto, rev, forensics, misc) and the bounty classes (IDOR, SSRF, XSS,
  auth, injection), with intake suggesting the matching set (#23).
- **Exit:** opening an engagement loads the right playbooks; a web and a pwn challenge can each be
  driven end to end from their pack on a practice target.

### Stage 21 — Verification, evidence and reports
- The deliverable. *PR A:* the flag/PoC verification loop — flag recognition and optional submit
  for CTF, a minimal re-runnable PoC for bounty (#24). *PR B:* the evidence set in `db` and the
  writeup/report generator in the harness (#25).
- **Exit:** a solved CTF challenge produces a verified flag and a writeup; a bounty finding
  produces a re-runnable PoC and a report with impact, repro steps, evidence and remediation.
