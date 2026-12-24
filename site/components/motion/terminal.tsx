"use client";

// The terminal mock, played back line by line (replayable), and a command
// that types itself once it is on screen.

import { useEffect, useRef, useState } from "react";
import { motion, useInView, useReducedMotion } from "motion/react";

type TerminalLine = { kind: "user" | "act" | "ok" | "think"; text: string; meta?: string };

const list = {
  hidden: {},
  show: { transition: { staggerChildren: 0.3, delayChildren: 0.1 } },
};
const item = {
  hidden: { opacity: 0, y: 7 },
  show: { opacity: 1, y: 0, transition: { duration: 0.35, ease: "easeOut" as const } },
};
const caret = {
  hidden: { opacity: 0 },
  show: { opacity: 1, transition: { duration: 0.2 } },
};

export function TerminalPlay({
  title,
  lines,
  status,
  ariaLabel,
}: {
  title: string;
  lines: TerminalLine[];
  status: string[];
  ariaLabel: string;
}) {
  const [run, setRun] = useState(0);

  return (
    <div className="terminal" role="img" aria-label={ariaLabel}>
      <div className="terminal-bar">
        <span className="t-dot" />
        <span className="t-dot" />
        <span className="t-dot" />
        <span className="t-title">{title}</span>
        <button
          type="button"
          className="terminal-replay"
          onClick={() => setRun((value) => value + 1)}
          aria-label="Replay the animation"
        >
          replay ↻
        </button>
      </div>

      <div className="terminal-body">
        <motion.div
          key={run}
          variants={list}
          initial="hidden"
          whileInView="show"
          viewport={{ once: true, amount: 0.35 }}
          className="t-lines"
        >
          {lines.map((line, index) => (
            <motion.div key={index} variants={item} className={`t-line t-${line.kind}`}>
              {line.kind === "user" && <span className="t-prompt">›</span>}
              {line.kind === "act" && <span className="t-mark">▸</span>}
              {line.kind === "ok" && <span className="t-mark t-mark-ok">✓</span>}
              {line.kind === "think" && <span className="t-mark">…</span>}
              <span className="t-text">{line.text}</span>
              {line.meta && <span className="t-meta">{line.meta}</span>}
            </motion.div>
          ))}
          <motion.div variants={caret} className="t-line t-input">
            <span className="t-prompt">›</span>
            <span className="t-caret" />
          </motion.div>
        </motion.div>
      </div>

      <div className="terminal-status">
        {status.map((entry, index) => (
          <motion.span
            key={entry}
            initial={{ opacity: 0 }}
            whileInView={{ opacity: 1 }}
            viewport={{ once: true }}
            transition={{ delay: 0.7 + index * 0.1, duration: 0.4 }}
          >
            {entry}
          </motion.span>
        ))}
      </div>
    </div>
  );
}

export function TypeLine({
  text,
  className,
  speed = 26,
  startDelay = 0,
  caret = true,
}: {
  text: string;
  className?: string;
  speed?: number;
  startDelay?: number;
  caret?: boolean;
}) {
  const ref = useRef<HTMLSpanElement>(null);
  const inView = useInView(ref, { once: true, amount: 0.8 });
  const reduce = useReducedMotion();
  const [shown, setShown] = useState(0);

  useEffect(() => {
    if (!inView) return;
    if (reduce) {
      setShown(text.length);
      return;
    }
    let index = 0;
    let timer = setTimeout(function tick() {
      index += 1;
      setShown(index);
      if (index < text.length) timer = setTimeout(tick, speed);
    }, startDelay);
    return () => clearTimeout(timer);
  }, [inView, text, speed, startDelay, reduce]);

  return (
    <span ref={ref} className={className}>
      <span aria-hidden="true">
        {text.slice(0, shown)}
        {caret && <span className="type-caret" />}
      </span>
      <span className="sr-only">{text}</span>
    </span>
  );
}
