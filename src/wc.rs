//! `brokkr wc` - list rust source files above a line-count threshold.
//!
//! A convenience wrapper: scans tracked and untracked-not-ignored `.rs`
//! files (via `git ls-files`, so `target/` and other gitignored output is
//! excluded) and prints those over the threshold, largest first.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::output;

brokkr_policy::declare! {
    pub(crate) WC_POLICIES in "src/wc.rs" {
        /// Default threshold: files with strictly more lines than this are listed.
        pub const DEFAULT_THRESHOLD: Lines(usize) = 800;
        "Line count threshold" => "wc THRESHOLD";
    }
}

struct Entry {
    path: PathBuf,
    lines: usize,
}

pub fn run(
    console: &ConsoleSession,
    project_root: &Path,
    threshold: usize,
) -> Result<(), DevError> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut unreadable = 0;
    let mut first_error = None;
    let paths = crate::git::visible_paths(console, project_root)?;
    for rel in paths
        .into_iter()
        .filter(|path| path.extension() == Some(OsStr::new("rs")))
    {
        let abs = project_root.join(&rel);
        let lines = match count_lines(&abs) {
            Ok(Some(lines)) => lines,
            Ok(None) => continue,
            // Git can list an index path that is absent from the working tree
            // or whose working-tree file was replaced by a directory.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                        | io::ErrorKind::IsADirectory
                ) =>
            {
                continue;
            }
            Err(error) => {
                unreadable += 1;
                first_error.get_or_insert((abs, error));
                continue;
            }
        };
        if lines > threshold {
            entries.push(Entry { path: rel, lines });
        }
    }

    if let Some((path, error)) = first_error {
        console.query_warn(&format!(
            "wc: skipped {} it could not read (first: {}: {error})",
            output::count(unreadable, "file"),
            output::path(&path),
        ));
    }
    if entries.is_empty() {
        console.wc_msg(&format!("no rust files over {threshold} lines"));
        return Ok(());
    }

    // Largest first; ties broken by path for a stable order.
    entries.sort_by(|a, b| b.lines.cmp(&a.lines).then_with(|| a.path.cmp(&b.path)));

    let width = entries
        .iter()
        .map(|e| count_digits(e.lines))
        .max()
        .unwrap_or(0)
        .max("lines".len());

    console.try_data_stdout(&format!("{:>width$}  file", "lines"))?;
    for entry in &entries {
        console.try_data_stdout(&table_row(entry, width))?;
    }
    console.wc_msg(&format!(
        "{} over {threshold} lines",
        output::count(entries.len(), "file")
    ));

    Ok(())
}

fn table_row(entry: &Entry, width: usize) -> String {
    let lines = entry.lines;
    match entry.path.to_str() {
        Some(path) if !path.contains(char::is_control) => format!("{lines:>width$}  {path}"),
        _ => format!("{lines:>width$}  {:?}", entry.path),
    }
}

fn count_digits(n: usize) -> usize {
    if n == 0 {
        return 1;
    }
    let mut digits = 0usize;
    let mut v = n;
    while v > 0 {
        digits += 1;
        v /= 10;
    }
    digits
}

/// Count LF-delimited lines with the same final-line rule as `str::lines()`.
/// File contents need no text decoding, and long lines use the same buffer.
fn count_lines(path: &Path) -> io::Result<Option<usize>> {
    let Some((mut file, _)) = open_regular(path, LeafSymlinks::Follow)? else {
        return Ok(None);
    };
    let mut buffer = [0; 8192];
    let mut lines = 0;
    let mut last = b'\n';
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(Some(lines + usize::from(last != b'\n'))),
            Ok(bytes_read) => {
                lines += buffer[..bytes_read]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count();
                last = buffer[bytes_read - 1];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_on_one_row() {
        for name in ["a\n99999  fake.rs", "a\r.rs", "a\x1b.rs", "a\t.rs"] {
            let entry = Entry {
                path: name.into(),
                lines: 42,
            };
            let row = table_row(&entry, 5);
            assert!(!row.contains(char::is_control));
            assert_eq!(row, format!("   42  {name:?}"));
        }
        let entry = Entry {
            path: "a b.rs".into(),
            lines: 42,
        };
        assert_eq!(table_row(&entry, 5), "   42  a b.rs");
    }

    #[test]
    fn count_digits_matches_decimal_length() {
        assert_eq!(count_digits(0), 1);
        assert_eq!(count_digits(9), 1);
        assert_eq!(count_digits(10), 2);
        assert_eq!(count_digits(800), 3);
        assert_eq!(count_digits(1234), 4);
    }
}
