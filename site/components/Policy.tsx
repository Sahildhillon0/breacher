import { CopyButton } from "./motion/surfaces";
import { StaggerCode } from "./motion/code";
import { MaskReveal, Reveal } from "./motion/core";

const policySnippet = `protect = ["migrations/**"]
never_send = ["vault"]
deny_tools = ["github.*"]
deny_commands = ["git push"]
checks = ["cargo test"]

[budgets]
steps_per_turn = 40
tokens_per_session = 2000000
minutes_per_session = 60
cost_per_session_usd = 2.50
cost_per_account_usd = 10`;

const budgetRows: [string, string][] = [
  ["steps_per_turn", "Actions in one turn"],
  ["tokens_per_session", "Tokens in one session"],
  ["minutes_per_session", "Wall-clock minutes in one session"],
  ["cost_per_session_usd", "US dollars in one session"],
  ["cost_per_account_usd", "US dollars across all of an account's sessions"],
];

export default function Policy() {
  return (
    <section id="policy" className="chapter">
      <div className="wrap chapter-grid">
        <aside className="chapter-side">
          <span className="chapter-index">04</span>
          <span className="chapter-label">Policy &amp; budgets</span>
          <p className="chapter-note">
            Two files, one rule set: the repository&apos;s <code>AGENTS.md</code> and your own{" "}
            <code>policy.toml</code>. The strictest rule wins.
          </p>
        </aside>

        <div className="chapter-main">
          <header className="chapter-head">
            <h2 className="chapter-title">
              <MaskReveal>A repo can only make it stricter.</MaskReveal>
            </h2>
            <p className="chapter-lede">
              Rules come from two places: <code>AGENTS.md</code> in the repository (prose for the agent plus one
              fenced <code>breacher-policy</code> TOML block Breacher enforces) and your own <code>policy.toml</code>. Press
              ctrl+p to see every rule in force and where it came from.
            </p>
          </header>

          <Reveal className="merge-strip" amount={0.2}>
            <div className="merge-node">
              <span className="merge-who">repo</span>
              <b>AGENTS.md</b>
              <i>breacher-policy block</i>
            </div>
            <span className="merge-op" aria-hidden="true">
              ∧
            </span>
            <div className="merge-node">
              <span className="merge-who">you</span>
              <b>policy.toml</b>
              <i>your own rules</i>
            </div>
            <span className="merge-arrow" aria-hidden="true">
              →
            </span>
            <div className="merge-node is-out">
              <span className="merge-who">in force</span>
              <b>the strictest wins</b>
              <i>nothing can be loosened</i>
            </div>
          </Reveal>

          <div className="policy-grid">
            <Reveal className="policy-code" amount={0.15}>
              <div className="code-head">
                <span>AGENTS.md</span>
                <span className="code-head-right">
                  <span className="code-lang">breacher-policy</span>
                  <CopyButton text={policySnippet} alwaysVisible />
                </span>
              </div>
              <pre>
                <StaggerCode code={policySnippet} />
              </pre>
            </Reveal>

            <div className="policy-side">
              <Reveal className="panel" delay={0.08}>
                <h3 className="panel-title">How layering works</h3>
                <ul className="tight">
                  <li>The strictest rule wins. Every rule from every file applies.</li>
                  <li>Budgets take the lowest value.</li>
                  <li>
                    A project can&apos;t turn the network on, raise a budget, turn on Auto or drop one of your rules.
                  </li>
                  <li>Nested <code>AGENTS.md</code> files are read too (up to 32, 8 levels deep).</li>
                </ul>
              </Reveal>

              <Reveal className="panel" delay={0.16}>
                <h3 className="panel-title">Budgets have no defaults</h3>
                <p className="panel-note">
                  Only what you set limits a run. They&apos;re checked between actions, and at the limit the agent
                  stops cleanly.
                </p>
                <div className="keys">
                  {budgetRows.map(([k, v]) => (
                    <div key={k} className="key-row">
                      <kbd>{k}</kbd>
                      <span>{v}</span>
                    </div>
                  ))}
                </div>
              </Reveal>
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}
