# Audit and replay

## Replay a session

1. Press `ctrl-s` to list sessions. Type to search.
2. Select one and press `ctrl-v` to replay it read-only.

## Export an audit

From the session list, press `ctrl-e`. In an open session, type `/export`. From the shell:

```sh
breacher --export <session>
```

Breacher writes three files and says where:

- a hash-chained JSONL audit log,
- the same as Markdown,
- the same as HTML.

They go in the exports directory: `~/.local/share/breacher/exports` on Linux (or `$XDG_DATA_HOME/breacher/exports`), `~/Library/Application Support/breacher/exports` on macOS, `%LOCALAPPDATA%\breacher\exports` on Windows.

The export holds the session header, every message as stored, every action with its verdict, who or what approved it, its checkpoint and result, every network request an action made, and every redaction as its placeholder. Secret values are never in it, because they were never stored.

## Verify an export

```sh
breacher --verify ~/.local/share/breacher/exports/<file>.jsonl
```

Each record carries its sequence number and the SHA-256 of the record before it, and a final `seal` record repeats the count. An edited, moved or removed line (including a cut tail) fails verification, and Breacher says which line.

## Keep the head hash apart

The chain is **unkeyed**. Someone who can rewrite the whole file can also recompute every hash, and the result will verify. The export reports the chain's head hash (the hash of the seal line). Store it somewhere the file's holder can't change, such as a ticket, a commit message or a separate system, and compare it later.
