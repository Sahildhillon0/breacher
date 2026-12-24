export type Feature = {
  id: string;
  stage: string;
  title: string;
  summary: string;
  points: string[];
};

export const features: Feature[] = [
  {
    id: "sandbox",
    stage: "Stage 4",
    title: "A real sandbox, not a promise",
    summary: "The agent runs inside bubblewrap + Landlock + seccomp on Linux. Commands can't reach outside the workspace, and only the sandbox's own localhost works.",
    points: [
      "Every launch asks where the agent works: an empty sandbox, this directory, or this directory inside the sandbox (real files or a copy).",
      "Network starts off. ctrl+n allows crates.io, npm, PyPI, GitHub, your own hosts, or everything.",
      "Every request goes through a logging host-side proxy; local and private addresses are never reachable.",
    ],
  },
  {
    id: "jobs",
    stage: "Stage 6",
    title: "Background jobs and your own terminal",
    summary: "Long builds and test suites run as background jobs (up to 4 at once, 30 min each by default), each its own process tree.",
    points: [
      "Ending one job never touches another.",
      "ctrl+t opens a full-screen terminal in the same place as the agent, invisible to it and untouched by what it runs.",
      "When a job finishes the agent is told and carries on by itself; a desktop notification and the bell tell you if you're away.",
    ],
  },
  {
    id: "edits",
    stage: "Stage 7",
    title: "Safe edits, undo, redaction",
    summary: "Edits are patches against the version the agent read, so a stale edit fails instead of overwriting newer work.",
    points: [
      "A checkpoint of the workspace is taken before every edit, command and turn; ctrl-z or /undo restores it, even after rm -rf.",
      "Secrets headed for the model become placeholders like ‹secret:aws-access-key#3f2a›; what's saved is the redacted form.",
      "Reading .env still asks, even in Auto.",
    ],
  },
  {
    id: "plan",
    stage: "Stage 8",
    title: "Plan mode and the verify loop",
    summary: "The agent reads, then proposes the whole change as one plan: each edit as a diff, each command as text.",
    points: [
      "Approve once, take steps out, edit a command, or say what should change.",
      "A step whose file changed meanwhile stops the run.",
      "After a turn that changed files, the project's checks (cargo test, npm test, or what AGENTS.md says) run and failures go back to the agent, within a budget.",
    ],
  },
  {
    id: "code",
    stage: "Stage 10",
    title: "Code intelligence",
    summary: "Language-server diagnostics after every edit, a repo map at session start, CodeGraph for call paths, Context7 for current library docs.",
    points: [
      "The agent fixes compiler errors without running a build.",
      "Language servers run inside the sandbox; CodeGraph and Context7 run on the host.",
      "In an indexed repo, \"who calls this\" goes through CodeGraph.",
    ],
  },
  {
    id: "parallel",
    stage: "Stage 13",
    title: "Parallel and background agents",
    summary: "Tabs run several sessions at once, each in its own sandbox; worktrees give an agent its own branch.",
    points: [
      "ctrl+g, ctrl+w, ctrl+1…9 for tabs; \"Sandbox in a new worktree\" for an isolated branch, reviewed and merged with ctrl-r.",
      "A session can outlive the TUI: breacher --serve, --attach, --stop; ctrl-q detaches.",
    ],
  },
  {
    id: "ui",
    stage: "Stage 16",
    title: "A one-column terminal UI",
    summary: "The transcript as one-line entries, the message box, and one status line with isolation, mode, account and model, sources and budget.",
    points: [
      "ctrl+o shows an action's output under its line.",
      "Sessions start in Auto everywhere; default_mode = \"ask\" in config.toml puts Ask back.",
    ],
  },
];
