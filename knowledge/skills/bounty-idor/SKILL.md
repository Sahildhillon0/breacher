---
name: bounty-idor
description: Bug-bounty IDOR and broken access control: find and prove object-reference and authorization flaws with two controlled accounts, in scope only.
---

# IDOR & Broken Access Control Playbook

## 1. When to use & rules of engagement

Use this when an in-scope app exposes **object identifiers** (numeric IDs, UUIDs, slugs, filenames, account/tenant handles) or has **role/permission boundaries** (user vs admin, free vs paid, org A vs org B) and you want to test whether the server actually enforces who may read or change what.

**Authorization & non-destructive rules — read before touching anything:**
- Only test hosts/apps that are **explicitly in scope** for the program. Breacher's scope-checked proxy will gate requests; do not try to route around it.
- **Use objects you own.** Create/control your own test accounts and your own records. Prove access by reaching *your own second account's* data, never by reading, altering, or deleting a **real other user's** data.
- **Non-destructive only.** Prefer `GET`/read. For state-changing IDOR (`PUT`/`PATCH`/`DELETE`/`POST`), target an object *you* created and can restore. Never mass-enumerate real users' PII, never delete/overwrite production data, never exfiltrate beyond the single record needed to prove the point.
- Respect the program's **rate limit and rules of engagement**. Breacher rate-limits; keep ID sweeps small (a handful of IDs, not thousands) — one adjacent ID is usually enough to prove impact.
- If you accidentally pull another user's data, stop, minimize, and note it for the report (Stage 21). Don't keep digging.

## 2. Methodology checklist (ordered)

1. **Provision two accounts you control** — `userA` (attacker) and `userB` (victim-you-own). Where roles matter, also get a low-priv and a high-priv account. Note each account's IDs, tokens/cookies.
2. **Map authenticated surface.** Browse/crawl as `userA` through the proxy; capture every request that references an object (IDs in path, query, body, headers, JSON).
3. **Inventory object identifiers.** List each parameter that selects an object: `id`, `user_id`, `account`, `order`, `uuid`, `file`, `doc`, `invoice`, `?org=`, path segments, GUIDs in bodies.
4. **Horizontal test.** As `userA`, replay a request but swap in **`userB`'s object ID**. Does `userA` get `userB`'s data/action? → horizontal IDOR.
5. **Vertical test.** As a low-priv user, call **admin/privileged endpoints** or set privileged fields. Granted? → privilege escalation / missing function-level access control.
6. **Parameter/ID manipulation.** Try sibling IDs (±1), predictable patterns, re-encoded IDs, wrapped IDs (`[id]`, `id[]`, `id.json`), and leaked IDs from other responses.
7. **Mass assignment / over-posting.** Add fields the UI never sends (`role`, `is_admin`, `verified`, `owner_id`, `price`, `balance`) to create/update bodies.
8. **Forced browsing.** Request admin/internal paths and unlinked endpoints directly (`/admin`, `/api/internal/*`, `/export`, old API versions).
9. **Method & content-type juggling.** Swap `GET`↔`POST`, try `PUT`/`PATCH`/`DELETE`, flip `Content-Type` (form↔JSON), to dodge method-based ACL checks.
10. **Confirm with the second account**, minimize, and capture a reproducible PoC (Stage 21 writes the report).

## 3. Tools to reach for

- **Intercept/replay proxy (primary).** List captured requests, pick the authenticated one, **mutate the ID / swap the session token**, replay. This is the cleanest way to do an A↔B swap: take `userA`'s request, substitute `userB`'s object ID while keeping `userA`'s cookie/bearer, and compare responses. Do the inverse to baseline.
- **httpx** — quickly probe endpoint existence/status/length across a path list; good for spotting which object IDs return `200` vs `403`/`404`.
  ```
  httpx -l ids.txt -status-code -content-length -H "Cookie: session=<userA>"
  # ids.txt = https://app.example.com/api/orders/1001 ... built from YOUR adjacent IDs
  ```
- **ffuf** — forced browsing and bounded ID fuzzing with auth, diffing by status/size. Keep wordlists small and in scope.
  ```
  ffuf -u https://app.example.com/api/invoices/FUZZ -w ids.txt \
       -H "Authorization: Bearer <userA>" -mc all -fc 404 -ac
  ffuf -u https://app.example.com/FUZZ -w paths.txt \
       -H "Cookie: session=<lowpriv>" -mc 200,302
  ```
- **nuclei** — run access-control/exposure templates against in-scope hosts to catch unauth-accessible endpoints and known patterns. Review matches manually.
  ```
  nuclei -u https://app.example.com -tags exposure,misconfig,auth-bypass -rl 20
  ```
- **curl** — precise single-request reproduction for the PoC (two accounts, same request):
  ```
  # userA's own object (baseline, should succeed)
  curl -s -H "Authorization: Bearer $A" https://app.example.com/api/orders/$A_ID
  # userA reaching userB's object (the bug, should FAIL but succeeds)
  curl -s -H "Authorization: Bearer $A" https://app.example.com/api/orders/$B_ID
  ```

## 4. Techniques — worked patterns

- **Horizontal IDOR (read).** `GET /api/users/1024/profile` with `userA`'s token returns `userB`'s (=1024, your second account) profile. Confirm by diffing against the request made with `userB`'s own token.
- **Horizontal IDOR (write).** `PATCH /api/orders/{B_ID}` as `userA` changes an order you own under `userB`. Only touch your own object; verify the change landed, then revert.
- **UUID "not guessable" ≠ safe.** UUIDs/slugs often **leak** in other responses (listings, notifications, emails, referer, embedded JSON). Harvest a legit `userB` UUID from a shared/public surface, then replay as `userA`.
- **Mass assignment.** Registration/profile update accepts extra JSON:
  ```json
  { "name": "test", "email": "a@you.test", "role": "admin", "org_id": "<yours>" }
  ```
  Confirm the privileged field actually took effect (re-fetch the object; check UI/behavior), not just that the request returned `200`.
- **Vertical / function-level.** UI hides the admin button, but `POST /api/admin/users/{id}/disable` still works for a low-priv token. Prove with your own second (disposable) account as the target.
- **ID wrapping / parser confusion.** If `id=123` is rejected, try `id=123.json`, `id[]=123`, `id=123;`, path vs query duplication, or an array where a scalar is expected — these sometimes bypass the ownership check.
- **Method/route downgrade.** `DELETE` blocked but `POST /resource/{id}?_method=DELETE` or an older `/v1/` route isn't. Test only against your own object.
- **Tenant/org boundary.** Swap `org_id`/`tenant`/`workspace` to a second org you control and see if cross-tenant data appears.

## 5. Confirming impact & minimal PoC

An access-control finding is **confirmed** when you can show, with two accounts you control, that `userA` reliably obtains or changes `userB`'s object that `userA` has no right to — and that the baseline (same request with the rightful token, or as an unauthenticated user) behaves differently.

Build the **minimal PoC**:
- Two requests side by side: the **authorized** one (rightful token → success) and the **cross-account** one (attacker token + victim ID → unexpected success). Keep everything else identical so the only variable is identity.
- State the exact object identifier changed and the observed vs expected authorization result.
- **Minimize blast radius:** one adjacent object, your own accounts, read-only where possible; for writes, an object you created and then restored.
- Record impact class: cross-user read (info disclosure), cross-user write (integrity), or privilege escalation (vertical).
- Note that **evidence capture and the formal report are Stage 21** — here you only need a clean, re-runnable reproduction (the proxy history + the two curl commands) and a one-line impact statement.
