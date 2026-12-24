//! `file://` URIs, as language servers name documents.

use std::path::{Path, PathBuf};

/// `path` without the `\\?\` that `canonicalize` puts before a path on Windows: a server can't read
/// that form in a URI, and doesn't say so. Any other path is left as it is.
pub(crate) fn plain(path: &Path) -> PathBuf {
    let Some(rest) = path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) else { return path.to_path_buf() };
    match rest.strip_prefix(r"UNC\") {
        Some(share) => PathBuf::from(format!(r"\\{share}")),
        None if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        None => path.to_path_buf(),
    }
}

/// The URI of an absolute path: `/` separators, a `/` before a Windows drive, a share's server as
/// the host, everything but letters, digits and `-._~/:` percent-encoded as UTF-8.
pub(crate) fn from_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let share = text.starts_with(r"\\");
    let text = text.replace('\\', "/");
    let mut uri = String::from(if share { "file:" } else { "file://" });
    if !text.starts_with('/') {
        uri.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The path a `file://` URI names, or `None` for any other kind of URI or a bad escape. A Windows
/// path comes back with its drive in upper case and `/` separators, however the server spelled it
/// (`file:///c%3A/dir` is what VS Code's own library writes).
pub(crate) fn to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(rest.len());
    let mut input = rest.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let high = (input.next()? as char).to_digit(16)?;
            let low = (input.next()? as char).to_digit(16)?;
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    let text = String::from_utf8(bytes).ok()?;
    // `/C:/dir` is a Windows path.
    let drive = text.as_bytes();
    if drive.len() >= 3 && drive[0] == b'/' && drive[1].is_ascii_alphabetic() && drive[2] == b':' {
        let letter = text[1..2].to_ascii_uppercase();
        return Some(PathBuf::from(letter + &text[2..].replace('\\', "/")));
    }
    // What stands before the first `/` is a host: a Windows share's server.
    if cfg!(windows) && !text.starts_with('/') {
        return Some(PathBuf::from(format!("//{text}")));
    }
    Some(PathBuf::from(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_round_trips_with_spaces_and_non_ascii() {
        let path = Path::new("/work/my project/é🦀.rs");
        let uri = from_path(path);
        assert_eq!(uri, "file:///work/my%20project/%C3%A9%F0%9F%A6%80.rs");
        assert_eq!(to_path(&uri).as_deref(), Some(path));
    }

    #[test]
    fn other_schemes_and_bad_escapes_are_not_paths() {
        assert_eq!(to_path("https://example.com/a"), None);
        assert_eq!(to_path("file:///a%zz"), None);
        assert_eq!(to_path("file:///a%4"), None);
    }

    #[test]
    fn a_windows_drive_path_is_read_back() {
        assert_eq!(to_path("file:///C:/work/a.rs"), Some(PathBuf::from("C:/work/a.rs")));
        for spelled in ["file:///c%3A/work/a.rs", "file:///c:/work/a.rs", "file:///C:%5Cwork%5Ca.rs"] {
            let path = to_path(spelled).unwrap();
            assert_eq!(path.to_str(), Some("C:/work/a.rs"), "{spelled} is the same file");
        }
    }

    #[test]
    fn a_verbatim_windows_path_gets_a_uri_a_server_can_read() {
        let uri = |path: &str| from_path(&plain(Path::new(path)));
        assert_eq!(uri(r"\\?\C:\work\a.rs"), "file:///C:/work/a.rs");
        assert_eq!(uri(r"C:\work\a.rs"), "file:///C:/work/a.rs");
        assert_eq!(uri(r"\\?\UNC\server\share\a.rs"), "file://server/share/a.rs");
        assert_eq!(uri("/work/a.rs"), "file:///work/a.rs");
        #[cfg(windows)]
        assert_eq!(to_path("file://server/share/a.rs"), Some(PathBuf::from(r"\\server\share\a.rs")));
    }
}
