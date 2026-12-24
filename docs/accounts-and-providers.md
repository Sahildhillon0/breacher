# Accounts and providers

Every model provider and every integration key goes through one place. You can keep several accounts per provider, such as *work* and *personal*, and switch between them inside a session.

## Add an account

Type `/connect`, then press `a`, to open the setup screen. It opens on its own the first time.

| Kind | Providers | What you give Breacher |
|---|---|---|
| API key | Anthropic, OpenAI, Google Gemini, OpenRouter, Mistral, Groq, OpenCode Go, any OpenAI-compatible endpoint | The key (masked). Breacher checks it with a cheap test call, then you pick a model from the provider's list |
| Sign-in | OpenRouter; Anthropic (a Claude subscription or a Console account) | A browser login |
| Local | LM Studio, Ollama, llama.cpp server | A base URL, no secret |
| Cloud | Claude on Amazon Bedrock; Gemini or Claude on Google Vertex AI; OpenAI models or Claude on Azure / Microsoft Foundry | Your AWS profile, gcloud configuration or Entra tenant |

Breacher starts with the account you set up last and remembers it across restarts.

### Local models

Start the server with a model loaded, then give Breacher its URL:

- LM Studio: `http://localhost:1234/v1`
- Ollama: `http://localhost:11434/v1`

Pick a model that can call tools. Nothing leaves your machine.

### OpenRouter sign-in

Breacher first shows what leaves your machine and asks you to confirm. Everything in the conversation goes to OpenRouter and the model's host, and free models may log or train on prompts. Don't use it with private code. Breacher can't revoke the key it gets: delete it in your OpenRouter key settings when you're done.

### Anthropic sign-in

Choose a Claude subscription or a Console account, approve in the browser, and paste back the code it shows. A subscription is saved as `anthropic:claude`; a Console sign-in creates an API key saved as `anthropic:console`.

### OpenCode Go

Choose **OpenCode Go API key** and paste the key from your Go subscription ([opencode.ai/console/go](https://opencode.ai/console/go)). Breacher lists Go's models (decision and embedding models are left out, since they can't act, and so are models that train on your requests) and talks to the one you pick through Go's OpenAI-compatible API, `https://opencode.ai/inference/go/openai/v1`. The free-tier models (outside your plan's usage) are listed and marked free, but your requests to them are retained and may be reviewed by the provider, so don't send them anything private. Requests count against your plan's limits; Breacher doesn't estimate a cost. A pay-as-you-go OpenCode key is served from another address and won't work here, so `OPENCODE_API_KEY` isn't read from the environment.

### Cloud routes

Breacher asks your own `aws`, `gcloud` or `az` CLI for short-lived credentials and never stores them. These routes haven't been tested against the real clouds yet.

## Where keys live

Keys go in the OS keychain: Secret Service on Linux, Keychain on macOS, Credential Manager on Windows. They never go in a config file, the logs, the sandbox or the model's context. Only the last four characters of a key are ever shown.

## Environment variables

```sh
export GEMINI_API_KEY=...       # or ANTHROPIC_API_KEY, OPENAI_API_KEY, MISTRAL_API_KEY, GROQ_API_KEY
export BREACHER_MODEL=claude-opus-5-5
breacher
```

| Variable | Meaning |
|---|---|
| `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENAI_API_KEY`, `MISTRAL_API_KEY`, `GROQ_API_KEY` | Used as a read-only account for that provider, never saved |
| `CONTEXT7_API_KEY` | Context7's key (library docs), not a model key |
| `BREACHER_MODEL` | The model. Claude default: `claude-sonnet-5-5`. Required for other providers in CI |
| `BREACHER_EFFORT` | `low`, `medium`, `high`, `xhigh` or `max`. Default: the model's own |
| `BREACHER_LOG` | `error`, `warn`, `info`, `debug` or `trace`. Default: `info` |
| `BREACHER_NOTIFY` | `desktop` (default), `bell` or `off` |
| `NO_COLOR` | Turn colour off |

`GOOGLE_API_KEY` is not read, because it's often a key for another Google service. Surrounding spaces and a trailing newline are trimmed from keys.

## The account switcher

`/connect` lists every account with its model and what it has used across sessions.

| Key | Action |
|---|---|
| `enter` | Switch the open session to this account, even another provider. The conversation goes on |
| `d` | Make it the default |
| `p` | Pin it to the current directory, so sessions started there use it |
| `m` | Change its model, from the models its provider lists (not a cloud account: remove it and add it again). Used from the next turn |
| `r` | Rename |
| `x` | Remove |
| `a` | Add an account |

Pins are kept in Breacher's data folder, never in the project, so nothing the agent writes can choose who pays.

## Per-account usage

The usage shown is summed over all of that account's sessions. A cost Breacher can't know, such as an interrupted step's, shows as `+?`, never as zero. To cap it, set `cost_per_account_usd` (see [Policy and budgets](policy-and-budgets.md)).
