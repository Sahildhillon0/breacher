"use client";

import { useState, type ReactNode } from "react";
import { AnimatePresence, motion } from "motion/react";
import { keyMap, modes } from "@/lib/modes";
import { MaskReveal, Reveal } from "./motion/core";

const tags: Record<string, string[]> = {
  Ask: ["prompt per action", "y allows", "esc refuses"],
  Plan: ["read-only", "one plan, one approval", "stale step stops the run"],
  Auto: ["default everywhere", "still asks for secrets", "still asks for AGENTS.md"],
  LOCKED: ["talk and read only", "writes denied", "no prompt"],
};

const tone: Record<string, string> = { Ask: "ask", Plan: "plan", Auto: "auto", LOCKED: "locked" };

const previews: Record<string, ReactNode> = {
  Ask: (
    <>
      <p className="mp-line mp-dim">┌ Approve action? ─────────────────</p>
      <p className="mp-line">
        <span className="mp-key">exec</span> rm -rf build/
      </p>
      <p className="mp-line">
        <span className="mp-key">why</span> &quot;clean before rebuild&quot;
      </p>
      <p className="mp-line mp-actions">
        <b>[y]</b> allow <b>[n]</b> deny <b>[a]</b> allow all rm
      </p>
      <p className="mp-line mp-dim">└──────────────────────────────────┘</p>
    </>
  ),
  Plan: (
    <>
      <p className="mp-line mp-dim">plan · 3 steps · nothing run yet</p>
      <p className="mp-line">
        <span className="mp-n">1</span> patch <span className="mp-ok">db/src/store.rs</span>{" "}
        <span className="mp-add">+12</span> <span className="mp-del">−4</span>
      </p>
      <p className="mp-line">
        <span className="mp-n">2</span> exec cargo test -p breacher-db
      </p>
      <p className="mp-line">
        <span className="mp-n">3</span> patch <span className="mp-ok">CHANGELOG.md</span>{" "}
        <span className="mp-add">+2</span>
      </p>
      <p className="mp-line mp-actions">
        <b>[a]</b> approve <b>[e]</b> edit <b>[d]</b> drop <b>[f]</b> feedback
      </p>
    </>
  ),
  Auto: (
    <>
      <p className="mp-line">
        <span className="mp-ok">●</span> Ran&nbsp; cargo test -p breacher-db <span className="mp-auto">auto</span>{" "}
        <span className="mp-meta">3.2s</span>
      </p>
      <p className="mp-line mp-indent mp-dim">exit 0 · all green</p>
      <p className="mp-line">
        <span className="mp-ok">✓</span> Wrote memory note <span className="mp-auto">auto</span>{" "}
        <span className="mp-meta">12ms</span>
      </p>
      <p className="mp-line">
        <span className="mp-ask">?</span> Read <span className="mp-ok">.env</span>{" "}
        <span className="mp-meta">asks anyway · secret file</span>
      </p>
      <p className="mp-line mp-dim">› waiting for you…</p>
    </>
  ),
  LOCKED: (
    <>
      <p className="mp-line">
        <span className="mp-deny">✗</span> Denied&nbsp; exec rm -rf build/
      </p>
      <p className="mp-line mp-indent mp-dim">LOCKED: writes and commands are refused</p>
      <p className="mp-line">
        <span className="mp-ok">○</span> Read&nbsp; Cargo.toml <span className="mp-meta">allowed · 2ms</span>
      </p>
      <p className="mp-line">
        <span className="mp-ok">○</span> Read&nbsp; notes/todo.md <span className="mp-meta">allowed · 1ms</span>
      </p>
      <p className="mp-line mp-dim">no prompt will open in this mode</p>
    </>
  ),
};

export default function Modes() {
  const [active, setActive] = useState(2); // Auto, the default
  const m = modes[active];

  return (
    <section id="modes" className="chapter">
      <div className="wrap">
        <div className="chapter-grid">
          <aside className="chapter-side">
            <span className="chapter-index">03</span>
            <span className="chapter-label">Modes &amp; approvals</span>
            <p className="chapter-note">The mode decides when Breacher asks before the agent acts.</p>
          </aside>

          <div className="chapter-main">
            <div className="chapter-head">
              <h2 className="chapter-title">
                <MaskReveal>You decide when it asks.</MaskReveal>
              </h2>
              <p className="chapter-lede">
                Every session starts in <b>Auto</b>, and the status line always shows the current mode.
              </p>
            </div>

            <div className="modes-console">
              <div className="modes-rail" role="tablist" aria-label="Agent modes" aria-orientation="vertical">
                {modes.map((mode, i) => {
                  const isActive = active === i;
                  return (
                    <button
                      key={mode.name}
                      role="tab"
                      aria-selected={isActive}
                      className={`mode-row tone-${tone[mode.name]}${isActive ? " is-active" : ""}`}
                      onClick={() => setActive(i)}
                    >
                      {isActive && (
                        <motion.span
                          layoutId="mode-row-bg"
                          className="mode-row-bg"
                          transition={{ type: "spring", stiffness: 400, damping: 34 }}
                        />
                      )}
                      <span className="mode-row-n">{String(i + 1).padStart(2, "0")}</span>
                      <span className="mode-row-name">{mode.name}</span>
                      <span className="mode-row-key">{mode.key === "default" ? "default" : mode.key}</span>
                    </button>
                  );
                })}
              </div>

              <AnimatePresence mode="wait" initial={false}>
                <motion.div
                  key={m.name}
                  className={`mode-stage tone-${tone[m.name]}`}
                  initial={{ opacity: 0, y: 12 }}
                  animate={{ opacity: 1, y: 0 }}
                  exit={{ opacity: 0, y: -10 }}
                  transition={{ duration: 0.25, ease: [0.22, 1, 0.36, 1] }}
                >
                  <div className="mode-stage-head">
                    <span className="mode-stage-name">{m.name}</span>
                    <span className="mode-stage-badge">
                      {m.key === "default" ? "the default" : `switch · ${m.key}`}
                    </span>
                  </div>
                  <p className="mode-stage-body">{m.body}</p>
                  <div className="mode-preview">{previews[m.name]}</div>
                  <div className="mode-tags">
                    {tags[m.name].map((t) => (
                      <span key={t} className="chip">
                        {t}
                      </span>
                    ))}
                  </div>
                </motion.div>
              </AnimatePresence>
            </div>

            <div className="two-col">
              <Reveal className="panel" delay={0.05}>
                <h3 className="panel-title">What still asks in Auto</h3>
                <ul className="tight">
                  <li>Reading .env and similar secret files.</li>
                  <li>Commands your policy lists under ask_commands.</li>
                  <li>Every action while your policy has a problem (bad TOML, unknown key, unclosed block).</li>
                  <li>Changes the agent made to AGENTS.md, until you accept them in ctrl+p.</li>
                </ul>
              </Reveal>
              <Reveal className="panel" delay={0.12}>
                <h3 className="panel-title">What never asks, it&apos;s refused</h3>
                <ul className="tight">
                  <li>Edits under a protect path, mounted read-only in the sandbox.</li>
                  <li>Tools and sources blocked by deny_tools or never_send.</li>
                  <li>Anything in LOCKED mode that writes or runs.</li>
                </ul>
              </Reveal>
            </div>

            <Reveal className="panel panel-gap" delay={0.05}>
              <h3 className="panel-title">Keys a newcomer needs</h3>
              <div className="keys">
                {keyMap.map(([k, v]) => (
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
    </section>
  );
}
