"use client";

// Which section is in the reading band? Shared by the nav capsule and the
// section rail. Scans are throttled to ~8/s (each one measures every section),
// and a trailing scan always runs so a quick jump never leaves a stale state.

import { useEffect, useState } from "react";

export function useSectionSpy(sections: { id: string }[], band = 0.3): string | null {
  const [active, setActive] = useState<string | null>(null);

  useEffect(() => {
    let ticking = false;
    let lastRun = 0;
    let timer: number | undefined;
    let cancelled = false;

    const scan = () => {
      if (cancelled) return;
      const line = window.innerHeight * band;
      let best: string | null = null;
      let bestDistance = Infinity;
      for (const section of sections) {
        const element = document.getElementById(section.id);
        if (!element) continue;
        const rect = element.getBoundingClientRect();
        if (rect.bottom < 0 || rect.top > window.innerHeight) continue;
        const distance = Math.abs(rect.top - line);
        if (distance < bestDistance) {
          bestDistance = distance;
          best = section.id;
        }
      }
      setActive(best);
    };

    const onScroll = () => {
      if (ticking) return;
      ticking = true;
      const wait = Math.max(0, 120 - (performance.now() - lastRun));
      timer = window.setTimeout(() => {
        ticking = false;
        lastRun = performance.now();
        requestAnimationFrame(scan);
      }, wait);
    };

    onScroll();
    window.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      cancelled = true;
      if (timer) window.clearTimeout(timer);
      window.removeEventListener("scroll", onScroll);
    };
  }, [sections, band]);

  return active;
}
