"use client";

// Surfaces that react to the pointer: a card that tilts with a spotlight,
// and a copy button with a springy state change.

import { useEffect, useRef, useState, type ReactNode } from "react";
import {
  AnimatePresence,
  motion,
  useMotionTemplate,
  useMotionValue,
  useReducedMotion,
  useSpring,
} from "motion/react";

const SPRING = { stiffness: 180, damping: 20, mass: 0.6 } as const;
const EASE = [0.22, 1, 0.36, 1] as const;

export function TiltCard({
  children,
  className,
  max = 5,
  delay = 0,
}: {
  children: ReactNode;
  className?: string;
  max?: number;
  delay?: number;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const reduce = useReducedMotion();
  const rawRotateX = useMotionValue(0);
  const rawRotateY = useMotionValue(0);
  const rotateX = useSpring(rawRotateX, SPRING);
  const rotateY = useSpring(rawRotateY, SPRING);
  const spotX = useMotionValue(50);
  const spotY = useMotionValue(50);
  const glow = useMotionTemplate`radial-gradient(340px circle at ${spotX}% ${spotY}%, rgba(212, 162, 78, 0.12), transparent 70%)`;

  const reset = () => {
    rawRotateX.set(0);
    rawRotateY.set(0);
  };

  return (
    <motion.div
      ref={ref}
      className={className ? `tilt ${className}` : "tilt"}
      initial={{ opacity: 0, y: 26 }}
      whileInView={{ opacity: 1, y: 0 }}
      viewport={{ once: true, amount: 0.3 }}
      transition={{ duration: 0.7, delay, ease: EASE }}
      onPointerMove={(event) => {
        if (reduce || event.pointerType !== "mouse" || !ref.current) return;
        const rect = ref.current.getBoundingClientRect();
        const px = (event.clientX - rect.left) / rect.width;
        const py = (event.clientY - rect.top) / rect.height;
        spotX.set(px * 100);
        spotY.set(py * 100);
        rawRotateY.set((px - 0.5) * 2 * max);
        rawRotateX.set(-(py - 0.5) * 2 * max);
      }}
      onPointerLeave={reset}
      style={{ rotateX, rotateY, transformPerspective: 1100 }}
    >
      <motion.span className="tilt-glow" aria-hidden="true" style={{ background: glow }} />
      {children}
    </motion.div>
  );
}

export function CopyButton({
  text,
  alwaysVisible = false,
  className,
}: {
  text: string;
  alwaysVisible?: boolean;
  className?: string;
}) {
  const [copied, setCopied] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(
    () => () => {
      if (timer.current) clearTimeout(timer.current);
    },
    [],
  );

  const copy = async () => {
    let ok = false;
    if (navigator.clipboard?.writeText) {
      try {
        await navigator.clipboard.writeText(text);
        ok = true;
      } catch {
        ok = false;
      }
    }
    if (!ok) {
      const area = document.createElement("textarea");
      area.value = text;
      area.setAttribute("readonly", "");
      area.style.position = "fixed";
      area.style.top = "-1000px";
      area.style.opacity = "0";
      document.body.appendChild(area);
      area.select();
      try {
        ok = document.execCommand("copy");
      } catch {
        ok = false;
      }
      area.remove();
    }
    if (!ok) return;
    setCopied(true);
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => setCopied(false), 1600);
  };

  return (
    <button
      type="button"
      className={`copy-btn${alwaysVisible ? " is-visible" : ""}${className ? ` ${className}` : ""}`}
      onClick={copy}
      aria-label={copied ? "Copied" : `Copy: ${text}`}
    >
      <AnimatePresence mode="wait" initial={false}>
        <motion.span
          key={copied ? "yes" : "no"}
          initial={{ opacity: 0, y: 5 }}
          animate={{ opacity: 1, y: 0 }}
          exit={{ opacity: 0, y: -5 }}
          transition={{ duration: 0.16 }}
        >
          {copied ? "copied ✓" : "copy"}
        </motion.span>
      </AnimatePresence>
    </button>
  );
}
