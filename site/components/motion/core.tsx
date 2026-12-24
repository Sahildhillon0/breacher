"use client";

// Small motion primitives shared by every section. Each one is a client
// island: server components pass their rendered children through it, so the
// page keeps its server-rendered content and only the animation ships to the
// browser.

import { useEffect, useRef, type ReactNode } from "react";
import {
  animate,
  motion,
  useInView,
  useMotionValue,
  useReducedMotion,
  useScroll,
  useSpring,
  useTransform,
} from "motion/react";

const EASE = [0.22, 1, 0.36, 1] as const;
const SPRING = { stiffness: 240, damping: 24, mass: 0.5 } as const;

/* ------------------------------------------------------------------ */
/* Reveal: fade-and-rise when scrolled into view                        */
/* ------------------------------------------------------------------ */

type RevealAs =
  | "div"
  | "section"
  | "article"
  | "aside"
  | "header"
  | "p"
  | "span"
  | "li"
  | "tr"
  | "ul"
  | "ol"
  | "dl"
  | "dt"
  | "dd";

const TAGS = {
  div: motion.div,
  section: motion.section,
  article: motion.article,
  aside: motion.aside,
  header: motion.header,
  p: motion.p,
  span: motion.span,
  li: motion.li,
  tr: motion.tr,
  ul: motion.ul,
  ol: motion.ol,
  dl: motion.dl,
  dt: motion.dt,
  dd: motion.dd,
} as unknown as Record<RevealAs, typeof motion.div>;

export function Reveal({
  as = "div",
  delay = 0,
  y = 22,
  amount = 0.3,
  once = true,
  className,
  children,
}: {
  as?: RevealAs;
  delay?: number;
  y?: number;
  amount?: number;
  once?: boolean;
  className?: string;
  children: ReactNode;
}) {
  const Comp = TAGS[as];
  return (
    <Comp
      className={className}
      initial={{ opacity: 0, y }}
      whileInView={{ opacity: 1, y: 0 }}
      viewport={{ once, amount }}
      transition={{ duration: 0.7, delay, ease: EASE }}
    >
      {children}
    </Comp>
  );
}

/* ------------------------------------------------------------------ */
/* MaskReveal: the line rises out of a clipped band                     */
/* ------------------------------------------------------------------ */

export function MaskReveal({
  children,
  delay = 0,
  className,
}: {
  children: ReactNode;
  delay?: number;
  className?: string;
}) {
  return (
    <motion.span
      className={className ? `mask ${className}` : "mask"}
      initial="hidden"
      whileInView="show"
      viewport={{ once: true, amount: 0.5 }}
    >
      {/* The trigger is the outer mask: the inner line starts fully clipped, so
          observing the inner one would never see it in the viewport. */}
      <motion.span
        className="mask-inner"
        variants={{ hidden: { y: "108%" }, show: { y: "0%" } }}
        transition={{ duration: 0.95, delay, ease: EASE }}
      >
        {children}
      </motion.span>
    </motion.span>
  );
}

/* ------------------------------------------------------------------ */
/* SplitText: letter-by-letter entrance, one masked character each     */
/* ------------------------------------------------------------------ */

export function SplitText({
  text,
  className,
  delay = 0,
}: {
  text: string;
  className?: string;
  delay?: number;
}) {
  return (
    <span className={className}>
      <span className="sr-only">{text}</span>
      <span aria-hidden="true">
        {text.split("").map((char, index) => (
          <span className="split-char" key={`${char}-${index}`}>
            <motion.span
              className="split-inner"
              initial={{ y: "112%", rotate: 5 }}
              animate={{ y: "0%", rotate: 0 }}
              transition={{ duration: 1.05, delay: delay + index * 0.055, ease: EASE }}
            >
              {char === " " ? "\u00A0" : char}
            </motion.span>
          </span>
        ))}
      </span>
    </span>
  );
}

/* ------------------------------------------------------------------ */
/* Magnetic: the element leans toward the pointer                       */
/* ------------------------------------------------------------------ */

export function Magnetic({
  children,
  strength = 0.3,
  className,
}: {
  children: ReactNode;
  strength?: number;
  className?: string;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const reduce = useReducedMotion();
  const rawX = useMotionValue(0);
  const rawY = useMotionValue(0);
  const x = useSpring(rawX, SPRING);
  const y = useSpring(rawY, SPRING);
  const reset = () => {
    rawX.set(0);
    rawY.set(0);
  };

  return (
    <motion.div
      ref={ref}
      className={className ? `magnetic ${className}` : "magnetic"}
      style={{ x, y }}
      onPointerMove={(event) => {
        if (reduce || event.pointerType !== "mouse" || !ref.current) return;
        const rect = ref.current.getBoundingClientRect();
        rawX.set((event.clientX - (rect.left + rect.width / 2)) * strength);
        rawY.set((event.clientY - (rect.top + rect.height / 2)) * strength);
      }}
      onPointerLeave={reset}
      onBlur={reset}
    >
      {children}
    </motion.div>
  );
}

/* ------------------------------------------------------------------ */
/* CountUp: the number counts to its value when seen                    */
/* ------------------------------------------------------------------ */

export function CountUp({
  to,
  from = 0,
  duration = 1.6,
  className,
}: {
  to: number;
  from?: number;
  duration?: number;
  className?: string;
}) {
  const ref = useRef<HTMLSpanElement>(null);
  const inView = useInView(ref, { once: true, amount: 0.6 });
  const count = useMotionValue(from);
  const text = useTransform(count, (value) => String(Math.round(value)));

  useEffect(() => {
    if (!inView) return;
    const controls = animate(count, to, { duration, ease: EASE });
    return () => controls.stop();
  }, [inView, count, to, duration]);

  return (
    <motion.span ref={ref} className={className}>
      {text}
    </motion.span>
  );
}

/* ------------------------------------------------------------------ */
/* Parallax: content drifts against the scroll                         */
/* ------------------------------------------------------------------ */

export function Parallax({
  children,
  speed = 40,
  className,
}: {
  children: ReactNode;
  speed?: number;
  className?: string;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const reduce = useReducedMotion();
  const { scrollYProgress } = useScroll({ target: ref, offset: ["start end", "end start"] });
  const raw = useTransform(scrollYProgress, [0, 1], [speed, -speed]);
  const y = useSpring(raw, { stiffness: 120, damping: 28, mass: 0.4 });

  return (
    <motion.div ref={ref} className={className} style={reduce ? undefined : { y }}>
      {children}
    </motion.div>
  );
}
