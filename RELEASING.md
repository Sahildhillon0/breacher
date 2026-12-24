# Releasing Breacher

A release is a `v*` tag. `.github/workflows/release.yml` (D-187) then:

1. checks the tag matches `version` in `Cargo.toml`'s `[workspace.package]`;
2. builds the archives:

   | Archive | Holds |
   |---|---|
   | `breacher-<v>-x86_64-unknown-linux-gnu.tar.gz`, `…-aarch64-unknown-linux-gnu.tar.gz` | `breacher`, `breacher-sandboxd`, `breacher-sandboxd-static` (built on Ubuntu 22.04: glibc 2.35+) |
   | `breacher-<v>-aarch64-apple-darwin.tar.gz`, `…-x86_64-apple-darwin.tar.gz` | `breacher`, and the static Linux daemon for the engine's VM (arm64, x86_64) |
   | `breacher-<v>-x86_64-pc-windows-msvc.zip` | `breacher.exe`, and the x86_64 static Linux daemon |

3. publishes a GitHub Release with them, `SHA256SUMS`, `install.sh`, `install.ps1` and the Scoop
   manifest, with notes from `packaging/render.sh`;
4. updates the Homebrew tap and the Scoop bucket, and submits the winget manifests. Each of these
   is skipped, with a notice in the run, until its secret is set.

The binaries aren't signed (macOS Gatekeeper and Windows SmartScreen may warn); the release notes
say what to do.

## Cutting one

```sh
# on main, with CI green
# Edit the version line under [workspace.package] in Cargo.toml (e.g. 0.2.0), then:
cargo update -w                                           # Cargo.lock follows
git commit -am "release 0.2.0" && git push
git tag v0.2.0 && git push origin v0.2.0
```

A published release is never rebuilt (its hashes would change under people who installed it): bump the version instead. A release still in draft, from a run that failed part-way, can be finished by running the workflow by hand with its tag.

A pull request that changes `release.yml`, `packaging/`, the install scripts, the static daemon script or `Cargo.toml`/`Cargo.lock` runs the whole build and packaging as a dry run, publishing nothing.

## One-time setup for the package managers

| What | Needs |
|---|---|
| Homebrew: `brew install sahildhillon0/tap/breacher` | a public repo `Sahildhillon0/homebrew-tap`, and a repository secret `HOMEBREW_TAP_TOKEN`: a fine-grained token with Contents read and write on that repo |
| Scoop: `scoop bucket add breacher https://github.com/sahildhillon0/scoop-bucket` | a public repo `Sahildhillon0/scoop-bucket`, and `SCOOP_BUCKET_TOKEN` the same way |
| winget: `winget install Sahildhillon0.Breacher` | `WINGET_TOKEN`: a classic token with `public_repo`, which `wingetcreate` uses to fork `microsoft/winget-pkgs` and open the pull request. Microsoft reviews it, so it shows up in winget a day or so later |

## Trying the install scripts without a release

Both scripts take `BREACHER_RELEASES_URL` (with `BREACHER_VERSION`), to point them at a mirror or a
local server holding `download/v<version>/<archive>` and `SHA256SUMS`, and `install.ps1` takes
`BREACHER_NO_MODIFY_PATH=1` to leave `PATH` alone. `BREACHER_INSTALL_DIR` picks the folder.
