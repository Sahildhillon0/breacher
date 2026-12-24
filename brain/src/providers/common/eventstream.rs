//! AWS event stream framing (`application/vnd.amazon.eventstream`), how Amazon Bedrock streams
//! a response (D-115). Each message: a 12-byte prelude (total length, headers length, CRC-32 of
//! the first 8 bytes), headers, the payload, and a CRC-32 of everything before it; integers
//! big-endian, CRC-32 the IEEE (zlib) one. A message whose checksums don't match ends the
//! stream: nothing in it is used.

/// The largest message taken: the service's limits (24 MB of payload, 128 kB of headers) with
/// room to spare. Anything larger is refused rather than buffered.
const MAX_MESSAGE: usize = 25 * 1024 * 1024;

/// One message: its string headers (other header types are read past) and its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Message {
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) payload: Vec<u8>,
}

impl Message {
    /// A string header's value.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, value)| value.as_str())
    }
}

/// Turns the bytes of a response, as they arrive, into whole messages.
#[derive(Debug, Default)]
pub(crate) struct Parser {
    pending: Vec<u8>,
}

impl Parser {
    /// Adds bytes; returns every message they complete. `Err` says why the stream can't be read.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<Message>, String> {
        self.pending.extend_from_slice(bytes);
        let mut messages = Vec::new();
        loop {
            if self.pending.len() < 12 {
                return Ok(messages);
            }
            let total = be32(&self.pending[0..4]) as usize;
            let headers_len = be32(&self.pending[4..8]) as usize;
            if crc32(&self.pending[0..8]) != be32(&self.pending[8..12]) {
                return Err("a message's prelude checksum doesn't match".into());
            }
            if total < 16 || headers_len > total - 16 || total > MAX_MESSAGE {
                return Err(format!("a message's lengths don't add up ({total} bytes, {headers_len} of headers)"));
            }
            if self.pending.len() < total {
                return Ok(messages);
            }
            let message: Vec<u8> = self.pending.drain(..total).collect();
            if crc32(&message[..total - 4]) != be32(&message[total - 4..]) {
                return Err("a message's checksum doesn't match".into());
            }
            let headers = parse_headers(&message[12..12 + headers_len])?;
            let payload = message[12 + headers_len..total - 4].to_vec();
            messages.push(Message { headers, payload });
        }
    }
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Header: name length (1 byte), name, type (1 byte), value. Only strings are kept.
fn parse_headers(mut bytes: &[u8]) -> Result<Vec<(String, String)>, String> {
    let bad = || "a message's headers can't be read".to_string();
    let mut headers = Vec::new();
    while !bytes.is_empty() {
        let name_len = usize::from(bytes[0]);
        let name = bytes.get(1..1 + name_len).ok_or_else(bad)?;
        let name = String::from_utf8(name.to_vec()).map_err(|_| bad())?;
        let kind = *bytes.get(1 + name_len).ok_or_else(bad)?;
        let rest = &bytes[2 + name_len..];
        let fixed = |n: usize| if rest.len() >= n { Ok(n) } else { Err(bad()) };
        let variable = || -> Result<usize, String> {
            let len = rest.get(0..2).ok_or_else(bad)?;
            fixed(2 + usize::from(u16::from_be_bytes([len[0], len[1]])))
        };
        let used = match kind {
            0 | 1 => 0,
            2 => fixed(1)?,
            3 => fixed(2)?,
            4 => fixed(4)?,
            5 | 8 => fixed(8)?,
            6 | 7 => variable()?,
            9 => fixed(16)?,
            _ => return Err(bad()),
        };
        if kind == 7 {
            let value = String::from_utf8(rest[2..used].to_vec()).map_err(|_| bad())?;
            headers.push((name, value));
        }
        bytes = &rest[used..];
    }
    Ok(headers)
}

/// CRC-32 (IEEE 802.3, the zlib one), bitwise from a table built at compile time.
fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 == 1 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
                k += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    !bytes.iter().fold(!0u32, |crc, b| TABLE[((crc ^ u32::from(*b)) & 0xFF) as usize] ^ (crc >> 8))
}

/// A message as AWS frames it, for tests and recorded fixtures.
#[cfg(test)]
pub(crate) fn frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::new();
    for (name, value) in headers {
        encoded.push(u8::try_from(name.len()).unwrap());
        encoded.extend_from_slice(name.as_bytes());
        encoded.push(7);
        encoded.extend_from_slice(&u16::try_from(value.len()).unwrap().to_be_bytes());
        encoded.extend_from_slice(value.as_bytes());
    }
    let total = u32::try_from(16 + encoded.len() + payload.len()).unwrap();
    let mut message = Vec::new();
    message.extend_from_slice(&total.to_be_bytes());
    message.extend_from_slice(&u32::try_from(encoded.len()).unwrap().to_be_bytes());
    let prelude = crc32(&message);
    message.extend_from_slice(&prelude.to_be_bytes());
    message.extend_from_slice(&encoded);
    message.extend_from_slice(payload);
    let crc = crc32(&message);
    message.extend_from_slice(&crc.to_be_bytes());
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_is_the_ieee_one() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926, "the standard check value");
        assert_eq!(crc32(b""), 0);
    }

    /// A message from the AWS event stream spec's examples: no headers, payload `{'foo':'bar'}`.
    #[test]
    fn a_message_built_elsewhere_reads_back() {
        let mut bytes = vec![0, 0, 0, 0x1D, 0, 0, 0, 0, 0xFD, 0x52, 0x8C, 0x5A];
        bytes.extend_from_slice(b"{'foo':'bar'}");
        bytes.extend_from_slice(&[0xC3, 0x65, 0x39, 0x36]);
        let messages = Parser::default().push(&bytes).unwrap();
        assert_eq!(messages, vec![Message { headers: vec![], payload: b"{'foo':'bar'}".to_vec() }]);
    }

    #[test]
    fn messages_split_anywhere_come_out_whole_with_their_headers() {
        let one = frame(&[(":message-type", "event"), (":event-type", "chunk")], b"{\"bytes\":\"e30=\"}");
        let two = frame(&[(":message-type", "exception"), (":exception-type", "throttlingException")], b"{}");
        let all = [one.clone(), two].concat();
        for cut in 1..all.len() {
            let mut parser = Parser::default();
            let mut got = parser.push(&all[..cut]).unwrap();
            got.extend(parser.push(&all[cut..]).unwrap());
            assert_eq!(got.len(), 2, "cut at {cut}");
            assert_eq!(got[0].header(":event-type"), Some("chunk"));
            assert_eq!(got[1].header(":exception-type"), Some("throttlingException"));
        }
        assert!(Parser::default().push(&one[..10]).unwrap().is_empty(), "an unfinished message waits");
    }

    #[test]
    fn a_damaged_message_ends_the_stream() {
        let mut bad = frame(&[(":event-type", "chunk")], b"payload");
        let last = bad.len() - 6;
        bad[last] ^= 1;
        assert!(Parser::default().push(&bad).unwrap_err().contains("checksum"));
        let mut prelude = frame(&[], b"x");
        prelude[3] ^= 1;
        assert!(Parser::default().push(&prelude).unwrap_err().contains("prelude"));
        let mut huge = (u32::try_from(MAX_MESSAGE).unwrap() + 1).to_be_bytes().to_vec();
        huge.extend_from_slice(&[0, 0, 0, 0]);
        let crc = crc32(&huge);
        huge.extend_from_slice(&crc.to_be_bytes());
        assert!(Parser::default().push(&huge).unwrap_err().contains("don't add up"), "never buffered");
    }
}
