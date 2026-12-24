#!/usr/bin/env bash
# Installs the toolkit's install-at-setup tools (Stage 18, #20) on Debian/Ubuntu, under /usr so both
# sandbox backends see them: the bwrap sandbox mounts the host's /usr read-only, and the container
# backend's image is built from this script (see Dockerfile), so there is one tool list.
#
# These are the tools that don't fit the reproducible bundle (packaging/toolkit/build.sh) because
# they need a package manager, pip, or a build, or their licence restricts redistribution:
#   nmap, gdb (+ pwndbg), radare2, john, binwalk, pwntools, and with --ghidra, Ghidra (+ a JDK).
#
#   packaging/toolkit/setup.sh [--ghidra]
#
# apt needs root: on a host, run it with sudo. It records what it installed in a marker the harness
# reads (/usr/local/share/breacher/toolkit-setup.json), so the agent is told which tools it has.
set -euo pipefail

want_ghidra=0
for arg in "$@"; do
  case "$arg" in
    --ghidra) want_ghidra=1 ;;
    *) echo "setup.sh: unknown argument '$arg' (only --ghidra)" >&2; exit 1 ;;
  esac
done

as_root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }

# verify <file> <sha256> — fail unless the download matches, printing the real hash to pin.
verify() {
  local got; got="$(sha256sum "$1" | cut -d' ' -f1)"
  if [ "$got" != "$2" ]; then
    echo "setup.sh: $1 sha256 is $got, expected $2" >&2
    exit 1
  fi
}

installed=()

echo "== apt: nmap gdb radare2 john binwalk =="
as_root env DEBIAN_FRONTEND=noninteractive apt-get update -qq
as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
  nmap gdb radare2 john binwalk python3 python3-pip git curl ca-certificates unzip
installed+=(nmap gdb radare2 john binwalk)

echo "== pwntools (pip, into /usr/local) =="
# --break-system-packages puts it under /usr/local, the admin space, not the distro's packages.
as_root pip3 install --break-system-packages --no-cache-dir pwntools
installed+=(pwntools)

echo "== pwndbg (from its tag; a 'pwndbg' launcher beside gdb) =="
# pwndbg isn't on PyPI; it installs from git and leaves a 'pwndbg' launcher that starts gdb with it.
if as_root pip3 install --break-system-packages --no-cache-dir \
    "git+https://github.com/pwndbg/pwndbg.git@2026.10.28" && command -v pwndbg >/dev/null; then
  installed+=(pwndbg)
else
  echo "  pwndbg not installed (gdb still works); skipping"
fi

if [ "$want_ghidra" = 1 ]; then
  echo "== Ghidra 12.2 + Temurin JDK 21 (into /usr/local) =="
  tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
  jdk_url="https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz"
  gh_url="https://github.com/NationalSecurityAgency/ghidra/releases/download/Ghidra_12.2_build/ghidra_12.2_PUBLIC_20261016.zip"
  curl -fsSL "$jdk_url" -o "$tmp/jdk.tgz"
  verify "$tmp/jdk.tgz" "bb8a93f9ae6e7a693b2b721e85dbeff26ae1a77447985a8d7afcdd9c7cf6222e"
  curl -fsSL "$gh_url" -o "$tmp/ghidra.zip"
  verify "$tmp/ghidra.zip" "2c2cd776db3c1f6a097ba418922378ac3649cadd5e844a6f5f088ae628a7be67"
  as_root rm -rf /usr/local/share/breacher-jdk21 /usr/local/share/ghidra
  as_root mkdir -p /usr/local/share/breacher-jdk21 /usr/local/share
  as_root tar -xzf "$tmp/jdk.tgz" -C /usr/local/share/breacher-jdk21 --strip-components=1
  as_root unzip -q "$tmp/ghidra.zip" -d /tmp/ghidra-x
  as_root sh -c 'mv /tmp/ghidra-x/ghidra_* /usr/local/share/ghidra && rmdir /tmp/ghidra-x'
  # Wrappers on PATH that point Ghidra at the bundled JDK.
  for prog in ghidraRun analyzeHeadless; do
    as_root tee "/usr/local/bin/$prog" >/dev/null <<WRAP
#!/bin/sh
export JAVA_HOME=/usr/local/share/breacher-jdk21
exec /usr/local/share/ghidra/support/$prog "\$@"
WRAP
    as_root chmod 0755 "/usr/local/bin/$prog"
  done
  as_root ln -sf /usr/local/bin/ghidraRun /usr/local/bin/ghidra
  installed+=(ghidra)
fi

echo "== recording what was installed =="
marker=/usr/local/share/breacher/toolkit-setup.json
as_root mkdir -p "$(dirname "$marker")"
printf '%s\n' "${installed[@]}" \
  | python3 -c 'import json,sys; print(json.dumps({"tools":[t.strip() for t in sys.stdin if t.strip()]}))' \
  | as_root tee "$marker" >/dev/null

echo "installed: ${installed[*]}"
echo "wrote $marker"
