"use client";

// Motion for the user guide: page entrances, a reading progress bar and the
// on-page table of contents with its sliding marker.

import { useEffect, useState } from "react";
import { motion, useScroll, useSpring } from "motion/react";

export function PageTransition({ children }: { children: React.ReactNode }) {
  return (
    <motion.div
      initial={{ opacity: 0, y: 14 }}
      animate={{ opacity: 1, y: 0 }}
      transition={{ duration: 0.5, ease: [0.22, 1, 0.36, 1] }}
    >
      {children}
    </motion.div>
  );
}

export function ReadingProgress() {
  const { scrollYProgress } = useScroll();
  const scaleX = useSpring(scrollYProgress, { stiffness: 140, damping: 28, restDelta: 0.001 });
  return <motion.span className="docs-progress" style={{ scaleX }} aria-hidden="true" />;
}

export type TocHeading = { id: string; text: string; depth: number };

export function DocsToc({ headings }: { headings: TocHeading[] }) {
  const [active, setActive] = useState<string | null>(headings[0]?.id ?? null);

  useEffect(() => {
    let ticking = false;
    const update = () => {
      ticking = false;
      const band = 140;
      let current: string | null = headings[0]?.id ?? null;
      for (const heading of headings) {
        const element = document.getElementById(heading.id);
        if (!element) continue;
        if (element.getBoundingClientRect().top <= band) current = heading.id;
      }
      setActive(current);
    };
    const onScroll = () => {
      if (ticking) return;
      ticking = true;
      requestAnimationFrame(update);
    };
    update();
    window.addEventListener("scroll", onScroll, { passive: true });
    window.addEventListener("resize", onScroll);
    return () => {
      window.removeEventListener("scroll", onScroll);
      window.removeEventListener("resize", onScroll);
    };
  }, [headings]);

  if (headings.length < 2) return null;

  return (
    <nav className="docs-toc" aria-label="On this page">
      <span className="docs-toc-title">On this page</span>
      {headings.map((heading) => {
        const isActive = active === heading.id;
        return (
          <a
            key={heading.id}
            href={`#${heading.id}`}
            className="docs-toc-link"
            aria-current={isActive ? "location" : undefined}
          >
            {isActive && (
              <motion.span
                layoutId="docs-toc-marker"
                className="docs-toc-marker"
                transition={{ type: "spring", stiffness: 380, damping: 34 }}
              />
            )}
            <span className={heading.depth > 2 ? "docs-toc-sub" : "docs-toc-label"}>{heading.text}</span>
          </a>
        );
      })}
    </nav>
  );
}
