---
name: bounty-auth
description: Bug-bounty authentication and session flaws: login, registration, password reset, session handling, JWT, MFA and OAuth, confirmed safely with your own accounts, in scope only.
---

# Authentication & Session Playbook

## 1. When to use & rules of engagement

Use this for in-scope apps with **accounts, login, or sessions**: login/registration flows, password reset/recovery, session cookies/tokens, JWTs, MFA/2FA, "remember me", and OAuth/OIDC sign-in.

**Authorization & non-destructive rules — read before touching anything:**
- Only test **in-scope** auth endpoints. Breacher's scope-checked proxy gates requests and rate-limits; stay within scope and the program's rules.
- **Use accounts you control.** Register your own `attacker` and `victim` accounts. Prove account takeover, session reuse, or MFA bypass against **your own second account**, never a real user's.
- **No credential attacks on real users.** No password spraying/brute force against real accounts, no flooding reset emails to third parties, no harvesting real tokens. If you test reset-token entropy/reuse, do it on your own addresses.
- **Non-destructive & low-volume.** Keep request counts small (auth endpoints are rate-limited for a reason and ROE often forbids brute force). Don't lock out real users, don't disable MFA on accounts you don't own, don't invalidate others' sessions.
- Many programs have **explicit rules** about auth testing (no brute force, no credential stuffing, limited reset emails). Honor them; when in doubt, stay conservative.

## 2. Methodology checklist (ordered)

1. **Provision two accounts you control** and capture their cookies/tokens, user IDs, and emails.
2. **Map the auth surface** via the proxy: login, logout, register, reset request, reset confirm, change password, change email, MFA enroll/verify, OAuth callback, token refresh.
3. **Login logic** — user enumeration (differential responses/timing between valid/invalid user), rate-limit presence, default/weak credential acceptance on *your* account, response to locked/unverified states.
4. **Registration** — duplicate/normalized email (`a@x.com` vs `a+1@x.com`, unicode/case), auto-verification gaps, mass-assignment of privileged fields at signup.
5. **Password reset** — token **entropy** (guessable/sequential/short), token **leakage** (in URL/Referer/response/`Host` header), token **reuse** (works twice / after login / across accounts), **no expiry**, host-header poisoning of the reset link, and reset→full-takeover chains. Test on **your** addresses.
6. **Session management** — cookie flags (`HttpOnly`, `Secure`, `SameSite`), session **fixation** (does the ID rotate on login?), **invalidation** on logout/password-change, concurrent-session handling, predictable session IDs.
7. **JWT** — decode and inspect; test `alg:none`, algorithm confusion (RS256→HS256 with public key as secret), **weak HMAC secret**, missing signature verification, `exp`/`nbf` ignored, `kid` injection, claim tampering (`sub`/`role`/`admin`).
8. **MFA/2FA** — can you skip the second step (direct access to post-MFA endpoint), reuse/replay codes, brute-force OTP (entropy + rate limit), disable MFA without re-auth, backup-code weaknesses.
9. **OAuth/OIDC** — `redirect_uri` validation, `state` presence (CSRF), `code` reuse/leakage, scope/`id_token` handling, account-linking confusion.
10. **Confirm safely** with your controlled accounts; build minimal PoC. Report/evidence is Stage 21.

## 3. Tools to reach for

- **Intercept/replay proxy (primary).** The core tool for auth work: capture login/reset/MFA flows, then **replay with mutated tokens, swapped session cookies, tampered JWT claims, or altered headers** (e.g. inject `Host:` on a reset request). Compare responses to detect fixation (ID unchanged after login), token reuse (same reset token accepted twice), or MFA skip (post-MFA endpoint reachable without the code). Use it to copy `attacker`'s session into `victim`'s context and vice versa.
- **httpx** — quick differential probing (status/length/time) for **user enumeration** and to confirm whether an endpoint enforces auth.
  ```
  httpx -l login-probes.txt -status-code -content-length -response-time
  ```
- **ffuf** — bounded fuzzing where the program allows: OTP/reset-token space sampling to *demonstrate* weak entropy or missing rate limits (keep it tiny and on your own account), or discovering auth endpoints. Diff by status/size.
  ```
  ffuf -u "https://app.example.com/reset?token=FUZZ" -w sample-tokens.txt -ac -mc 200,302
  ```
- **nuclei** — run auth/exposure/misconfig and JWT templates against in-scope hosts to catch known weaknesses (exposed tokens, default creds patterns, weak JWT). Verify manually.
  ```
  nuclei -u https://app.example.com -tags jwt,auth-bypass,exposure,default-login -rl 20
  ```
- **curl** — precise reproduction and JWT/header tampering for the PoC:
  ```
  # replay victim session with attacker-obtained token
  curl -s -H "Authorization: Bearer $FORGED_JWT" https://app.example.com/api/me
  # reset-token reuse check (same token, second time)
  curl -s "https://app.example.com/reset/confirm" --data "token=$T&password=New1234!"
  ```
  JWT decode/inspect (no external service needed):
  ```
  echo "$JWT" | cut -d. -f2 | tr '_-' '/+' | base64 -d 2>/dev/null
  ```

## 4. Techniques — worked patterns

- **User enumeration.** Compare login/reset/register responses for a known-valid vs known-invalid username (message text, status, timing). A reliable differential is a finding (info disclosure) and amplifies other auth bugs.
- **Weak reset token.** Request a reset for *your* account, inspect the token: short/sequential/time-based/low-entropy? Request two and diff. If guessable, demonstrate on your own second account only.
- **Reset-token reuse / no expiry.** Use the token, then try it **again**, or try it **after logging in**, or **long after issuance**. Reuse that still changes the password = takeover primitive.
- **Host-header poisoning of reset link.** Send the reset request with `Host: attacker.you.test` (or `X-Forwarded-Host`); if the emailed link uses your host, the token leaks to you → one-click takeover. Test with your own email.
- **Session fixation.** Note the pre-login session ID, log in, check if it **rotated**. If the same ID is valid post-auth, a fixed ID set before login grants access afterward. Prove with two of your own sessions.
- **Broken logout/invalidation.** After logout or password change, replay the **old** cookie/JWT. Still valid? Sessions aren't invalidated.
- **JWT `alg:none`.** Re-encode the header with `"alg":"none"`, strip the signature, tamper `role`/`sub`. If accepted → signature not verified.
- **JWT algorithm confusion / weak secret.** RS256→HS256 signing with the public key as HMAC secret; or crack a weak HMAC secret offline against a token you were legitimately issued, then forge an elevated claim and test on your own account.
- **MFA bypass.** After password step, call the **post-MFA** endpoint/resource directly (skip verify); replay a previously used OTP; brute a small OTP space if no rate limit (own account); or hit "disable MFA"/"change email" without re-auth.
- **OAuth.** Tamper `redirect_uri` (subdomain/path/open-redirect) to steal the `code`; drop/replay `state` to test CSRF on account linking; reuse a `code`. Confirm with accounts you control.

## 5. Confirming impact & minimal PoC

An auth finding is **confirmed** when you can show, with accounts you control, a concrete security boundary broken — e.g. attacker gains `victim`'s session/account, a forged/tampered token is accepted, a reset token leaks or is reusable, a session survives logout, or MFA is skippable — and the baseline (correct flow) behaves as expected.

Build the **minimal PoC**:
- The minimal request sequence (proxy history or a couple of `curl`/replay steps) showing the broken boundary, with the **mutated element isolated** (the forged JWT, the reused token, the swapped cookie, the injected `Host`).
- State the impact class: account takeover, auth bypass, session hijack/fixation, MFA bypass, or info disclosure (enumeration).
- **Minimize:** your own two accounts only; no real-user credentials, tokens, or reset emails; request counts small enough to respect rate limits and ROE; don't leave MFA disabled or sessions broken on anything you don't own.
- Evidence capture and the formal report are **Stage 21** — here, leave a clean re-runnable reproduction and a one-line impact statement.
