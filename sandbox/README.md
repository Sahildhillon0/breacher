# sandbox — acts

Executes an `Action` in isolation and returns an `Observation`. The only place anything actually happens. Enforces its own hard limits.

| | |
|---|---|
| **Owns** | Isolation (one backend per OS; Linux: bubblewrap + Landlock + seccomp), workspace mount, resource limits, network policy, built-in actions, output capture |
| **Does not own** | Deciding what to run |
| **Contract** | Implements `Sandbox` |
| **Depends on** | `contracts` only |
| **Comes alive** | Fake in Stage 2, isolated out-of-process on Linux in Stage 4, network allowlist proxy, terminal PTY and background jobs in Stage 6, patches and checkpoints in Stage 7, LSP and repo map in Stage 10, macOS + Windows backends in Stage 16 |

Backends today: `fake::FakeSandbox` (in memory) and `host::HostSandbox`, which works on the real
files of one host directory with no isolation. The user picks the second at start-up ("This
directory", D-039); it refuses paths that leave the directory, hides the secrets the harness
names from commands, and caps time (120 s default, 600 s max) and output (64 KiB per stream).

**macOS: a Seatbelt profile, not yet a backend (Stage 16 PR C, D-169). UNVERIFIED on real
hardware.** `src/seatbelt.rs` writes the SBPL profile the daemon would run under with
`sandbox-exec -p`: deny by default, writes only in the workspace and a private temp directory,
protected paths (and the directories holding them) denied writes, and network only to the proxy's
loopback port. Paths are quoted SBPL literals; one holding a control character, or not written
as Seatbelt resolves it (`..`, `//`, `/tmp` for `/private/tmp`), is refused. Its unit tests run
on every OS and check the profile text, nothing more. No place uses it yet, because
`breacher-sandboxd` is still Linux-only. Apple has deprecated `sandbox-exec`.

**The Windows sandbox (Stage 16 PR D, D-172 to D-174), checked by hand on Windows 11.**
The harness uses it only on Windows when no container engine works (the container wins).
`windows::WindowsSandbox` runs each command in `cmd.exe` in an AppContainer with no capabilities
and a Job Object of its own (kill on close, 512 processes, 4 GiB per process, CPU time up to the
time limit, UI restrictions); the workspace is granted to the container through one inherited ACL
entry, removed on drop. Files, undo and the repo map go through `HostSandbox`, after
`winplan::check_path` refuses `..`, drives, UNC, streams, trailing dots, device and 8.3 names.
It doesn't stop reads of what every AppContainer may read (most of `C:\Windows`), kernel or
Win32k attacks, or commands changing protected paths; it has no services, LSP or
network allowlist, and reports the network as `Unrestricted`. The pure parts (`src/winplan.rs`)
are tested on every OS; `tests/windows_conformance.rs` runs only on the `windows-latest` CI job.
Commands see only the system's environment variables (`winplan::command_env`), as Linux's
`--clearenv`; two sandboxes on one workspace in one process share its profile and grant.
The Win32 calls live in `src/windows/container.rs`, the workspace's only `unsafe` (D-174).

**Cuts keep whole lines and never split a token (Stage 7, D-074).** Wherever output is cut to
fit a cap (a command's first 64 KiB, a job's last bytes, a patch's diff), the cut moves to a line
break within 4 KiB (so a value keeps the name on its line), or else off any token, back to the
last whitespace, quote, bracket, `,`, `;` or `|`, or forward past a tail's first token
(`src/cut.rs`, shared with the daemon). The controller's scrubber runs after the cut, so a key is
kept whole or not at all. `tests/escape.rs` `cut_output_never_ends_inside_a_key` checks it in the
daemon.

**Protected paths (Stage 7, D-080).** `Sandbox::protect(rules)` takes the policy's `protect`
globs (matched with `contracts`' `glob_matches`, ignoring case). Every backend refuses
`WriteFile` and `Patch` on a protected path, as written and as it resolves through links inside
the workspace (`src/protect.rs`), and a restore leaves protected paths as they are
(`checkpoint/mod.rs`). `BwrapSandbox` also binds each existing match read-only over itself in
`/workspace`, and each directory above it over itself, so neither it nor a parent can be removed,
moved or renamed over; new rules restart the daemon (its jobs end as lost, the terminal closes).
`Protection` reports what was kept, rules that matched nothing (gate only), and the gaps: a hard
link made before, a matching symlink, more than 256 paths. `HostSandbox` mounts nothing: file
actions only. `tests/protect.rs` tries every way round the mounts; the escape and terminal suites
run with a policy active (`common::policy_sandbox`).

Every backend runs **background jobs** (`Exec { background: true }`, then `JobStatus`,
`JobOutput`, `JobStop`, and `SandboxEvent::JobFinished` through `subscribe()`, which says how the
job ended in the same words `JobStatus` uses, or that it was lost with its sandbox), with the limits in
`JobLimits` (4 at once, 30 min default and 2 h max each, the last 1 MiB of each stream; D-063).
The job table and the words the agent reads live in `src/job.rs`, shared by the daemon,
`HostSandbox` (host processes, one process group per job) and `FakeSandbox` (jobs end at once).

`bwrap::BwrapSandbox` (Linux, Stage 4) starts `breacher-sandboxd`
inside bubblewrap and talks to it over length-prefixed JSON frames on stdio (`src/protocol.rs`,
protocol VERSION 10: requests carry ids and may overlap, the daemon pushes `Event` frames
between replies (D-062), and the user's terminal has its own requests and frames). The daemon applies Landlock (filesystem) and a seccomp deny-list to
itself at start-up, and does reads, writes and listings itself with `openat2(RESOLVE_BENEATH)`
beneath `/workspace`. Each command, foreground or background, runs under its own supervisor
(`breacher-sandboxd --limited`, a child subreaper that applies the rlimits and starts
`/bin/sh -c`), so a job is exactly that supervisor's descendants, `setsid` and double forks
included; ending a job kills that tree and nothing else (D-061, which replaces D-043's
kill-everything sweep). Limits: a time limit per command (one that reaches it answers with what
it had printed, and a warning), 64 KiB per
output stream (the command is killed past it), rlimits (never above the hard limit already set),
and a `systemd-run --user --scope`
cgroup with memory and task caps when the user's systemd allows it (otherwise the backend is
named `bubblewrap (rlimits only, no cgroup)`; systemd before 253 has no `OOMPolicy` for scopes, so
the scope goes without it). The task cap leaves room for 64 processes beyond a command's own limit,
and the daemon reads and writes its frames on two threads it starts once, so a job that takes every
process can't silence it. It reports `isolated: true` only when
namespaces, Landlock and seccomp are all active; a kernel without Landlock runs degraded and
the backend name says so. Decisions: D-040 to D-046, D-061 to D-063, D-066, D-119 to D-121.

`BwrapSandbox::new` first runs `/bin/true` under `bwrap` with the sandbox's own namespaces (5 s at
most; `BwrapSandbox::check` does it alone), so a `bwrap` that is installed but refused by the
system is unavailable with its own reason. One without `--disable-userns` (before 0.8, as on Ubuntu
22.04, or installed setuid) is used without it: the seccomp filter still refuses `unshare`,
`setns` and `clone` with namespace flags, and the backend name says `(no --disable-userns)`.

**Ubuntu:** from 23.10 on, AppArmor refuses user namespaces to programs without a profile that
allows them, and `bwrap` fails with `setting up uid map: Permission denied`. The narrow way to
allow it is a profile for `bwrap` alone, in `/etc/apparmor.d/bwrap`:

```
abi <abi/4.0>,
include <tunables/global>

profile bwrap /usr/bin/bwrap flags=(unconfined) {
  userns,
  include if exists <local/bwrap>
}
```

then `sudo systemctl reload apparmor`. (`sudo sysctl -w
kernel.apparmor_restrict_unprivileged_userns=0` lifts the restriction for every program instead,
until the next start.)

**The container fallback (D-175 to D-177):** `BwrapSandbox::in_container` runs the same daemon
in podman or docker instead of bubblewrap; `src/container.rs` finds the engine (podman first,
only one that answers `info`), checks the image is local (never pulled) and the daemon is static
(`scripts/build-static-daemon.sh` builds `breacher-sandboxd-static`), and builds the `run`
arguments: `--rm -i`, `--network none`, `--read-only`, `--cap-drop ALL`, `no-new-privileges`,
`--pids-limit`, memory and CPU limits, the workspace owner's uid (`--userns keep-id` with rootless
podman), and bind mounts for the workspace, the protected paths (read-only over themselves), the
daemon and the proxy's socket directory. A path with a comma, double quote or line break is
refused rather than quoted into `--mount`. Containers are labelled `breacher.sandbox`, removed
before the daemon's input closes, and reaped at start-up when their Breacher is gone. A second label,
`breacher.owner`, names the pid namespace (and boot) their Breacher runs in, and only containers of the
same one are reaped: with an engine shared by Windows and WSL distributions, a pid means another
process elsewhere. So a container left from before a restart of the machine stays until
`docker rm -f`. The engine gets 6 s to answer a question and 5 s to remove a container; a stuck one
is passed over with that reason. A docker on this Linux that renumbers users (rootless, or
`userns-remap`) is refused: the workspace belongs to root inside it, so commands running as its
owner couldn't write it. Weaker than
bubblewrap: the engine is trusted as well as the kernel, and image contents are the user's.
Run `sandbox/tests/container.rs` with `BREACHER_CONTAINER_DAEMON=<static daemon>` and
`BREACHER_CONTAINER_IMAGE=<local image>`; without them it says `SKIPPED`.

**On macOS and Windows (D-178 to D-180, UNVERIFIED there):** only the client is built; the
daemon runs in the engine's Linux VM. `container::translate` turns host paths into what the VM
mounts (`C:\x` is `C:/x` for Docker Desktop and `/mnt/c/x` for a podman machine; UNC paths,
`.`/`..` parts and streams are refused), `detect` reads the VM's architecture and the daemon
must match it, and a stopped engine is refused with how to start it. The network proxy is a
stub there (`src/proxy_off.rs`): the network stays off. Protected-path mounts are case-sensitive while the host's file system usually isn't, so they're weaker there (D-179). Build the daemon on any host with
`scripts/build-static-daemon-in-container.sh`.

**Language servers (D-119 to D-121):** `Diagnostics`, `Definition`, `References` and `Hover` are
answered by an LSP client (`src/lsp/`) on the sandbox's side of the protocol: inside
`breacher-sandboxd` for `BwrapSandbox` (since version 6) and in the process for `HostSandbox`, so a
server never runs outside the sandbox of a sandboxed place. `FakeSandbox` lists none
(`capabilities().lsp` is false). Servers start on first need, one per language, with the time
limits and the restart cap of `LspConfig`; an unhandled file type, a server that isn't
installed and a project without its marker file are `Outcome::NoLanguageServer`. Positions are
converted between the agent's and UTF-16 at the edge (`lsp/text.rs`).

**The repo map (D-127 to D-129):** `RepoMap` is built by `src/repomap/` on every backend the same
way: `collect` walks the workspace through the backend's own confined listing and reading (the
`Tree` trait: `HostFiles` here, `DaemonFiles` in `breacher-sandboxd`, a map of files in the fake),
leaving out hidden names, build output, what `.gitignore` files ignore and the caller's
excludes; `build` parses each file with tree-sitter, takes what it defines and refers to from
the grammar's tags query, ranks by the files that refer to a name, and cuts the text to the
budget between lines. The outlines are cached by path and content hash, per backend. Tests:
`src/repomap/tests.rs` (every language, ranking, the cut, determinism, the walk, `.gitignore`,
the cache), `host::tests` (a real fixture directory), and the conformance suite's repo map
checks. The daemon builds a map on a thread of its own, so its jobs, the terminal and other
requests go on meanwhile; one that takes over 120 s, or whose caller goes away, is given up alone.

**Patches (D-070):** `SandboxAction::Patch` applies search/replace edits against the file's
SHA-256 (every `ReadFile` returns it, as `Outcome::File`). A stale hash fails with the current
one; each search must match exactly once; all the edits apply or none do. The file is replaced
by a new one renamed over it, with the same mode, and a symbolic link is never followed, its own
name included. In the daemon, `WriteFile` replaces an existing file the same way, so a write that
fails halfway (a full disk) leaves the old contents. The logic and the hash are shared
(`src/patch.rs`). The daemon opens through `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`,
`HostSandbox` checks `symlink_metadata` first, and `FakeSandbox` works in memory.

**Checkpoints (D-071):** `checkpoint()`, `restore(id)` and `diff(from, to)` in every backend.
`FakeSandbox` copies its files; `HostSandbox` and `BwrapSandbox` use `src/checkpoint/`, a
content-addressed store of our own in the directory the harness gives
(`CheckpointConfig { dir, cap }`; created 0700, removed with the sandbox). Blobs are on disk
under their SHA-256; trees are in memory, shared between checkpoints. Unchanged files are
recognised by device, inode, size, mtime and ctime, and the first 2 s of a change are always
re-read: 10,000 files take about 12 ms unchanged and 11 ms with one changed. Past the cap a
checkpoint is `LimitExceeded` and keeps nothing; the cap is checked from a file's size before it
is read and again while it is copied, so a sparse file is refused at once. Snapshots go 256
levels deep at most (a deeper workspace can't be checkpointed, and says why), and removing a
tree of any depth works in rounds of 64 levels, so nothing recurses with the tree's depth. A fixed list of build directories (`target`,
`node_modules`, …, `EXCLUDED`) and special files are left out, and `.gitignore` is never read.
A restore leaves the records, branches and commits of the repository's git worktrees as they are,
since another agent may be working there; a branch git has packed since gets a file of its own
before `packed-refs` goes back.
For `BwrapSandbox`, snapshot and restore run **on the host** over the mounted directory, never
through the daemon, and the store is never mounted. Every entry is hostile:
- everything is relative to held directory descriptors, one name at a time;
- `O_NOFOLLOW` everywhere: links are stored as links, their targets never read;
- FIFOs, sockets and devices are never opened;
- a restore removes a link where a directory was, without following it, and writes files as
  new ones renamed into place;
- on Windows, the checks are by path (`windows.rs`).

**The network (D-064):** `BwrapSandbox` owns a host-side proxy (`src/proxy/`): a Unix socket in a
private directory mounted read-only at `/run/breacher`, which the daemon forwards from
`127.0.0.1:3128`. HTTPS is CONNECT with an SNI check; plain HTTP is absolute-form, sent as one
request with `Host` from the checked URL; names are resolved on the host and only public
addresses are dialled, IP literals need an exact rule, and every request is logged into the
foreground command's observation and as a `SandboxEvent`. **The allowlist limits which servers
are reached, not which sites they serve:** inside an HTTPS tunnel the `Host` is encrypted, so
allowing a name on a shared CDN lets commands ask that server for its other sites too. The
policy starts Off (no proxy variables for commands, nothing logged). Services and language servers
get the proxy variables even then, since they may outlive the change that turns the network on: the
port closes every connection while it is Off. The presets live in `src/network.rs`.
`HostSandbox` reports the network as unrestricted; `FakeSandbox` keeps the policy it is given.

**The user's terminal (D-066):** `Sandbox::open_terminal(size)` → a `Terminal` handle and a stream
of output then `Closed { reason }`. In `BwrapSandbox` the daemon opens a PTY in the sandbox's own
`devpts` and runs bash (or sh) under its own supervisor (`src/bin/breacher-sandboxd/terminal.rs`; the
supervisor starts a session and takes the PTY as its controlling terminal in `exec.rs`): a job
for rlimits, cgroup and tree tracking, but not the agent's (no time limit or output cap, not in
the job table, no `JobFinished`, untouched by the agent's commands); `close`, `reset` and the
daemon ending stop it, one at a time. Output is flow-controlled (64 KiB ahead of the client's
acknowledgements). The daemon's Landlock layer allows `/dev/ptmx`, `/dev/pts` and the terminal's home
`/breacher-home` (a tmpfs, so its start-up files and history aren't the agent's); each agent
command's supervisor adds a second layer without them (`landlock.rs`), so the agent's commands
can't open the user's terminal, plant files its shell runs, read its history, or reach its
shell's `/proc/<pid>/fd` and `environ` (they can still see command lines and send signals; and
what the user runs from the workspace is code the agent may have written). TIOCSTI stays refused
by seccomp. Without Landlock there is no terminal. `HostSandbox` runs the user's `$SHELL` on a PTY (`src/host_terminal.rs`, `portable-pty`,
Unix), without the hidden variables, killed in `Drop`. On Windows both `HostSandbox` and `WindowsSandbox` run their shell on a ConPTY (`src/windows/pty.rs`, `src/windows/terminal.rs`, D-183): PowerShell (or a Windows `$SHELL`) on the host, `cmd.exe` in the AppContainer.
`FakeSandbox` has a scripted one.

**Services (D-147):** `Sandbox::start_service(ServiceSpec { program, args, env })` → a `Service`
handle (`write`, `close`) and a stream of output then `Closed { reason }`, for a long-lived
program (a user-added MCP server). In `BwrapSandbox` the daemon runs it under its own
supervisor with a socket for its stdin and stdout, exactly as it runs a language server
(`src/bin/breacher-sandboxd/service.rs`, since protocol version 8): confined like one (rlimits,
Landlock, network proxy), not the agent's job, several at once, flow-controlled output
(64 KiB ahead of the acknowledgements), its stderr's tail in the closed reason. Its
environment is the daemon's own plus the spec's variables, never the host process's.
`HostSandbox` runs it directly (`src/host_service.rs`, Unix), with an allowlist of the
environment like the host MCP transport's, in a process group killed on close. `FakeSandbox` scripts `cat` (echoes) and ends any other
program. Without Landlock the bwrap backend has no service.

Tests: `src/lsp/tests.rs` (a fake server: positions in the agent's terms, a changed file asked
again, work that never ends reported as not settled, no server as an answer, bad arguments
refused before any server starts, a request with no answer failing in time, a server that keeps
dying given up on until a reset), `tests/lsp.rs` (a server inside the sandbox, a reset, a
missing server or project), `tests/undo.rs` (patches through the daemon never following a link; links the agent
makes to host files never entering the store; a directory swapped for a link to the host before
an undo; `.gitignore` hiding nothing; a FIFO not hanging a checkpoint), the store's own tests
(`src/checkpoint/tests.rs`: links never read, special files, churn, file and directory swaps,
hard links, locked directories, the cap, metadata put back, and the 10,000-file timing,
`--ignored`), `tests/terminal.rs` (the same sandbox, survives everything the agent does, close kills
its whole tree at once and nothing else, exit / reset / daemon death with reasons, one at a time,
invisible to the agent's job actions and events, its requests attributed to it, no secret
environment or host files, unreachable from the agent's commands, TIOCSTI refused),
`tests/service.rs` (a service in the sandbox sees only its own environment, several at once
closing independently, a missing program ending with a reason, closing killing its whole tree),
`tests/network.rs` (blocked and allowed hosts, private addresses, IP literals, ports, raw
TCP and UDP, Off, the mount, job attribution; two `needs_internet_` tests run with `--ignored`),
the proxy's own tests (`src/proxy/tests.rs`), `tests/bwrap_conformance.rs` (the contract suite), `tests/bwrap.rs` (cancellation, reset,
daemon restart, limits), `tests/jobs.rs` (background jobs: a job's whole tree dies with it and
nothing else does, `setsid` orphans, a job that kills its own supervisor, the limits, reset,
events while a command runs) and `tests/escape.rs` (canaries outside the workspace and in `$HOME`,
symlinks, `..`, `/proc/*/root`, the parent environment, host processes, the network, a fork bomb,
a memory hog, timeouts, huge output, host sockets). They need `bwrap` and unprivileged user
namespaces; without `bwrap` they print a loud SKIPPED banner. On Ubuntu (including CI runners)
AppArmor blocks unprivileged user namespaces, so CI runs
`sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` first.

See [ARCHITECTURE.md](../ARCHITECTURE.md) for how this module fits the whole.
