"use client";

// A code block whose lines arrive one after another, like a file being read.

import { useRef } from "react";
import { motion, useInView } from "motion/react";

export function StaggerCode({ code, className }: { code: string; className?: string }) {
  const ref = useRef<HTMLElement>(null);
  const inView = useInView(ref, { once: true, amount: 0.3 });
  const lines = code.split("\n");

  return (
    <code ref={ref} className={className}>
      {lines.map((line, index) => (
        <motion.span
          key={index}
          className="code-line"
          initial={{ opacity: 0 }}
          animate={inView ? { opacity: 1 } : undefined}
          transition={{ delay: 0.05 + index * 0.04, duration: 0.35 }}
        >
          {line || " "}
          {"\n"}
        </motion.span>
      ))}
    </code>
  );
}
