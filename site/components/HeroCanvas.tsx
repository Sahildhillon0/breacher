"use client";

import { useEffect, useRef } from "react";

const TICKS = Array.from({ length: 72 }, (_, index) => {
  const angle = (index / 72) * Math.PI * 2;
  const long = index % 6 === 0;
  const r1 = 46.4;
  const r2 = long ? 43.6 : 45.1;
  return {
    x1: 50 + Math.cos(angle) * r1,
    y1: 50 + Math.sin(angle) * r1,
    x2: 50 + Math.cos(angle) * r2,
    y2: 50 + Math.sin(angle) * r2,
    long,
  };
});

/**
 * A sandbox boundary: a slowly rotating ring of points, with a handful of
 * "agent" points moving inside it and never leaving. Particles are clamped to
 * the circle's interior, which is the whole idea of the product in one visual.
 * An instrument ring around it turns slowly, like a dial.
 */
export default function HeroCanvas() {
  const ref = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    const canvas = ref.current;
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const reduce = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    let W = 0;
    let H = 0;
    let raf = 0;
    let t = 0;

    type Particle = {
      a: number; // angle
      r: number; // radius fraction 0..1
      va: number;
      vr: number;
      tone: 0 | 1 | 2;
      size: number;
    };

    let ring: Particle[] = [];
    let agents: Particle[] = [];
    let dust: Particle[] = [];

    function build() {
      ring = [];
      agents = [];
      dust = [];
      const R = Math.min(W, H) * 0.36;
      // the boundary
      const ringCount = Math.round(R * 1.4);
      for (let i = 0; i < ringCount; i++) {
        ring.push({
          a: (i / ringCount) * Math.PI * 2,
          r: 1 + (Math.random() - 0.5) * 0.012,
          va: 0.0004 + Math.random() * 0.0004,
          vr: 0,
          tone: Math.random() < 0.12 ? 1 : 0,
          size: 0.6 + Math.random() * 0.9,
        });
      }
      // agents inside
      for (let i = 0; i < 34; i++) {
        agents.push({
          a: Math.random() * Math.PI * 2,
          r: Math.random() * 0.92,
          va: (0.002 + Math.random() * 0.004) * (Math.random() < 0.5 ? -1 : 1),
          vr: (Math.random() - 0.5) * 0.004,
          tone: Math.random() < 0.1 ? 2 : Math.random() < 0.25 ? 1 : 0,
          size: 0.8 + Math.random() * 1.6,
        });
      }
      // dust outside
      for (let i = 0; i < 70; i++) {
        dust.push({
          a: Math.random() * Math.PI * 2,
          r: 1.05 + Math.random() * 0.5,
          va: (Math.random() - 0.5) * 0.001,
          vr: 0,
          tone: Math.random() < 0.2 ? 1 : 0,
          size: 0.5 + Math.random() * 1,
        });
      }
    }

    function resize() {
      const rect = canvas!.getBoundingClientRect();
      W = rect.width;
      H = rect.height;
      canvas!.width = Math.round(W * dpr);
      canvas!.height = Math.round(H * dpr);
      ctx!.setTransform(dpr, 0, 0, dpr, 0, 0);
      build();
      paint();
    }

    function toneColor(tone: number, alpha: number) {
      if (tone === 2) return `rgba(94,234,212,${alpha})`;
      if (tone === 1) return `rgba(212,162,78,${alpha})`;
      return `rgba(236,233,225,${alpha})`;
    }

    function paint() {
      if (!ctx) return;
      ctx.clearRect(0, 0, W, H);
      const cx = W / 2;
      const cy = H / 2;
      const R = Math.min(W, H) * 0.36;
      ctx.globalCompositeOperation = "lighter";

      // boundary ring, breathing
      const breath = 1 + Math.sin(t * 0.6) * 0.006;
      for (const p of ring) {
        const rr = R * p.r * breath;
        const x = cx + Math.cos(p.a) * rr;
        const y = cy + Math.sin(p.a) * rr;
        ctx.fillStyle = toneColor(p.tone, 0.32);
        ctx.fillRect(x, y, p.size, p.size);
      }

      // agents, connected to the boundary by faint spokes
      for (const p of agents) {
        const rr = R * p.r * breath;
        const x = cx + Math.cos(p.a) * rr;
        const y = cy + Math.sin(p.a) * rr;
        ctx.strokeStyle = toneColor(p.tone, 0.05);
        ctx.lineWidth = 0.5;
        ctx.beginPath();
        ctx.moveTo(x, y);
        ctx.lineTo(cx + Math.cos(p.a) * R * breath, cy + Math.sin(p.a) * R * breath);
        ctx.stroke();
        ctx.fillStyle = toneColor(p.tone, p.tone ? 0.7 : 0.55);
        ctx.fillRect(x, y, p.size, p.size);
      }

      // dust outside the boundary
      for (const p of dust) {
        const rr = R * p.r * breath;
        const x = cx + Math.cos(p.a) * rr;
        const y = cy + Math.sin(p.a) * rr;
        ctx.fillStyle = toneColor(p.tone, 0.16);
        ctx.fillRect(x, y, p.size, p.size);
      }
      ctx.globalCompositeOperation = "source-over";
    }

    function step() {
      t += 0.016;
      for (const p of ring) p.a += p.va;
      for (const p of dust) p.a += p.va;
      for (const p of agents) {
        p.a += p.va;
        p.r += p.vr;
        // the sandbox wall: agents bounce off the boundary, never cross it
        if (p.r > 0.94) {
          p.r = 0.94;
          p.vr = -Math.abs(p.vr);
        }
        if (p.r < 0.06) {
          p.r = 0.06;
          p.vr = Math.abs(p.vr);
        }
        if (Math.random() < 0.01) p.vr = (Math.random() - 0.5) * 0.004;
      }
      paint();
    }

    // Only draw while the figure is on screen, and at most ~30 fps: it is
    // decoration, and it should never compete with scrolling.
    let running = false;
    let lastFrame = 0;
    function frame(now: number) {
      raf = requestAnimationFrame(frame);
      if (now - lastFrame < 33) return;
      lastFrame = now;
      step();
    }
    function start() {
      if (running || reduce) return;
      running = true;
      raf = requestAnimationFrame(frame);
    }
    function stop() {
      running = false;
      cancelAnimationFrame(raf);
    }

    resize();
    window.addEventListener("resize", resize);
    const observer = new IntersectionObserver(
      ([entry]) => (entry.isIntersecting ? start() : stop()),
      { rootMargin: "80px" },
    );
    observer.observe(canvas);

    return () => {
      stop();
      observer.disconnect();
      window.removeEventListener("resize", resize);
    };
  }, []);

  return (
    <div className="hero-canvas-wrap" aria-hidden="true">
      <svg className="hero-orbit" viewBox="0 0 100 100">
        <circle className="orbit-dash" cx="50" cy="50" r="48.6" />
        {TICKS.map((tick, index) => (
          <line
            key={index}
            className={tick.long ? "orbit-tick is-long" : "orbit-tick"}
            x1={tick.x1}
            y1={tick.y1}
            x2={tick.x2}
            y2={tick.y2}
          />
        ))}
        <circle className="orbit-dot" cx="50" cy="1.4" r="0.85" />
      </svg>
      <canvas ref={ref} className="hero-canvas" />
    </div>
  );
}
