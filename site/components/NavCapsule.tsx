"use client";

import { useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import { useSectionSpy } from "@/lib/use-section-spy";

const links = [
  ["#modules", "Modules"],
  ["#features", "Features"],
  ["#modes", "Modes"],
  ["#policy", "Policy"],
  ["#audit", "Audit"],
  ["#accounts", "Accounts"],
  ["#integrations", "Knowledge"],
  ["#extend", "Extend"],
  ["#roadmap", "Roadmap"],
  ["#install", "Install"],
] as const;

const spySections = links.map(([href]) => ({ id: href.slice(1) }));

const EASE = [0.22, 1, 0.36, 1] as const;

export default function NavCapsule() {
  const [open, setOpen] = useState(false);
  const active = useSectionSpy(spySections, 0.25) ?? "modules";

  const linkRow = (withPill: boolean) =>
    links.map(([href, label]) => {
      const isActive = active === href.slice(1);
      return (
        <a
          key={href}
          href={href}
          className="capsule-link"
          aria-current={isActive ? "true" : undefined}
          onClick={() => setOpen(false)}
        >
          {withPill && isActive && (
            <motion.span
              layoutId="capsule-pill"
              className="nav-pill"
              transition={{ type: "spring", stiffness: 350, damping: 30 }}
            />
          )}
          <span className="capsule-link-label">{label}</span>
        </a>
      );
    });

  return (
    <header className="capsule-wrap">
      <nav className="capsule" aria-label="Breacher sections">
        <a className="capsule-brand" href="#top" aria-label="Breacher home">
          <span className="capsule-glyph" aria-hidden="true">
            N
          </span>
          <span className="capsule-word">BREACHER</span>
        </a>

        <div className="capsule-links capsule-links-desktop">
          {linkRow(true)}
          <a href="/docs" className="capsule-link">
            <span className="capsule-link-label">Docs</span>
          </a>
        </div>

        <motion.a
          className="capsule-cta"
          href="#install"
          whileHover={{ scale: 1.04 }}
          whileTap={{ scale: 0.96 }}
        >
          Get started
        </motion.a>

        <button
          className="capsule-burger"
          aria-label={open ? "Close menu" : "Open menu"}
          aria-expanded={open}
          onClick={() => setOpen((value) => !value)}
        >
          <motion.span animate={open ? { rotate: 45, y: 0 } : { rotate: 0, y: -3 }} />
          <motion.span animate={open ? { rotate: -45, y: 0 } : { rotate: 0, y: 3 }} />
        </button>
      </nav>

      <AnimatePresence>
        {open && (
          <motion.div
            className="capsule-menu"
            initial={{ opacity: 0, y: -10, scale: 0.98 }}
            animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: -8, scale: 0.98 }}
            transition={{ duration: 0.22, ease: EASE }}
          >
            {linkRow(false)}
            <a href="/docs" className="capsule-link" onClick={() => setOpen(false)}>
              Docs
            </a>
          </motion.div>
        )}
      </AnimatePresence>
    </header>
  );
}
