export type Mode = {
  name: string;
  key: string;
  body: string;
  accent?: boolean;
};

export const modes: Mode[] = [
  {
    name: "Ask",
    key: "shift-tab",
    body: "Every edit and command shows a prompt first. y allows, n or esc refuses.",
  },
  {
    name: "Plan",
    key: "shift-tab",
    body: "The agent only reads, then proposes the whole change as one plan: each edit as a diff, each command as text. Approve it once, take steps out, edit a command, or say what should change. Approved steps run without more prompts.",
  },
  {
    name: "Auto",
    key: "default",
    body: "The agent works without asking, except reading secret files, ask_commands, policy errors, and changes to AGENTS.md. Where sessions start everywhere.",
    accent: true,
  },
  {
    name: "LOCKED",
    key: "m",
    body: "Talk and read only. Writes, commands and mutating knowledge tools are denied without asking.",
  },
];

export const keyMap: [string, string][] = [
  ["enter", "Send your message"],
  ["y / n / esc", "Allow / refuse the action on screen"],
  ["shift-tab", "Cycle the mode: Ask, Plan, Auto"],
  ["m", "Cycle the mode, including LOCKED"],
  ["ctrl-o", "Show or fold an action's output"],
  ["ctrl-z / /undo", "Preview, then restore a checkpoint"],
  ["/connect · /model", "Accounts and setup · the model"],
  ["ctrl-s", "List and search sessions"],
  ["ctrl-n", "Network for this run"],
  ["ctrl-t", "Full-screen terminal of your own"],
  ["ctrl-p", "The policy in force, and where each rule came from"],
  ["ctrl-k", "Knowledge sources"],
  ["ctrl-g / ctrl-w / ctrl-1…9", "New / close / switch tab"],
  ["ctrl-c", "Interrupt. Twice quits"],
];
