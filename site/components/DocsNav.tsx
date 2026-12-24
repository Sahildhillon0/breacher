"use client";

import Link from "next/link";
import { usePathname } from "next/navigation";
import { motion } from "motion/react";

export default function DocsNav({ pages }: { pages: { slug: string; title: string }[] }) {
  const path = usePathname();
  const entries = [{ slug: "", title: "Overview" }, ...pages];
  return (
    <nav className="docs-nav" aria-label="User guide">
      {entries.map((page) => {
        const href = page.slug ? `/docs/${page.slug}` : "/docs";
        const current = path === href;
        return (
          <Link key={href} href={href} className="docs-nav-link" aria-current={current ? "page" : undefined}>
            {current && (
              <motion.span
                layoutId="docs-nav-active"
                className="docs-nav-active"
                transition={{ type: "spring", stiffness: 380, damping: 34 }}
              />
            )}
            <span className="docs-nav-label">{page.title}</span>
          </Link>
        );
      })}
    </nav>
  );
}
