#!/usr/bin/env bash
# Builds the static Linux `breacher-sandboxd` inside a throwaway Rust container, for hosts that
# can't build one themselves (macOS, Windows through Git Bash or WSL; D-180). The engine's VM
# runs the build, so the daemon matches the engine's architecture. Needs network access to pull
# the Rust image and the crates; the result is target/static/breacher-sandboxd-static.
#   scripts/build-static-daemon-in-container.sh [docker|podman]
set -euo pipefail
cd "$(dirname "$0")/.."
engine="${1:-}"
if [ -z "$engine" ]; then
  for e in podman docker; do
    if command -v "$e" >/dev/null 2>&1 && "$e" info >/dev/null 2>&1; then engine="$e"; break; fi
  done
fi
if [ -z "$engine" ]; then
  echo "build-static-daemon-in-container: no running podman or docker (start Docker Desktop or \`podman machine start\`)" >&2
  exit 1
fi
image="docker.io/library/rust:1-bookworm"
src="$PWD"
# Git Bash (MSYS) rewrites arguments that look like POSIX paths before docker.exe sees them:
# `/c/x:/src` would become `C:\x;C:\Program Files\Git\src`. Turn that off and give the engine
# the Windows form of the folder (`C:/x`) instead.
case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'; src="$(cygpath -m "$PWD")" ;;
esac
# The build's own target dir, so host build output (another OS's) is never mixed in.
"$engine" run --rm -v "$src:/src" -w /src -e CARGO_TARGET_DIR=/src/target/static-container \
  "$image" sh -c 'host="$(rustc -vV | sed -n "s/^host: //p")" &&
    RUSTFLAGS="-C target-feature=+crt-static" cargo build --release -p breacher-sandbox --bin breacher-sandboxd --target "$host" &&
    mkdir -p target/static &&
    cp "target/static-container/$host/release/breacher-sandboxd" target/static/breacher-sandboxd-static'
echo "target/static/breacher-sandboxd-static"
