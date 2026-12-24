"use client";

// A paragraph that lights up word by word as it crosses the viewport.

import { useRef } from "react";
import { motion, useReducedMotion, useScroll, useTransform, type MotionValue } from "motion/react";

export function ScrollWords({
  text,
  emphasis,
  className,
}: {
  text: string;
  emphasis?: string;
  className?: string;
}) {
  const ref = useRef<HTMLParagraphElement>(null);
  const reduce = useReducedMotion();
  const { scrollYProgress } = useScroll({ target: ref, offset: ["start 0.85", "end 0.45"] });
  const words = [
    ...text
      .split(/\s+/)
      .filter(Boolean)
      .map((word) => ({ word, em: false })),
    ...(emphasis
      ? emphasis
          .split(/\s+/)
          .filter(Boolean)
          .map((word) => ({ word, em: true }))
      : []),
  ];

  return (
    <p ref={ref} className={className}>
      {words.map(({ word, em }, index) =>
        reduce ? (
          <span key={`${word}-${index}`} className={em ? "scroll-word is-em" : "scroll-word"}>
            {word}{" "}
          </span>
        ) : (
          <Word
            key={`${word}-${index}`}
            progress={scrollYProgress}
            range={[index / words.length, (index + 1) / words.length]}
            em={em}
          >
            {word}
          </Word>
        ),
      )}
    </p>
  );
}

function Word({
  progress,
  range,
  em,
  children,
}: {
  progress: MotionValue<number>;
  range: [number, number];
  em: boolean;
  children: string;
}) {
  const opacity = useTransform(progress, range, [0.16, 1]);
  return (
    <motion.span className={em ? "scroll-word is-em" : "scroll-word"} style={{ opacity }}>
      {children}{" "}
    </motion.span>
  );
}
