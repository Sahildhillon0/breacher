# Quick start

## Install

```sh
curl -fsSL https://github.com/Sahildhillon0/breacher-harness/releases/latest/download/install.sh | sh   # macOS, Linux
```

```powershell
irm https://github.com/Sahildhillon0/breacher-harness/releases/latest/download/install.ps1 | iex       # Windows
```

`cargo install` works too, and more: see [Installing](../README.md#installing). The rest of this page uses `cargo run -p breacher-harness --`; with an installed release, that's just `breacher`.

## Prerequisites

- On Linux, for the sandbox: `bwrap` from bubblewrap.
- To build from source: Rust 1.85 or newer.

```sh
sudo pacman -S bubblewrap      # Arch
sudo apt install bubblewrap    # Debian, Ubuntu
```

The sandbox needs bubblewrap on Linux; on macOS and Windows it runs in a container (below). On Windows without a container engine, commands run in an AppContainer instead: weaker than the container, and with no network.

## Build from source

```sh
git clone https://github.com/Sahildhillon0/breacher-harness
cd breacher-harness
cargo build --workspace
```

`cargo build --workspace` also builds the sandbox daemon, `breacher-sandboxd`. Breacher looks for it next to the `breacher` binary or on `PATH`. If `bwrap` or the daemon is missing, the sandboxed choices show as unavailable, with the reason.

### No bubblewrap? Use podman or docker

On Linux without `bwrap`, Breacher can run the sandbox in a container instead. You need a working podman or docker, a static build of the daemon, and the image already pulled (Breacher never pulls one itself):

```sh
./scripts/build-static-daemon.sh                       # makes target/static/breacher-sandboxd-static
cp target/static/breacher-sandboxd-static target/debug/   # beside breacher, or anywhere on PATH
podman pull docker.io/library/debian:bookworm-slim     # or: docker pull debian:bookworm-slim
```

The start screen then shows `Sandbox  container (podman) isolated: ...` and the status line `container (podman) ● isolated`. It's a real sandbox, but a weaker one than bubblewrap: you're trusting the container engine too. Commands only get the tools that are in the image. When `bwrap` is installed it's always used instead.

### macOS and Windows: Docker Desktop or Podman

On a Mac or a Windows PC, the sandbox runs in a container too. This hasn't been tested on real Macs or Windows machines yet, and the start screen says so (`UNVERIFIED on macOS`).

1. Install and start Docker Desktop, or Podman with `podman machine init` and `podman machine start`. Colima works on a Mac as well. If the engine isn't running, the sandboxed choices say so and tell you how to start it.
2. Build the daemon inside a container, so it matches your engine (on Windows, run this from Git Bash or WSL):

   ```sh
   ./scripts/build-static-daemon-in-container.sh       # makes target/static/breacher-sandboxd-static
   ```

3. Point Breacher at it and pull the image:

   ```sh
   export BREACHER_CONTAINER_DAEMON="$PWD/target/static/breacher-sandboxd-static"
   docker pull debian:bookworm-slim                    # or: podman pull docker.io/library/debian:bookworm-slim
   ```

   On Windows, set it where you start Breacher, with the Windows path: in PowerShell,
   `$env:BREACHER_CONTAINER_DAEMON = "C:\path\to\breacher-sandboxd-static"` (a Git Bash `/c/...` path
   isn't understood by `breacher.exe`). Or put the file beside `breacher`.

The start screen then shows `Sandbox  container (docker, UNVERIFIED on macOS) isolated: ...`. Keep your project somewhere the engine shares with its VM: your home folder works with all of them. Windows network shares (`\\server\share`) can't be used. Protected paths are weaker here: macOS and Windows ignore letter case, and a command can reach a protected `.git/hooks` as `.GIT/hooks`. The agent has no network here: the domain allowlist only works on Linux for now, so turning the network on is refused.

## Check your setup

```sh
cargo run -p breacher-harness -- doctor
```

`breacher doctor` checks everything Breacher needs on this machine and says what to fix:
- the config file;
- the data folder and history;
- which sandbox it will use (or exactly why there is none);
- whether this folder can be worked in;
- your accounts and the keychain;
- `git`.

It sets nothing up, and exits with an error only when something would stop Breacher working. On a machine where Breacher has already started, it does what a start would: it takes the accounts lock and upgrades the history to this version. Before the first start, it doesn't touch either.

## Try it offline first

```sh
cargo run -p breacher-harness -- --fake
```

`--fake` uses a scripted agent: no API key, no network, and nothing saved to your history. It's a safe way to learn the screens.

## First real run

```sh
cargo run -p breacher-harness
```

1. With no account set up, Breacher opens the setup screen. Paste an Anthropic API key, point it at a local model, or sign in. See [Accounts and providers](accounts-and-providers.md).
2. Breacher asks where the agent works:
   - an **empty sandbox**,
   - **this directory** (your real files, no isolation),
   - **this directory inside the sandbox**, with your real files or a copy.
3. Type a task and press `enter`, for example: `Explain what this project does and list its tests.`
4. The agent starts in **Auto**: it works without asking, each action showing as one line in the transcript (`✓ Ran cargo test  1.2 s`). Press `ctrl-o` to see the latest action's output, and again to fold it. Reading a secrets file such as `.env` still asks: `y` allows, `n` or `esc` refuses.
5. Want it to ask first? Press `shift-tab` to switch to Ask, or set it for every session in `config.toml` (see [Modes and approvals](modes-and-approvals.md)).

## Keys a newcomer needs

| Key | What it does |
|---|---|
| `enter` | Send your message |
| `y` / `n` (or `esc`) | Allow / refuse the action on screen |
| `shift-tab` | Cycle the mode: Ask, Plan, Auto |
| `ctrl-o` | Show or fold an action's output under its line |
| `tab` | Move between your message and the transcript (then `↑`/`↓` choose an action) |
| `m` (when not typing) | Cycle the mode, including LOCKED |
| `ctrl-z` or `/undo` | Show what going back would change, then restore |
| `/connect` | Accounts and setup |
| `/model` | Choose the model for this session |
| `ctrl-s` | List and search sessions |
| `ctrl-n` | Network for this run (off by default in the sandbox) |
| `ctrl-t` | A full-screen terminal of your own where the agent works (`ctrl-]` then `ctrl-t` to come back) |
| `ctrl-p` | The policy in force and where each rule came from |
| `ctrl-k` | Knowledge sources |
| `ctrl-g` / `ctrl-w` / `ctrl-1`..`ctrl-9` | New tab / close tab / switch tab |
| `ctrl-c` | Interrupt. Press twice to quit |

## Next sessions

```sh
breacher --continue    # resume the latest conversation started in this directory
```

Sessions are stored in `~/.local/share/breacher/breacher.db` on Linux (or `$XDG_DATA_HOME/breacher/breacher.db`), `~/Library/Application Support/breacher/breacher.db` on macOS, and `%LOCALAPPDATA%\breacher\breacher.db` on Windows.

Run `breacher --help` for every flag.

## Updating

```sh
breacher update
```

`breacher update` installs the latest release over your copy, after checking it against the release's `SHA256SUMS`. If Homebrew, Scoop, winget or cargo installed Breacher, it prints that tool's update command instead. Running the install script again does the same as `breacher update`.

You don't have to watch for releases. Once a day Breacher asks GitHub whether a newer one is out, and if so the status line shows `⬆ <version> available` and the conversation says how to update. The request carries nothing about you or your projects, but GitHub sees your IP address. To turn the check off, set `BREACHER_NO_UPDATE_CHECK=1`, or put this in `config.toml`:

```toml
update_check = false
```

`breacher doctor` also has an `update` line saying whether you're on the latest release. When the check is off, doctor doesn't ask GitHub either.
