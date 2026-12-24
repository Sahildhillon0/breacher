"use client";

import { useRef } from "react";
import { motion, useReducedMotion, useScroll, useSpring, useTransform } from "motion/react";
import { ScrollWords } from "./motion/scroll-text";

export default function Manifesto({
  text,
  emphasis,
  cite,
}: {
  text: string;
  emphasis: string;
  cite: string;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const reduce = useReducedMotion();
  const { scrollYProgress } = useScroll({ target: ref, offset: ["start end", "end start"] });
  const rawY = useTransform(scrollYProgress, [0, 1], [40, -70]);
  const rawRotate = useTransform(scrollYProgress, [0, 1], [-4, 7]);
  const y = useSpring(rawY, { stiffness: 110, damping: 26, mass: 0.5 });
  const rotate = useSpring(rawRotate, { stiffness: 110, damping: 26, mass: 0.5 });

  return (
    <div className="manifesto" role="note" aria-label="Project motto" ref={ref}>
      <motion.span
        className="manifesto-n"
        aria-hidden="true"
        style={reduce ? undefined : { y, rotate }}
      >
        N
      </motion.span>
      <div className="wrap">
        <ScrollWords className="manifesto-quote" text={text} emphasis={emphasis} />
        <p className="manifesto-cite">{cite}</p>
      </div>
    </div>
  );
}
