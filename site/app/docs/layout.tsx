import Link from "next/link";
import { listDocs } from "@/lib/docs";
import DocsNav from "@/components/DocsNav";
import { ReadingProgress } from "@/components/motion/docs";

export default function DocsLayout({ children }: { children: React.ReactNode }) {
  const pages = listDocs();
  return (
    <>
      <header className="docs-top">
        <div className="wrap docs-top-inner">
          <Link className="capsule-brand" href="/" aria-label="Breacher home">
            <span className="capsule-glyph" aria-hidden="true">
              N
            </span>
            <span className="capsule-word">BREACHER</span>
          </Link>
          <span className="docs-top-label">User guide</span>
          <a className="docs-top-link" href="https://github.com/Sahildhillon0/breacher-harness">
            GitHub ↗
          </a>
        </div>
        <ReadingProgress />
      </header>
      <div className="wrap docs-shell">
        <DocsNav pages={pages.map(({ slug, title }) => ({ slug, title }))} />
        <main className="docs-main">{children}</main>
      </div>
    </>
  );
}
