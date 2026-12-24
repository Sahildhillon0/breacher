"use client";

import { Fragment, useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import { modules } from "@/lib/modules";
import { MaskReveal } from "./motion/core";

const EASE = [0.22, 1, 0.36, 1] as const;

const flow: { label: string; accent?: boolean; fan?: string[] }[] = [
  { label: "you" },
  { label: "controller", accent: true },
  { label: "brain" },
  { label: "policy", accent: true },
  { label: "fan", fan: ["sandbox", "knowledge"] },
  { label: "db" },
  { label: "you" },
];

const nodeVariant = {
  hidden: { opacity: 0, y: 7 },
  show: { opacity: 1, y: 0, transition: { duration: 0.35 } },
};

export default function Modules() {
  const [active, setActive] = useState(2); // controller selected by default
  const current = modules[active];

  return (
    <section id="modules" className="chapter">
      <div className="wrap">
        <div className="chapter-grid">
          <aside className="chapter-side">
            <span className="chapter-index">01</span>
            <span className="chapter-label">Architecture</span>
            <p className="chapter-note">
              One cargo workspace, one crate per module, one shared contract between them.
            </p>
          </aside>

          <div className="chapter-main">
            <div className="chapter-head">
              <h2 className="chapter-title">
                <MaskReveal>
                  Eight modules.
                  <br />
                  One contract.
                </MaskReveal>
              </h2>
              <p className="chapter-lede">
                Want a new LLM provider? Touch <code>brain/</code>. Postgres instead of SQLite?{" "}
                <code>db/</code>. Notion instead of Obsidian? <code>knowledge/</code>. Nothing else moves.
              </p>
            </div>

            <div className="explorer">
              <div className="explorer-list" role="tablist" aria-label="Modules" aria-orientation="vertical">
                {modules.map((m, i) => (
                  <button
                    key={m.folder}
                    role="tab"
                    id={`mod-tab-${m.folder}`}
                    aria-selected={active === i}
                    aria-controls="mod-detail"
                    className={`explorer-item${active === i ? " is-active" : ""}`}
                    onClick={() => setActive(i)}
                  >
                    {active === i && (
                      <motion.span
                        layoutId="module-glow"
                        className="explorer-glow"
                        transition={{ type: "spring", stiffness: 400, damping: 34 }}
                      />
                    )}
                    <span className="explorer-index">{String(i + 1).padStart(2, "0")}</span>
                    <span className="explorer-name">{m.name}</span>
                    <span className="explorer-job">{m.job}</span>
                  </button>
                ))}
              </div>

              <div
                id="mod-detail"
                role="tabpanel"
                aria-labelledby={`mod-tab-${current.folder}`}
                className="explorer-detail-wrap"
              >
                <AnimatePresence mode="wait" initial={false}>
                  <motion.div
                    key={current.folder}
                    className="explorer-detail"
                    initial={{ opacity: 0, y: 12 }}
                    animate={{ opacity: 1, y: 0 }}
                    exit={{ opacity: 0, y: -8 }}
                    transition={{ duration: 0.25, ease: EASE }}
                  >
                    <span className="explorer-path">
                      {current.folder}/ · knows: {current.knows}
                    </span>
                    <h3 className="explorer-title">{current.name}</h3>
                    <p className="explorer-text">{current.detail}</p>
                    <div className="explorer-knows">
                      <span className="chip-label">depends on</span>
                      <span className="chip">
                        {current.knows === "nothing"
                          ? "nothing"
                          : current.knows.startsWith("everything")
                            ? "every module (wiring only)"
                            : "contracts"}
                      </span>
                    </div>
                  </motion.div>
                </AnimatePresence>
              </div>
            </div>

            <motion.div
              className="pipeline"
              aria-label="How one action flows through the modules"
              initial="hidden"
              whileInView="show"
              viewport={{ once: true, amount: 0.5 }}
              variants={{ show: { transition: { staggerChildren: 0.07 } } }}
            >
              {flow.map((node, i) => (
                <Fragment key={`${node.label}-${i}`}>
                  {i > 0 && (
                    <motion.span className="pipeline-arrow" variants={nodeVariant}>
                      →
                    </motion.span>
                  )}
                  {node.fan ? (
                    <motion.div className="pipeline-fan" variants={nodeVariant}>
                      {node.fan.map((label) => (
                        <span key={label} className="pipeline-node">
                          {label}
                        </span>
                      ))}
                    </motion.div>
                  ) : (
                    <motion.span
                      className={node.accent ? "pipeline-node is-accent" : "pipeline-node"}
                      variants={nodeVariant}
                    >
                      {node.label}
                    </motion.span>
                  )}
                </Fragment>
              ))}
              <motion.span className="pipeline-caption" variants={nodeVariant}>
                one action, start to finish · each hop only through contracts
              </motion.span>
            </motion.div>
          </div>
        </div>
      </div>
    </section>
  );
}
