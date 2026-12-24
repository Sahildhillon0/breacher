---
name: ctf-misc
description: CTF misc & OSINT: approach unusual challenges — Python/pyjail and shell sandbox escapes, esolangs, QR/barcodes, scripting a remote service with pwntools tubes, and OSINT (search, metadata, geolocation, archives) scoped to the challenge target. For authorized CTF use only.
---

# CTF Misc & OSINT Playbook

## 1. When to use + scope

Use for the grab-bag: jails/sandbox escapes, weird languages, encoded media
(QR/barcode), "connect to this service and win" automation, and OSINT puzzles.
**Authorized CTF challenges only.** OSINT here targets **challenge-provided
artifacts and fictional challenge personas — never real private individuals.**
Reach remote services only through the scoped proxy / in-scope host list.

## 2. Methodology checklist

1. **Classify**: is it a program to break (jail), a format to decode (QR, esolang),
   a service to script, or an investigation (OSINT)?
2. **Read the source / rules** if given — the whitelist/blacklist defines the win.
3. **Enumerate the sandbox**: what builtins, modules, chars are allowed/blocked?
4. **Pick the smallest escape** that the filter permits.
5. **For services**: script with pwntools; parse the protocol, loop/automate.
6. **For OSINT**: pivot from the given artifact (username, image, domain) outward.
7. **Extract the flag**, validate format.

## 3. Tools & approaches

- `python3` + **pwntools** for tubes; `nc` / `ncat` for manual poking.
- Barcodes: `zbarimg qr.png` (QR/EAN/Code128); PIL to clean up the image.
- Esolangs: online/offline interpreters — Brainfuck, Whitespace, Ook, Piet,
  Malbolge; identify by alphabet (`+-<>[].,` = BF; spaces/tabs = Whitespace).
- OSINT: web search, `exiftool` for image metadata/GPS, reverse image search,
  Wayback Machine / archive.today, `whois`/DNS, cert transparency — all via the
  scoped proxy. Keep it to the challenge's own targets.

## 4. Common challenge types — worked patterns

### Python pyjail escapes

First, fingerprint the filter (what's blocked: `import`, `os`, `eval`, `_`, `.`,
`"`, digits?). Then reach for the least-blocked primitive:

- **Builtins still present** — `__import__('os').system('cat flag*')` or
  `().__class__` chain:
```python
# object -> subclasses -> find a useful class (e.g. subprocess.Popen / os._wrap)
[c for c in ().__class__.__base__.__subclasses__() if 'Popen' in c.__name__]
```
- **No `import` keyword** — use `__import__`, or `breakpoint()` / `help()` to get
  an interactive prompt, or `__builtins__`.
- **Chars blocked** — build strings via `chr()`, `bytes`, f-strings, or
  `getattr`; avoid blocked substrings by concatenation (`'o'+'s'`).
- **`eval(input())` jails** — `[].__class__.__base__.__subclasses__()` to reach
  `os`/`subprocess`; or read the flag with `open('flag.txt').read()` if open is
  allowed.
- **Restricted `__builtins__`** — recover via
  `().__class__.__bases__[0].__subclasses__()` to find `catch_warnings` →
  `._module.__builtins__`.
- Last resort if format-string injection exists: `{0.__class__}`-style traversal.

### Shell / command-injection sandbox escapes

- Filtered spaces → `{cat,flag.txt}` or `cat$IFS$9flag.txt` or `<flag.txt`.
- Filtered slashes → `cd`+relative, or `${PATH:0:1}` to synthesize `/`.
- Blacklisted keywords → quote-splitting `c""at fl'a'g`, globbing `cat fl*`,
  `/???/??t` wildcards, backslashes `\c\a\t`.
- No output → exfil via error channel, timing, or `curl` to an in-scope collector.
- Restricted shell (rbash) → escape via `vi`/`less`/`awk`/`find -exec`/`python -c`.

### Esolangs & encodings

- Identify by alphabet, then run an interpreter. Brainfuck quick-run in Python:
```python
def bf(code, inp=b""):
    tape=[0]*30000; p=0; out=[]; i=0; ip=0
    while i<len(code):
        c=code[i]
        if c=='>':p+=1
        elif c=='<':p-=1
        elif c=='+':tape[p]=(tape[p]+1)%256
        elif c=='-':tape[p]=(tape[p]-1)%256
        elif c=='.':out.append(tape[p])
        elif c==',':tape[p]=inp[ip] if ip<len(inp) else 0; ip+=1
        elif c=='[' and tape[p]==0:
            d=1
            while d: i+=1; d+=(code[i]=='[')-(code[i]==']')
        elif c==']' and tape[p]!=0:
            d=1
            while d: i-=1; d+=(code[i]==']')-(code[i]=='[')
        i+=1
    return bytes(out)
print(bf(open("prog.bf").read()))
```
- Whitespace → use a Whitespace interpreter; Piet → image-based, use `npiet`.

### QR / barcodes

```bash
zbarimg --raw code.png
```
If it won't scan: upscale/threshold with PIL, fix quiet zone, correct rotation,
or reconstruct a damaged QR (modules are a grid — rebuild from pixels and let the
error-correction recover it). Aztec/DataMatrix also via zbar/zxing.

### Scripting a remote service (pwntools)

```python
from pwn import *
io = remote("host", 1337)           # or process([...]) locally
io.recvuntil(b"? ")
io.sendline(b"answer")
# loop: solve N rounds of a proof-of-work / math / game
while True:
    line = io.recvline()
    if b"flag" in line.lower(): print(line); break
    # parse challenge, compute, respond
    io.sendline(str(eval(line.split(b"=")[0])).encode())
io.interactive()
```
Common service puzzles: solve-the-equation loops, hashcash proof-of-work
(brute a suffix so the hash has N leading zeros), guessing games with a weak
PRNG (recover seed/state), or stateful protocols — read the banner, model the
protocol, automate it.

### OSINT (challenge targets only)

- **Image** → `exiftool` for GPS/camera/software; reverse image search; identify
  landmarks/signage/sun angle for geolocation.
- **Username/handle** → check across platforms, pivot to linked accounts the
  challenge intends you to find.
- **Domain/IP** → `whois`, DNS records, certificate transparency logs,
  subdomain enumeration — all through the scoped proxy.
- **Historical content** → Wayback Machine / archive.today for deleted pages.
- Keep strictly to the fictional persona / infrastructure the challenge sets up.
  Do not profile real private people.

## 5. Recovering the flag

- `cat flag*` / `grep -rIE '[A-Za-z0-9_]{2,}\{[^}]*\}'` once you have code exec.
- Decode the final layer (base64/hex) from service output or esolang result.
- Validate against the challenge's flag format before submitting.
