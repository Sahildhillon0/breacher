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
# The bundle holds tools that are a single pinned artifact (a release binary or a pinned source
# checkout), which is what makes it reproducible, checksum-verified and offline: ffuf, sqlmap,
# nuclei, httpx, gobuster, feroxbuster. Tools that need a build or pip, or whose licence restricts
# redistribution, are installed at setup instead (see the harness): pwntools, binwalk, gdb (+pwndbg),
# radare2, john, nmap, and Ghidra (which also needs a JDK). Only the tools with a build_<id> function
# below are ready; more release-binary tools are added here the same way.
set -euo pipefail

DEFAULT_TOOLS="ffuf sqlmap nuclei httpx gobuster feroxbuster"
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

# unpack a .zip with python3's zipfile (python3 is required above); modes are set on install.
unzip_to() { python3 -m zipfile -e "$1" "$2"; }

build_nuclei() {
  local v="3.11.1"
  fetch "https://github.com/projectdiscovery/nuclei/releases/download/v$v/nuclei_${v}_linux_amd64.zip" \
    "ea63d4ae232808cd7c6bc00d0142428e231fab59dae01042246097d195835ab6" "$work/nuclei.zip"
  unzip_to "$work/nuclei.zip" "$work/nuclei.d"
  install -m 0755 "$work/nuclei.d/nuclei" "$bundle/bin/nuclei"
  cp "$work/nuclei.d/LICENSE.md" "$bundle/licenses/nuclei.LICENSE"
  # nuclei fetches its templates on first run; in the sandbox that needs the network proxy.
}

build_httpx() {
  local v="1.13.1"
  fetch "https://github.com/projectdiscovery/httpx/releases/download/v$v/httpx_${v}_linux_amd64.zip" \
    "04c90929d8b20afec1ba859036beb86277cefa91e48adeff770137c9b37a9866" "$work/httpx.zip"
  unzip_to "$work/httpx.zip" "$work/httpx.d"
  install -m 0755 "$work/httpx.d/httpx" "$bundle/bin/httpx"
  cp "$work/httpx.d/LICENSE.md" "$bundle/licenses/httpx.LICENSE"
}

build_gobuster() {
  local v="3.8.2"
  fetch "https://github.com/OJ/gobuster/releases/download/v$v/gobuster_Linux_x86_64.tar.gz" \
    "c8a8c6a966eeb011d682a0ef2305a3e3a86b8b3fabe744350c00a766cc0f8021" "$work/gobuster.tgz"
  tar -xzf "$work/gobuster.tgz" -C "$work" gobuster LICENSE
  install -m 0755 "$work/gobuster" "$bundle/bin/gobuster"
  cp "$work/LICENSE" "$bundle/licenses/gobuster.LICENSE"
}

build_feroxbuster() {
  local v="2.14.0"
  fetch "https://github.com/epi052/feroxbuster/releases/download/v$v/x86_64-linux-feroxbuster.tar.gz" \
    "3ab2cefdb03af090bcf11c4b82bd85a7e8a2b4439237ac06993568eade28ee96" "$work/ferox.tgz"
  tar -xzf "$work/ferox.tgz" -C "$work" feroxbuster
  install -m 0755 "$work/feroxbuster" "$bundle/bin/feroxbuster"
  # The tarball carries no licence; take feroxbuster's MIT LICENSE from the tag.
  fetch "https://raw.githubusercontent.com/epi052/feroxbuster/v$v/LICENSE" \
    "fa189713b5ba5b96fd8d6b3905aba1ca7fb925f85a14f7843579e7a28dba93ea" "$bundle/licenses/feroxbuster.LICENSE"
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
