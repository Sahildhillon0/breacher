//! What a command printed, as text. Programs write UTF-8 or the console's own code page, and
//! nothing in the bytes says which: `cmd`'s built-ins (`dir`, `echo`) and Windows' localised tools
//! use the OEM code page, git, cargo and node UTF-8. A program that writes the ANSI code page to a
//! pipe (older Pythons) is read as OEM too, so its accents may come out as other letters.

/// `CP_OEMCP`: the system's OEM code page, which a new console starts in.
const OEM: u32 = 1;

// Declared here because it is the one call needed from windows-sys's `Win32_Globalization`.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn MultiByteToWideChar(page: u32, flags: u32, from: *const u8, len: i32, to: *mut u16, room: i32) -> i32;
}

/// `bytes` as text, line by line, since one output often mixes both encodings: a line that isn't
/// UTF-8 is read in the OEM code page. Binary output (it holds a NUL) isn't guessed at.
pub(crate) fn decode(bytes: &[u8]) -> String {
    if bytes.contains(&0) {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut text = String::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        match std::str::from_utf8(line) {
            Ok(line) => text.push_str(line),
            // UTF-8 up to a character the end of the output cut through.
            Err(err) if err.error_len().is_none() => text.push_str(&String::from_utf8_lossy(line)),
            Err(_) => text.push_str(&oem(line)),
        }
    }
    text
}

/// `line` read in the OEM code page.
fn oem(line: &[u8]) -> String {
    // No code page has a byte that takes more than one UTF-16 unit.
    let mut wide = vec![0u16; line.len()];
    let Ok(len) = i32::try_from(line.len()) else { return String::from_utf8_lossy(line).into_owned() };
    // SAFETY: both pointers are valid for the `len` elements they are said to have.
    let written = unsafe { MultiByteToWideChar(OEM, 0, line.as_ptr(), len, wide.as_mut_ptr(), len) };
    match usize::try_from(written) {
        Ok(written) if written > 0 => String::from_utf16_lossy(&wide[..written.min(wide.len())]),
        _ => String::from_utf8_lossy(line).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_line_that_is_not_utf8_is_read_in_the_console_code_page() {
        // 0x82 is `é` in the code pages 437 and 850, and never starts a UTF-8 character.
        let mixed = decode(b"caf\xc3\xa9 from git\r\ncaf\x82 from dir\r\nplain\r\n");
        let lines: Vec<&str> = mixed.lines().collect();
        assert_eq!((lines[0], lines[2]), ("café from git", "plain"));
        assert!(lines[1].starts_with("caf") && lines[1].ends_with(" from dir"), "{mixed}");
        assert_ne!(lines[1], "caf\u{fffd} from dir", "the byte must be read in the code page");
    }

    #[test]
    fn a_character_cut_at_the_end_does_not_change_the_rest_of_its_line() {
        assert_eq!(decode(b"na\xc3\xafve caf\xc3"), "naïve caf\u{fffd}");
        assert_eq!(decode(b"\x00\x82\n"), "\0\u{fffd}\n", "binary output isn't guessed at");
    }
}
