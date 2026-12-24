#!/bin/sh
# Installs Breacher on macOS or Linux from its GitHub release (D-187):
#   curl -fsSL https://github.com/Sahildhillon0/breacher-harness/releases/latest/download/install.sh | sh
# Downloads the archive for this OS and CPU, checks it against the release's SHA256SUMS, and puts
# breacher (and its sandbox daemons) in ~/.local/bin, or BREACHER_INSTALL_DIR. BREACHER_VERSION picks a
# release (e.g. 0.1.0); the latest by default. BREACHER_RELEASES_URL replaces
# https://github.com/Sahildhillon0/breacher-harness/releases (a mirror, or a test server; it then needs
# BREACHER_VERSION). Needs curl or wget, tar, and sha256sum or shasum.
#
# Everything is in main, called on the last line: a download cut short runs nothing.

set -eu

repo="Sahildhillon0/breacher-harness"

say() { printf 'breacher: %s\n' "$*"; }
fail() {
  printf 'breacher: %s\n' "$*" >&2
  exit 1
}

fetch() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then
    wget -q "$1" -O "$2"
  else
    fail "needs curl or wget"
  fi
}

# The CPU to install for. A shell under Rosetta on Apple silicon says x86_64, but the arm64 build
# is the right one there, and its container daemon matches the engine's arm64 VM.
cpu() {
  case "$(uname -m)" in
    x86_64 | amd64)
      if [ "$(uname -s)" = Darwin ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ]; then
        echo aarch64
      else
        echo x86_64
      fi
      ;;
    arm64 | aarch64) echo aarch64 ;;
    *) fail "no build for this CPU ($(uname -m))" ;;
  esac
}

# The Linux builds need glibc 2.35 or later (they are built on Ubuntu 22.04). Refuses musl
# (Alpine) and older glibc before downloading, rather than installing a binary that can't start.
check_glibc() {
  if ldd --version 2>&1 | grep -qi musl; then
    fail "this Linux uses musl (Alpine?): the builds need glibc 2.35 or later; build from source instead"
  fi
  glibc="$(ldd --version 2>/dev/null | head -n 1 | grep -oE '[0-9]+\.[0-9]+$' || true)"
  if [ -z "$glibc" ]; then
    say "couldn't tell the glibc version; the builds need 2.35 or later"
    return
  fi
  major="${glibc%%.*}"
  minor="${glibc#*.}"
  if [ "$major" -lt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -lt 35 ]; }; then
    fail "glibc $glibc is too old: the builds need 2.35 or later (Ubuntu 22.04, Debian 12, Fedora 36 and newer); build from source instead"
  fi
}

main() {
  dir="${BREACHER_INSTALL_DIR:-$HOME/.local/bin}"
  os="$(uname -s)"
  arch="$(cpu)"
  case "$os" in
    Linux)
      target="$arch-unknown-linux-gnu"
      check_glibc
      ;;
    Darwin) target="$arch-apple-darwin" ;;
    *) fail "this script is for macOS and Linux; on Windows use install.ps1" ;;
  esac

  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT INT TERM

  if [ -n "${BREACHER_VERSION:-}" ]; then
    version="${BREACHER_VERSION#v}"
  else
    fetch "https://api.github.com/repos/$repo/releases/latest" "$work/latest.json"
    version="$(sed -n 's/.*"tag_name": *"v\{0,1\}\([^"]*\)".*/\1/p' "$work/latest.json" | head -n 1)"
    [ -n "$version" ] || fail "couldn't find the latest release"
  fi

  name="breacher-$version-$target"
  base="${BREACHER_RELEASES_URL:-https://github.com/$repo/releases}/download/v$version"

  say "downloading $name"
  fetch "$base/$name.tar.gz" "$work/$name.tar.gz"
  fetch "$base/SHA256SUMS" "$work/SHA256SUMS"

  want="$(awk -v f="$name.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "$work/SHA256SUMS")"
  [ -n "$want" ] || fail "SHA256SUMS has no line for $name.tar.gz"
  if command -v sha256sum >/dev/null 2>&1; then
    got="$(sha256sum "$work/$name.tar.gz" | awk '{ print $1 }')"
  else
    got="$(shasum -a 256 "$work/$name.tar.gz" | awk '{ print $1 }')"
  fi
  [ "$want" = "$got" ] || fail "the download's checksum doesn't match SHA256SUMS: not installing it"

  tar -xzf "$work/$name.tar.gz" -C "$work"
  mkdir -p "$dir"
  for file in breacher breacher-sandboxd breacher-sandboxd-static; do
    if [ -f "$work/$name/$file" ]; then
      cp "$work/$name/$file" "$dir/$file.new"
      chmod 755 "$dir/$file.new"
      mv -f "$dir/$file.new" "$dir/$file"
    fi
  done
  say "installed breacher $version in $dir"

  case ":$PATH:" in
    *":$dir:"*) ;;
    *) say "$dir isn't on your PATH: add it (for example to ~/.profile) with: export PATH=\"$dir:\$PATH\"" ;;
  esac
  if [ "$os" = Linux ] && ! command -v bwrap >/dev/null 2>&1; then
    say "the sandbox needs bubblewrap: apt install bubblewrap, pacman -S bubblewrap or dnf install bubblewrap"
  fi
  if [ "$os" = Darwin ]; then
    say "the sandbox runs in Docker Desktop or Podman (with debian:bookworm-slim pulled)"
  fi
  say "run 'breacher doctor' to check the setup, then 'breacher' in a project folder"
}

main "$@"
