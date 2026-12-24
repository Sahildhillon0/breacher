import { MaskReveal, Reveal } from "./motion/core";

const accountKinds: [string, string, string][] = [
  ["API key", "Anthropic, OpenAI, Gemini, OpenRouter, Mistral, Groq, any OpenAI-compatible endpoint", "Paste the key (masked); validated with a cheap test call"],
  ["Sign-in", "OpenRouter; Anthropic (Claude subscription or Console)", "Browser login, refreshed and revoked for you"],
  ["Local", "LM Studio, Ollama, llama.cpp server", "Base URL, no secret"],
  ["Cloud", "Claude on Bedrock; Gemini or Claude on Vertex AI; OpenAI or Claude on Azure / Foundry", "Your AWS profile, gcloud config or Entra tenant"],
  ["Environment", "ANTHROPIC_API_KEY, GEMINI_API_KEY, OPENAI_API_KEY, MISTRAL_API_KEY, GROQ_API_KEY, CONTEXT7_API_KEY", "Picked up as a read-only account"],
];

const switcher = [
  { provider: "anthropic", account: "work", method: "api key", used: "$1.82", state: "valid", star: true },
  { provider: "anthropic", account: "personal", method: "api key", used: "$0.00", state: "valid", star: false },
  { provider: "openai", account: "env", method: "env var", used: "$0.10", state: "valid", star: false },
  { provider: "ollama", account: "local", method: "local", used: "offline", state: "offline", star: false },
  { provider: "context7", account: "default", method: "api key", used: "—", state: "valid", star: false },
];

export default function Accounts() {
  return (
    <section id="accounts" className="chapter">
      <div className="wrap">
        <div className="chapter-grid">
          <aside className="chapter-side">
            <span className="chapter-index">06</span>
            <span className="chapter-label">Accounts &amp; providers</span>
            <p className="chapter-note">Every provider, key and pin goes through one place.</p>
          </aside>

          <div className="chapter-main">
            <div className="chapter-head">
              <h2 className="chapter-title">
                <MaskReveal>Bring any account you have.</MaskReveal>
              </h2>
              <p className="chapter-lede">
                Every provider and every integration key goes through one place, and you can keep several accounts
                per provider (work and personal) and switch between them inside a session. Breacher starts with the
                account you set up last and remembers it across restarts.
              </p>
            </div>

            <Reveal className="table-wrap" amount={0.15}>
              <table className="table">
                <thead>
                  <tr>
                    <th>Kind</th>
                    <th>Examples</th>
                    <th>How you add it</th>
                  </tr>
                </thead>
                <tbody>
                  {accountKinds.map((r) => (
                    <tr key={r[0]}>
                      <td className="td-strong">{r[0]}</td>
                      <td>{r[1]}</td>
                      <td>{r[2]}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </Reveal>

            <div className="accounts-panels">
              <Reveal className="terminal account-term" amount={0.2}>
                <div className="terminal-bar">
                  <span className="t-dot" />
                  <span className="t-dot" />
                  <span className="t-dot" />
                  <span className="t-title">accounts · ctrl-a</span>
                </div>
                <div className="terminal-body acct-body">
                  <div className="acct-head" aria-hidden="true">
                    <span>provider / account</span>
                    <span>used today</span>
                    <span />
                  </div>
                  {switcher.map((row, index) => (
                    <div key={row.provider + row.account} className={`acct-row${index === 0 ? " is-active" : ""}`}>
                      <span className={`acct-dot is-${row.state}`} aria-hidden="true" />
                      <span className="acct-who">
                        <b>{row.provider}</b>
                        <i>
                          {row.account} · {row.method}
                        </i>
                      </span>
                      <span className={row.state === "offline" ? "acct-used is-off" : "acct-used"}>{row.used}</span>
                      <span className="acct-star" aria-hidden="true">
                        {row.star ? "★" : ""}
                      </span>
                    </div>
                  ))}
                </div>
                <div className="terminal-status acct-status">
                  <span>enter use</span>
                  <span>d default</span>
                  <span>p pin</span>
                  <span>a add</span>
                  <span>x remove</span>
                </div>
              </Reveal>

              <div className="accounts-side">
                <Reveal className="panel">
                  <h3 className="panel-title">Keys live in the OS keychain</h3>
                  <p className="panel-note">
                    Secret Service on Linux, Keychain on macOS, Credential Manager on Windows. Never in a config
                    file, the logs, the sandbox or the model&apos;s context. Only the last four characters are ever
                    shown.
                  </p>
                </Reveal>
                <Reveal className="panel" delay={0.08}>
                  <h3 className="panel-title">Pins never touch the project</h3>
                  <p className="panel-note">
                    Pins are kept in Breacher&apos;s data folder, never in the project, so nothing the agent writes can
                    choose who pays. A cost Breacher can&apos;t know shows as <code>+?</code>, never as zero.
                  </p>
                </Reveal>
              </div>
            </div>
          </div>
        </div>
      </div>
    </section>
  );
}
