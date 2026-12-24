"use client";

// The audit chain: each link lands in order, then a light runs along it.

import { useRef } from "react";
import { motion, useInView } from "motion/react";

type ChainNode = { label: string; detail: string };

export function ChainFlow({ nodes }: { nodes: ChainNode[] }) {
  const ref = useRef<HTMLDivElement>(null);
  const inView = useInView(ref, { once: true, amount: 0.4 });

  return (
    <div className="chain" ref={ref} aria-hidden="true">
      {nodes.map((node, index) => (
        <motion.span
          key={`${node.label}-${index}`}
          className={`chain-node${node.label === "SHA-256" ? " is-hash" : node.label === "seal" ? " is-seal" : ""}`}
          initial={{ opacity: 0, y: 14, scale: 0.97 }}
          animate={inView ? { opacity: 1, y: 0, scale: 1 } : undefined}
          transition={{ delay: index * 0.13, duration: 0.5, ease: [0.22, 1, 0.36, 1] }}
        >
          <b>{node.label}</b>
          <i>{node.detail}</i>
        </motion.span>
      ))}
      <span className="chain-sweep-clip" aria-hidden="true">
        <motion.span
          className="chain-sweep"
          animate={{ x: ["-120%", "560%"] }}
          transition={{ repeat: Infinity, duration: 4.6, ease: "linear", delay: 1.4 }}
        />
      </span>
    </div>
  );
}
