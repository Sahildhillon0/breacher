---
name: ctf-forensics
description: CTF forensics: file/data analysis (file, strings, binwalk extract, carving), steganography (LSB, steghide/zsteg/exiftool, audio spectrograms), memory forensics (Volatility-style plugins), disk images, and pcap/network analysis (tshark/tcpdump — follow streams, extract files, creds). For authorized CTF use only.
---

# CTF Forensics Playbook

## 1. When to use + scope

Use when a challenge gives you a file, image, audio clip, capture (`.pcap`),
memory/disk dump, or archive and asks what's hidden inside. **Authorized CTF /
lab artifacts only.** Treat every downloaded file as untrusted: drop it in its
own empty directory, run analyzers against it by path, never execute it.

## 2. Methodology checklist

1. **Identify the file**: `file artifact` — don't trust the extension.
2. **Look for strings/flags cheaply**: `strings -n 6 artifact | grep -iE 'flag|ctf|\{'`
   (also `-e l` for UTF-16LE).
3. **Inspect metadata**: `exiftool artifact` (comments, GPS, author, software).
4. **Check for embedded/appended data**: `binwalk artifact`; look past the real
   EOF marker (data appended after image/ZIP end is a classic).
5. **Extract/carve**: `binwalk -e` or `foremost`/`photorec` to pull out embedded
   files; `unzip`, `7z x`, `tar xf` nested archives.
6. **Branch by type**: image/audio → stego; pcap → network; dump → memory/disk.
7. **Recurse**: extracted files go back through step 1.
8. **Assemble the flag**, validate format.

## 3. Tools & approaches

- Triage: `file`, `strings`, `xxd | head`, `exiftool`, `binwalk`.
- Carving: `binwalk -e --dd='.*'`, `foremost -i img -o out`, `photorec`.
- Stego: `zsteg` (PNG/BMP LSB), `steghide extract -sf f.jpg` (JPEG/WAV, often
  empty passphrase), `stegsolve`-style plane analysis (do it in Python/PIL),
  `exiftool`, `outguess`.
- Audio: Sonic Visualiser / spectrogram (generate with Python below), `Audacity`.
- Network: `tshark`, `tcpdump`, Wireshark display filters, `NetworkMiner`-style
  extraction.
- Memory: `volatility`/`vol.py` (v2 or v3 plugin names differ).
- Archives/passwords: `john`/`zip2john`, `pdf2john`, `fcrackzip`.

## 4. Common challenge types — worked patterns

### File / data forensics

- **Wrong/empty header** — compare magic bytes with `xxd artifact | head`; fix a
  corrupted PNG header (`89 50 4E 47 0D 0A 1A 0A`) or JPEG (`FF D8 FF`) by hand.
- **Appended data** — `binwalk` shows a ZIP/PNG after the main file; carve it:
```bash
binwalk -e artifact.png          # auto-extract to _artifact.png.extracted/
# or slice manually once you know the offset:
dd if=artifact.png of=hidden.zip bs=1 skip=<offset>
```
- **Polyglot / nested archives** — keep running `file` + `7z x` until you hit the
  flag; watch for password-protected zips → `zip2john f.zip > h; john h`.

### Steganography

- **PNG/BMP LSB** — `zsteg -a artifact.png` tries every bit-plane/channel order.
  Hand-rolled LSB extract:
```python
from PIL import Image
img = Image.open("artifact.png").convert("RGB")
bits = "".join(str(px[c] & 1) for px in img.getdata() for c in range(3))
data = bytes(int(bits[i:i+8],2) for i in range(0, len(bits)//8*8, 8))
print(data[:200])
```
- **JPEG/WAV** — `steghide extract -sf artifact.jpg -p ''` (try empty, then a
  wordlist of likely passphrases from the challenge text).
- **Metadata / visual** — `exiftool` comments; toggle bit planes and color
  channels (a flag often hides in the blue LSB plane or a single plane).
- **Audio** — hidden text in the **spectrogram**:
```python
import numpy as np, scipy.io.wavfile as w, matplotlib
matplotlib.use("Agg"); import matplotlib.pyplot as plt
r, d = w.read("a.wav"); d = d[:,0] if d.ndim>1 else d
plt.specgram(d, Fs=r); plt.savefig("spec.png")
```
  Also check DTMF tones, Morse in amplitude, or data in one stereo channel.

### Memory forensics (Volatility)

```bash
# v3
vol -f dump.raw windows.info
vol -f dump.raw windows.pslist
vol -f dump.raw windows.cmdline
vol -f dump.raw windows.filescan | grep -i flag
vol -f dump.raw windows.dumpfiles --virtaddr <addr>
# v2
vol.py -f dump.raw imageinfo
vol.py -f dump.raw --profile=<P> pslist / cmdscan / consoles / hashdump
```
Useful leads: `cmdline`/`consoles` (typed commands), `netscan`, `clipboard`,
`hashdump` (then crack with john), `lsadump`, process memory dumps → `strings`.

### Disk images

- `file image.dd`; `fdisk -l image.dd` / `mmls image.dd` for partitions.
- Mount read-only loop or use TSK: `fls -r image.dd`, `icat image.dd <inode>`.
- Carve deleted files with `photorec`/`foremost`; check slack space & `$Recycle`.

### PCAP / network analysis

```bash
tshark -r cap.pcap -q -z io,phs           # protocol hierarchy — what's inside
tshark -r cap.pcap -Y 'http.request'      # HTTP requests
tshark -r cap.pcap -z follow,tcp,ascii,0  # follow a stream
tshark -r cap.pcap -Y 'http' -T fields -e http.file_data   # dump payloads
```
- **Extract transferred files** — Wireshark *File > Export Objects > HTTP*, or
  carve from a followed stream; FTP/TFTP data channels; SMB `--export-objects`.
- **Credentials** — filter `ftp`, `http.authorization`, `telnet`, POST bodies;
  `tshark -Y 'ftp.request.command=="PASS"'`.
- **DNS/ICMP exfil** — look at `dns.qry.name` subdomains or ICMP payload bytes;
  decode base32/hex of the concatenated labels.
- **USB keystrokes** — `usb.capdata` → map HID codes to characters.
- **TLS** — need the key/`SSLKEYLOGFILE`; set it in Wireshark prefs to decrypt.

## 5. Recovering the flag

- After each extraction, re-run `strings | grep -iE 'flag|ctf|\{'`.
- The flag may be split across carved files or stream directions — concatenate.
- Reverse the last encoding layer (base64/hex) you find.
- Validate against the challenge's flag format before submitting.
