# controller — decides

Runs the agent loop and is the only orchestrator: asks the brain, gates every action through policy, dispatches to the sandbox, records to the db, emits events.

| | |
|---|---|
| **Owns** | Loop state machine, policy gate (allow / ask / deny), routing to sandbox or knowledge, session primer and write-back, budgets, interrupts, retries |
| **Does not own** | How thinking, execution, storage or rendering work |
| **Contract** | Consumes `Brain`, `Sandbox`, `Store`, `Knowledge`, `ApprovalPort`, `EventSink` |
| **Depends on** | `contracts` only |
| **Comes alive** | Minimal in Stage 2; job results and wake-ups in Stage 6; redaction and project policy in Stage 7; plan mode and the verify loop in Stage 8; full policy, budgets, replay's records and the audit's provenance in Stage 14 |

See [ARCHITECTURE.md](../ARCHITECTURE.md) for how this module fits the whole.

## Stage 2 status

The loop from ARCHITECTURE.md §4 runs end to end against fakes:

- **Policy:** every action is `Ask` → `ApprovalPort`. A port answer of `Ask` counts as a denial.
- **Routing:** `Action::Sandbox` → `Sandbox::execute`; `Action::Knowledge` → `Knowledge::call` / `record`.
- **Recording:** user, agent, reasoning, proposal (`Content::Action`) and observation messages go to
  the conversation and the `Store`; each action is stored as an `ActionRecord` with its final verdict.
- **One step, one message:** a step's whole output (reasoning, text, every proposed action) is
  recorded in stream order before any action runs. The observations then follow together. If the
  step stops early (interrupt, infrastructure error), every proposal that never ran is closed with a
  `Denied` observation, so each proposal has a result (D-028).
- **Turns:** one at a time; messages sent during a turn are queued. The conversation carries across turns.
- **What goes back to the agent:** a denial, and an action that failed by itself: a limit hit (a
  command's time limit names `timeout_ms` and `background`), an action this sandbox doesn't have,
  a knowledge tool or source that failed. Each is an observation, and the turn goes on.
- **Ending a turn:** `Done`, a brain error, an infrastructure error from the sandbox (it is gone),
  a step with no intent, the per-turn step cap (`max_steps`, announced as a system message), or an interrupt.
- **Interrupt / shutdown:** signals the turn, which stops at its next cancellation point (the
  context's tool list, brain stream, approval prompt, action or checkpoint), keeps the text
  streamed so far as the agent's message, closes an open action with a `Denied`/`Failed`
  observation and records "interrupted by the user". Store writes are never cancelled.
- **Shown vs recorded:** `Done` summaries are stored in the db only, as `Content::Summary`
  (D-056). They are not announced, and they're kept out of the conversation the brain sees,
  because they aren't part of the model's message (D-029). One that says the provider stopped the
  model (`stopped: output limit`) is also said to the user and the agent, as the system message
  a budget's stop is, after the results of the step's actions. A `Say` streams `TextDelta`s and then announces the full text, so the
  harness should replace the streamed text with the final message, not append both.

## Stage 5: resume (D-057)

`Controller::resume_session(id)` continues a stored session instead of creating one; new
messages are appended to it.

- **UI:** after the usual start events, the history is told again with the existing events:
  `Message` for each text message, `ActionProposed` and `ActionFinished` for each past action
  (the observation carries the outcome: done, denied or failed), with the turn ids the session
  had. No turn starts, and turn numbers carry on.
- **Brain:** the stored conversation comes back as it was, minus `Content::Summary` (D-029).
- **A tool call that was never answered** (Breacher quit or crashed while it waited for approval or
  ran) is closed first with a `Failed` observation and a `Deny` record: "not finished: Breacher quit
  before this action finished, so it may not have run, or may have run only in part". Providers
  reject a tool call with no result, and the agent mustn't assume either way.
- **Notice:** a system message, shown and stored, tells the agent the session was resumed and
  that the workspace may have changed (the place isn't stored: it is chosen at every launch).
  When the session was recorded with another account, it says so and continues with the current
  one; a missing or different account never fails the resume. When it was recorded in another
  directory, it names both: what the history speaks of may be only there.
- **Ids stay apart:** plan numbers go on from the stored ones, and a call stored with an id used
  before (older sessions, some servers) comes back as `<id>-r2`, with its result: providers
  refuse a request that holds an id twice.
- **Budget:** what is left is reported at once, from what the session had already spent.

`Controller::run` ends a session with nothing lost: messages still queued are recorded and said
to be unanswered, ended jobs are noted, and running background jobs are stopped and noted (5 s at
most), since the sandbox can outlive the session.

## Stage 6: job results and wake-ups (D-068)

The loop subscribes to the sandbox's events. Jobs are watched from the `Started` observation of
the agent's own background `exec` (`src/jobs.rs`); nothing else counts (network requests, the
user's terminal, other sessions' jobs).

- **The note:** a watched job's end is emitted as `Event::JobFinished` and given to the agent
  once, as a system message in the sandbox's words (`Background job: job j1 exited with code 0
  after 3.1 s (\`cargo build\`).`), at the next think step: never between an action and its
  result.
- **Wake-ups:** idle, and the agent was waiting on the job (it started it, and the user hasn't
  written since; not if the agent stopped it), the controller starts a turn: `Event::WakeUp`, a
  recorded system message saying so, then the notes. Ends within `wake_delay` (1 s) share one
  turn; `max_wakes` (3) in a row at most, after which the notes are recorded between turns. Never
  during a turn or an approval. A user message cancels a pending wake; its turn gets the notes.
  Wake-up turns are ordinary turns: the same gate (Ask asks) and step cap.
- **Early ends:** an end that comes before the job's `Started` (it failed at once) is kept, up to
  32, and taken when the job is known.
- **The session's end** stops its running jobs and says so in the session (D-063).
- **Resume:** jobs a stored session started and never saw end (Breacher was killed) are said lost,
  once; starts and ends are paired in order, since ids start again at `j1` in every launch.
- **Not covered:** a background `exec` interrupted while it starts may leave a job running that
  the agent never hears of (the cancel stops only foreground commands); reset and the session's
  end stop it.

## Stage 7: checkpoints and undo (D-072)

- **Checkpoints:** when the sandbox keeps them, one is taken before every patch, write and
  command (foreground or background) that passed the gate, and one at the start of every turn
  (so "undo the last turn" is one step). Each is announced (`Event::Checkpoint { turn,
  checkpoint, before }`) and stored on the action's `ActionRecord.checkpoint`.
- **None taken** (the store's cap, a failure): the action runs anyway. The user gets
  `Event::NotUndoable`, and the agent a note at its next step.
- **`Command::Undo { to, seen }`:** between turns only (kept while a turn or approval is open).
  It is refused if this controller took a checkpoint newer than `seen` (the user didn't see those
  changes). Otherwise, in order:
  1. it counts as the user leading, so nothing wakes the agent;
  2. the agent's running background jobs are stopped;
  3. a checkpoint is taken, so the undo can itself be undone; when it can't be, nothing is
     restored and an error says why, and the same undo sent again goes ahead without it;
  4. the restore runs, and `Event::Restored` follows;
  5. one note between turns tells the agent which paths went back (git's own files counted, not
     listed), that its reads are stale, and which jobs were stopped.
- **Tests:** the order (checkpoint, then action; reads and listings get none; a denied action
  none), the cap, undo between turns only and after an open approval, a stale `seen`, jobs
  stopped first, and the note given once.

## Stage 7: secret redaction (D-074, D-076)

- **The scrubber** (`src/scrub/`, `pub mod scrub`): `Scrubber::new()` per session (a random
  HMAC key), shared with the harness through `ControllerConfig.scrubber`; `set_known` takes the
  accounts' `SecretFingerprints`; `find`, `scrub` and `scrub_except` (the values the user sends as
  they are). Detectors in `scrub/detect.rs`; their false-positive cases in `scrub/tests.rs`.
- **Where it runs:** `record_user` (the user's message: scrubbed for the agent except what they
  chose, fully for the record), `finish_action` (every observation, its warnings, its network
  hosts and URLs, before the UI, the agent and the store), `record_action` (the verdict; what a
  refusal quotes of the command or path is replaced by its scrubbed form, `unquoted`), `record_message` (Breacher's notes), `begin` (the primer), `emit`
  (error words, `NotUndoable` reasons), `observe` (a job's end, for the UI), `resume_session`
  (every stored message), and `for_record` (the stored form of the agent's own output; a
  reasoning block that holds a secret, which can't be edited, isn't stored). Each secret found
  is one `Event::SecretRedacted` per placeholder. What can't be checked (a value that doesn't
  round-trip through JSON) is not kept, and the UI is told.
- **Sensitive files** (`src/sensitive.rs`): the gate answers `Asking::Always` for `read_file` of
  `.env` and the like, so Auto asks.
- **A placeholder written into a file:** the observation's `warnings` say so.
- **Tests:** `tests/redaction.rs`, one per way in, each with a recording brain and checking the
  store and the events; break-to-fail for observations, resume, storage, fingerprints, keyed tags
  and Auto asking. A survey of a real tree is the ignored `what_a_real_tree_would_have_redacted`.

## Stage 7: the project policy (D-079, D-080)

- **The gate** (`src/policy.rs`), before any approval and in every mode, wake-up turns included:
  a write or patch to a path `ControllerConfig.policy` protects, and a command matching
  `deny_commands`, are refused with the rule and its source; `ask_read` and `ask_commands` ask
  with `Asking::Always`; while the policy has problems, everything asks with `Asking::Always`.
  Paths are normalised first (`project::workspace_path`: `/workspace/…`, the host root, `./`,
  `//`, `..`); symlinks are the sandbox's to resolve.
- **The instructions** (`src/project.rs`): the policy's prose, scrubbed (`RedactionSource::ProjectRules`),
  inside `<project-rules>` tags labelled as data from the repository, then the rules in force.
- **`Command::Policy`**, between turns: the policy the user accepted replaces the one in force,
  and the agent is told what changed.
- **Tests:** `tests/policy.rs` (refused before approval in Auto, in a wake-up turn, commands
  refused or asked, the prose labelled and scrubbed, an accepted change, the step budget, a broken
  policy); break-to-fail for the gate check, path normalisation and the broken policy.

## Stage 8: plan mode and the verify loop (D-083 to D-086)

- **The mode** (`Command::Mode`, from the running turn's next step): while planning,
  `build_context` offers only the reads in `plan::READ_ONLY`, the knowledge tools that change
  nothing, and `Context.planning`; `mode_rule` lets reads through without asking and refuses the
  rest (`plan::PLAN_IT`). No wake-up starts a planning turn.
- **A plan** (`run_plan`): `plan_problems` (shape, gate, readable files with the agent's hashes)
  before `ask_plan`; `plan::approved_changes` and the gate again after it; one checkpoint; each
  step proposed and run with `run_action(.., approved)`, ids `plan<N>-<step>`; `plan::stops` ends
  the run. Actions beside a plan are closed with `BESIDE_A_PLAN`; after a plan, `mode_rule` asks
  with `Asking::Always`.
- **The checks** (`after_turn`, `run_checks`, `src/checks.rs`): only `ControllerConfig.checks`
  (what the user confirmed); run when the turn's start checkpoint diff shows a change; each
  through the gate; output scrubbed and `checks::cut`; `CheckBudget` (5 fix turns, 15 minutes,
  500,000 tokens) and `Spend`; a fix turn counts as a wake-up.
  - **Heard throughout** (`Listening`): `Event::ChecksStarted` comes first, and an interrupt or
    shutdown until the matching `ChecksEnded` stops the checks (`checks_stopped`).
  - **Before a fix turn** (`before_fix`): a waiting message, undo or interrupt, or LOCKED, cancels
    it (`fix_cancelled`); an accepted policy, changed checks or a new mode apply to it.
  - **Time:** a check may take what is left of the loop's 15 minutes (120 s at least), within the
    sandbox's own maximum. When running out of time is the only failure, no fix turn follows.
  - **LOCKED** runs no check.
  - **Audit:** each check is stored as an `ActionRecord` (`check-…`) with who allowed it, its
    output and its network requests; the agent gets only the note.
- **Tests:** `tests/plan.rs`, `tests/checks.rs` (with the Stage 8 exit test), `tests/common`.

## Stage 10: language-server diagnostics (D-122, D-123)

- **The gate** (`src/policy.rs`): the four queries are allowed in every mode, planning included,
  except where a read of the same path would ask (`ask_to_read`).
- **The repo map** (`src/repomap.rs`): `give_map` asks the sandbox for a `RepoMap` (the project's
  ask-before-reading globs as `exclude`, `REPO_MAP_BUDGET` tokens) and records it as a system
  message at the first turn and again when `Freshness` says the code changed a lot: 10 files
  since the last map, or any added or removed, read from each turn's checkpoint diff by
  `note_map_changes` (D-130). It never goes into the instructions, so the cached prefix holds.
- **The edit loop** (`src/diagnostics.rs`): `lsp_baseline` before the first edit of a file,
  `lsp_after_edit` after each patch or write (the errors it added, told once as a note at the
  next step), `lsp_check` at the end of the turn (the errors still there, as the check
  `language server diagnostics` of the verify loop). Each question waits at most
  `ControllerConfig.diagnostics_wait` (10 s); an answer that doesn't come is said once.
- **Tests:** `tests/diagnostics.rs` (the first Stage 10 exit test: the agent sees and fixes a
  new error after an edit without a build; what the file already reported is never told; a
  server that doesn't answer never holds the turn up; queries free in Ask and Plan; without a
  server nothing is asked and nothing added); break-to-fail for the baseline, the settled flag
  and the gate's asking.

## Stage 14: per-source rules, budgets and approval provenance (D-152, D-153, D-154)

- **Per-source and per-tool rules** (`src/policy.rs`): `never_send` refuses a knowledge call or
  record with the rule, never asks, and `build_context` leaves the source out: its tools, its
  primer, its instructions (`ControllerConfig.source_instructions`), and what it answered before
  the rule was in force (`silence`: the call keeps a result saying why; the record keeps the
  answer). What the agent itself wrote from an answer stays; `deny_tools` refuses `source.tool` the same way. LOCKED (`mode_rule`) came first.
- **Budgets** (`src/budget.rs`): there are no defaults. The policy's `Budgets` (steps a turn,
  tokens, minutes, cost per session and per account) are checked between steps in `run_turn`:
  `Spent` counts every step's usage, time counts from the session's start or resume, the
  account's cost comes from `Store::usage_of_account`, and a used-up budget ends the turn with a
  "stopped:" message after the last action finished. `Event::Budget` carries what is left for
  the status bar. `ControllerConfig.max_steps` is only an embedder's cap, `None` by default.
- **Approval provenance** (D-154): every `ActionRecord` says who or what approved it
  (`ApprovedBy`: the plan, the user, Auto, a policy rule, CI). For a question, the
  `ApprovalPort` says who answered (`decide`); when it doesn't, the mode does.
- **An interrupted command's network requests** (`execute`) are kept from the sandbox's events,
  and those logged within 300 ms of stopping it.
- **Tests:** `tests/budget.rs` (the Stage 14 exit test: an unattended run stops cleanly at a
  configured step, token, cost or account limit; no budget means no cap), `tests/never_send.rs`,
  and `controller.rs` for the provenance.

## Stage 17: subagents (D-199 to D-203)

- **One worker** (`WorkerTools::run`) is a second `Controller` with its own session, in a place
  from `ControllerConfig.workers`, for one turn. The place's lease is released after the worker
  and its sandbox are gone.
- **Its mode** is Auto, or LOCKED under a LOCKED lead. `WorkerApprovals` approves what asks by
  mode and refuses what asks even in Auto. The spawn's own prompt says so.
- **Its bounds** (`bound_by`, in `mode_rule` and `build_context`) are the lead's mode as it is at
  each action: in Plan and LOCKED a worker only reads; in Ask it can't call a tool that may change
  something outside Breacher (D-145), or one that isn't listed, and it writes and runs commands only
  when the user approved its start. One that Auto started only reads once the lead is in Ask.
- **Its result** goes by how its turn ended: an answer is `Outcome::Text`; a failure, a stop, a
  budget or the step cap is `Outcome::Failed` with the reason, then the last thing it said. Both
  name its session.
- **A group** (`run_worker_group`) runs four at once, the next starting when one ends. An
  interrupt keeps the answers that came, records a worker at work as approved and interrupted,
  with its session, and denies only those that never started.

Not yet: retries, session write-back (Stage 11).

Tests: `cargo test -p breacher-controller`. The fakes live in `tests/controller.rs` because the
controller may depend only on `contracts`.
