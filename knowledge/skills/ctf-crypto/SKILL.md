---
name: ctf-crypto
description: CTF cryptography: recognise the scheme first, then run the classic attacks — RSA (small e, common modulus, Wiener, Fermat, factordb, LSB/padding oracles), AES modes (ECB, CBC bit-flip & padding oracle, CTR nonce reuse), hashes (identify, crack, length-extension), classical ciphers (XOR, Vigenere, substitution), and encodings. For authorized CTF use only.
---

# CTF Cryptography Playbook

## 1. When to use + scope

Use this when a challenge hands you ciphertext, a key-handling bug, a crypto
oracle service, or "encrypted" data and wants the plaintext/flag. **Authorized
CTF / lab targets only.** Reach in-scope services only through the scoped proxy;
do not attack keys, hosts, or data you are not explicitly permitted to.

Golden rule: **recognise the scheme before you attack it.** Most wasted time in
crypto CTF comes from attacking the wrong primitive.

## 2. Methodology checklist

1. **Collect everything**: ciphertext, source (`.py`, `.sage`), public params
   (N, e, c), any oracle/service, and the format of the expected flag (e.g.
   `flag{...}`, `CTF{...}`).
2. **Read the source if given** — the intended bug is almost always visible
   (reused nonce, small e, no padding check feedback, custom PRNG seed).
3. **Identify the scheme**: encoding vs classical vs symmetric (AES/DES) vs
   asymmetric (RSA/ECC) vs hash. Use the recognition table below.
4. **Measure**: ciphertext length, alphabet, entropy, block alignment (mult. of
   8 or 16?), repeated blocks.
5. **Check the easy wins first**: encodings, factordb for N, known-plaintext,
   tiny keyspaces.
6. **Match to a known attack** and apply the matching snippet.
7. **Automate against oracles** with pwntools; don't hand-poke a padding oracle.
8. **Decode to flag**, validate against the expected format.

### Recognition quick table
- Only `A–Za–z0–9+/=` → **base64**; `A–Z2–7=` → **base32**; all hex → **hex**;
  `%xx` → URL; `\u` / `&#` → unicode/html entities.
- Numbers `n`, `e`, `c` (e often 3 or 65537) → **RSA**.
- Blob length multiple of 16, binary → **AES** (or 8 → DES/3DES).
- Fixed-length hex: 32=MD5, 40=SHA1, 64=SHA256, 128=SHA512; `$...$` → crypt hash.
- Readable-ish letters only, frequency looks like English → **classical**
  (Caesar/Vigenere/substitution).
- Equal-length key & msg, XOR-ish → **one-time-pad / repeating-key XOR**.
- Curve params / points `(x,y)`, `G`, `P` → **ECC**.

## 3. Tools & approaches

- `python3` with **pycryptodome** (`from Crypto.Util.number import ...`),
  **sympy**, **gmpy2** if present; **pwntools** for oracle services.
- Factoring: try **factordb** first (via the scoped proxy), then
  `sympy.factorint`, Fermat (close primes), Pollard rho.
- Hash ID & cracking: `john`, `hashid`/`hashcat` modes; wordlists if provided.
- `xortool` (or hand-rolled) for repeating-key XOR; `CyberChef`-style
  decode chains you implement in Python.
- Quick encoding sweep:

```python
import base64, binascii
s = b"..."   # bytes
for name, fn in [("b64", base64.b64decode), ("b32", base64.b32decode),
                 ("hex", binascii.unhexlify), ("b85", base64.b85decode)]:
    try:
        print(name, fn(s)[:80])
    except Exception as e:
        print(name, "x", e)
```

## 4. Common challenge types — worked patterns

### RSA

Setup helpers:
```python
from Crypto.Util.number import long_to_bytes, inverse, GCD
# given n, e, c
```

- **Small e, no padding (e=3)** — if `m^e < n`, plaintext is just the integer
  cube root:
```python
import gmpy2
m, exact = gmpy2.iroot(c, e)
if exact: print(long_to_bytes(int(m)))
```
  If `m^e` slightly exceeds n, try adding `k*n` for small k before rooting.

- **Factorable / known N** — look up on factordb; or Fermat when `p,q` close:
```python
import gmpy2
def fermat(n):
    a = gmpy2.isqrt(n)
    if a*a < n: a += 1
    while True:
        b2 = a*a - n
        b = gmpy2.isqrt(b2)
        if b*b == b2: return int(a-b), int(a+b)
        a += 1
p, q = fermat(n)
d = inverse(e, (p-1)*(q-1)); print(long_to_bytes(pow(c, d, n)))
```

- **Common modulus** — same N, two coprime e1,e2, two ciphertexts:
```python
g, a, b = (lambda x,y: __import__('math').gcd(x,y), None, None)  # use ext gcd
def egcd(a,b):
    if b==0: return (a,1,0)
    g,x,y = egcd(b,a%b); return (g, y, x-(a//b)*y)
g, s1, s2 = egcd(e1, e2)
c2i = inverse(c2, n) if s2 < 0 else c2
m = (pow(c1, s1, n) * pow(c2, s2, n)) % n  # handle negative exps via inverse
print(long_to_bytes(m))
```

- **Wiener (small d)** — use continued-fraction attack (RsaCtfTool, or
  `sympy`-based convergents of e/n) when e is huge.

- **LSB / parity oracle** — service tells you parity of decrypted msg: binary
  search the plaintext by multiplying `c` by `2^e`.

- **Padding oracle (RSA / Bleichenbacher)** — PKCS#1 v1.5 decrypt oracle →
  adaptive chosen-ciphertext; automate with pwntools, it is slow but mechanical.

- Swiss-army fallback: **RsaCtfTool** covers most of the above if present.

### AES / block ciphers

- **ECB detection** — identical plaintext blocks → identical ciphertext blocks:
```python
ct = bytes.fromhex(hexct)
blocks = [ct[i:i+16] for i in range(0, len(ct), 16)]
print("ECB" if len(blocks) != len(set(blocks)) else "not obvious ECB")
```
  **ECB byte-at-a-time decryption** when you control a prefix: align the unknown
  byte to a block boundary, brute 1 byte at a time against the oracle.

- **CBC bit-flipping** — flip a byte in ciphertext block `C[i]` to flip the
  corresponding plaintext byte in `P[i+1]`: `C[i][j] ^= P_have[j] ^ P_want[j]`.
  Classic for turning `admin=0` into `admin=1`.

- **CBC padding oracle** — oracle leaks valid/invalid PKCS#7 padding → recover
  plaintext block by block. Use pwntools to drive it:
```python
# For target block C, prev block P: find intermediate I[k] s.t.
#   I[k] = forged_prev[k] ^ pad.  Then plaintext = I ^ real_prev.
# Work bytes from last to first, setting pad = 1,2,...,16.
```

- **CTR / stream nonce reuse** — same keystream twice → `C1 ^ C2 = P1 ^ P2`.
  Crib-drag known words through the XOR of ciphertexts to recover both plaintexts.

### Hashes

- Identify: `john` auto-detects; or `hashid '<hash>'`.
- Crack: `echo '<hash>' > h.txt; john --wordlist=rockyou.txt h.txt; john --show h.txt`
  (format hint e.g. `--format=raw-md5`).
- **Length extension** (MD5/SHA1/SHA256 of `secret||data`, length known) →
  forge `secret||data||pad||append` without knowing secret. Tool: `hashpumpy`:
```python
import hashpumpy
new_sig, new_msg = hashpumpy.hashpump(orig_sig, orig_data, b"&admin=1", secret_len)
```

### Classical & XOR

- **Single-byte XOR** — brute all 256 keys, score by English frequency / printability:
```python
best=None
for k in range(256):
    p = bytes(b^k for b in ct)
    score = sum(32<=c<127 for c in p)
    if not best or score>best[0]: best=(score,k,p)
print(best[1], best[2])
```
- **Repeating-key XOR** — find keysize by normalized Hamming distance, then
  solve each column as single-byte XOR (`xortool -c ' '` if present).
- **Caesar/ROT** — try all 25 shifts (and ROT13/ROT47). **Vigenere** — Kasiski /
  index of coincidence to find key length, then per-column frequency.
- **Substitution** — frequency analysis + `quipqiup`-style solver or crib words.

## 5. Recovering the flag

- Convert recovered integers with `long_to_bytes`; strip PKCS padding.
- `grep -aoE '[A-Za-z0-9_]{2,}\{[^}]*\}'` the decrypted output for the flag.
- If output is still garbled, you likely identified the wrong scheme or missed a
  second encoding layer — re-run the encoding sweep on the result.
- Validate against the challenge's flag format before submitting.
