export type Stage = {
  n: number;
  name: string;
  delivers: string;
  status: "done" | "in progress" | "planned" | "later";
};

export const stages: Stage[] = [
  { n: 0, name: "Foundations", delivers: "Repo, docs, folder skeleton", status: "done" },
  { n: 1, name: "Contracts", delivers: "Cargo workspace, shared types, CI on Linux/macOS/Windows, boundary checks", status: "done" },
  { n: 2, name: "Walking skeleton", delivers: "TUI + controller loop with fake brain, sandbox, store and knowledge", status: "done" },
  { n: 3, name: "Real brain", delivers: "First LLM provider, streaming, context management, key in the OS keychain", status: "in progress" },
  { n: 4, name: "Real sandbox", delivers: "Out-of-process isolation on Linux (bubblewrap + Landlock + seccomp)", status: "done" },
  { n: 5, name: "Real memory", delivers: "SQLite store, session resume, transcript search", status: "done" },
  { n: 6, name: "Working in the sandbox", delivers: "Network allowlist, ctrl+t terminal, background jobs, notifications", status: "done" },
  { n: 7, name: "Safe edits", delivers: "Patch action, undo checkpoints, secret redaction, AGENTS.md policy", status: "done" },
  { n: 8, name: "Plan mode & verify loop", delivers: "Approve a whole plan; the test/lint loop within a budget", status: "done" },
  { n: 9, name: "Accounts & providers", delivers: "All major providers, many accounts per provider, cloud accounts, local profiles", status: "done" },
  { n: 10, name: "Code intelligence", delivers: "LSP diagnostics, repo map, CodeGraph + Context7", status: "done" },
  { n: 11, name: "Knowledge — personal", delivers: "MCP client, Obsidian + claude-mem, cross-OS discovery, write-back", status: "done" },
  { n: 12, name: "Extensibility", delivers: "User MCP servers, skills, slash commands, ctrl+k panel", status: "done" },
  { n: 13, name: "Parallel & background agents", delivers: "Tabs, git worktrees with merge review, detachable service", status: "done" },
  { n: 14, name: "Policy, replay & audit", delivers: "LOCKED mode, per-source rules, budgets, replay, audit export", status: "done" },
  { n: 15, name: "Editor & CI", delivers: "Agent Client Protocol, GitHub Action / CI mode", status: "done" },
  { n: 16, name: "Every OS, memory, new UI", delivers: "macOS/Windows sandboxes, agent memory, one-column UI, Auto default", status: "in progress" },
  { n: 17, name: "Hardening & release", delivers: "breacher doctor, installers and packages, docs site, v0.1.0", status: "in progress" },
  { n: 18, name: "Team", delivers: "Shared policy and budgets, org-wide audit logs, session sharing", status: "later" },
];
