---
name: bounty-ssrf
description: Bug-bounty SSRF: find URL-taking features, confirm with out-of-band callbacks you control, and build safe non-pivoting PoCs, in scope only.
---

# SSRF (Server-Side Request Forgery) Playbook

## 1. When to use & rules of engagement

Use this when an in-scope app takes a **URL, host, or resource reference** from the user and the **server** fetches it — webhooks, URL imports, "fetch from URL", link preview/unfurl, PDF/screenshot/image generators, avatar-by-URL, file imports (XML/SVG/CSV with remote refs), SSO/OIDC metadata URLs, proxy/relay params.

**Authorization & non-destructive rules — read before touching anything:**
- Test **only in-scope** targets. Breacher's scope-checked proxy gates outbound requests; stay within it and the engagement's defined scope.
- **Prove the fetch, do not pivot.** The goal is to demonstrate that *the server makes a request you control*. Do **not** use a confirmed SSRF to read internal services, dump cloud metadata/credentials, scan internal ranges aggressively, or reach anything out of scope. A single controlled callback (or one benign internal-endpoint read explicitly permitted by the program) is enough to prove impact.
- **Out-of-band infra must be yours.** Use a callback host/collaborator you own and control (your own DNS/HTTP listener). Never point the target at third-party infrastructure.
- **Non-destructive.** No destructive internal actions (no `POST`/`DELETE` to internal services, no writing to metadata, no triggering internal workflows). Keep it to a GET/DNS lookup that proves reachability.
- Respect **rate limits and rules of engagement** — a few probes, not a flood. Many programs have specific SSRF/metadata clauses; honor them.

## 2. Methodology checklist (ordered)

1. **Enumerate URL-taking inputs.** Crawl via the proxy; flag every param/field/header that is a URL or could be coerced into one (`url=`, `uri`, `callback`, `webhook`, `src`, `image`, `feed`, `import`, `target`, `dest`, `redirect`, `proxy`, `host`, `file`, plus JSON/XML bodies and `Referer`-style headers the app re-fetches).
2. **Baseline the feature.** Point it at **your own callback host** and confirm the server fetches it (you see the hit). This establishes server-side fetch before any bypass work.
3. **Classify: full-response vs blind.** Does the response body/metadata reflect the fetched content (full-response SSRF) or do you only see out-of-band evidence (blind SSRF)?
4. **Confirm with OOB callback.** Trigger DNS + HTTP to your collaborator; record the source IP (often the server's egress) and any headers leaked.
5. **Assess reach — conceptually first.** Note *whether* internal/metadata targets would be reachable; prove reachability minimally (one benign internal/loopback probe if the program allows) rather than exploiting.
6. **Try filter bypasses** if a naive `http://127.0.0.1` is blocked (see §4).
7. **Check protocol handling** — `file://`, `gopher://`, `dict://`, `http(s)://` redirects — only to the extent needed to prove the class; don't weaponize.
8. **Determine impact class** (blind callback only / internal service reachable / metadata/credential exposure) and build the minimal PoC. Evidence/report is Stage 21.

## 3. Tools to reach for

- **Intercept/replay proxy (primary).** Find the request behind the URL feature, replace the URL with **your callback**, replay, and watch for the hit. Then iterate bypasses by mutating just the URL value and comparing server responses/timing. Full-response SSRF shows up directly in the replayed response.
- **Out-of-band listener (your own).** Stand up an HTTP+DNS catcher you control to catch blind callbacks:
  ```
  # simple HTTP catcher on your controlled host
  python3 -I -m http.server 80
  # watch DNS/HTTP hits (use your own collaborator/interactsh-style server you run)
  ```
  Use a unique subdomain token per test (`<token>.oob.you.test`) so you can attribute hits.
- **httpx** — fingerprint the feature's egress behavior, follow/observe redirects, confirm which scheme/port the server will fetch.
  ```
  httpx -u "https://app.example.com/api/fetch?url=http://<token>.oob.you.test" -follow-redirects -sc -title
  ```
- **ffuf** — fuzz the URL parameter name and payload variants, diff by response size/time to spot a working internal target or an unfiltered scheme.
  ```
  ffuf -u "https://app.example.com/import?FUZZ=http://<token>.oob.you.test" -w params.txt -ac
  ffuf -u "https://app.example.com/import?url=FUZZ" -w ssrf-bypass.txt -ac -mc all
  ```
- **nuclei** — run SSRF/OOB templates (interactsh integration) against in-scope hosts to catch obvious blind SSRF automatically; verify every match by hand.
  ```
  nuclei -u https://app.example.com -tags ssrf -rl 20
  ```
- **curl** — clean single-shot reproduction for the PoC:
  ```
  curl -s "https://app.example.com/api/fetch" --data-urlencode "url=http://<token>.oob.you.test/poc"
  ```

## 4. Techniques — worked patterns

- **Blind confirmation first.** Feed `http://<token>.oob.you.test/` and confirm a DNS lookup + HTTP GET arrives at your listener. The requester IP and `User-Agent` tell you it's the server, not your browser.
- **Full-response SSRF.** If the fetched body is echoed back, point at a harmless controlled URL and confirm your content appears in the response. (Internal reads are what *would* escalate — note it; don't harvest.)
- **Internal/metadata targets — conceptual + minimal proof.** Classic internal targets are loopback (`127.0.0.1`, `::1`, `0.0.0.0`), link-local metadata (`169.254.169.254`), and internal hostnames. Prove reachability with the *least* intrusive probe the program permits (e.g., a benign `GET` that returns a status), and **stop** — do not pull credentials/tokens.
- **Filter bypasses** (when `127.0.0.1`/`localhost` is blocked):
  - Alternate IP encodings: decimal `2130706433`, octal `0177.0.0.1`, hex `0x7f000001`, IPv6 `[::1]`, IPv4-mapped `[::ffff:127.0.0.1]`.
  - DNS tricks: a host **you control** that resolves to `127.0.0.1`/internal; or `localtest.me`-style wildcard resolvers pointing at loopback.
  - Parser confusion in the authority: `http://expected-host@127.0.0.1/`, `http://127.0.0.1#@expected-host/`, `http://127.0.0.1\t`, added ports.
  - **Open-redirect chain:** the app allows `expected-host`, but `expected-host` 302-redirects to `http://<token>.oob.you.test` (or an internal target). Confirm the server follows redirects.
  - Scheme swaps: `https`→`http`, or non-HTTP schemes (`file://`, `gopher://`, `dict://`) if the fetcher honors them — test only to demonstrate the class.
- **Second-order / stored SSRF.** The URL is stored (profile webhook, saved import) and fetched later by a backend job. Confirm via a delayed OOB hit to a unique token.
- **File-format SSRF.** SVG/XML uploads with external entities or `<image href>` to your callback; PDF/HTML-to-image renderers fetching remote `<img>`/CSS `url()`. Point at your OOB host to confirm server-side rendering fetch.

## 5. Confirming impact & minimal PoC

SSRF is **confirmed** when you can show the **server** made a request **to a destination you controlled**, attributable to your unique token (DNS or HTTP hit at your listener), or — for full-response SSRF — your controlled content reflected in the app's response.

Build the **minimal PoC**:
- The single request that triggers the fetch (proxy entry or one `curl`), plus the matching **OOB hit record** (timestamp, your token/subdomain, requester IP/User-Agent).
- State the **impact class** precisely and conservatively: blind OOB callback only; internal service *reachable* (one benign proof); or metadata/credential exposure (demonstrated minimally, secrets redacted — do not exfiltrate full credentials).
- **Do not pivot.** Reachability is the finding; chaining into internal systems is out of scope unless the program explicitly invites it. Keep probe count tiny and within rate limits.
- Evidence capture and the formal write-up are **Stage 21** — here, leave a clean re-runnable trigger, your unique token, and a one-line impact statement.
