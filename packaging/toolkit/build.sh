#!/usr/bin/env bash
# Builds an offensive-toolkit bundle (Stage 18, #20): a directory the sandbox mounts read-only,
# with a manifest.json, a bin/ on PATH, each tool's files, and each tool's licence. It also writes
# a .tar.gz and its line in SHA256SUMS, which the harness checks before it uses a downloaded bundle.
#
#   packaging/toolkit/build.sh <version> <out-dir> [tool ...]
#
# Run it on Linux (x86_64) with curl, tar and python3, or through build-in-container.sh. With no
# tools named it builds DEFAULT_TOOLS. Each download is checked against a pinned SHA-256, so a build
# is the same every time; a new or changed download fails and prints the hash to pin.
#
# The full bundle is: ffuf, sqlmap, pwntools (+ python), gdb (+ pwndbg), radare2, binwalk, john.
# Ghidra ships as its own bundle (it needs Java); nmap is installed at setup, not bundled, because
# its licence restricts redistribution. Only the tools with a build_<id> function below are ready;
# the rest are added here as their steps land, and DEFAULT_TOOLS grows with them.
set -euo pipefail

DEFAULT_TOOLS="ffuf sqlmap"
TARGET="x86_64-unknown-linux-gnu"
# Where the bundle is mounted in the sandbox; wrappers that call an interpreter use it.
INSIDE="/opt/breacher-toolkit"

version="${1:?usage: build.sh <version> <out-dir> [tool ...]}"
out="${2:?usage: build.sh <version> <out-dir> [tool ...]}"
shift 2
tools=("$@")
[ "${#tools[@]}" -eq 0 ] && read -r -a tools <<< "$DEFAULT_TOOLS"

for cmd in curl tar python3 sha256sum; do
  command -v "$cmd" >/dev/null || { echo "build.sh: needs $cmd" >&2; exit 1; }
done

name="breacher-toolkit-$version-$TARGET"
bundle="$out/$name"
rm -rf "$bundle"
mkdir -p "$bundle/bin" "$bundle/tools" "$bundle/licenses"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# fetch <url> <sha256> <dest> — download and verify, so every build is identical.
fetch() {
  local url="$1" want="$2" dest="$3"
  echo "  fetch $url"
  curl -fsSL "$url" -o "$dest"
  local got; got="$(sha256sum "$dest" | cut -d' ' -f1)"
  if [ "$got" != "$want" ]; then
    echo "build.sh: $url" >&2
    echo "  sha256 is $got, expected $want (pin this if the version is right)" >&2
    exit 1
  fi
}

build_ffuf() {
  local v="2.1.0"
  fetch "https://github.com/ffuf/ffuf/releases/download/v$v/ffuf_${v}_linux_amd64.tar.gz" \
    "fc2c82736c14dcbea4daf3d3cf3878c1c4773008ba45c2bc0fceba7d17b40bb5" "$work/ffuf.tgz"
  tar -xzf "$work/ffuf.tgz" -C "$work" ffuf LICENSE
  install -m 0755 "$work/ffuf" "$bundle/bin/ffuf"
  cp "$work/LICENSE" "$bundle/licenses/ffuf.LICENSE"
}

build_sqlmap() {
  local v="1.9"
  fetch "https://github.com/sqlmapproject/sqlmap/archive/refs/tags/$v.tar.gz" \
    "7954fb45930ad5a0fb49834d42d3c895dbf9723784c439ee1d47a12615a5307c" "$work/sqlmap.tgz"
  mkdir -p "$bundle/tools/sqlmap"
  tar -xzf "$work/sqlmap.tgz" -C "$bundle/tools/sqlmap" --strip-components=1
  cp "$bundle/tools/sqlmap/LICENSE" "$bundle/licenses/sqlmap.LICENSE"
  cat > "$bundle/bin/sqlmap" <<WRAP
#!/bin/sh
exec python3 "$INSIDE/tools/sqlmap/sqlmap.py" "\$@"
WRAP
  chmod 0755 "$bundle/bin/sqlmap"
}

ids=()
for tool in "${tools[@]}"; do
  if ! declare -f "build_$tool" >/dev/null; then
    echo "build.sh: no builder for '$tool' yet" >&2
    exit 1
  fi
  echo "building $tool"
  "build_$tool"
  ids+=("$tool")
done

# manifest.json: the bundle's version and its tools, by id.
{
  printf '{\n  "version": "%s",\n  "tools": [\n' "$version"
  for i in "${!ids[@]}"; do
    sep=","; [ "$i" -eq $(( ${#ids[@]} - 1 )) ] && sep=""
    printf '    { "id": "%s" }%s\n' "${ids[$i]}" "$sep"
  done
  printf '  ]\n}\n'
} > "$bundle/manifest.json"
python3 -c 'import json,sys; json.load(open(sys.argv[1]))' "$bundle/manifest.json"

# A deterministic archive: fixed order, times and ownership, and gzip without its timestamp, so
# the same tools always give the same bytes (and the same SHA-256 the harness pins).
tar --sort=name --mtime="@0" --owner=0 --group=0 --numeric-owner -C "$out" -cf - "$name" \
  | gzip -n -9 > "$out/$name.tar.gz"
( cd "$out" && sha256sum "$name.tar.gz" >> SHA256SUMS )
echo "built $bundle (${#ids[@]} tools: ${ids[*]})"
echo "wrote $out/$name.tar.gz"
