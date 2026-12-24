---
name: ctf-rev
description: CTF reverse engineering playbook — triage an unknown binary (file, strings, binwalk), do static analysis in radare2 and Ghidra, dynamic analysis with gdb/pwndbg (breakpoints, watchpoints, patching), and crack common patterns (license/flag checks, XOR/crypto routines, VMs, obfuscation, anti-debug) to recover the flag. Use for authorized CTF reversing challenges.
---

# CTF Reverse Engineering (rev)

## 1. When to use + scope

Use this when you have an unknown binary (ELF/PE/Mach-O, firmware blob, bytecode, or
packed executable) and must understand what it does to recover a flag — usually by
finding the check that validates a correct input, or by extracting/decoding embedded
data. The win condition is the flag string, typically `CTF{...}` / `flag{...}`.

**Scope note:** AUTHORIZED CTF challenges, training labs, and in-scope engagement
artifacts only. Do not reverse or redistribute software you are not permitted to
analyze.

## 2. Methodology checklist

1. **Triage**: `file`, `strings`, `checksec`/`rabin2 -I` — arch, format, packer, hints.
2. **Carve** embedded data if it's a blob/firmware: `binwalk`, `binwalk -e`.
3. **Grep strings** for the flag directly, format hints, prompts, and symbol names.
4. **Find `main`/entry** and the input→comparison path (where user input meets a check).
5. **Static read** the check in radare2 (fast triage) and/or Ghidra (clean decompile).
6. **Identify the pattern** (section 4): direct compare, XOR/arith transform, crypto,
   VM/bytecode interpreter, obfuscation, anti-debug.
7. **Go dynamic** when static is slow or data is computed at runtime: breakpoints,
   watchpoints, dump memory, patch branches.
8. **Recover the input/flag**: solve the constraints (by hand, script, or z3), or read
   it straight out of memory.
9. **Verify** by feeding the recovered input back to the binary.

## 3. Tools & commands

**Triage:**
```bash
file ./chall
strings -n 6 ./chall | grep -iE 'flag|ctf\{|correct|wrong|key|license|password'
rabin2 -I ./chall          # bininfo: arch, bits, canary, pic, stripped
rabin2 -z ./chall          # strings with addresses (xref targets)
nm -C ./chall 2>/dev/null  # symbols/demangled if not stripped
```

**Embedded / packed data:**
```bash
binwalk ./blob.bin         # scan for embedded files / signatures
binwalk -e ./blob.bin      # auto-extract (into _blob.bin.extracted/)
upx -d ./chall             # if 'strings' shows UPX! -> unpack
# entropy high + few strings -> likely packed/encrypted
```

**radare2 (fast interactive static + some dynamic):**
```bash
r2 -A ./chall              # open + auto-analyze (same as aaa inside)
[0x..]> aaa                # analyze all
[0x..]> afl                # list functions
[0x..]> afl~main           # grep function list for main
[0x..]> s main; pdf        # seek + disassemble function
[0x..]> pdc                # pseudo-decompile (quick C-ish view)
[0x..]> axt @ sym.check    # xrefs TO a function/addr
[0x..]> iz                 # strings in data sections
[0x..]> VV                 # visual graph (ASCII CFG); Vv for panels
[0x..]> / flag             # search bytes/strings in memory
```
Debug mode: `r2 -d ./chall`, then `db <addr>` (breakpoint), `dc` (continue),
`dr` (registers), `px @ <addr>` (hexdump).

**Ghidra (best decompiler for dense logic):**
```bash
ghidraRun                                   # GUI: import -> auto-analyze -> decompile
# headless (batch / scripted):
analyzeHeadless /tmp/proj ctf -import ./chall -postScript Decompile.java
```
In the GUI: double-click `main`, read the Decompiler pane; rename variables (L) and
functions to track meaning; `Ctrl+Shift+G` for xrefs; use "Window → Defined Strings".
Use Ghidra to understand *logic*; use radare2 to move fast and for dynamic peeking.

**gdb + pwndbg (dynamic):**
```bash
gdb ./chall
pwndbg> b *0x401234 / b main      # break at the check
pwndbg> r AAAA                    # run with input
pwndbg> watch *0x4040a0           # break when a memory cell changes
pwndbg> p $rax / x/s $rdi         # inspect compare operands
pwndbg> telescope $rsp 20
pwndbg> set {int}0x4040a0 = 1     # patch a variable
pwndbg> set $eflags ^= (1<<6)     # flip ZF to force a branch (jz/jnz)
pwndbg> dump memory out.bin 0x.. 0x..   # dump a decoded buffer
```

## 4. Common patterns & how to crack them

**Direct comparison** (`strcmp(input, "secret")` or char-by-char):
- The flag/key is often a literal — grep strings, or break at the compare and read the
  expected operand (`x/s $rsi`).

**XOR / arithmetic transform** (`for i: out[i] = in[i] ^ key[i%n] (+c)`):
- Reconstruct the transform, then invert it. Often the stored "target" bytes are the
  encoded flag; XOR is its own inverse:
```python
enc = bytes.fromhex('...')      # bytes pulled from .data / Ghidra
key = b'somekey'
print(bytes(c ^ key[i % len(key)] for i, c in enumerate(enc)))
```
- If only `enc` is known and it's single-byte XOR, brute all 256 keys and look for
  printable / `{`.

**Crypto routines** (AES/RC4/base64/custom): identify by constants — AES S-box
(`0x63,0x7c,0x77...`), RC4 KSA loop (256-byte array swap), base64 alphabet string.
Reimplement in Python or feed the key+ciphertext to a known lib to decrypt.

**Per-character constraint checks** (each input byte tested independently, e.g.
`in[i]*3 + 7 == const[i]`): extract the constants array and solve, or hand each
constraint to **z3**:
```python
from z3 import *
s = Solver(); c = [BitVec(f'c{i}',8) for i in range(N)]
for i in range(N):
    s.add(c[i]*3 + 7 == consts[i])
s.check(); m = s.model()
print(bytes(m[c[i]].as_long() for i in range(N)))
```

**VM / bytecode interpreter** (a big `switch` on an opcode byte, a program array in
`.data`): identify the dispatch loop and each handler, recover the opcode table, then
disassemble the embedded program by hand or with a small script. The flag check lives
in the VM "program," not native code.

**Obfuscation / packing**: if the decompile is junk or strings are empty, suspect a
packer (UPX → `upx -d`) or runtime decryption. Dynamic beats static here: let it
unpack in memory, then `dump memory` the real code / decoded strings.

**Anti-debug** (`ptrace(PTRACE_TRACEME)`, `/proc/self/status` TracerPid, timing checks):
- Patch the check: in gdb set the return value (`set $rax = 0`) or flip the branch;
  in radare2 write a patch (`r2 -w`, `wa nop @ addr`, or `wx` the opcode).
- Or NOP the `ptrace` call site statically and run the patched binary.

## 5. Recovering the flag

- **Found as a literal / decoded buffer**: read it out — `strings` after unpack,
  `x/s`, or `dump memory` then `strings out.bin | grep -i '{'`.
- **Must supply correct input**: solve the constraints (by hand, script, or z3), then
  run the binary with that input to confirm it prints "correct"/the flag.
- **Flag is computed from your input**: the correct input often *is* the flag, or the
  program prints it after acceptance.
- Flags match `\w+\{.*?\}` — grep final output for that. If the challenge gives no
  prompt, the flag is usually sitting in `.rodata` / a decoded buffer: search memory
  (`/ {` in r2, or grep a memory dump).
- Always **verify**: feed the recovered value back into the binary and check it is
  accepted.
