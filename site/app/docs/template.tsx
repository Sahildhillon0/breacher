import { PageTransition } from "@/components/motion/docs";

// A template remounts on every navigation, so each page of the guide enters
// with the same short fade-and-rise.
export default function Template({ children }: { children: React.ReactNode }) {
  return <PageTransition>{children}</PageTransition>;
}
