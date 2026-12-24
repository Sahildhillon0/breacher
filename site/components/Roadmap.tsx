"use client";

import { useRef } from "react";
import { motion, useScroll, useSpring } from "motion/react";
import { stages } from "@/lib/stages";
import { CountUp, MaskReveal } from "./motion/core";

export default function Roadmap() {
  const done = stages.filter((s) => s.status === "done").length;
  const pct = Math.round((done / stages.length) * 100);
  const spineRef = useRef<HTMLOListElement>(null);
  const { scrollYProgress } = useScroll({ target: spineRef, offset: ["start 0.8", "end 0.55"] });
  const fill = useSpring(scrollYProgress, { stiffness: 120, damping: 28 });

  return (
    <section id="roadmap" className="chapter">
      <div className="wrap chapter-grid">
        <aside className="chapter-side">
          <span className="chapter-index">10</span>
          <span className="chapter-label">Roadmap</span>
          <p className="chapter-note">
            Every stage has explicit exit criteria, and a stage is only done when something runs.
          </p>
        </aside>

        <div className="chapter-main">
          <header className="chapter-head">
            <h2 className="chapter-title">
              <MaskReveal>Built in stages, each one runs.</MaskReveal>
            </h2>
            <p className="chapter-lede">
              {done} of {stages.length} stages are done, with explicit exit criteria for every one.
            </p>
          </header>

          <div className="roadmap-top">
            <div className="progress-num">
              <CountUp to={done} />
              <span> / {stages.length}</span>
            </div>
            <div className="progress">
              <div
                className="progress-bar"
                role="progressbar"
                aria-valuenow={done}
                aria-valuemin={0}
                aria-valuemax={stages.length}
                aria-label="Stages done"
              >
                <motion.span
                  className="progress-fill"
                  initial={{ scaleX: 0 }}
                  whileInView={{ scaleX: pct / 100 }}
                  viewport={{ once: true, amount: 0.6 }}
                  transition={{ duration: 1.4, ease: [0.22, 1, 0.36, 1] }}
                />
              </div>
              <span className="progress-label">
                {pct}% · {stages.length - done} stages open
              </span>
            </div>
          </div>

          <div className="spine-wrap">
            <span className="spine-line" aria-hidden="true">
              <motion.span className="spine-fill" style={{ scaleY: fill }} />
            </span>
            <ol className="spine" ref={spineRef}>
              {stages.map((s) => (
                <motion.li
                  key={s.n}
                  className={`stage is-${s.status.replace(" ", "-")}`}
                  initial={{ opacity: 0, y: 16 }}
                  whileInView={{ opacity: 1, y: 0 }}
                  viewport={{ once: true, amount: 0.6 }}
                  transition={{ duration: 0.5, ease: [0.22, 1, 0.36, 1] }}
                >
                  <span className="stage-n">{String(s.n).padStart(2, "0")}</span>
                  <div className="stage-main">
                    <div className="stage-top">
                      <h3>{s.name}</h3>
                      <span className="stage-status">{s.status}</span>
                    </div>
                    <p>{s.delivers}</p>
                  </div>
                </motion.li>
              ))}
            </ol>
          </div>
        </div>
      </div>
    </section>
  );
}
