import { TiltCard } from "./motion/surfaces";
import { MaskReveal, Reveal } from "./motion/core";

const acpJson = `{
  "agent_servers": {
    "Breacher": {
      "type": "custom",
      "command": "breacher",
      "args": ["acp"],
      "env": {}
    }
  }
}`;

const ciCmd = `export GEMINI_API_KEY=...   # from your secret store
export BREACHER_MODEL=<model id>
breacher run --ci \\
  --task 'Fix the spelling in the guide' \\
  --steps 12 --allow-edits \\
  --output ../results \\
  --events ../results/events.jsonl
breacher --verify ../results/audit.jsonl`;

const exitCodes: [string, string][] = [
  ["0", "The turn completed (some actions may still have been denied)"],
  ["1", "Missing or ambiguous key, or a provider, sandbox or output failure"],
  ["2", "Invalid invocation, task or policy, or no budget"],
  ["3", "Stopped at a budget. Artifacts are still written"],
];

export default function Extend() {
  return (
    <section id="extend" className="chapter">
      <div className="wrap chapter-grid">
        <aside className="chapter-side">
          <span className="chapter-index">09</span>
          <span className="chapter-label">Extend</span>
          <p className="chapter-note">An editor, a pipeline, a script: one engine behind each.</p>
        </aside>

        <div className="chapter-main">
          <header className="chapter-head">
            <h2 className="chapter-title">
              <MaskReveal>An editor, a pipeline, a script.</MaskReveal>
            </h2>
            <p className="chapter-lede">
              The same engine runs in your terminal, inside an editor that speaks ACP, and headless in CI. What
              changes is who holds the keyboard &mdash; not the sandbox, the policy or the audit log.
            </p>
          </header>

          <div className="extend-grid">
            <TiltCard className="tilt-panel">
              <article className="panel extend-card">
                <div className="extend-head">
                  <h3 className="panel-title">Editor &middot; ACP</h3>
                  <span className="badge">stdio</span>
                </div>
                <p className="panel-note">
                  <code>breacher acp</code> runs Breacher as an Agent Client Protocol agent. Your editor starts it as
                  a child process and talks newline-delimited JSON-RPC 2.0 over stdin and stdout (ACP version 1).
                  Approvals arrive as the editor&apos;s permission requests, changes as diffs, plans as a plan
                  list.
                </p>
                <p className="panel-note">
                  <b>The editor never writes.</b> Every write happens inside Breacher&apos;s sandbox, which mounts
                  the session directory; the editor just sees files change on disk.
                </p>
                <div className="code-block">
                  <div className="code-head">
                    <span>Zed &middot; agent_servers</span>
                    <span className="code-lang">json</span>
                  </div>
                  <pre>
                    <code>{acpJson}</code>
                  </pre>
                </div>
                <p className="panel-note">
                  Every ACP editor needs the same three things: command <code>breacher</code>, argument{" "}
                  <code>acp</code>, and optionally a provider key plus <code>BREACHER_MODEL</code> in the
                  environment. <code>breacher acp --fake</code> checks the wiring with no key and no network. The
                  entry above follows Zed&apos;s External Agents format; Breacher has not been tested in Zed yet.
                </p>
              </article>
            </TiltCard>

            <TiltCard className="tilt-panel" delay={0.1}>
              <article className="panel extend-card">
                <div className="extend-head">
                  <h3 className="panel-title">CI &middot; GitHub Action</h3>
                  <span className="badge">headless</span>
                </div>
                <p className="panel-note">
                  <code>breacher run --ci</code> runs one unattended turn: no TUI, no history, no questions. It
                  works in the sandbox, then writes an event log, a verifiable audit log, a patch and a summary.
                  The composite action opens a pull request with the patch.
                </p>
                <div className="code-block">
                  <div className="code-head">
                    <span>shell</span>
                    <span className="code-lang">sh</span>
                  </div>
                  <pre>
                    <code>{ciCmd}</code>
                  </pre>
                </div>
                <ul className="tight" style={{ marginTop: 14 }}>
                  <li>
                    A budget is mandatory: one positive <code>--steps</code>, <code>--tokens</code>,{" "}
                    <code>--minutes</code> or <code>--cost-usd</code>, or a <code>[budgets]</code> entry in
                    AGENTS.md or policy.toml. The strictest limit wins; without one the run exits 2 before
                    anything starts.
                  </li>
                  <li>
                    Nobody can answer a prompt in CI, so anything that would ask is denied and recorded.{" "}
                    <code>--allow-edits</code> pre-authorizes reads, listings, writes and patches; plans, shell
                    commands and mandatory prompts stay denied.
                  </li>
                  <li>
                    Put <code>--output</code> and <code>--events</code> outside the checkout, in new paths, then
                    verify the audit with <code>breacher --verify</code>.
                  </li>
                </ul>
                <div className="exit-codes">
                  <span className="chapter-label">Exit codes</span>
                  {exitCodes.map(([c, m]) => (
                    <div key={c} className="exit-row">
                      <kbd>{c}</kbd>
                      <span>{m}</span>
                    </div>
                  ))}
                </div>
              </article>
            </TiltCard>
          </div>

          <Reveal className="panel plus-panel">
            <h3 className="panel-title">And it ships as a project you extend</h3>
            <p className="panel-note">
              Your own <b>MCP servers</b> (<code>[mcp.&lt;name&gt;]</code>), <b>skills</b> (
              <code>SKILL.md</code> folders) and <b>slash commands</b> (Markdown templates) extend the agent per
              user or project. The agent memory is itself just Markdown in git, so you can read every note and
              undo any change.
            </p>
          </Reveal>
        </div>
      </div>
    </section>
  );
}
