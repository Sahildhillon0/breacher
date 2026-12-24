"use client";

// Ambient motion around the whole page: the reduced-motion policy, the top
// scroll bar, the pointer glow and the section rail.

import { useEffect, type ReactNode } from "react";
import { motion, MotionConfig, useMotionValue, useReducedMotion, useScroll, useSpring } from "motion/react";
import { useSectionSpy } from "@/lib/use-section-spy";

export function MotionProvider({ children }: { children: ReactNode }) {
  // "user" honours prefers-reduced-motion everywhere, including inside every
  // motion component on the page.
  return <MotionConfig reducedMotion="user">{children}</MotionConfig>;
}

export function ScrollProgress() {
  const { scrollYProgress } = useScroll();
  const scaleX = useSpring(scrollYProgress, { stiffness: 160, damping: 30, restDelta: 0.001 });
  return <motion.div className="scroll-progress" style={{ scaleX }} aria-hidden="true" />;
}

export function CursorGlow() {
  const reduce = useReducedMotion();
  const x = useMotionValue(-600);
  const y = useMotionValue(-600);
  const smoothX = useSpring(x, { stiffness: 50, damping: 18, mass: 0.6 });
  const smoothY = useSpring(y, { stiffness: 50, damping: 18, mass: 0.6 });

  useEffect(() => {
    const move = (event: PointerEvent) => {
      x.set(event.clientX);
      y.set(event.clientY);
    };
    window.addEventListener("pointermove", move, { passive: true });
    return () => window.removeEventListener("pointermove", move);
  }, [x, y]);

  if (reduce) return null;

  return <motion.div className="cursor-glow" style={{ x: smoothX, y: smoothY }} aria-hidden="true" />;
}

export function SectionRail({ sections }: { sections: { id: string; label: string }[] }) {
  const active = useSectionSpy(sections);

  return (
    <nav className="section-rail" aria-label="Sections of this page">
      {sections.map((section) => {
        const isActive = active === section.id;
        return (
          <a
            key={section.id}
            href={`#${section.id}`}
            className={`section-rail-link${isActive ? " is-active" : ""}`}
            aria-current={isActive ? "true" : undefined}
          >
            <span className="section-rail-label">{section.label}</span>
            <span className="section-rail-dot">
              {isActive && (
                <motion.span
                  layoutId="section-rail-ring"
                  className="section-rail-ring"
                  transition={{ type: "spring", stiffness: 350, damping: 30 }}
                />
              )}
            </span>
          </a>
        );
      })}
    </nav>
  );
}
