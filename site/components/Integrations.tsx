import { MaskReveal, Reveal } from "./motion/core";

const knowledge: [string, string, string, string][] = [
  ["claude-mem", "Long-term memory shared with Claude Code: past observations, timelines, session summaries; Breacher sessions written back", "claude-mem's local worker + MCP search server", "11"],
  ["Obsidian vault", "Your notes as context: search, read, follow [[links]]; a session note written at the end", "Directly on the vault's Markdown; Obsidian doesn't need to be running", "11"],
  ["CodeGraph", "Semantic code navigation: symbols, source, call paths", "CodeGraph MCP server / CLI, only when a .codegraph/ index exists", "10"],
  ["Context7", "Current, version-specific library documentation", "Context7 MCP server", "10"],
  ["Agent memory", "The agent's own notes between sessions, as layered git repositories (user and project)", "Plain Markdown in git repos outside your workspace", "16"],
  ["Your MCP servers", "Anything you add under [mcp.<name>] in config", "Host-side, or inside the sandbox for stdio servers", "12"],
  ["Skills & slash commands", "SKILL.md folders and Markdown command templates, per user or project", "Files you write", "12"],
];

const marks: Record<string, string> = {
  "claude-mem": "cm",
  "Obsidian vault": "ob",
  CodeGraph: "cg",
  Context7: "c7",
  "Agent memory": "am",
  "Your MCP servers": "mcp",
  "Skills & slash commands": "sk",
};

export default function Integrations() {
  return (
    <section id="integrations" className="chapter">
      <div className="wrap">
        <header className="chapter-head-split">
          <div>
            <span className="chapter-kicker">
              <span className="chapter-kicker-n">07</span> Knowledge
            </span>
            <h2 className="chapter-title">
              <MaskReveal>It knows your notes, your code, your memory.</MaskReveal>
            </h2>
          </div>
          <p className="chapter-note">
            Auto-detected on every OS. If one is missing, the status bar says so and Breacher carries on.{" "}
            <code>ctrl+k</code> switches each for the session.
          </p>
        </header>

        <div className="source-grid">
          {knowledge.map(([name, gets, via, stage], i) => (
            <Reveal as="article" key={name} className="source-card" delay={(i % 3) * 0.06} amount={0.15}>
              <div className="source-top">
                <span className="source-mono" aria-hidden="true">
                  {marks[name]}
                </span>
                <span className="source-stage">stage {stage}</span>
              </div>
              <h3>{name}</h3>
              <p>{gets}</p>
              <span className="source-via">{via}</span>
            </Reveal>
          ))}
        </div>

        <Reveal className="panel memory-panel" delay={0.08}>
          <h3 className="panel-title">Agent memory, auditable by design</h3>
          <p className="panel-note">
            Notes live in two git repositories outside your workspace: yours (every session, every project) and this
            project&apos;s. Every write is one commit whose message is the agent&apos;s own reason, secrets are
            scrubbed first, and the sandbox can&apos;t read it. Undo any change with <code>git revert</code>, or turn
            a layer off with <code>space</code> in <code>ctrl+k</code>.
          </p>
        </Reveal>
      </div>
    </section>
  );
}
