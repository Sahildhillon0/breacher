import type { Metadata } from "next";
import Link from "next/link";
import { notFound } from "next/navigation";
import { docHeadings, listDocs, renderDoc } from "@/lib/docs";
import { DocsToc } from "@/components/motion/docs";

// Every page is made at build time from docs/*.md; any other slug is a 404.
export const dynamicParams = false;

export function generateStaticParams() {
  return listDocs().map((page) => ({ slug: page.slug }));
}

export async function generateMetadata({ params }: { params: Promise<{ slug: string }> }): Promise<Metadata> {
  const { slug } = await params;
  const page = listDocs().find((p) => p.slug === slug);
  return { title: `${page?.title ?? "Docs"} · Breacher`, description: page?.summary };
}

export default async function DocPage({ params }: { params: Promise<{ slug: string }> }) {
  const { slug } = await params;
  const doc = renderDoc(slug);
  if (!doc) notFound();
  const pages = listDocs();
  const index = pages.findIndex((page) => page.slug === slug);
  const previous = index > 0 ? pages[index - 1] : null;
  const next = index >= 0 && index < pages.length - 1 ? pages[index + 1] : null;
  const source = `https://github.com/Sahildhillon0/breacher-harness/edit/main/docs/${slug}.md`;

  return (
    <div className="docs-page">
      <article className="docs-article">
        <div dangerouslySetInnerHTML={{ __html: doc.html }} />
        <p className="docs-edit">
          <a href={source}>Edit this page on GitHub ↗</a>
        </p>
        {(previous || next) && (
          <nav className="docs-pager" aria-label="Previous and next page">
            {previous && (
              <Link href={`/docs/${previous.slug}`} className="docs-pager-link">
                <span>← Previous</span>
                <b>{previous.title}</b>
              </Link>
            )}
            {next && (
              <Link href={`/docs/${next.slug}`} className="docs-pager-link is-next">
                <span>Next →</span>
                <b>{next.title}</b>
              </Link>
            )}
          </nav>
        )}
      </article>
      <DocsToc headings={docHeadings(slug)} />
    </div>
  );
}
