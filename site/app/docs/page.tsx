import type { Metadata } from "next";
import Link from "next/link";
import { listDocs, renderDoc } from "@/lib/docs";
import { Reveal } from "@/components/motion/core";

export const metadata: Metadata = {
  title: "User guide · Breacher",
  description: "Install Breacher, set up a model, and learn its modes, policy, audit, editor and CI use.",
};

export default function DocsIndex() {
  const index = renderDoc("index");
  const intro = index?.html.split("<h2")[0] ?? "";
  return (
    <article className="docs-article">
      <div dangerouslySetInnerHTML={{ __html: intro }} />
      <ul className="docs-cards">
        {listDocs().map((page, i) => (
          <Reveal as="li" key={page.slug} className="docs-card-item" delay={(i % 4) * 0.05}>
            <Link href={`/docs/${page.slug}`} className="docs-card">
              <span className="docs-card-title">{page.title}</span>
              <span className="docs-card-summary">{page.summary}</span>
            </Link>
          </Reveal>
        ))}
      </ul>
    </article>
  );
}
