"use client";

// An endless strip that drifts on its own and eases to a stop under the
// pointer. The content is rendered twice; the offset wraps at the width of
// one copy, so the seam is never visible.

import { useEffect, useRef, useState } from "react";
import {
  motion,
  useAnimationFrame,
  useMotionValue,
  useReducedMotion,
  useSpring,
  useTransform,
} from "motion/react";

type MarqueeItem = string | { text: string; accent?: boolean };

export function Marquee({
  items,
  speed = 40,
  className,
}: {
  items: MarqueeItem[];
  speed?: number;
  className?: string;
}) {
  const groupRef = useRef<HTMLDivElement>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const visibleRef = useRef(true);
  const widthRef = useRef(0);
  const [width, setWidth] = useState(0);
  const reduce = useReducedMotion();
  const x = useMotionValue(0);
  const velocity = useMotionValue(speed);
  const smoothVelocity = useSpring(velocity, { stiffness: 60, damping: 24 });

  const wrapped = useTransform(x, (value) => {
    const copyWidth = widthRef.current;
    if (!copyWidth) return value;
    return (((value % copyWidth) + copyWidth) % copyWidth) - copyWidth;
  });

  useEffect(() => {
    const element = groupRef.current;
    if (!element) return;
    const measure = () => {
      widthRef.current = element.offsetWidth;
      setWidth(element.offsetWidth);
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  // Drift only while the strip is on screen.
  useEffect(() => {
    const element = rootRef.current;
    if (!element) return;
    const observer = new IntersectionObserver(
      ([entry]) => {
        visibleRef.current = entry.isIntersecting;
      },
      { rootMargin: "100px" },
    );
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  useAnimationFrame((_, delta) => {
    if (!visibleRef.current || reduce || width === 0) return;
    x.set(x.get() - smoothVelocity.get() * (delta / 1000));
  });

  return (
    <div
      ref={rootRef}
      className={className ? `marquee ${className}` : "marquee"}
      onPointerEnter={(event) => {
        if (event.pointerType === "mouse") velocity.set(0);
      }}
      onPointerLeave={() => velocity.set(speed)}
    >
      <motion.div className="marquee-track" style={{ x: wrapped }}>
        {[0, 1].map((copy) => (
          <div
            className="marquee-group"
            ref={copy === 0 ? groupRef : undefined}
            key={copy}
            aria-hidden={copy === 1 ? "true" : undefined}
          >
            {items.map((item, index) => {
              const { text, accent } = typeof item === "string" ? { text: item, accent: false } : item;
              return (
                <span key={`${copy}-${index}`} className={accent ? "marquee-item is-accent" : "marquee-item"}>
                  {text}
                </span>
              );
            })}
          </div>
        ))}
      </motion.div>
    </div>
  );
}
