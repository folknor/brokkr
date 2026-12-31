//! Making what a test printed safe to show.

/// Drop CSI escape sequences, so coloured text still matches.
pub(crate) fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            // Parameters and intermediates, then one final byte. A sequence
            // cut short is kept, so it cannot take the text after it along.
            let mut sequence = String::from("\u{1b}[");
            while let Some(c) = chars.next_if(|c| (' '..='?').contains(c)) {
                sequence.push(c);
            }
            if chars.next_if(|c| ('@'..='~').contains(c)).is_none() {
                out.push_str(&sequence);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `text` with nothing left that a terminal acts on: colour and cursor
/// sequences are dropped, and any other control character but a newline or tab
/// is spelled out, so a test cannot overwrite its own diagnosis.
pub(crate) fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in strip_ansi(&text.replace("\r\n", "\n")).chars() {
        if c.is_control() && c != '\n' && c != '\t' {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_cannot_drive_the_terminal() {
        assert_eq!(
            printable("\u{1b}[31mred\u{1b}[0m\r\nnext\tcol"),
            "red\nnext\tcol"
        );
        assert_eq!(
            printable("50%\r100%\u{0}\u{7}\u{1b}]0;title"),
            "50%\\r100%\\u{0}\\u{7}\\u{1b}]0;title"
        );
        assert_eq!(printable("plain \u{e6}\n"), "plain \u{e6}\n");
        // A sequence cut short takes none of the evidence after it.
        assert_eq!(
            printable("cut \u{1b}[3\nthe cause"),
            "cut \\u{1b}[3\nthe cause"
        );
    }
}
