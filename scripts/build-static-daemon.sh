#!/usr/bin/env bash
# Builds the static Linux `breacher-sandboxd` the container backend runs (D-176) and puts it at
# target/static/breacher-sandboxd-static. Needs a Linux host with the glibc static libraries.
set -euo pipefail
cd "$(dirname "$0")/.."
host="$(rustc -vV | sed -n 's/^host: //p')"
case "$host" in
  *-linux-gnu) ;;
  *) echo "build-static-daemon: needs a Linux (gnu) host, not $host" >&2; exit 1 ;;
esac
RUSTFLAGS="-C target-feature=+crt-static" \
  cargo build --release --locked -p breacher-sandbox --bin breacher-sandboxd --target "$host" --target-dir target/static
cp "target/static/$host/release/breacher-sandboxd" target/static/breacher-sandboxd-static
echo "target/static/breacher-sandboxd-static"
