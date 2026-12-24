//! The detectors: known key formats, private-key blocks (also base64-encoded), passwords in
//! URLs, `Authorization` credentials, the AWS secret next to its key id, and high-entropy values
//! assigned to secret-ish names (D-074). Each gives byte
//! ranges of `text` with a kind; the scrubber resolves overlaps and replaces them.
//!
//! Written by hand rather than with a regex engine: every rule is a prefix and a character
//! class, and a byte scan keeps a 64 KiB output to a few milliseconds.

/// A detector's hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) kind: &'static str,
}

/// Characters of a key's body.
#[derive(Debug, Clone, Copy)]
enum Class {
    /// `A-Z a-z 0-9 _ -`
    Word,
    /// `A-Z a-z 0-9`
    Alnum,
    /// `0-9 a-f`
    Hex,
    /// `A-Z 0-9`
    UpperAlnum,
    /// `A-Z a-z 0-9 _`
    WordNoDash,
    /// `A-Z a-z 0-9 /`
    SlackPath,
    /// `A-Z a-z 0-9 _ - .`
    WordDot,
}

impl Class {
    fn has(self, b: u8) -> bool {
        match self {
            Self::Word => b.is_ascii_alphanumeric() || b == b'_' || b == b'-',
            Self::Alnum => b.is_ascii_alphanumeric(),
            Self::Hex => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
            Self::UpperAlnum => b.is_ascii_uppercase() || b.is_ascii_digit(),
            Self::WordNoDash => b.is_ascii_alphanumeric() || b == b'_',
            Self::SlackPath => b.is_ascii_alphanumeric() || b == b'/',
            Self::WordDot => b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'),
        }
    }
}

/// A key format: a literal prefix, then at least `min` (and, if set, exactly `exact`)
/// characters of `class`.
struct Format {
    kind: &'static str,
    prefixes: &'static [&'static str],
    class: Class,
    min: usize,
    exact: Option<usize>,
}

/// Longer prefixes first where one starts another (`sk-ant-` before `sk-`).
const FORMATS: &[Format] = &[
    Format { kind: "anthropic-key", prefixes: &["sk-ant-"], class: Class::Word, min: 20, exact: None },
    Format { kind: "openrouter-key", prefixes: &["sk-or-v1-"], class: Class::Hex, min: 32, exact: None },
    Format {
        kind: "openai-key",
        prefixes: &["sk-proj-", "sk-svcacct-", "sk-admin-"],
        class: Class::Word,
        min: 20,
        exact: None,
    },
    Format { kind: "openai-key", prefixes: &["sk-"], class: Class::Alnum, min: 32, exact: None },
    Format {
        kind: "github-token",
        prefixes: &["ghp_", "gho_", "ghu_", "ghs_", "ghr_"],
        class: Class::Alnum,
        min: 36,
        exact: None,
    },
    Format { kind: "github-token", prefixes: &["github_pat_"], class: Class::WordNoDash, min: 22, exact: None },
    Format {
        kind: "aws-access-key",
        prefixes: &["AKIA", "ASIA", "ABIA", "ACCA"],
        class: Class::UpperAlnum,
        min: 16,
        exact: Some(16),
    },
    Format {
        kind: "slack-token",
        prefixes: &["xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-", "xoxe-"],
        class: Class::Word,
        min: 10,
        exact: None,
    },
    Format {
        kind: "slack-webhook",
        prefixes: &["https://hooks.slack.com/services/"],
        class: Class::SlackPath,
        min: 20,
        exact: None,
    },
    Format {
        kind: "stripe-key",
        prefixes: &["sk_live_", "sk_test_", "rk_live_", "rk_test_", "whsec_"],
        class: Class::Alnum,
        min: 16,
        exact: None,
    },
    Format { kind: "google-api-key", prefixes: &["AIza"], class: Class::Word, min: 35, exact: Some(35) },
    Format { kind: "gitlab-token", prefixes: &["glpat-"], class: Class::Word, min: 20, exact: None },
    Format { kind: "huggingface-token", prefixes: &["hf_"], class: Class::Alnum, min: 30, exact: None },
    // `SG.` + 22 + `.` + 43.
    Format { kind: "sendgrid-key", prefixes: &["SG."], class: Class::WordDot, min: 60, exact: None },
];

/// Every detector's hits, unsorted and possibly overlapping.
pub(crate) fn all(text: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    private_keys(text, &mut hits);
    encoded_private_keys(text, &mut hits);
    formats(text, &mut hits);
    authorizations(text, &mut hits);
    jwts(text, &mut hits);
    url_passwords(text, &mut hits);
    let aws: Vec<Hit> = hits.iter().filter(|h| h.kind == "aws-access-key").cloned().collect();
    for key in aws {
        aws_secret_near(text, &key, &mut hits);
    }
    gcp_key_ids(text, &mut hits);
    assignments(text, &mut hits);
    hits
}

/// Whether a token can start at `at`: no letter, digit or `_` is before it, but for one that ends
/// an escape.
fn boundary_before(bytes: &[u8], at: usize) -> bool {
    at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') || escape_before(&bytes[..at])
}

/// Whether `before` ends in an escape: a string's `\n` or `\u000a` (a file inside JSON), or a
/// terminal's colour code (`ESC[32m`, `ESC[K`), whose own escape can be spelt out too.
fn escape_before(before: &[u8]) -> bool {
    let len = before.len();
    if escaped_break(before.get(len.wrapping_sub(2)..).unwrap_or_default()) || before.ends_with(b"\\b") {
        return true;
    }
    let unicode = before.get(len.wrapping_sub(6)..).unwrap_or_default();
    if unicode.starts_with(b"\\u") && unicode[2..].iter().all(u8::is_ascii_hexdigit) {
        return true;
    }
    let Some((last, code)) = before.split_last() else { return false };
    let parameters = code.iter().rev().take_while(|&&b| b.is_ascii_digit() || matches!(b, b';' | b':' | b'?')).count();
    let Some(code) = code[..code.len() - parameters].strip_suffix(b"[") else { return false };
    last.is_ascii_alphabetic()
        && [&b"\x1b"[..], b"\\u001b", b"\\u001B", b"\\x1b", b"\\x1B", b"\\033", b"\\e"]
            .iter()
            .any(|escape| code.ends_with(escape))
}

/// Whether `at` starts with a line break or a tab as a string's escape: `\n`, or `\\n` in a string
/// inside a string.
fn escaped_break(at: &[u8]) -> bool {
    let slashes = at.iter().take_while(|&&b| b == b'\\').count();
    slashes > 0 && at.get(slashes).is_some_and(|b| matches!(b, b'n' | b'r' | b't' | b'f'))
}

/// Every occurrence of `needle` in `text`.
fn occurrences<'t>(text: &'t str, needle: &'t str) -> impl Iterator<Item = usize> + 't {
    text.match_indices(needle).map(|(at, _)| at)
}

fn formats(text: &str, hits: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    let mut taken: Vec<(usize, usize)> = Vec::new();
    for format in FORMATS {
        for prefix in format.prefixes {
            for at in occurrences(text, prefix) {
                if !boundary_before(bytes, at) || taken.iter().any(|&(s, e)| at >= s && at < e) {
                    continue;
                }
                let body = at + prefix.len();
                let len = bytes[body..].iter().take_while(|&&b| format.class.has(b)).count();
                let ok = match format.exact {
                    Some(exact) => len == exact,
                    None => len >= format.min,
                };
                if ok {
                    taken.push((at, body + len));
                    hits.push(Hit { start: at, end: body + len, kind: format.kind });
                }
            }
        }
    }
}

fn base64url(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// `eyJ…` header, payload and signature, each at least 8 characters.
fn jwts(text: &str, hits: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    for at in occurrences(text, "eyJ") {
        if !boundary_before(bytes, at) {
            continue;
        }
        let mut end = at;
        let mut parts = 0;
        loop {
            let len = bytes[end..].iter().take_while(|&&b| base64url(b)).count();
            if len < 8 {
                break;
            }
            end += len;
            parts += 1;
            if parts == 3 || bytes.get(end) != Some(&b'.') {
                break;
            }
            end += 1;
        }
        if parts == 3 {
            hits.push(Hit { start: at, end, kind: "jwt" });
        }
    }
}

/// PEM private keys, raw or with JSON's `\n` escapes, to their `END` line, or to the end of the
/// text when it was cut. An `END` line with no `BEGIN` before it (the text starts inside a key)
/// takes the key lines just before it. A marker with no key beside it is code that looks for one.
fn private_keys(text: &str, hits: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    let mut covered = 0;
    for at in occurrences(text, "-----BEGIN ") {
        if at < covered {
            continue;
        }
        let Some(close) = text[at + 11..].find("-----") else { continue };
        let label = &text[at + 11..at + 11 + close];
        if !label.ends_with("PRIVATE KEY") && !label.ends_with("PRIVATE KEY BLOCK") {
            continue;
        }
        let after = at + 11 + close + 5;
        if !key_follows(&bytes[after..]) {
            continue;
        }
        let end = match text[after..].find("-----END ") {
            Some(rel) => {
                let end_at = after + rel + 9;
                text[end_at..].find("-----").map_or(text.len(), |rel| end_at + rel + 5)
            }
            None => text.len(),
        };
        hits.push(Hit { start: at, end, kind: "private-key" });
        covered = end;
    }
    for at in occurrences(text, "-----END ") {
        let Some(close) = text[at + 9..].find("-----") else { continue };
        if !text[at + 9..at + 9 + close].contains("PRIVATE KEY") || hits.iter().any(|h| at >= h.start && at < h.end) {
            continue;
        }
        let end = at + 9 + close + 5;
        if let Some(start) = key_before(&bytes[..at]) {
            hits.push(Hit { start, end, kind: "private-key" });
        }
    }
}

/// Whether a key's body follows its `BEGIN` marker: a line of base64, past any header lines
/// (`Proc-Type:`, `Version:`), before another marker. Looser than the format, as the body can be
/// indented, quoted, numbered or put together in code.
fn key_follows(after: &[u8]) -> bool {
    let near = &after[..after.len().min(400)];
    let near = &near[..near.windows(5).position(|w| w == b"-----").unwrap_or(near.len())];
    if near.split(|&b| !base64_byte(b)).any(key_like) {
        return true;
    }
    // Wrapped in narrow lines, maybe in a string: whole lines of one width that make it together.
    let near = String::from_utf8_lossy(near).replace("\\r", "").replace("\\n", "\n");
    let (mut body, mut width) = (Vec::new(), 0);
    for line in near.lines() {
        let (indent, content) = key_line(line.as_bytes());
        if content.is_empty() {
            continue;
        }
        if indent + content.len() != width {
            body.clear();
            width = indent + content.len();
        }
        if content.iter().all(|&b| base64_byte(b)) {
            body.extend_from_slice(content);
        } else {
            width = 0;
        }
        if key_like(&body) {
            return true;
        }
    }
    false
}

/// A line of a key, without what leads it (indentation, a diff's sign), and how much that is.
fn key_line(line: &[u8]) -> (usize, &[u8]) {
    let line = line.trim_ascii_end();
    let indent = line.iter().take_while(|b| matches!(b, b' ' | b'\t' | b'-' | b'+')).count();
    (indent, &line[indent..])
}

/// Where a key wrapped in narrow lines starts, when `before` ends with one: whole lines of one
/// width, but for the last, and the first where the text was cut in it.
fn narrow_key_before(before: &[u8]) -> Option<usize> {
    let (mut start, mut body, mut lines, mut width) = (None, Vec::new(), 0, 0);
    let mut top = before.len();
    while top > 0 {
        let end = top - 1;
        top = before[..end].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
        let (indent, content) = key_line(&before[top..end]);
        if content.is_empty() {
            continue;
        }
        let len = indent + content.len();
        let fits = match lines {
            0 => true,
            1 => len >= width,
            _ => len == width || (len < width && top == 0),
        };
        if !fits || !content.iter().all(|&b| base64_byte(b)) {
            break;
        }
        if lines < 2 {
            width = len;
        }
        lines += 1;
        body.extend_from_slice(content);
        start = Some(top + indent);
    }
    start.filter(|_| key_like(&body))
}

/// Whether `run`, all base64, is long and mixed enough to be of a key, not a word or a name.
fn key_like(run: &[u8]) -> bool {
    run.len() >= 32
        && run.iter().any(u8::is_ascii_digit)
        && run.iter().any(u8::is_ascii_uppercase)
        && run.iter().any(u8::is_ascii_lowercase)
}

/// Where the key that `before` ends with starts, when it ends with one: `before` is the text up
/// to an `END` marker.
fn key_before(before: &[u8]) -> Option<usize> {
    let key_byte = |b: u8| base64_byte(b) || b == b'\\';
    // Indentation, and a diff's sign.
    let lead = |b: &u8| matches!(b, b' ' | b'\t' | b'-' | b'+');
    let own = before.iter().rposition(|&b| !key_byte(b)).map_or(0, |p| p + 1);
    let line = before.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    // On the marker's own line: a key in a string, with its line breaks escaped.
    let mut start = before[own..].split(|&b| b == b'\\').any(|run| run.len() >= 16).then_some(own);
    if !before[line..own].iter().all(lead) {
        return start;
    }
    // The lines above it, past what leads them. A short one is a key's only as its last line, or
    // where the text was cut inside it.
    let mut top = line;
    while top > 0 {
        let end = top - 1;
        top = before[..end].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
        let first = top + before[top..end].iter().take_while(|b| lead(b)).count();
        let content = before[first..end].trim_ascii_end();
        if content.is_empty() {
            continue;
        }
        if !content.iter().all(|&b| key_byte(b)) || (content.len() < 20 && start.is_some() && top > 0) {
            break;
        }
        start = Some(first);
    }
    start.into_iter().chain(narrow_key_before(&before[..line])).min()
}

/// `-----BEGIN ` in base64, as it starts a Kubernetes secret's `tls.key` or any base64-encoded
/// PEM file: always these characters at the start of the encoding.
const ENCODED_BEGIN: &str = "LS0tLS1CRUdJTi";

fn base64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')
}

/// A base64-encoded PEM private key, to the end of its encoding (over line breaks, when it is
/// wrapped). One that decodes to another block (a certificate) is not a secret.
fn encoded_private_keys(text: &str, hits: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    for at in occurrences(text, ENCODED_BEGIN) {
        if !boundary_before(bytes, at) || hits.iter().any(|h| at >= h.start && at < h.end) {
            continue;
        }
        let run = |from: usize| bytes[from..].iter().take_while(|&&b| base64_byte(b)).count();
        let mut line = run(at);
        let mut end = at + line;
        // A wrapped encoding (lines of 64 or 76) goes on while the next line is all base64.
        while line >= 60 {
            let next = if bytes[end..].starts_with(b"\r\n") {
                end + 2
            } else if bytes[end..].starts_with(b"\n") {
                end + 1
            } else {
                break;
            };
            let len = run(next);
            let line_end = next + len;
            if len == 0 || !(line_end == bytes.len() || matches!(bytes[line_end], b'\r' | b'\n')) {
                break;
            }
            end = line_end;
            line = len;
        }
        let head: Vec<u8> = bytes[at..end].iter().copied().filter(|&b| base64_byte(b)).take(64).collect();
        if decode_base64(&head).windows(11).any(|w| w == b"PRIVATE KEY") {
            hits.push(Hit { start: at, end, kind: "private-key" });
        }
    }
}

/// Standard base64, as far as it decodes in whole groups of four.
fn decode_base64(encoded: &[u8]) -> Vec<u8> {
    let value = |b: u8| match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(encoded.len() / 4 * 3);
    for group in encoded.chunks_exact(4) {
        let Some(v) = group.iter().map(|&b| value(b)).collect::<Option<Vec<u8>>>() else { break };
        let n = (u32::from(v[0]) << 18) | (u32::from(v[1]) << 12) | (u32::from(v[2]) << 6) | u32::from(v[3]);
        out.extend_from_slice(&n.to_be_bytes()[1..]);
    }
    out
}

/// The credentials after `Authorization: Bearer ` or `Basic ` (a curl `-H`, an `.http` file, a
/// log, a JSON header map): `authorization` holds no value of its own, and the value follows a
/// space.
fn authorizations(text: &str, hits: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    for scheme in ["Bearer ", "bearer ", "Basic ", "basic "] {
        for at in occurrences(text, scheme) {
            // `authorization` earlier on the same line, close by. In bytes: 40 back can be inside
            // a character.
            let before = &bytes[at.saturating_sub(40)..at];
            let line = before.rsplit(|&b| b == b'\n').next().unwrap_or(before);
            if !line.windows(13).any(|w| w.eq_ignore_ascii_case(b"authorization")) {
                continue;
            }
            let from = at + scheme.len();
            // RFC 6750's token characters.
            let len =
                bytes[from..].iter().take_while(|&&b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)).count();
            let value = &text[from..from + len];
            let shouting = value.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '-');
            if len >= 12 && !shouting && classes(value) >= 2 {
                hits.push(Hit { start: from, end: from + len, kind: "authorization" });
            }
        }
    }
}

/// Passwords that stand for one in docs and tests: never real, and redacting them would only
/// confuse the agent reading an example.
const DUMMY_PASSWORDS: &[&str] = &[
    "pass", "password", "passwd", "pwd", "secret", "changeme", "example", "test", "user", "username", "foo", "bar",
    "foobar", "baz",
];

/// The password in `scheme://user:password@host`.
fn url_passwords(text: &str, hits: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    for at in occurrences(text, "://") {
        let rest = &bytes[at + 3..];
        // The user info ends at the last `@` (a password can hold one, unescaped) before any `/`,
        // whitespace or quote, or, past an `@`, a query or an escape.
        let mut info = None;
        for (len, &b) in rest.iter().enumerate() {
            match b {
                b'@' => info = Some(len),
                b'/' | b'"' | b'\'' | b'`' | b'<' | b'>' => break,
                b'?' | b'\\' if info.is_some() => break,
                b if b.is_ascii_whitespace() => break,
                _ => {}
            }
        }
        let Some(len) = info else { continue };
        let info = &text[at + 3..at + 3 + len];
        let Some(colon) = info.find(':') else { continue };
        let password = &info[colon + 1..];
        let user = &info[..colon];
        if password.len() < 3
            || reference(password)
            || password.bytes().all(|b| b == b'*' || b == b'x')
            || password.eq_ignore_ascii_case(user)
            || DUMMY_PASSWORDS.iter().any(|dummy| password.eq_ignore_ascii_case(dummy))
        {
            continue;
        }
        let start = at + 3 + colon + 1;
        hits.push(Hit { start, end: start + password.len(), kind: "url-password" });
    }
}

/// A value that names a secret rather than being one: `${VAR}`, `$VAR`, `<your-key>`, `{{ x }}`,
/// `%(x)s`, `%s`.
fn reference(value: &str) -> bool {
    // Not `%d0`, which is an escaped byte.
    let printf = value.strip_prefix("%s").or_else(|| value.strip_prefix("%d"));
    if printf.is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric())) {
        return true;
    }
    value.starts_with('$')
        || value.starts_with("{{")
        || value.starts_with("%(")
        || (value.starts_with('<') && value.ends_with('>'))
}

fn aws_secret_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'/' || b == b'+'
}

/// The 40-character AWS secret key, within a few lines of an access key id.
fn aws_secret_near(text: &str, key: &Hit, hits: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    let mut from = key.start.saturating_sub(300);
    let to = (key.end + 300).min(bytes.len());
    while from < to {
        if !aws_secret_byte(bytes[from]) || (from > 0 && aws_secret_byte(bytes[from - 1])) {
            from += 1;
            continue;
        }
        let len = bytes[from..].iter().take_while(|&&b| aws_secret_byte(b)).count();
        let candidate = &text[from..from + len];
        if len == 40 && classes(candidate) >= 2 && entropy(candidate) >= 3.5 {
            hits.push(Hit { start: from, end: from + len, kind: "aws-secret-key" });
        }
        from += len.max(1);
    }
}

/// `"private_key_id": "<40 hex>"` in a GCP service-account file.
fn gcp_key_ids(text: &str, hits: &mut Vec<Hit>) {
    for at in occurrences(text, "\"private_key_id\"") {
        let rest = &text[at + 16..];
        let Some(open) = rest.find('"') else { continue };
        if !rest[..open].trim().trim_start_matches(':').trim().is_empty() {
            continue;
        }
        let value = &rest[open + 1..];
        let len = value.bytes().take_while(u8::is_ascii_hexdigit).count();
        if len == 40 && value.as_bytes().get(40) == Some(&b'"') {
            let start = at + 16 + open + 1;
            hits.push(Hit { start, end: start + 40, kind: "gcp-private-key-id" });
        }
    }
}

/// Shannon entropy of `s`, in bits per character.
pub(crate) fn entropy(s: &str) -> f64 {
    let mut counts = [0u32; 256];
    for b in s.bytes() {
        counts[usize::from(b)] += 1;
    }
    let n = s.len() as f64;
    counts.iter().filter(|&&c| c > 0).map(|&c| f64::from(c) / n).map(|p| -p * p.log2()).sum()
}

/// How many of lower case, upper case, digits and other characters `s` has.
fn classes(s: &str) -> usize {
    let has = |f: fn(&u8) -> bool| usize::from(s.bytes().any(|b| f(&b)));
    has(u8::is_ascii_lowercase)
        + has(u8::is_ascii_uppercase)
        + has(u8::is_ascii_digit)
        + has(|b| !b.is_ascii_alphanumeric())
}

/// The kind a secret-ish name gives its value, or `None` for an ordinary name.
fn secret_name(name: &str) -> Option<&'static str> {
    let flat: String = name.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
    // Names that hold hashes of public data, not secrets. `sha` only as a hash (`commit_sha`,
    // `sha256`), not inside a word (`SharedAccessKey`).
    let sha = flat.ends_with("sha") || ["sha1", "sha2", "sha3", "sha5", "shasum"].iter().any(|n| flat.contains(n));
    if sha || ["checksum", "integrity", "hash", "digest", "nonce"].iter().any(|n| flat.contains(n)) {
        return None;
    }
    if ["password", "passwd", "passphrase"].iter().any(|n| flat.contains(n)) || flat.ends_with("pwd") {
        return Some("password");
    }
    // `pass` only as the last word (`SMTP_PASS`, `dbPass`), not the end of one (`bypass`).
    let last = name.rsplit(['_', '-', '.']).next().unwrap_or(name);
    if last.eq_ignore_ascii_case("pass") || last.ends_with("Pass") {
        return Some("password");
    }
    if flat.contains("token") || flat.contains("bearer") {
        return Some("token");
    }
    if [
        "apikey",
        "accesskey",
        "accountkey",
        "privatekey",
        "signingkey",
        "encryptionkey",
        "masterkey",
        "authkey",
        "secretkey",
    ]
    .iter()
    .any(|n| flat.contains(n))
    {
        return Some("api-key");
    }
    if flat.contains("secret") || flat.contains("credential") || flat == "auth" {
        return Some("secret");
    }
    None
}

/// Whether an assigned value looks like a secret: long enough, varied, high in entropy, and not
/// code (`e.password`, `Type::new`, an unquoted `TypeName`), a reference (`${KEY}`) or a word.
fn secret_value(value: &str, quoted: bool) -> bool {
    // Unquoted, an identifier without a digit is a name in code; a random secret of this length
    // almost always has a digit.
    let identifier = value.starts_with(|c: char| c.is_ascii_alphabetic())
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !value.chars().any(|c| c.is_ascii_digit());
    if !quoted && identifier {
        return false;
    }
    // `CLIENT_TRAFFIC_SECRET`, `YOUR-API-TOKEN`: a constant's name or a placeholder.
    let shouting = value.contains(['_', '-'])
        && value.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if shouting {
        return false;
    }
    let code_path = value.split('.').count() > 1
        && value.split('.').all(|part| {
            part.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
    value.len() >= 12
        && !reference(value)
        && !code_path
        && !value.contains("::")
        && !value.contains('‹')
        && classes(value) >= 2
        && entropy(value) >= 3.3
}

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// A character of an unquoted value. Not `:`: unquoted, `name: Type::new` is code.
fn value_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+/=_-.~@%!$&*^".contains(&b)
}

/// Whether an unquoted value is complete with `after` following it: a config value (`.env`,
/// shell, YAML, ini) is the rest of its line, while in code (`token: Type,`, `key = call();`,
/// `x.token = fn_name;`) something follows it. Looks no further than it must: a minified file is
/// one line with thousands of these.
fn ends_value(after: &[u8]) -> bool {
    let blank = after.iter().take_while(|b| matches!(b, b' ' | b'\t' | b'\r')).count();
    match after.get(blank) {
        None | Some(b'\n') => true,
        // A comment may follow, after a space: `TOKEN=… # ci`, `key = … ; prod`.
        Some(b'#' | b';') if blank > 0 => true,
        Some(b';') => next_pair(after),
        // The line's end, in a file inside a string.
        Some(b'\\') => escaped_break(&after[blank..]),
        _ => false,
    }
}

/// Whether `after` is the next pair of a connection string: `AccountKey=…;EndpointSuffix=…`.
fn next_pair(after: &[u8]) -> bool {
    let Some(next) = after.strip_prefix(b";") else { return false };
    let name = next.iter().take(64).take_while(|b| b.is_ascii_alphanumeric()).count();
    name > 0 && next.get(name) == Some(&b'=')
}

/// How far a value with any characters in it goes (`Kx9#mP2$vL7q!Wz4`), when it is one: to
/// `quote`, the one its pair is in, or to the end of its line.
fn any_value(rest: &[u8], quote: Option<u8>) -> Option<usize> {
    let near = &rest[..rest.len().min(1024)];
    let stop = (0..near.len()).find(|&at| {
        near[at].is_ascii_whitespace()
            || Some(near[at]) == quote
            || (quote.is_some() && escaped_break(&near[at..]))
            || next_pair(&near[at..])
    });
    let len = match stop {
        Some(at) if Some(near[at]) == quote => near[..at].iter().rposition(|&b| b != b'\\').map_or(0, |p| p + 1),
        Some(at) => at,
        None if near.len() == rest.len() => near.len(),
        None => return None,
    };
    let ended = stop.is_some_and(|at| Some(near[at]) == quote) || ends_value(&rest[len..]);
    (ended && !expression(&rest[..len])).then_some(len)
}

/// Where a form body's or a query's value in `quote` ends, before its next pair
/// (`token=…&client_id=…`): `rest`'s length when no pair follows.
fn form_value(rest: &[u8], quote: u8) -> usize {
    let pair = |at: usize| {
        let next = &rest[at + 1..];
        let name = next.iter().take(64).take_while(|&&b| name_byte(b)).count();
        name > 0 && next.get(name) == Some(&b'=')
    };
    (0..rest.len().min(1024))
        .take_while(|&at| rest[at] != quote && !rest[at].is_ascii_whitespace())
        .find(|&at| rest[at] == b'&' && pair(at))
        .unwrap_or(rest.len())
}

/// Whether `value` is code that gives a value, not one: `get_token(cfg1)`, `os.environ["TOKEN1"]`,
/// `{token}`, `a${B}`, or a statement or an argument with its `;` or `,`; or an address
/// (`TOKEN_URL=https://…`), whose password is looked for on its own.
fn expression(value: &[u8]) -> bool {
    let closed =
        |open: u8, close: u8| value.iter().position(|&b| b == open).is_some_and(|at| value[at..].contains(&close));
    let name = value.iter().take_while(|&&b| name_byte(b)).count();
    let called = match value.get(name) {
        Some(b'(') => closed(b'(', b')'),
        Some(b'[') => closed(b'[', b']'),
        _ => false,
    };
    called
        || value.starts_with(b"\\(")
        || closed(b'{', b'}')
        || value.contains(&b'`')
        || matches!(value.last(), Some(b';' | b','))
        || value.windows(3).any(|w| w == b"://")
}

/// High-entropy values assigned to secret-ish names: `KEY=…`, `KEY: …`, `"key": "…"`,
/// `key = '…'`, `key := …`, `'key' => '…'`, `"KEY=…"`, and in a string inside a string,
/// `\"key\": \"…\"`.
fn assignments(text: &str, hits: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    for (at, &b) in bytes.iter().enumerate() {
        if b != b'=' && b != b':' {
            continue;
        }
        // Not `==`, `=>` handled below, not `::`, not `://`.
        if b == b':'
            && (bytes.get(at + 1) == Some(&b':')
                || bytes.get(at + 1) == Some(&b'/')
                || (at > 0 && bytes[at - 1] == b':'))
        {
            continue;
        }
        if b == b'='
            && (bytes.get(at + 1) == Some(&b'=') || (at > 0 && matches!(bytes[at - 1], b'=' | b'!' | b'<' | b'>')))
        {
            continue;
        }
        // The name: back over spaces, a closing quote, then name characters.
        let mut end = at;
        if b == b'=' && end > 0 && bytes[end - 1] == b':' {
            end -= 1;
        }
        while end > 0 && bytes[end - 1] == b' ' {
            end -= 1;
        }
        let spaced = end < at;
        let mut named_in_quotes = false;
        if end > 0 && matches!(bytes[end - 1], b'"' | b'\'') {
            named_in_quotes = true;
            end = bytes[..end - 1].iter().rposition(|&b| b != b'\\').map_or(0, |p| p + 1);
        }
        let start = bytes[..end].iter().rposition(|&b| !name_byte(b)).map_or(0, |p| p + 1);
        let name = &text[start..end];
        // After a `\n` in a string, whose `n` is not the name's.
        let in_string = start > 0 && escaped_break(&bytes[start - 1..end]);
        let own_name = if in_string { &name[1..] } else { name };
        let Some(kind) = secret_name(own_name).or_else(|| secret_name(name)) else { continue };
        // The value: past `>` of `=>`, spaces, an opening quote.
        let mut from = at + 1;
        if bytes.get(from) == Some(&b'>') {
            from += 1;
        }
        while bytes.get(from).is_some_and(|&b| b == b' ' || b == b'\t') {
            from += 1;
        }
        // In a string inside a string, both quotes have their backslashes.
        let slashes = bytes[from..].iter().take_while(|&&b| b == b'\\').count();
        let quote = bytes.get(from + slashes).copied().filter(|&b| b == b'"' || b == b'\'');
        if quote.is_some() {
            from += slashes + 1;
        }
        let rest = &bytes[from..];
        let len = match quote {
            Some(q) => {
                let len = rest.iter().position(|&b| b == q || b == b'\n').unwrap_or(0);
                if slashes == 0 { len } else { rest[..len].iter().rposition(|&b| b != b'\\').map_or(0, |p| p + 1) }
            }
            None => {
                // The quote the whole pair is in: `"DB_PASSWORD=…"`, `-H "X-API-Key: …"`.
                let around =
                    (start > 0 && !named_in_quotes).then(|| bytes[start - 1]).filter(|&b| b == b'"' || b == b'\'');
                let rest = around.map_or(rest, |quote| &rest[..form_value(rest, quote)]);
                let around = around.or(in_string.then_some(b'"'));
                let len = rest.iter().take_while(|&&b| value_byte(b)).count();
                // A `.env` line: `NAME=value` with no spaces, the name first on it or in capitals.
                let first = bytes[..start].strip_suffix(b"export ").unwrap_or(&bytes[..start]);
                let env = b == b'='
                    && !spaced
                    && from == at + 1
                    && (first.last().is_none_or(|&b| b == b'\n') || !name.contains(|c: char| c.is_ascii_lowercase()));
                if ends_value(&rest[len..]) {
                    len
                } else if let Some(len) = (around.is_some() || env).then(|| any_value(rest, around)).flatten() {
                    len
                } else {
                    continue;
                }
            }
        };
        let value = &text[from..from + len];
        if value.chars().any(char::is_whitespace) || !secret_value(value, quote.is_some()) {
            continue;
        }
        hits.push(Hit { start: from, end: from + len, kind });
    }
}
