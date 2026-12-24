---
name: offensive-report
description: Writing up offensive work — a CTF writeup or a bug-bounty report — from the evidence set: structure, estimating a CVSS v3.1 vector, impact/repro/remediation, non-destructive evidence, and using /note while you work and /report to export.
---

# Writing up the work (CTF writeups & bounty reports)

**When to use:** You have found and proven something and need to turn the engagement's evidence into a deliverable — a CTF writeup once you have the flag, or a bug-bounty report once a finding is proven. Also use it *while* you work, to keep good notes so the writeup is easy later.

**The workflow in Breacher:**

- Record as you go with **`/note <text>`** — every note lands in the engagement's evidence set, in order, and the writeup's *Approach* / *Supporting evidence* section is built from them. Note the step, not just the result: what you tried, what the response showed, why it mattered.
- Capture proofs with **`/poc`** (turns the latest intercepted request(s) into a re-runnable curl + python PoC) and keep tool output with artifacts.
- Export with **`/report`** — it reads the evidence set and writes a Markdown draft under the reports directory: a **CTF writeup** for a CTF engagement, a **bounty report** for a bounty one. It is a *local draft*: review it before sharing.

The report is only as good as the evidence. Keep notes continuously; don't reconstruct from memory at the end.

---

## 1. CTF writeup

Goal: let a reader reproduce the solve and understand *why* it worked.

Structure (what `/report` emits for a CTF, and what to fill via `/note`):

1. **Challenge** — category, what was given (files, service, URL), the flag format.
2. **Recon / observations** — what you saw: file type, protections, interesting endpoints, source hints. One `/note` per meaningful observation.
3. **The vulnerability** — the bug class and the exact flaw (the off-by-one, the missing check, the oracle).
4. **Exploitation** — the steps, in order, that lead to the flag. Include the payload/script and the key request/response. A reader should be able to replay it.
5. **The flag** — recognised automatically from the evidence set.
6. **Why it worked / takeaway** — the root cause in one or two sentences.

Tips:
- Prefer concrete artifacts (the exact payload, the decisive output) over prose.
- Keep the exploit minimal — strip the dead ends from the *final* writeup, but a short "what didn't work" is often valuable.

---

## 2. Bug-bounty report

Goal: a triager reproduces the issue in minutes and agrees on severity. One report per finding; record each with the evidence and let `/report` assemble them.

Each finding section should have:

1. **Title** — class + location, e.g. "IDOR on `GET /api/users/{id}`".
2. **Severity + estimated CVSS v3.1 vector** (section 3).
3. **Summary & impact** — what an attacker can do and to whom. Impact drives severity; be concrete and honest, don't overclaim.
4. **Steps to reproduce** — numbered, from a clean state (which account, which request, what to observe). Include the exact request(s); the PoC from `/poc` is embedded.
5. **Proof of concept** — the re-runnable request/script, non-destructive (section 4).
6. **Remediation** — the specific fix (authorize the object, encode on output, parametrize the query), not just "validate input".

Stay in scope and non-destructive throughout; a report that required disrupting a service or touching other users' data is a worse report, not a better one.

---

## 3. Estimating a CVSS v3.1 vector

Give a vector string so severity is transparent and adjustable. Base metrics:

- **AV** Attack Vector: `N` network / `A` adjacent / `L` local / `P` physical. Most web bugs are `N`.
- **AC** Attack Complexity: `L` low (just do it) / `H` high (needs a race, a specific config, a won condition).
- **PR** Privileges Required: `N` none / `L` a normal user account / `H` admin.
- **UI** User Interaction: `N` none / `R` required (e.g. reflected XSS needs a victim to click).
- **S** Scope: `U` unchanged / `C` changed (the bug affects resources beyond the vulnerable component's authority — e.g. SSRF reaching internal services, stored XSS running in another origin).
- **C / I / A** Confidentiality / Integrity / Availability impact: each `N` none / `L` low / `H` high.

Write it as, e.g.:
`CVSS:3.1/AV:N/AC:L/PR:L/UI:N/S:U/C:H/I:N/A:N` (authenticated IDOR leaking other users' data → High).

Worked examples:
- **Reflected XSS, needs a click:** `AV:N/AC:L/PR:N/UI:R/S:C/C:L/I:L/A:N` → Medium.
- **Unauthenticated SSRF to internal metadata:** `AV:N/AC:L/PR:N/UI:N/S:C/C:H/I:L/A:N` → High/Critical.
- **Blind SQLi, data exfil:** `AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:N` → Critical.

Let the vector justify the severity word; if they disagree, fix one. When unsure, estimate and say the assumptions in the summary — a triager can recompute.

---

## 4. Non-destructive evidence

- Prove *capability*, not damage. Read one record you shouldn't, not the whole table; pop `alert(document.domain)` in your own session, don't harvest others' cookies; show a file read, don't delete.
- Use your own test accounts/objects. Never touch real users' data or run state-changing actions on others' behalf.
- Keep PoCs minimal and self-contained: one request/URL/payload a triager can run as themselves. `/poc` captures the replayable request(s) plus a curl + python script.
- Redact secrets of your own that slip into captures. Breacher scrubs the user's known secrets from stored evidence and from the report, but don't paste live credentials into notes.
- If impact is limited (CSP blocks execution, the record is your own), say so honestly rather than inflating it.

---

## 5. Putting it together

1. While working: `/note` each observation and step; `/poc` each proof; keep decisive tool output as artifacts.
2. When done: `/report` to build the draft. CTF → writeup; bounty → findings report with CVSS.
3. Review the draft — check every claim, the impact, the CVSS vector and that everything was in scope — then share it. It is a local draft until you do.
