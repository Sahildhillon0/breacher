// The user guide, read from the repository's docs/*.md at build time (D-188): one source for
// GitHub and the site. Links are rewritten so they work here: another page of the guide
// becomes /docs/<page>, anything else in the repository a GitHub link.
import fs from "node:fs";
import path from "node:path";
import { Marked, type Tokens } from "marked";

const repo = "https://github.com/Sahildhillon0/breacher-harness";
// The site is built from site/ (locally and on Vercel), so the guide is one folder up.
const docsDir = path.join(process.cwd(), "..", "docs");

export type DocPage = { slug: string; title: string; summary: string };

/** The guide's pages, in the order docs/README.md lists them. */
export function listDocs(): DocPage[] {
  const index = read("README.md");
  const pages: DocPage[] = [];
  for (const line of index.split("\n")) {
    const m = line.match(/^- \[([^\]]+)\]\(([a-z0-9-]+)\.md\):?\s*(.*)$/);
    if (m && fs.existsSync(path.join(docsDir, `${m[2]}.md`))) {
      pages.push({ slug: m[2], title: m[1], summary: m[3] });
    }
  }
  return pages;
}

export type DocHeading = { id: string; text: string; depth: number };

/** A page's h2/h3 headings, with the same ids the rendered HTML gets. */
export function docHeadings(slug: string): DocHeading[] {
  if (slug !== "index" && !listDocs().some((page) => page.slug === slug)) return [];
  const source = read(slug === "index" ? "README.md" : `${slug}.md`);
  const headings: DocHeading[] = [];
  const used = new Map<string, number>();
  let fence = false;
  for (const line of source.split("\n")) {
    if (/^\s*```/.test(line)) {
      fence = !fence;
      continue;
    }
    if (fence) continue;
    const match = line.match(/^(#{2,3})\s+(.+)$/);
    if (!match) continue;
    const text = plainHeading(match[2].trim());
    let id = anchor(text);
    const seen = used.get(id) ?? 0;
    used.set(id, seen + 1);
    if (seen > 0) id = `${id}-${seen}`;
    headings.push({ id, text, depth: match[1].length });
  }
  return headings;
}

/** Heading markdown reduced to the text a reader sees. */
function plainHeading(markdown: string): string {
  return markdown
    .replace(/\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/`([^`]*)`/g, "$1")
    .replace(/\*\*([^*]*)\*\*/g, "$1")
    .replace(/\*([^*]*)\*/g, "$1")
    .replace(/_([^_]*)_/g, "$1")
    .replace(/<[^>]*>/g, "")
    .trim();
}

/** A page's title (its first heading) and HTML; `null` when there is no such page. */
export function renderDoc(slug: string): { title: string; html: string } | null {
  if (slug !== "index" && !listDocs().some((page) => page.slug === slug)) return null;
  const source = read(slug === "index" ? "README.md" : `${slug}.md`);
  const title = source.match(/^#\s+(.+)$/m)?.[1]?.trim() ?? slug;
  return { title, html: markdown().parse(source, { async: false }) as string };
}

function read(file: string): string {
  return fs.readFileSync(path.join(docsDir, file), "utf8").replace(/\r\n/g, "\n");
}

/** GitHub's anchor for a heading's text, so `page.md#section` links keep working. */
export function anchor(text: string): string {
  return text
    .toLowerCase()
    .replace(/<[^>]*>/g, "")
    .replace(/&[a-z]+;|&#\d+;/g, "")
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .trim()
    .replace(/\s/g, "-");
}

/** Where a link in `docs/` should point on the site. */
export function rewriteHref(href: string): string {
  if (/^[a-z]+:/i.test(href) || href.startsWith("#") || href.startsWith("/")) return href;
  const [file, hash] = href.split("#", 2);
  const suffix = hash ? `#${hash}` : "";
  const page = file.match(/^(?:\.\/)?([a-z0-9-]+)\.md$/i);
  if (page) return page[1].toLowerCase() === "readme" ? `/docs${suffix}` : `/docs/${page[1]}${suffix}`;
  const resolved = path.posix.normalize(path.posix.join("docs", file));
  if (resolved === "README.md") return `${repo}${suffix}`;
  return `${repo}/blob/main/${resolved}${suffix}`;
}

function markdown(): Marked {
  const used = new Map<string, number>();
  return new Marked({
    gfm: true,
    renderer: {
      heading(this: { parser: { parseInline(tokens: Tokens.Generic[]): string } }, { tokens, depth }: Tokens.Heading) {
        const text = this.parser.parseInline(tokens);
        let id = anchor(text);
        const seen = used.get(id) ?? 0;
        used.set(id, seen + 1);
        if (seen > 0) id = `${id}-${seen}`;
        // The page's own title is the page heading; the rest link to themselves.
        if (depth === 1) return `<h1 id="${id}">${text}</h1>\n`;
        // A mouse affordance only: out of the tab order and hidden from screen readers, which
        // reach the section through the heading itself.
        return `<h${depth} id="${id}"><a class="docs-anchor" href="#${id}" aria-hidden="true" tabindex="-1">#</a>${text}</h${depth}>\n`;
      },
      link(this: { parser: { parseInline(tokens: Tokens.Generic[]): string } }, { href, title, tokens }: Tokens.Link) {
        const text = this.parser.parseInline(tokens);
        const target = rewriteHref(href);
        const external = /^https?:/.test(target);
        const attrs = [
          `href="${attribute(target)}"`,
          title ? `title="${attribute(title)}"` : "",
          external ? `rel="noopener"` : "",
        ];
        return `<a ${attrs.filter(Boolean).join(" ")}>${text}</a>`;
      },
    },
  });
}

/** `text` safe inside a double-quoted HTML attribute. */
export function attribute(text: string): string {
  return text.replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/</g, "&lt;");
}
