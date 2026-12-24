//! Positions: the agent's (1-based line, 1-based column in Unicode scalar values) against the
//! language server's (0-based line, UTF-16 code units). Converted here, at the edge, so nothing
//! outside this module ever sees UTF-16 (D-119).

use breacher_contracts::Position;

/// A position as the language server counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Utf16Position {
    pub line: u32,
    pub character: u32,
}

/// The lines of `text` without their terminators (`\n`, `\r\n` or `\r`, which is how the
/// protocol splits them). There is always at least one line; a text that ends with a terminator
/// ends with an empty line.
pub(crate) fn lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let (mut start, mut at) = (0, 0);
    while at < bytes.len() {
        match bytes[at] {
            b'\n' => {
                out.push(&text[start..at]);
                at += 1;
                start = at;
            }
            b'\r' => {
                out.push(&text[start..at]);
                at += if bytes.get(at + 1) == Some(&b'\n') { 2 } else { 1 };
                start = at;
            }
            _ => at += 1,
        }
    }
    out.push(&text[start..]);
    out
}

/// The agent's position in `text` as the server counts it. A column past the end of its line
/// means the end of the line; a line past the end of the file, or a 0, is an error in words.
pub(crate) fn to_lsp(text: &str, position: Position) -> Result<Utf16Position, String> {
    if position.line == 0 || position.column == 0 {
        return Err("lines and columns count from 1".into());
    }
    let lines = lines(text);
    let Some(line) = lines.get(position.line as usize - 1) else {
        return Err(format!("line {} is past the end of the file, which has {} lines", position.line, lines.len()));
    };
    let character = line.chars().take(position.column as usize - 1).map(|c| c.len_utf16() as u32).sum();
    Ok(Utf16Position { line: position.line - 1, character })
}

/// The server's position in a text's [`lines`] as the agent counts it: the lines are split once for
/// all the positions of a file. A position past the end of its line
/// is the end of the line, past the end of the file the end of the last line, and one inside a
/// surrogate pair the start of its character.
pub(crate) fn from_lsp(lines: &[&str], line: u32, character: u32) -> Position {
    let index = (line as usize).min(lines.len() - 1);
    let scalars = if index == line as usize {
        let mut units = 0;
        let mut scalars = 0;
        for c in lines[index].chars() {
            let next = units + c.len_utf16() as u32;
            if next > character {
                break;
            }
            units = next;
            scalars += 1;
        }
        scalars
    } else {
        lines[index].chars().count() as u32
    };
    Position { line: index as u32 + 1, column: scalars + 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(line: u32, column: u32) -> Position {
        Position { line, column }
    }

    #[test]
    fn columns_count_scalars_and_the_server_counts_utf16() {
        // 'é' is one unit, the crab is a surrogate pair: one scalar, two units.
        let text = "let é = \"🦀x\";\n";
        assert_eq!(to_lsp(text, at(1, 1)), Ok(Utf16Position { line: 0, character: 0 }));
        assert_eq!(to_lsp(text, at(1, 5)), Ok(Utf16Position { line: 0, character: 4 }));
        // Column 11 is the `x` after the crab: 10 scalars before it, 11 units.
        assert_eq!(to_lsp(text, at(1, 11)), Ok(Utf16Position { line: 0, character: 11 }));
        assert_eq!(from_lsp(&lines(text), 0, 11), at(1, 11));
        assert_eq!(from_lsp(&lines(text), 0, 4), at(1, 5));
    }

    #[test]
    fn a_position_inside_a_surrogate_pair_is_the_start_of_the_character() {
        let text = "a🦀b";
        assert_eq!(
            from_lsp(&lines(text), 0, 2),
            at(1, 2),
            "unit 2 is the middle of the crab, which starts at column 2"
        );
        assert_eq!(from_lsp(&lines(text), 0, 3), at(1, 3));
    }

    #[test]
    fn past_the_end_of_a_line_is_its_end_and_past_the_file_is_an_error_in_words() {
        let text = "ab\r\ncd\ref\n";
        assert_eq!(to_lsp(text, at(1, 99)), Ok(Utf16Position { line: 0, character: 2 }));
        assert_eq!(to_lsp(text, at(2, 2)), Ok(Utf16Position { line: 1, character: 1 }));
        assert_eq!(to_lsp(text, at(3, 1)), Ok(Utf16Position { line: 2, character: 0 }));
        // The text ends with a terminator, so there is an empty fourth line, and no fifth.
        assert_eq!(to_lsp(text, at(4, 1)), Ok(Utf16Position { line: 3, character: 0 }));
        assert!(to_lsp(text, at(5, 1)).unwrap_err().contains("past the end of the file"));
        assert_eq!(from_lsp(&lines(text), 99, 99), at(4, 1));
        assert_eq!(from_lsp(&lines(text), 0, 99), at(1, 3));
    }

    #[test]
    fn zero_is_refused() {
        assert!(to_lsp("x", at(0, 1)).is_err());
        assert!(to_lsp("x", at(1, 0)).is_err());
    }
}
