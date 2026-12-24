//! AWS Signature Version 4, for Amazon Bedrock (D-115): the request is signed with the account's
//! AWS keys, which come from the user's own AWS profile through the accounts module and are never
//! stored. HMAC-SHA256 and SHA-256 from `ring`.
//!
//! For services other than S3, the canonical URI is the request's path, already percent-encoded
//! once on the wire, encoded again; the payload is hashed into the canonical request but not
//! sent as `x-amz-content-sha256`. A temporary key's session token goes in
//! `x-amz-security-token` and is signed.

use ring::{digest, hmac};

/// What a request is signed with.
pub(crate) struct Keys<'a> {
    pub(crate) access_key_id: &'a str,
    pub(crate) secret_access_key: &'a str,
    pub(crate) session_token: Option<&'a str>,
}

/// Who signs, for which service and region, and when.
pub(crate) struct Signer<'a> {
    pub(crate) keys: Keys<'a>,
    pub(crate) region: &'a str,
    pub(crate) service: &'a str,
    pub(crate) unix_seconds: u64,
}

/// The headers that make a request signed: `x-amz-date`, `x-amz-security-token` (for a
/// temporary key) and `authorization`. `headers` are the request's other headers that must be
/// signed (lower-case names), besides `host`, which comes from the URL.
pub(crate) fn sign(
    signer: &Signer<'_>,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<Vec<(String, String)>, String> {
    let Signer { keys, region, service, unix_seconds } = signer;
    let (region, service, unix_seconds) = (*region, *service, *unix_seconds);
    let (host, path, query) = split(url).ok_or_else(|| format!("can't sign a request to `{url}`"))?;
    let amz_date = amz_date(unix_seconds);
    let date = &amz_date[..8];

    let mut signed: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .chain([("host".to_string(), host.to_string()), ("x-amz-date".to_string(), amz_date.clone())])
        .collect();
    if let Some(token) = keys.session_token {
        signed.push(("x-amz-security-token".into(), token.to_string()));
    }
    signed.sort();
    let canonical_headers: String = signed.iter().map(|(name, value)| format!("{name}:{value}\n")).collect();
    let signed_names = signed.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(";");

    let canonical_request = format!(
        "{method}\n{}\n{}\n{canonical_headers}\n{signed_names}\n{}",
        canonical_uri(path),
        canonical_query(query),
        hex(digest::digest(&digest::SHA256, body).as_ref())
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(digest::digest(&digest::SHA256, canonical_request.as_bytes()).as_ref())
    );
    let mut key = format!("AWS4{}", keys.secret_access_key).into_bytes();
    for part in [date, region, service, "aws4_request"] {
        key = mac(&key, part.as_bytes());
    }
    let signature = hex(&mac(&key, to_sign.as_bytes()));

    let mut out = vec![("x-amz-date".to_string(), amz_date)];
    if let Some(token) = keys.session_token {
        out.push(("x-amz-security-token".into(), token.to_string()));
    }
    out.push((
        "authorization".into(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_names}, Signature={signature}",
            keys.access_key_id
        ),
    ));
    Ok(out)
}

fn mac(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data).as_ref().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `https://host/path?query` → (host, path, query). The host keeps a port if it has one.
fn split(url: &str) -> Option<(&str, &str, &str)> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let (host, path_query) = rest.find('/').map_or((rest, "/"), |at| (&rest[..at], &rest[at..]));
    let (path, query) = path_query.split_once('?').unwrap_or((path_query, ""));
    (!host.is_empty()).then_some((host, path, query))
}

/// AWS's URI encoding: everything but `A-Z a-z 0-9 - . _ ~` as upper-case `%XX`.
fn encode(text: &str, keep_slash: bool) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            b'/' if keep_slash => "/".into(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The path as sent, encoded once more (non-S3 services).
fn canonical_uri(path: &str) -> String {
    if path.is_empty() { "/".into() } else { encode(path, true) }
}

/// The query's pairs, each part encoded (after undoing the wire's encoding), sorted.
fn canonical_query(query: &str) -> String {
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (encode(&decode(name), false), encode(&decode(value), false))
        })
        .collect();
    pairs.sort();
    pairs.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("&")
}

/// Undoes percent-encoding (a malformed escape stays as it is).
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((high * 16 + low) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `YYYYMMDDTHHMMSSZ`, UTC.
fn amz_date(unix_seconds: u64) -> String {
    let days = i64::try_from(unix_seconds / 86_400).unwrap_or(i64::MAX);
    let seconds = unix_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", seconds / 3_600, seconds / 60 % 60, seconds % 60)
}

/// The proleptic Gregorian date of a day count since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = u32::try_from(day_of_year - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The AWS SigV4 test suite's credentials and time (2015-08-30T12:36:00Z).
    const KEYS: Keys<'static> = Keys {
        access_key_id: "AKIDEXAMPLE",
        secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        session_token: None,
    };
    const AT: u64 = 1_440_938_160;

    fn suite(keys: Keys<'static>) -> Signer<'static> {
        Signer { keys, region: "us-east-1", service: "service", unix_seconds: AT }
    }

    fn authorization(signed: &[(String, String)]) -> &str {
        &signed.iter().find(|(name, _)| name == "authorization").unwrap().1
    }

    #[test]
    fn the_aws_test_suites_vanilla_requests_sign_as_published() {
        let get = sign(&suite(KEYS), "GET", "https://example.amazonaws.com/", &[], b"").unwrap();
        assert_eq!(
            authorization(&get),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert_eq!(get[0], ("x-amz-date".to_string(), "20150830T123600Z".to_string()));
        let post = sign(&suite(KEYS), "POST", "https://example.amazonaws.com/", &[], b"").unwrap();
        assert!(
            authorization(&post)
                .ends_with("Signature=5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b")
        );
        let query = "https://example.amazonaws.com/?Param2=value2&Param1=value1";
        let sorted = sign(&suite(KEYS), "GET", query, &[], b"").unwrap();
        assert!(
            authorization(&sorted)
                .ends_with("Signature=b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500")
        );
    }

    #[test]
    fn a_session_token_is_sent_and_signed() {
        let keys = Keys { session_token: Some("session-token-not-real"), ..KEYS };
        let signed = sign(&suite(keys), "GET", "https://example.amazonaws.com/", &[], b"").unwrap();
        assert!(signed.contains(&("x-amz-security-token".to_string(), "session-token-not-real".to_string())));
        assert!(authorization(&signed).contains("SignedHeaders=host;x-amz-date;x-amz-security-token"));
    }

    #[test]
    fn the_path_is_encoded_again_and_dates_are_utc() {
        assert_eq!(canonical_uri("/model/arn%3Aaws%3Abedrock/invoke"), "/model/arn%253Aaws%253Abedrock/invoke");
        assert_eq!(canonical_query("b=2&a=x%20y"), "a=x%20y&b=2");
        assert_eq!(amz_date(0), "19700101T000000Z");
        assert_eq!(amz_date(1_709_164_800 + 3_661), "20240229T010101Z", "a leap day");
        assert_eq!(amz_date(1_796_365_800), "20261204T063000Z");
    }
}
