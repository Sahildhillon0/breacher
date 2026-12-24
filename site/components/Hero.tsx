import HeroCanvas from "./HeroCanvas";
import { Magnetic, Parallax, Reveal, SplitText } from "./motion/core";

export default function Hero() {
  return (
    <header className="hero">
      <div className="hero-atmosphere" aria-hidden="true" />
      <div className="wrap hero-grid">
        <div className="hero-in">
          <Reveal as="p" className="hero-status" y={14}>
            <span className="dot" aria-hidden="true" />
            Breacher · open source (MIT) · Linux · macOS · Windows · sandbox on Linux today
          </Reveal>

          <h1 className="hero-title">
            <SplitText text="BREACHER" delay={0.15} />
          </h1>

          <Reveal as="p" className="hero-sub" delay={0.25} y={18}>
            A sandboxed, terminal-native AI agent harness by <b>Sahildhillon0</b>. Every part is a sealed module
            behind a contract: the brain that thinks, the controller that decides, the sandbox that acts.{" "}
            <i>Replace one, and the rest never notice.</i>
          </Reveal>

          <Reveal className="hero-actions" delay={0.35} y={16}>
            <Magnetic>
              <a className="btn btn-solid" href="#install">
                Get started
              </a>
            </Magnetic>
            <Magnetic strength={0.22}>
              <a className="btn btn-ghost" href="https://github.com/Sahildhillon0/breacher-harness">
                View on GitHub ↗
              </a>
            </Magnetic>
          </Reveal>

          <a className="hero-scroll" href="#modules">
            <span className="hero-scroll-line" aria-hidden="true" />
            <span>scroll</span>
          </a>
        </div>

        <Parallax speed={34} className="hero-figure-wrap">
          <div className="hero-figure">
            <HeroCanvas />
            <p className="figcap">
              Agents move inside the boundary and bounce off it. That ring is the sandbox: nothing crosses it.
            </p>
            <Reveal as="dl" className="hero-specs" delay={0.2}>
              <dt>isolation</dt>
              <dd>bubblewrap · Landlock · seccomp (Linux)</dd>
              <dt>surfaces</dt>
              <dd>TUI · ACP editor · CI</dd>
              <dt>modules</dt>
              <dd>8, behind 1 contract</dd>
              <dt>stages</dt>
              <dd>19, each ends in something that runs</dd>
            </Reveal>
          </div>
        </Parallax>
      </div>
    </header>
  );
}
