# knowledge — connects

Gives the agent access to memory and context that lives outside Breacher, and writes back to it.
Runs on the host; never inside, or reachable from, the sandbox.

| | |
|---|---|
| **Owns** | One adapter per source (`codegraph/`, `context7/`, `claude_mem/`, `obsidian/`, `skills/`, `user_mcp/` and `memory/` are live), `sources.rs` which uses several sets as one, a private MCP client (`mcp/`: stdio + HTTP), cross-OS discovery (`paths.rs`), health checks, result shaping |
| **Does not own** | Deciding when to query or write (controller, harness), Breacher's own transcripts (db), reading config (harness) |
| **Contract** | Implements `Knowledge` |
| **Depends on** | `contracts` only (gets `Credentials` and its config from the harness) |
| **Comes alive** | Fake in Stage 2; CodeGraph + Context7 in Stage 10; Obsidian + claude-mem in Stage 11; user MCP servers and skills in Stage 12; agent memory in Stage 16 |

| Source | Default | Found via (Linux / macOS / Windows) |
|---|---|---|
| claude-mem | on | `~/.claude-mem` / same / `%USERPROFILE%\.claude-mem` (or `CLAUDE_MEM_DATA_DIR`); the worker's address from `settings.json` or `CLAUDE_MEM_WORKER_URL` / `_HOST` / `_PORT` |
| Obsidian vault | on | Obsidian's `obsidian.json` in `~/.config/obsidian` (+ Flatpak/Snap) / `~/Library/Application Support/obsidian` / `%APPDATA%\obsidian`; the open vault, else the most recently used |
| Skills | on | `<config dir>/breacher/skills`, `<workspace>/.breacher/skills` and `.claude/skills`: folders with a `SKILL.md` |
| User MCP servers | on, if configured | `config.toml` `[mcp.<name>]`: a `command` (stdio, host) or a `url` (HTTP) |
| Agent memory (`user-memory`, `project-memory`) | on, if `git` is on `PATH` | `<data dir>/breacher/memory/user` and `.../projects/<workspace id>`, the folders the harness passes; `git` on `PATH` |
| CodeGraph | on, if the workspace has `.codegraph/` | executable on `PATH` |
| Context7 | on | remote MCP endpoint (optional API key: the `context7` account, or `CONTEXT7_API_KEY`) |

What a source does when something is wrong or large:

- What is meant for this machine (claude-mem's worker, a local MCP server) never goes through a proxy, and is not redirected off it. Servers elsewhere are reached through the system's proxy.
- A claude-mem worker that fails (unreachable, slow, HTTP 5xx) loses its tools for 30 s, then the tool list tries it again.
- A source whose primer fails costs only its own part of it: a `Not loaded: <source>` line takes its place. The primer fails as a whole only when nothing else was gathered.
- A stdio MCP server or the CodeGraph indexer is ended together with what it started when Breacher lets go of it. If Breacher itself is killed first (on Linux and macOS also by a signal it doesn't handle, such as its terminal closing), a server is only told by its closed stdin, and an indexer runs to its end.
- One look at the vault lists at most 5000 notes out of 100,000 files, and `search` and `links` say when there was more. It runs off the async threads and ends when the turn is interrupted.
- A project skill's name is letters, digits, `-`, `_` and `.` (64 at most). With any other name in its frontmatter it goes by its folder's, and is left out if that isn't one either.

See [ARCHITECTURE.md § 5](../ARCHITECTURE.md#5-integrations-the-knowledge-module). Every source is live as of Stage 12. Agent memory (D-162, D-166 to D-168) came in Stage 16: the agent's own notes as two git repositories, one for the user and one per project, written one commit per change with git isolated from the user's config. A user MCP server runs on the host, or inside the sandbox when it is set to `run = "sandbox"` (D-147, through `Sandbox::start_service`); `Sources` holds the set the `ctrl-k` panel turns sources on and off in (D-148).
