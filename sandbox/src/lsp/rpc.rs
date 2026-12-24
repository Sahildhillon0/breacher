//! JSON-RPC over `Content-Length` frames, as language servers speak it on their pipes.

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// The largest message either side sends or accepts, in bytes.
pub(crate) const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// The longest header line accepted, in bytes.
const MAX_HEADER: u64 = 8 * 1024;

/// The next message, or `None` when the server closed its output between two messages.
pub(crate) async fn read_message<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Value>, String> {
    let mut length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let read = (&mut *reader)
            .take(MAX_HEADER)
            .read_line(&mut line)
            .await
            .map_err(|err| format!("reading the server's output failed: {err}"))?;
        if read == 0 {
            return if length.is_none() { Ok(None) } else { Err("the server's output ended inside a header".into()) };
        }
        if !line.ends_with('\n') {
            return Err(if read as u64 >= MAX_HEADER {
                format!("a header line over {MAX_HEADER} bytes")
            } else {
                "the server's output ended inside a header".into()
            });
        }
        let header = line.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse().map_err(|_| format!("a bad Content-Length: {}", value.trim()))?);
            }
        }
    }
    let length = length.ok_or("a message without Content-Length")?;
    if length > MAX_MESSAGE {
        return Err(format!("a message of {length} bytes, over the {MAX_MESSAGE} limit"));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.map_err(|err| format!("the server's output ended inside a message: {err}"))?;
    serde_json::from_slice(&body).map(Some).map_err(|err| format!("the server sent bad JSON: {err}"))
}

/// One message as the bytes to send.
pub(crate) fn encode(message: &Value) -> Result<Vec<u8>, String> {
    let body = serde_json::to_vec(message).map_err(|err| err.to_string())?;
    if body.len() > MAX_MESSAGE {
        return Err(format!("a message of {} bytes, over the {MAX_MESSAGE} limit", body.len()));
    }
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend(body);
    Ok(frame)
}

/// Sends one message, as the servers in the tests do.
#[cfg(test)]
pub(crate) async fn write_message<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Value,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let frame = encode(message)?;
    writer.write_all(&frame).await.map_err(|err| err.to_string())?;
    writer.flush().await.map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::{BufReader, duplex};

    use super::*;

    #[tokio::test]
    async fn messages_round_trip_and_the_end_between_them_is_none() {
        let (mut ours, theirs) = duplex(64 * 1024);
        let message = json!({"jsonrpc": "2.0", "id": 1, "method": "x", "params": {"s": "é🦀"}});
        write_message(&mut ours, &message).await.unwrap();
        write_message(&mut ours, &json!(null)).await.unwrap();
        drop(ours);
        let mut reader = BufReader::new(theirs);
        assert_eq!(read_message(&mut reader).await, Ok(Some(message)));
        assert_eq!(read_message(&mut reader).await, Ok(Some(json!(null))));
        assert_eq!(read_message(&mut reader).await, Ok(None));
    }

    async fn read_raw(bytes: &[u8]) -> Result<Option<Value>, String> {
        read_message(&mut BufReader::new(bytes)).await
    }

    #[tokio::test]
    async fn other_headers_are_ignored_and_the_name_is_case_blind() {
        let raw = b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: 2\r\n\r\n{}";
        assert_eq!(read_raw(raw).await, Ok(Some(json!({}))));
    }

    #[tokio::test]
    async fn a_malformed_stream_is_an_error_in_words_never_a_hang() {
        assert!(read_raw(b"\r\n{}").await.unwrap_err().contains("without Content-Length"));
        assert!(read_raw(b"Content-Length: x\r\n\r\n").await.unwrap_err().contains("bad Content-Length"));
        assert!(read_raw(b"Content-Length: 10\r\n\r\n{}").await.unwrap_err().contains("ended inside a message"));
        assert!(read_raw(b"Content-Length: 3\r\n\r\nnot").await.unwrap_err().contains("bad JSON"));
        assert!(read_raw(b"Content-Len").await.unwrap_err().contains("ended inside a header"));
        let over = format!("Content-Length: {}\r\n\r\n", MAX_MESSAGE + 1);
        assert!(read_raw(over.as_bytes()).await.unwrap_err().contains("over the"));
        let long = vec![b'a'; MAX_HEADER as usize + 10];
        assert!(read_raw(&long).await.unwrap_err().contains("header line over"));
    }
}
