# Benchmarks

What Breacher costs in time and memory, measured by the stress tests in this repository.

**Status:** the numbers below are the baseline, taken on 2026-12-23 at commit `f2fbbc8` (version
0.2.3), before the bug-fix pass that followed. Results after the fixes, the memory of a long real
session, and the system requirements are not measured yet.

## Test machine

| | |
|---|---|
| CPU | Intel Core 7 240H, 10 cores, 16 threads |
| Memory | 15.6 GB, about 7.6 GB free |
| System | Windows 11 Home |
| Build | release profile, rustc 1.100.1 |

Each number is from one run, with other work going on on the machine, so small differences mean
nothing. Linux and macOS were not measured. The model and the network are not part of any number.

## Program

| What | Result |
|---|---|
| Size of `breacher.exe` | 27.7 MiB |
| `breacher --version`, median of 10 | 9 ms |
| Idle service, working set | about 10 MiB |
| Idle service, private memory | 3.2 MiB |
| Idle service, threads / handles | 20 / 128 |
| Idle service, CPU over 15 s | 0.00% |
| Full release build, `-j 10` | 1 min 35 s |

The idle service is `breacher --serve --fake` with no client attached and no real session, so it is the
floor and not what a working session uses.

## Screen

One frame at 120x40, with messages of about 1 KB.

| What | Result |
|---|---|
| Frame, 10 messages | 0.381 ms |
| Frame, 100 messages | 2.236 ms |
| Frame, 1,000 messages | 17.716 ms |
| Frame, 10,000 messages | 177.252 ms |
| 2,000 streamed pieces after 200 messages, a frame for each | 8,064 ms |
| 1,891 window sizes (0x0 to 60x30) with hostile text | 1,166 ms, no panic |

The cost of a frame grows with the whole conversation. At 1,000 messages it already takes more than
the 16.7 ms a 60 Hz screen allows.

## Controller

Breacher's own cost for each step of a turn, with an instant fake model and sandbox and 4 KiB of output
for each command.

| Steps in the turn | Whole turn | Each step |
|---|---|---|
| 50 | 25.1 ms | 0.502 ms |
| 200 | 52.5 ms | 0.262 ms |
| 800 | 787.7 ms | 0.985 ms |

Scrubbing secrets from output:

| Text | 64 KiB | 1 MiB |
|---|---|---|
| Source code | 0.769 ms | 27.0 ms |
| Log lines | 1.098 ms | 26.4 ms |
| One line with no spaces | 0.524 ms | 6.2 ms |

## Session history

50 sessions of 400 messages, 20,000 in all, about 1 KiB each.

| What | Result |
|---|---|
| Save 20,000 messages one at a time | 3,821 ms |
| Save one message, 99th percentile, first session | 3.224 ms |
| Save one message, 99th percentile, last session | 3.199 ms |
| List 50 sessions | 0.228 ms |
| Load a session of 400 messages | 0.733 ms |
| Search, rare word (1 hit) | 3.7 ms |
| Search, phrase in every message (50 hits shown) | 319.6 ms |
| Open the database again | 26.2 ms |
| Size on disk | 89.1 MiB |

## Commands

Run in "This directory" on Windows, with no sandbox around them.

| What | Result |
|---|---|
| `echo hi`, median of 20 | 50.8 ms |
| `echo hi`, slowest of 20 | 97.9 ms |
| Eight `echo hi` at once | 275.6 ms |
| A command that prints 40 MB | 1,109 ms (64 KiB kept) |

## Checkpoints and repo map

Rust files of about 2 KiB, 100 to a folder.

| What | 500 files | 5,000 files |
|---|---|---|
| First checkpoint | 1,740 ms | **13,107 ms** |
| Checkpoint with nothing changed | 187 ms | **1,025 ms** |
| Undo 50 changed files | 92 ms | 643 ms |
| Repo map, first | 261 ms | 919 ms |
| Repo map, again | 108 ms | 440 ms |

A checkpoint is taken before each action that can change files, so the second row is a wait that
repeats. The repo map was measured with nothing excluded. A real session leaves out 27 patterns, so
results measured with those can't be compared with these two rows.

## Run them again

The tests are ignored by default. They use fakes and temporary folders, and spend nothing. Run them
one after another, because they disturb each other's timing:

```sh
cargo test --release -p breacher-harness --bins stress:: -- --ignored --nocapture --test-threads 1
cargo test --release -p breacher-controller --test stress -- --ignored --nocapture --test-threads 1
cargo test --release -p breacher-db --test stress -- --ignored --nocapture --test-threads 1
cargo test --release -p breacher-sandbox --test stress -- --ignored --nocapture --test-threads 1
```

Each result is a line that starts with `STRESS`. The figures under "Program" were taken separately,
by hand.
