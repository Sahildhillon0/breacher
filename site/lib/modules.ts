export type ModuleInfo = {
  folder: string;
  name: string;
  job: string;
  knows: string;
  detail: string;
};

export const modules: ModuleInfo[] = [
  {
    folder: "contracts",
    name: "Contracts",
    job: "The language every module speaks.",
    knows: "nothing",
    detail:
      "Shared types, traits and events. No logic lives here, which is exactly why every other module can depend on it without depending on each other.",
  },
  {
    folder: "brain",
    name: "Brain",
    job: "Thinks.",
    knows: "contracts",
    detail:
      "Turns context into intents (talk, act, done) through an LLM. It never executes anything: a new provider touches only this module.",
  },
  {
    folder: "controller",
    name: "Controller",
    job: "Decides.",
    knows: "contracts",
    detail:
      "Runs the agent loop: asks the brain, checks policy, routes each action to the sandbox or the knowledge layer, and records everything to the db.",
  },
  {
    folder: "sandbox",
    name: "Sandbox",
    job: "Acts, isolated.",
    knows: "contracts",
    detail:
      "Executes every command in isolation and returns observations. It is the only place commands run: bubblewrap, Landlock and seccomp on Linux.",
  },
  {
    folder: "db",
    name: "DB",
    job: "Remembers.",
    knows: "contracts",
    detail:
      "Persists Breacher's own sessions, transcripts and action logs in SQLite. Swap it for Postgres and nothing else notices.",
  },
  {
    folder: "knowledge",
    name: "Knowledge",
    job: "Connects.",
    knows: "contracts",
    detail:
      "External memory and context: claude-mem, your Obsidian vault, CodeGraph, Context7, MCP servers, the agent's own git-backed notes.",
  },
  {
    folder: "accounts",
    name: "Accounts",
    job: "Holds the keys.",
    knows: "contracts",
    detail:
      "Every account and API key (any provider, any integration, many per provider) lives in the OS keychain and is handed out on request. Never in a file, never in the sandbox.",
  },
  {
    folder: "harness",
    name: "Harness",
    job: "Shows and wires.",
    knows: "everything (wiring only)",
    detail:
      "The TUI binary and the composition root: it constructs the concrete modules and renders their events. It is the only crate that imports all of them, and it contains no business logic.",
  },
];
