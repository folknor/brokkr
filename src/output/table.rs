//! A plain aligned table for operator lines: a header, columns two spaces
//! apart, and a last column that takes what is left of the line. Widths are
//! terminal cells, not chars: a wide character takes two, a combining mark none.

use unicode_width::UnicodeWidthStr as _;

/// Which side a column's cells are padded on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Align {
    Left,
    Right,
}

impl Align {
    /// Pad to a minimum number of terminal cells. Rust format widths count chars.
    pub(crate) fn pad(self, text: &str, width: usize) -> String {
        let spaces = " ".repeat(width.saturating_sub(text.width()));
        match self {
            Self::Left => format!("{text}{spaces}"),
            Self::Right => format!("{spaces}{text}"),
        }
    }
}

/// The narrowest last column a cut leaves, however narrow the terminal.
const MIN_LAST: usize = 20;

/// The table's lines. A column with no text in any row is left out. With a
/// `width`, the last column is cut to fit it; without one (a pipe, a file)
/// every cell is whole.
pub(crate) fn table(
    columns: &[(&str, Align)],
    rows: &[Vec<String>],
    width: Option<usize>,
) -> Vec<String> {
    let used: Vec<usize> = (0..columns.len())
        .filter(|&i| rows.iter().any(|row| !row[i].is_empty()))
        .collect();
    let Some((&last, padded)) = used.split_last() else {
        return Vec::new();
    };
    let sizes: Vec<usize> = padded
        .iter()
        .map(|&i| {
            rows.iter()
                .map(|row| row[i].width())
                .chain([columns[i].0.width()])
                .max()
                .unwrap_or_default()
        })
        .collect();
    let taken: usize = sizes.iter().map(|size| size + 2).sum();
    let room = width.map(|width| width.saturating_sub(taken).max(MIN_LAST));
    let line = |cell: &dyn Fn(usize) -> String| {
        let mut out = String::new();
        for (&i, &size) in padded.iter().zip(&sizes) {
            let text = cell(i);
            out.push_str(&columns[i].1.pad(&text, size));
            out.push_str("  ");
        }
        out.push_str(&cut(&cell(last), room));
        out.truncate(out.trim_end().len());
        out
    };
    let header = line(&|i| columns[i].0.to_owned());
    std::iter::once(header)
        .chain(rows.iter().map(|row| line(&|i| row[i].clone())))
        .collect()
}

/// `text` in at most `room` terminal cells, ending in `...` when it was cut.
pub(crate) fn cut(text: &str, room: Option<usize>) -> String {
    match room {
        Some(room) if text.width() > room => {
            let room = room.saturating_sub(3);
            // Whole prefixes, since a sequence can differ from its chars' sum.
            let end = text
                .char_indices()
                .map(|(start, ch)| start + ch.len_utf8())
                .take_while(|&end| text[..end].width() <= room)
                .last()
                .unwrap_or_default();
            format!("{}...", &text[..end])
        }
        _ => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Align, cut, table};

    #[test]
    fn columns_align_and_only_the_last_is_cut() {
        let columns = [
            ("PID", Align::Right),
            ("IO", Align::Right),
            ("PROJECT", Align::Left),
            ("COMMAND", Align::Left),
        ];
        let row = |pid: &str, project: &str, command: &str| {
            vec![pid.into(), String::new(), project.into(), command.into()]
        };
        let rows = [
            row("7", "nidhogg", "check"),
            row("12345", "a", "bench --iterations 3 server-connect"),
        ];
        assert_eq!(
            table(&columns, &rows, None),
            [
                "  PID  PROJECT  COMMAND",
                "    7  nidhogg  check",
                "12345  a        bench --iterations 3 server-connect",
            ]
        );
        assert_eq!(
            table(&columns, &rows, Some(41))[2],
            "12345  a        bench --iterations 3 s..."
        );
        assert!(table(&columns, &[], None).is_empty());
    }

    #[test]
    fn widths_count_terminal_cells() {
        let columns = [
            ("P", Align::Left),
            ("N", Align::Right),
            ("COMMAND", Align::Left),
        ];
        let row = |a: &str, b: &str| vec![a.into(), b.into(), "check".into()];
        let rows = [row("\u{754c}\u{754c}", "1"), row("e\u{301}", "\u{754c}")];
        assert_eq!(
            table(&columns, &rows, None),
            [
                "P      N  COMMAND",
                "\u{754c}\u{754c}   1  check",
                "e\u{301}     \u{754c}  check",
            ]
        );
        // Four wide characters fill eight cells; a cut never splits one.
        let wide = "\u{754c}".repeat(4);
        assert_eq!(cut(&wide, Some(8)), wide);
        assert_eq!(cut(&wide, Some(7)), "\u{754c}\u{754c}...");
        assert_eq!(cut(&wide, Some(6)), "\u{754c}...");
    }
}
