"use client";

import { useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import { CopyButton } from "./motion/surfaces";
import { MaskReveal } from "./motion/core";

type Tab = { id: string; label: string; note: string; lines: string[] };

const repo = "https://github.com/Sahildhillon0/breacher-harness";

const releases = `${repo}/releases/latest/download`;

const tabs: Tab[] = [
  {
    id: "linux",
    label: "Linux",
    note: "Needs glibc 2.35+ (Ubuntu 22.04, Debian 12 or newer). The sandbox needs bubblewrap.",
    lines: [
      `curl -fsSL ${releases}/install.sh | sh`,
      "sudo apt install bubblewrap   # or pacman -S / dnf install",
      "breacher doctor",
    ],
  },
  {
    id: "macos",
    label: "macOS",
    note: "The sandbox runs in Docker Desktop or Podman. Installs into ~/.local/bin.",
    lines: [
      `curl -fsSL ${releases}/install.sh | sh`,
      "docker pull debian:bookworm-slim",
      "breacher doctor",
    ],
  },
  {
    id: "windows",
    label: "Windows",
    note: "PowerShell. The sandbox is an AppContainer (or Docker/Podman). No admin rights needed.",
    lines: [`irm ${releases}/install.ps1 | iex`, "breacher doctor"],
  },
];
const fakeDemo = "breacher --fake";

const EASE = [0.22, 1, 0.36, 1] as const;

export default function Install() {
  const [tab, setTab] = useState(tabs[0].id);
  const active = tabs.find((t) => t.id === tab) ?? tabs[0];

  return (
    <section id="install" className="chapter">
      <div className="wrap chapter-grid">
        <aside className="chapter-side">
          <span className="chapter-index">11</span>
          <span className="chapter-label">Install</span>
          <p className="chapter-note">
            One line on Linux, macOS and Windows, or cargo install with Rust.
          </p>
        </aside>

        <div className="chapter-main">
          <header className="chapter-head">
            <h2 className="chapter-title">
              <MaskReveal>One line, then a terminal.</MaskReveal>
            </h2>
            <p className="chapter-lede">
              The install script picks the build for your OS and CPU and checks its checksum.{" "}
              <code>breacher doctor</code> then says whether the sandbox, your accounts and the rest are ready.
              Start with <code>--fake</code> to learn the screens without a key.
            </p>
          </header>

          <div className="install-grid">
            <div className="terminal install-term">
              <div className="terminal-bar">
                <span className="t-dot" />
                <span className="t-dot" />
                <span className="t-dot" />
                <span className="t-title">~</span>
              </div>

              <div className="install-tabs" role="tablist" aria-label="Operating system">
                {tabs.map((t) => (
                  <button
                    key={t.id}
                    role="tab"
                    type="button"
                    aria-selected={tab === t.id}
                    className={`install-tab${tab === t.id ? " is-active" : ""}`}
                    onClick={() => setTab(t.id)}
                  >
                    {tab === t.id && (
                      <motion.span
                        layoutId="install-pill"
                        className="tab-pill"
                        transition={{ type: "spring", stiffness: 400, damping: 32 }}
                      />
                    )}
                    <span className="install-tab-label">{t.label}</span>
                  </button>
                ))}
              </div>

              <div className="terminal-body terminal-body-code" role="tabpanel" aria-label={`Install on ${active.label}`}>
                <AnimatePresence mode="wait" initial={false}>
                  <motion.div
                    key={active.id}
                    initial={{ opacity: 0, y: 8 }}
                    animate={{ opacity: 1, y: 0 }}
                    exit={{ opacity: 0, y: -6 }}
                    transition={{ duration: 0.2, ease: EASE }}
                  >
                    <p className="t-line install-note">
                      <span className="t-prompt">#</span>
                      <span>{active.note}</span>
                    </p>
                    {active.lines.map((line, index) => (
                      <motion.div
                        key={line}
                        className="t-line t-cmd"
                        initial={{ opacity: 0, x: -6 }}
                        animate={{ opacity: 1, x: 0 }}
                        transition={{ delay: 0.08 + index * 0.08, duration: 0.3 }}
                      >
                        <span className="t-prompt">$</span>
                        <code>{line}</code>
                        <CopyButton text={line} />
                      </motion.div>
                    ))}
                  </motion.div>
                </AnimatePresence>
              </div>
            </div>

            <div className="install-side">
              <div className="panel">
                <h3 className="panel-title">Try it offline first</h3>
                <div className="t-line t-cmd install-demo">
                  <span className="t-prompt">$</span>
                  <code>{fakeDemo}</code>
                  <CopyButton text={fakeDemo} alwaysVisible />
                </div>
                <p className="panel-note">
                  A scripted agent: no key, no network, nothing saved to history. A safe way to learn the
                  screens.
                </p>
              </div>

              <div className="panel">
                <h3 className="panel-title">Then set up a model</h3>
                <ul className="tight">
                  <li>An Anthropic API key (Claude), validated with a free call and kept in the OS keychain.</li>
                  <li>A local model: LM Studio or Ollama, nothing leaves your machine.</li>
                  <li>Or sign in with OpenRouter or Anthropic in the browser.</li>
                </ul>
              </div>
            </div>
          </div>

          <div className="install-links">
            <a className="btn btn-ghost" href={repo}>
              Repository ↗
            </a>
            <a className="btn btn-ghost" href="/docs/quick-start">
              Quick start
            </a>
            <a className="btn btn-ghost" href="/docs">
              Docs
            </a>
            <a className="btn btn-ghost" href={`${repo}/blob/main/ARCHITECTURE.md`}>
              Architecture ↗
            </a>
            <a className="btn btn-ghost" href={`${repo}/blob/main/DESIGN.md`}>
              Design ↗
            </a>
          </div>
        </div>
      </div>
    </section>
  );
}
