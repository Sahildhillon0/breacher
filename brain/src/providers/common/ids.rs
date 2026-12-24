//! Tool-call ids as every provider takes them back (D-108). A session's history can hold ids
//! from any provider it has used (D-104), and each provider has its own rules for the ids it is
//! sent: Anthropic only `^[a-zA-Z0-9_-]+$`, OpenAI's Chat Completions at most 40 characters, and
//! an OpenAI-compatible server may itself have sent something like `functions.read_file:0`.
//! So every provider sends ids through [`wire`]: an id that fits everyone is sent as it is (so
//! a provider's own ids, which its signed reasoning may name, never change), and any other id
//! becomes a stable hash of it, the same for a call and its result every time. Mistral's
//! stricter 9-character rule is applied after this, in its quirks (D-101).

use std::borrow::Cow;

/// The longest id sent as it is.
const MAX: usize = 40;

/// Base 62, for hashed ids.
const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// Whether every provider takes `id` as it is.
pub(crate) fn fits(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `id` as every provider takes it: itself when it fits, else `call_` and a hash of it.
pub(crate) fn wire(id: &str) -> Cow<'_, str> {
    if fits(id) {
        return Cow::Borrowed(id);
    }
    Cow::Owned(format!("call_{}", base62(fnv1a(id.as_bytes()), 11)))
}

/// FNV-1a, 64 bits.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// The low `len` base-62 digits of `n`.
pub(crate) fn base62(mut n: u64, len: usize) -> String {
    (0..len)
        .map(|_| {
            let digit = DIGITS[(n % 62) as usize] as char;
            n /= 62;
            digit
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_that_fit_stay_and_others_become_the_same_hash_every_time() {
        for id in ["toolu_01A09q90qw90lq917835lq9", "call_abc123", "gemini-19a2b-0", "plan1-s1", "D681PevKs"] {
            assert_eq!(wire(id), id, "{id} fits");
        }
        let foreign = wire("functions.read_file:0");
        assert!(fits(&foreign), "{foreign}");
        assert_eq!(foreign, wire("functions.read_file:0"), "a call and its result agree");
        assert_ne!(foreign, wire("functions.read_file:1"));
        assert!(fits(&wire(&"a".repeat(41))), "too long");
        assert!(fits(&wire("")), "empty");
    }
}
