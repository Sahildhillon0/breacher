import NavCapsule from "@/components/NavCapsule";
import Hero from "@/components/Hero";
import Modules from "@/components/Modules";
import Features from "@/components/Features";
import Modes from "@/components/Modes";
import Policy from "@/components/Policy";
import Audit from "@/components/Audit";
import Accounts from "@/components/Accounts";
import Integrations from "@/components/Integrations";
import TerminalUI from "@/components/TerminalUI";
import Extend from "@/components/Extend";
import Roadmap from "@/components/Roadmap";
import Install from "@/components/Install";
import Footer from "@/components/Footer";
import Manifesto from "@/components/Manifesto";
import { SectionRail } from "@/components/motion/ambient";
import { Marquee } from "@/components/motion/marquee";

const directory = [
  { text: "cargo workspace", accent: true },
  "contracts/",
  "brain/",
  "controller/",
  "sandbox/",
  "db/",
  "knowledge/",
  "accounts/",
  "harness/",
  "8 modules · 1 contract",
  "MIT · Rust 1.85+",
];

const sections = [
  { id: "modules", label: "Modules" },
  { id: "features", label: "Features" },
  { id: "modes", label: "Modes" },
  { id: "policy", label: "Policy" },
  { id: "audit", label: "Audit" },
  { id: "accounts", label: "Accounts" },
  { id: "integrations", label: "Knowledge" },
  { id: "terminal", label: "Interface" },
  { id: "extend", label: "Extend" },
  { id: "roadmap", label: "Roadmap" },
  { id: "install", label: "Install" },
];

export default function Home() {
  return (
    <>
      <SectionRail sections={sections} />
      <NavCapsule />
      <main id="top">
        <Hero />

        <div className="directory" aria-hidden="true">
          <Marquee items={directory} speed={32} />
        </div>

        <Modules />

        <Manifesto
          text="Modules talk only through contracts. No module imports a sibling. Replace one, and"
          emphasis="the rest never notice."
          cite="The rule that makes the whole thing work · ARCHITECTURE.md"
        />

        <Features />
        <Modes />
        <Policy />
        <Audit />
        <Accounts />
        <Integrations />
        <TerminalUI />
        <Extend />
        <Roadmap />
        <Install />
      </main>
      <Footer />
    </>
  );
}
