# accounts — holds the keys

Stores every account and credential you add, for any model provider or integration (many
accounts per provider), and hands out a valid credential on request.

| | |
|---|---|
| **Owns** | Account registry, OS keychain storage (Secret Service / Keychain / Credential Manager), encrypted-file fallback, sign-in flows where permitted, token refresh/revocation, key validation, env-var accounts, redaction |
| **Does not own** | Calling model APIs (brain), choosing a session's account (controller/harness), UI (harness) |
| **Contract** | Implements `Credentials` |
| **Depends on** | `contracts` only |
| **Comes alive** | In-memory fake in Stage 2; API keys + keychain in Stage 3; many accounts, renewal, revocation and the encrypted file in Stage 9 |

| Method | Examples |
|---|---|
| API key | Anthropic Console, OpenAI, Gemini, OpenRouter, Mistral, Groq, Context7, OpenAI-compatible |
| Cloud | Bedrock, Vertex AI, Azure / Microsoft Foundry |
| Sign-in (OAuth) | OpenRouter, Anthropic (Claude subscription or Console) |
| Local | Ollama, LM Studio, llama.cpp |
| Env | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, … (read-only) |

Never hands a credential to the sandbox; never lets one reach logs, the db, the vault,
claude-mem or the model's context. See [ARCHITECTURE.md § 6](../ARCHITECTURE.md#6-accounts-and-credentials).

## Status (Stage 9, PR A)

`KeychainCredentials` implements `Credentials`:

- **Storage:** secrets in the OS keychain (Secret Service on Linux, Keychain on macOS,
  Credential Manager on Windows) as `breacher/<provider>/<account>`, and a sign-in token's refresh
  token as `breacher/<provider>/<account>/refresh`. No plain-text file is written. Every write is
  read back and tried again until it reads back, up to 8 times, else it's an error: the
  keychain doesn't always keep what it's given (D-113).
- **Registry (D-088):** the non-secret account list lives in keychain entries: the index
  `breacher/_registry` (providers, and settings that belong to no account) and one shard per
  provider, `breacher/_registry/<provider>` (its accounts, compactly, each with its own settings).
  Every entry fits 1,280 UTF-16 units on every OS (Windows' 2,560 bytes), so a provider holds a
  dozen to two dozen accounts; past that, adding one is refused and nothing changes. A Stage 3
  registry is read as it is and rewritten sharded on the first change.
- **Many accounts:** any number per provider within that limit; add, `rename` (keeps the secrets,
  settings, default and `active_account`), remove, set default. Labels are plain lower-case,
  because Windows matches entry names case-insensitively.
- **Two instances (D-088):** with `KeychainConfig::lock_file`, every change runs under an OS
  advisory lock on that file (`fd-lock`), so two Breacher processes can't lose each other's updates;
  the OS drops the lock when a process dies.
- **Tokens (D-089):** `get` renews a token with less than a minute left through the provider's
  `TokenIssuer` (`KeychainConfig::issuers`), once for every caller waiting on it, in this process
  and in others sharing the lock file (the renewal runs under it), and never hands
  out an expired token or a refresh token; a failure is `RefreshFailed { account, why }` and never
  falls back to another account. A renewal once started is finished and stored even if its caller
  is dropped (an interrupted turn), since the provider may have replaced the refresh token by
  then; `finish_renewals(limit)` waits for those under way before quitting. Until the provider
  answers (at most one request's timeout, a minute for Anthropic) every other call that reads the
  accounts waits, in every instance. A rate limit (`RenewError::RateLimited`) is waited out
  without the lock, up to three tries, and only while a caller waits. `remove` revokes a
  sign-in's refresh token, then its access token (`TokenKind`), through the issuer and returns a
  `Revocation`: `Revoked`, `Failed` (removed anyway; also when a token was already gone from the
  keychain), `Unsupported` (OpenRouter: delete it at openrouter.ai/settings/keys) or
  `NotApplicable` for keys the user made.
- **Without a keychain (D-090):** `storage_status()` tells a missing keychain service
  (`NoKeychain`) from a locked or refusing one (`Locked`) and an unreadable registry or a lock
  file that can't be locked (`Unreadable`).
  `import_encrypted_file` moves a file's accounts into a keychain that works again, then deletes
  the file. With the user's agreement, `use_encrypted_file(path, passphrase,
  create)` keeps everything in an AES-256-GCM file keyed by PBKDF2-HMAC-SHA256 (both from
  `ring`): new nonce per write, written to a new 0600 file and renamed into place, plain text only
  in memory. A wrong passphrase, a truncated, changed or foreign file each fail with their own
  message and leave the file alone; creating never replaces a file.
- **Env accounts:** the harness passes keys it read from the environment
  (`KeychainConfig::env_keys`). Each one becomes a read-only `<provider>:env` account
  (`AuthMethod::Env`). It can't be added over, renamed or removed, is never stored, and is the
  provider's default unless a stored account is.
- **Kinds:** API keys, sign-in tokens (with expiry and refresh), local servers
  (`Credential::Local { base_url }`, at most 512 characters, kept as the registry hint with no
  secret entry), and cloud profiles (`Credential::CloudProfile { profile }`, the profile's name
  as the registry hint, no secret entry).
- **Cloud accounts (`cloud.rs`, D-114):** `get` on a `bedrock`, `vertex` or `azure` account
  hands out a `Credential::CloudSession`, from its provider's `CloudSource`
  (`KeychainConfig::cloud`): `CloudCli::all()` runs `aws configure export-credentials`,
  `gcloud auth print-access-token` or `az account get-access-token`, with a fixed argument list,
  no shell, no input and a one-minute limit, behind a `Runner` that tests replace. On Windows,
  stopping one also ends the program its batch file started. One run however
  many callers wait; the session is reused until two minutes before it expires (ten minutes when
  the tool gives no expiry), fingerprinted while held, forgotten on rename, replace or removal
  (a fetch under way for the old profile isn't kept), and never stored (`add` refuses it). A
  profile name must be letters, digits and `. _ - @ +`.
- **New secrets are told (`teach_new_secrets`, `on_new_secrets`):** whenever a cloud session is
  fetched or a sign-in token renewed, every listener gets the fingerprints of everything held,
  before the secret is handed out (D-114). One whose telling failed or was cut off, or that another
  instance renewed, is told by the next `get`. `teach_new_secrets(&scrubber, ..)` lasts as long as
  the scrubber, so each session's hears them until the session is gone; `on_new_secrets` lasts as
  long as the credentials.
- **Checks:** keys are checked locally (non-empty, no spaces or control characters).
- **Settings:** `setting` / `settings` (several from one read) / `set_setting` keep small
  non-secret values next to the accounts (`active_account`; an account's
  `model.<provider>:<label>`, kept with that account) (D-035). Never put a secret there.
- **Sign-in (`methods/`):** `OpenRouterSignIn` runs OpenRouter's OAuth PKCE flow
  (`start() -> (auth_url, Pending)`, then `Pending::finish().await -> Credential`), with a
  provider-neutral PKCE helper (S256, `ring`) and a loopback listener: 127.0.0.1 only (and
  `[::1]` on the same port), one request on `/callback`, 404 for anything else, connections read
  side by side (a silent one holds nothing up), headers ignored whatever their size, a 5-minute
  timeout, cancelled by dropping. `AnthropicSignIn` runs Anthropic's code-paste OAuth in two
  modes (D-136): a Claude subscription, whose tokens `AnthropicIssuer` renews and revokes, or a
  Console sign-in that creates an API key. Accounts opens no browser and draws nothing.
- **Fingerprints (D-075):** `fingerprints()` gives the scrubber salted fingerprints of every key,
  token and refresh token held, environment ones included, never the secrets. An account whose
  entry is gone from the keychain is skipped; one that can't be read is an error.
- **Threading:** storage calls run on tokio's blocking pool, so use it inside a tokio runtime.
- **In memory:** `KeychainCredentials::in_memory` behaves the same but keeps everything in
  memory, for tests and offline demos.

Tests never touch the real keychain: the conformance suite and the other tests run on the
in-memory store behind the same seam. The two real-keychain tests are ignored. Run them by
hand:

```sh
cargo test -p breacher-accounts -- --ignored real_keychain
```

One writes a throwaway entry (`breacher/breacher-manual-test/<pid>`), reads it back and deletes it;
the other writes `breacher-test/write-check` 40 times, checks each write was kept, and deletes it
(D-113).
