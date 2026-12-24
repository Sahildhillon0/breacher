import { ChainFlow } from "./motion/chain";
import { TypeLine } from "./motion/terminal";
import { MaskReveal, Reveal } from "./motion/core";

const chain = [
  { label: "record", detail: "seq 1 · action · verdict · result" },
  { label: "SHA-256", detail: "each record carries the hash of the one before" },
  { label: "record", detail: "seq 2 · action · verdict · result" },
  { label: "SHA-256", detail: "…" },
  { label: "seal", detail: "repeats the count · the head hash" },
];

const exportHolds = [
  "The session header, and every message as stored.",
  "Every action with its verdict, who or what approved it, its checkpoint and result.",
  "Every network request an action made.",
  "Every redaction as its placeholder. Secret values are never in it, because they were never stored.",
];

export default function Audit() {
  return (
    <section id="audit" className="chapter">
      <div className="wrap chapter-grid">
        <aside className="chapter-side">
          <span className="chapter-index">05</span>
          <span className="chapter-label">Replay &amp; audit</span>
          <p className="chapter-note">
            A session you can watch again read-only, and an export whose every line is chained to the one before.
          </p>
        </aside>

        <div className="chapter-main">
          <header className="chapter-head">
            <h2 className="chapter-title">
              <MaskReveal>Every session, replayable and provable.</MaskReveal>
            </h2>
            <p className="chapter-lede">
              Press ctrl-s to list sessions, ctrl-v to replay one read-only, ctrl-e (or /export, or{" "}
              <code>breacher --export &lt;session&gt;</code>) to write a hash-chained JSONL audit plus Markdown and HTML.
            </p>
          </header>

          <ChainFlow nodes={chain} />

          <div className="two-col">
            <Reveal className="panel">
              <h3 className="panel-title">What the export holds</h3>
              <ul className="tight">
                {exportHolds.map((line) => (
                  <li key={line}>{line}</li>
                ))}
              </ul>
            </Reveal>

            <Reveal className="panel" delay={0.08}>
              <h3 className="panel-title">Verify it</h3>
              <pre className="mini-code">
                <code>
                  <TypeLine text={"breacher --verify ~/exports/<file>.jsonl"} />
                </code>
              </pre>
              <p className="panel-note">
                An edited, moved or removed line fails verification, and Breacher says which line.
              </p>
              <p className="panel-note">
                The chain is unkeyed, so keep the head hash somewhere the file&apos;s holder can&apos;t change: a
                ticket, a commit message, another system.
              </p>
            </Reveal>
          </div>
        </div>
      </div>
    </section>
  );
}
