# Stage 18 — Engagements and the offensive toolkit (design)

Detailed design for Stage 18 of Breacher's offensive build-out. It delivers the first two
offensive capabilities from [ARCHITECTURE.md](../../ARCHITECTURE.md) §12:

- **#19 Engagement intake and workspace** — open a CTF challenge or an authorized bounty target
  as a first-class *engagement*, resumable with `--continue`.
- **#20 Offensive toolkit inside the sandbox** — a curated, versioned toolkit the agent can call,
  provisioned inside the sandbox and selected per engagement by a *toolkit profile*.

This design obeys the blackbox rule (§1): every new type goes in `contracts`; `db`, `harness` and
`sandbox` implement adapters against it. No new crate; the dependency rule does not change.

> **Authorization is a precondition, not a feature.** An engagement records the scope and rules of
> engagement at intake. Stage 18 only *captures* them; Stage 19 (#21) makes the sandbox *enforce*
> them. Nothing here reaches a target — it sets up the workspace and tools.

---

## 1. Goal and non-goals

**Goal.** After Stage 18, a user can open an engagement (a CTF challenge or a bounty target),
Breacher stores it, links the session to it, resumes it with `--continue`, and the agent can list
and run an offensive toolkit entirely inside the sandbox. The toolkit reaches nothing outside the
sandbox.

**Explicitly out of scope** (named so later stages own them, but *captured* now so they can):

| Deferred to | What |
|---|---|
| Stage 19 (#21) | Enforcing the scope / rules of engagement (the sandbox refusing out-of-scope actions). Stage 18 only stores `Scope`. |
| Stage 19 (#22) | Remote target connections: tubes (`nc`/pwntools `remote`) and the intercepting proxy. |
| Stage 20 (#23) | Category playbooks and solver skill packs. |
| Stage 21 (#24, #25) | Flag/PoC verification and the writeup/report generator. Stage 18 may store a `FlagFormat` so #24 can use it. |

---

## 2. New contract types (`contracts/src/engagement.rs`)

A new module, exported from `contracts/src/lib.rs`, mirroring the style of `store.rs` and
`context.rs`. IDs use the existing `id_type!` macro in `ids.rs`.

```rust
// ids.rs
id_type!(/// A single CTF challenge or bounty target the agent is working.
    EngagementId);

// engagement.rs
/// One CTF challenge or one authorized bounty target.
pub struct Engagement {
    pub id: EngagementId,
    pub kind: EngagementKind,
    /// A short human title ("picoCTF: baby-rev", "acme.com bounty").
    pub title: String,
    /// The workspace the engagement's files live in (reuses the existing type).
    pub workspace: WorkspaceInfo,
    /// What the agent is working against. At least one.
    pub targets: Vec<Target>,
    /// In/out-of-scope rules and rules of engagement. Captured now, enforced in Stage 19.
    pub scope: Scope,
    /// Which tools to provision for this engagement (#20).
    pub toolkit: ToolkitProfile,
    /// How a flag looks, for Stage 21's verifier. `None` for bounty engagements.
    pub flag_format: Option<FlagFormat>,
    pub created_at: Timestamp,
}

/// CTF and bounty are co-equal; the kind decides intake fields and the default toolkit/playbooks.
pub enum EngagementKind {
    Ctf { category: Category },
    Bounty { classes: Vec<BountyClass> },
}

pub enum Category { Web, Pwn, Crypto, Rev, Forensics, Misc }
pub enum BountyClass { Idor, Ssrf, Xss, Auth, Injection, Other(String) }

/// One thing the engagement works against.
pub struct Target {
    pub kind: TargetKind,
    /// A short label for the UI and reports.
    pub label: String,
}

pub enum TargetKind {
    /// A downloaded challenge file or binary already in the workspace (path relative to it).
    File { path: String },
    /// A raw TCP service: `nc host port`. `tls` for a TLS service.
    Remote { host: String, port: u16, tls: bool },
    /// A web target (a URL or an in-scope host/path prefix).
    Url { url: String },
}

/// What is in and out of scope, plus the rules of engagement. STORED in Stage 18; the sandbox
/// begins ENFORCING it in Stage 19 (#21), where this type likely moves/extends into policy.
pub struct Scope {
    pub in_scope: Vec<ScopeRule>,
    pub out_of_scope: Vec<ScopeRule>,
    /// Max requests/second per target, if the program sets one.
    pub rate_limit: Option<u32>,
    /// Payload classes the engagement forbids (no DoS, no destructive writes, ...).
    pub forbidden: Vec<String>,
    /// Free-text rules of engagement, shown to the agent and kept with the engagement.
    pub roe_note: Option<String>,
}

/// A host/port/path-prefix matcher. Starts simple; Stage 19 refines wildcards and paths.
pub struct ScopeRule { pub host: String, pub ports: Option<Vec<u16>>, pub path_prefix: Option<String> }

/// How a CTF flag looks, e.g. a regex `flag\{.*\}`.
pub struct FlagFormat { pub pattern: String }

/// The tools provisioned for an engagement (#20). A preset chosen by category, plus overrides.
pub struct ToolkitProfile {
    pub preset: ToolkitPreset,
    /// Tools to add beyond the preset.
    pub add: Vec<ToolId>,
    /// Tools to drop from the preset.
    pub remove: Vec<ToolId>,
}

pub enum ToolkitPreset { Web, Pwn, Crypto, Rev, Forensics, Bounty, Minimal }

/// A stable identifier for one tool the sandbox can provide.
id_type!(ToolId); // "pwntools", "gdb", "radare2", "ffuf", "nmap", "sqlmap", "hashcat", ...
```

All types derive `Debug, Clone, PartialEq, Serialize, Deserialize` like the rest of `contracts`.

**Why these shapes**

- `Engagement.workspace` reuses `WorkspaceInfo` (`context.rs`), so an engagement's files sit in the
  same workspace model the sandbox already mounts — no parallel notion of "where files are".
- `Target` is a flat enum rather than separate CTF/bounty types: a bounty may list `Url` targets
  and a CTF may list `Remote` + `File`, so the kinds are shared and `EngagementKind` carries the
  framing (category vs. classes).
- `Scope` lives in `contracts` now even though it is unused by the sandbox until Stage 19. Capturing
  it at intake is the whole point of #21 being "enforceable, not a note".

---

## 3. Persistence (`contracts/src/store.rs` + `db`)

**Decision: an engagement is its own record; a session links to it.** One engagement can span
several sessions (`--continue`, or returning the next day), so embedding it in a session is wrong.

`Store` trait additions:

```rust
async fn create_engagement(&self, new: NewEngagement) -> Result<Engagement, StoreError>;
async fn load_engagement(&self, id: &EngagementId) -> Result<Engagement, StoreError>;
async fn list_engagements(&self) -> Result<Vec<Engagement>, StoreError>;
/// Targets and scope can grow during work (a new in-scope host, a new sub-target).
async fn update_engagement(&self, engagement: &Engagement) -> Result<(), StoreError>;
```

`NewSession` gains `pub engagement: Option<EngagementId>` and `SessionInfo` surfaces it, so the
session list and `--continue` can show and resume the engagement. `--continue` already picks the
latest session for the directory; it then loads that session's engagement if set.

**db (SQLite):** a new `engagements` table (id, kind, title, workspace, json blob for
targets/scope/toolkit/flag_format, created_at) and a nullable `engagement_id` column on `sessions`.
A forward-only migration adds them; existing sessions have `engagement_id = NULL` and behave exactly
as today (a plain coding session with no engagement).

**Conformance:** extend `contracts/src/conformance/store` (the suite every `Store` backend passes)
with: create → load round-trips; a session created with an engagement loads it back; `list_*`
includes it; `update_engagement` persists a new target.

---

## 4. Intake flow (`harness`)

Intake is a new step layered onto the existing launch flow, not a replacement. Today the launch
picks a **`Place`** (`Sandbox`, `Here`, `SandboxHere`, `Worktree` — `harness/src/place.rs`) and a
`WorkspaceInfo`. Engagement intake sits alongside it:

1. On a new session the user may choose **"open an engagement"** (or start an ordinary session, as
   today — engagements are optional).
2. Pick the **kind**: CTF (then a category) or bounty (then one or more classes).
3. Enter the **kind-specific inputs**:
   - CTF: drop/point at challenge files, and/or a `nc host port`, a URL, a binary; the flag format
     (prefilled per event, editable).
   - Bounty: the in-scope hosts/paths and the program's rules of engagement; optional API docs.
4. The workspace follows from the inputs and reuses `Place`:
   - CTF with files → `Here`/`SandboxHere` (real files or a copy) rooted at the challenge folder.
   - Remote-only CTF or a bounty with no local files → `Sandbox` (empty).
5. Breacher writes the `Engagement` via `create_engagement`, then starts a session with
   `NewSession.engagement = Some(id)`.

`config.toml` gets defaults (default kind off; a default toolkit preset per category). The status
line and the session panel (`ctrl+l`) show the engagement title and kind.

No new approval modes, sandbox changes or event kinds are needed for intake — it is harness +
store only.

---

## 5. Offensive toolkit (`sandbox` + `contracts`, #20)

**Capability declaration.** `SandboxCapabilities` (`contracts/src/sandbox.rs`) gains:

```rust
/// The offensive tools this sandbox can run, by id. Empty on a backend that provides none.
#[serde(default)]
pub toolkit: Vec<ToolId>,
```

The controller only ever sees "tool X is present"; it never learns how the sandbox got it. The
harness shows the available toolkit in the session panel.

**Provisioning (Linux/bubblewrap first).** Two candidate mechanisms — this is the main open
question for PR B (§8):

- **(a) A prebuilt toolkit layer/image** mounted read-only into the sandbox. Deterministic,
  offline, reproducible; larger to ship.
- **(b) On-demand allowlisted install** (apt/pip/cargo for the chosen profile) through the existing
  network allowlist. Smaller to ship; needs network at setup and is less reproducible.

Either way the `ToolkitProfile` selects the subset actually exposed, and the tools run under the
**same** bubblewrap + Landlock + seccomp confinement as everything else — no extra reach. GPU
access for `hashcat`, if ever allowed, is an explicit per-engagement grant, not a default.

macOS/Windows toolkit parity follows the existing sandbox-backend order (Linux is proven first).

---

## 6. PR breakdown and exit criteria

**PR A — contracts, store, db.**
- `engagement.rs` types + `EngagementId`/`ToolId` ids; exported from `lib.rs`.
- `Store` trait additions, `NewSession.engagement`, `SessionInfo` surfacing it; SQLite migration.
- `SandboxCapabilities.toolkit` field (empty for existing backends, so nothing changes yet).
- Conformance tests for the store additions.
- **Exit:** an engagement can be created, stored, loaded and listed; a session links to it and
  `--continue` resumes it; every existing test still passes with `engagement = NULL`.

**PR B — harness intake + sandbox toolkit.**
- The intake screen and `config.toml` defaults; engagement shown in the status line and `ctrl+l`.
- Toolkit provisioning in the bubblewrap backend + `ToolkitProfile` selection; `toolkit` populated
  in `SandboxCapabilities`.
- **Exit:** a CTF or bounty engagement can be opened from the UI; the agent can list and run the
  toolkit inside the sandbox; the toolkit reaches nothing outside it.

---

## 7. Open questions

1. **Toolkit provisioning mechanism** (§5): prebuilt layer vs. on-demand install. Affects offline
   use, image size and reproducibility — needs a decision before PR B. Leaning prebuilt layer for
   determinism, with on-demand as a fallback for tools not in the layer.
2. **Engagement data on disk.** Where do downloaded challenge files and captured artifacts live
   under the data dir, and how does that relate to the session store? (Ties into #25's evidence set
   in Stage 21.)
3. **Scope schema richness at intake** (§2). How much of the Stage 19 scope model to capture now
   vs. let the user refine later. Start minimal (host/port/path prefix) and extend in Stage 19.
4. **Switching engagements.** Confirm a session belongs to at most one engagement for its life (no
   switching mid-session); a new engagement is a new session.
5. **Flag format presets.** Ship a small set of known CTF flag formats to prefill intake.

---

## 8. Relationship to the architecture

Everything above fits inside existing modules, exactly as §12 promises: new types in `contracts`;
`db` stores engagements; the `harness` runs intake and shows state; the `sandbox` provisions the
toolkit and declares it. No new crate, and the dependency rule is unchanged. When PRs land, record
the decisions in [DESIGN.md](../../DESIGN.md)'s log (next id after D-205) and tick the Stage 18
boxes in [ARCHITECTURE.md](../../ARCHITECTURE.md).
