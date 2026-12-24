import type { Metadata, Viewport } from "next";
import "./globals.css";
import { CursorGlow, MotionProvider, ScrollProgress } from "@/components/motion/ambient";

export const metadata: Metadata = {
  title: "Breacher — a sandboxed, terminal-native AI agent harness",
  description:
    "Breacher runs an AI coding agent inside a sandbox and lets you drive and watch it from a terminal UI. Every part is a sealed module behind a contract: brain, controller, sandbox, db, knowledge, accounts, harness.",
  openGraph: {
    title: "Breacher",
    description: "A sandboxed, terminal-native AI agent harness built from swappable blackbox modules.",
    type: "website",
  },
};

export const viewport: Viewport = {
  themeColor: "#09090d",
};

export default function RootLayout({ children }: { children: React.ReactNode }) {
  return (
    <html lang="en">
      <body>
        <MotionProvider>
          <CursorGlow />
          <ScrollProgress />
          <div className="site">{children}</div>
        </MotionProvider>
      </body>
    </html>
  );
}
