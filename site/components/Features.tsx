import type { ReactNode } from "react";
import { features } from "@/lib/features";
import { MaskReveal, Reveal } from "./motion/core";

// One simple line glyph per feature, drawn in the same ink as the rest.
const icons: Record<string, ReactNode> = {
  sandbox: (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.25">
      <path d="M12 3 20 6.5v5c0 4.5-3.4 8.3-8 9.5-4.6-1.2-8-5-8-9.5v-5L12 3Z" />
      <path d="M9 12h6M12 9v6" opacity=".55" />
    </svg>
  ),
  jobs: (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.25">
      <rect x="3" y="4.5" width="18" height="15" rx="2.5" />
      <path d="m7 9.5 2.5 2.5L7 14.5M12.5 15H17" />
    </svg>
  ),
  edits: (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.25">
      <path d="M4 9v-3a2 2 0 0 1 2-2h12a2 2 0 0 1 2 2v3M4 15v3a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-3" />
      <path d="M4 12h16M10 8l-3 4 3 4" />
    </svg>
  ),
  plan: (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.25">
      <path d="M9 6.5h11M9 12h11M9 17.5h7" />
      <path d="m3.5 6 1 1 2-2M3.5 11.5l1 1 2-2M3.5 17l1 1 2-2" />
    </svg>
  ),
  code: (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.25">
      <path d="m8 8-4 4 4 4M16 8l4 4-4 4M13.5 5l-3 14" />
    </svg>
  ),
  parallel: (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.25">
      <rect x="3" y="6" width="12" height="12" rx="2" />
      <path d="M9 3h10a2 2 0 0 1 2 2v10" />
    </svg>
  ),
  ui: (
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.25">
      <rect x="3" y="4.5" width="18" height="15" rx="2.5" />
      <path d="M3 10h18M3 15.5h18M8.5 10v9.5" opacity=".6" />
    </svg>
  ),
};

const sizes = ["bento-a", "bento-b", "bento-c", "bento-c", "bento-c", "bento-d", "bento-d"];

export default function Features() {
  return (
    <section id="features" className="chapter">
      <div className="wrap">
        <header className="chapter-head-split">
          <div>
            <span className="chapter-kicker">
              <span className="chapter-kicker-n">02</span> What it does
            </span>
            <h2 className="chapter-title">
              <MaskReveal>
                Every part earned
                <br />
                by a stage that runs.
              </MaskReveal>
            </h2>
          </div>
          <p className="chapter-note">
            Built in stages, each ending with something that runs. These are the ones that shape your day.
          </p>
        </header>

        <div className="bento-grid">
          {features.map((f, i) => (
            <Reveal as="article" key={f.id} className={`bento ${sizes[i]}`} delay={(i % 3) * 0.05} amount={0.15}>
              <div className="bento-top">
                <span className="bento-icon" aria-hidden="true">
                  {icons[f.id]}
                </span>
                <span className="bento-stage">{f.stage}</span>
                <span className="bento-num" aria-hidden="true">
                  {String(i + 1).padStart(2, "0")}
                </span>
              </div>
              <h3>{f.title}</h3>
              <p>{f.summary}</p>
              <ul className="bento-points">
                {f.points.map((point) => (
                  <li key={point}>{point}</li>
                ))}
              </ul>
            </Reveal>
          ))}
        </div>
      </div>
    </section>
  );
}
