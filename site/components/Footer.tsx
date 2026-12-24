import { Parallax } from "./motion/core";

const letters = "BREACHER".split("");

export default function Footer() {
  return (
    <footer className="foot">
      <div className="wrap">
        <Parallax speed={26} className="foot-big-wrap">
          <div className="foot-big" aria-hidden="true">
            {letters.map((letter, index) => (
              <span key={`${letter}-${index}`}>{letter}</span>
            ))}
          </div>
        </Parallax>
        <div className="foot-row">
          <span>
            <strong>Breacher</strong> · MIT · a sandboxed, terminal-native AI agent harness
          </span>
          <div className="foot-links">
            <a href="/docs">Docs</a>
            <a href="https://github.com/Sahildhillon0/breacher-harness">GitHub</a>
            <a href="https://github.com/Sahildhillon0/breacher-harness/blob/main/CONTRIBUTING.md">Contributing</a>
            <a href="https://github.com/Sahildhillon0/breacher-harness/blob/main/LICENSE">License</a>
            <a href="#top" aria-label="Back to top">
              ↑ top
            </a>
          </div>
        </div>
        <p className="foot-note">
          Built from the project&apos;s own docs: README, ARCHITECTURE, DESIGN and the user guide.
        </p>
      </div>
    </footer>
  );
}
