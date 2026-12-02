//! Git LFS pointers left in a `--commit` worktree.
//!
//! A worktree is cut with `GIT_LFS_SKIP_DOWNLOAD_ERRORS=1`, so a suppressed
//! download error can leave pointer text on disk. Skipped smudging and
//! committed pointer text can leave the same bytes. [`inspect`] reports the
//! bytes a build would see at admission, including when the worktree is reused.
//!
//! A candidate is a regular-file blob of at most [`POINTER_LIMIT`] bytes in
//! the commit's tree. The scan reads each candidate's worktree bytes. Git
//! attributes route filters and can change after checkout or differ from the
//! attributes in effect when the blob was committed.
//!
//! The scope is the snapshot at admission: tracked files of this repository,
//! not the contents of submodules, not the integrity of hydrated payloads, and
//! not what the build reads later.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::error::DevError;

brokkr_policy::declare! {
    pub(crate) WORKTREE_LFS_POLICIES in "src/worktree_lfs.rs" {
        /// The exclusive size limit for pointer text in the Git LFS v1 spec.
        const POINTER_LIMIT: Bytes(u64) = 1024;
        "Git LFS pointer size cutoff";
        const SHOWN: Count(usize) = 3;
        "Git LFS warning path count";
        const CHECKOUT_LIMIT: Chars(usize) = 160;
        "Git LFS checkout preview width";
    }
}

/// The version URLs git-lfs accepts on a pointer's first line.
const VERSIONS: [&str; 3] = [
    "https://git-lfs.github.com/spec/v1",
    "https://hawser.github.com/spec/v1",
    "http://git-media.io/v/2",
];

/// One tracked file left as an LFS pointer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pointer {
    /// Native repository-relative path for admission diagnostics.
    raw_path: PathBuf,
    /// The bench-history label: lossy text, so distinct non-UTF-8 paths can
    /// share this stored spelling. Kept lossy on purpose. Its one reader,
    /// results compare, prints a preview of the first and a count, and no
    /// stored decision keys or compares on it, while the oid and the count
    /// stay exact. Native bytes in history would be a protocol version bump
    /// under the bench store's one-protocol rule, never an opt-in field, and
    /// would buy no decision. A consumer that needs exact identity of the
    /// pointer file is what would change that.
    pub path: String,
    /// The object the pointer names, `sha256:<hex>`.
    pub oid: String,
}

/// Files containing pointer text among the tracked candidates, sorted by path.
/// A missing candidate still refuses admission.
pub fn inspect(console: &ConsoleSession, checkout: &Path) -> Result<Vec<Pointer>, DevError> {
    let candidates = crate::git::fold_nul_records(
        console,
        checkout,
        "ls-tree HEAD",
        ["ls-tree", "-r", "-l", "-z", "--full-tree", "HEAD"],
        &[],
        crate::git::ReadDeadline::Standard,
        Vec::new(),
        collect_candidate,
    )?;
    let mut found = Vec::new();
    for rel in candidates {
        if let Some(oid) = read_pointer(&checkout.join(&rel), &rel)? {
            found.push(Pointer {
                path: rel.to_string_lossy().into_owned(),
                raw_path: rel,
                oid,
            });
        }
    }
    found.sort();
    Ok(found)
}

fn collect_candidate(candidates: &mut Vec<PathBuf>, entry: &[u8]) -> Result<(), DevError> {
    if entry.is_empty() {
        return Ok(());
    }
    let Some((path, size)) = candidate(entry)? else {
        return Ok(());
    };
    // Keep the existing absence check even for a blob exactly at the
    // cutoff. Git status handles ordinary deletions before this scan.
    // Checking every larger path here would also turn intentionally
    // omitted non-LFS paths in sparse checkouts into new LFS refusals.
    if size <= POINTER_LIMIT {
        candidates.push(PathBuf::from(OsStr::from_bytes(path)));
    }
    Ok(())
}

/// One `ls-tree -l` record, `<mode> <type> <oid> <size>\t<path>`: the path
/// and blob size of a regular file, `None` for a symlink, gitlink or tree.
fn candidate(entry: &[u8]) -> Result<Option<(&[u8], u64)>, DevError> {
    let malformed = || {
        DevError::Config(format!(
            "unreadable git ls-tree record {:?}",
            String::from_utf8_lossy(entry)
        ))
    };
    let tab = entry
        .iter()
        .position(|b| *b == b'\t')
        .ok_or_else(malformed)?;
    let (meta, path) = (&entry[..tab], &entry[tab + 1..]);
    let meta = std::str::from_utf8(meta).map_err(|_| malformed())?;
    let mut fields = meta.split_ascii_whitespace();
    let (Some(mode), Some(kind), Some(_oid), Some(size)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(malformed());
    };
    if kind != "blob" || !matches!(mode, "100644" | "100755") {
        return Ok(None);
    }
    let size = size.parse::<u64>().map_err(|_| malformed())?;
    Ok(Some((path, size)))
}

/// Return the oid when the regular file at `file` contains pointer text.
/// The open rejects a final symlink and skips waiting on a FIFO before the
/// file type check. Reads stop at the pointer size limit.
fn read_pointer(file: &Path, rel: &Path) -> Result<Option<String>, DevError> {
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file);
    let handle = match opened {
        Ok(handle) => handle,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(DevError::Refused(format!(
                "{} is tracked at this commit but missing from the worktree at {}; a --commit \
                 worktree must be a full checkout (is sparse checkout configured for the repo?)",
                crate::output::path(rel),
                crate::output::path(file)
            )));
        }
        // A symlink where the tree has a regular file is not a pointer.
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(e) => {
            return Err(DevError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "cannot read {} to look for an LFS pointer: {e}",
                    crate::output::path(file)
                ),
            )));
        }
    };
    if !handle.metadata()?.is_file() {
        return Ok(None);
    }
    let mut head = Vec::new();
    handle.take(POINTER_LIMIT).read_to_end(&mut head)?;
    if head.len() as u64 == POINTER_LIMIT {
        return Ok(None);
    }
    Ok(parse(&head))
}

/// Recognize nonempty v1 pointer text from the on-disk snapshot. The Git LFS
/// v3.8.0 `lfs/pointer_test.go` fixtures cover legacy URLs, CRLF, trailing
/// whitespace, extension records and invalid keys. `git lfs pointer --check`
/// takes one file and returns a verdict without the decoded oid. The local
/// recognizer keeps the scan independent of the optional executable.
fn parse(text: &[u8]) -> Option<String> {
    let mut lines = std::str::from_utf8(text)
        .ok()?
        .trim()
        .lines()
        .filter(|line| !line.is_empty());
    let version = lines.next()?.strip_prefix("version ")?;
    if !VERSIONS.contains(&version) {
        return None;
    }
    let size = lines
        .next_back()?
        .strip_prefix("size ")?
        .parse::<i64>()
        .ok()?;
    if size < 0 {
        return None;
    }
    let mut oid = None;
    let mut extension_priorities = [false; 10];
    for line in lines {
        let (key, value) = line.split_once(' ')?;
        if key == "oid" && oid.is_none() {
            oid = Some(pointer_oid(value)?);
            continue;
        }
        // Git LFS rejects unknown keys. Treat them and duplicate fields as
        // unrecognized content so ambiguous text never drives an LFS warning.
        let [digit @ b'0'..=b'9', b'-', first, ..] = key.strip_prefix("ext-")?.as_bytes() else {
            return None;
        };
        if !first.is_ascii_alphanumeric() && *first != b'_' {
            return None;
        }
        let priority = usize::from(*digit - b'0');
        if std::mem::replace(&mut extension_priorities[priority], true) {
            return None;
        }
        pointer_oid(value)?;
    }
    oid.map(str::to_owned)
}

fn pointer_oid(value: &str) -> Option<&str> {
    let hex = value.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then_some(value)
}

/// A bounded, single-line preview of an operator path. Escape before
/// counting bytes and keep each escape sequence whole.
fn path_preview(path: &[u8], limit: usize) -> String {
    const TRUNCATED_END: &str = "...\"";
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut preview = String::from("\"");
    let limit = limit.saturating_sub(TRUNCATED_END.len());
    for chunk in path.utf8_chunks() {
        for ch in chunk.valid().chars() {
            let escaped = ch.escape_default();
            if preview.len() + escaped.clone().count() > limit {
                preview.push_str(TRUNCATED_END);
                return preview;
            }
            preview.extend(escaped);
        }
        for &byte in chunk.invalid() {
            if preview.len() + 4 > limit {
                preview.push_str(TRUNCATED_END);
                return preview;
            }
            preview.extend([
                '\\',
                'x',
                char::from(HEX[usize::from(byte >> 4)]),
                char::from(HEX[usize::from(byte & 0xf)]),
            ]);
        }
    }
    preview.push('"');
    preview
}

/// An escaped, bounded pointer path for an operator line, including one
/// read from stored bench history.
pub(crate) fn pointer_path_preview(path: &str) -> String {
    path_preview(path.as_bytes(), 72)
}

/// The operator line for a worktree admitted with pointer text, including
/// its checkout and a sample of paths. `None` when there are no pointers.
pub fn warning(checkout: &Path, commit: &str, pointers: &[Pointer]) -> Option<String> {
    if pointers.is_empty() {
        return None;
    }
    let mut paths: Vec<String> = pointers
        .iter()
        .take(SHOWN)
        .map(|p| path_preview(p.raw_path.as_os_str().as_bytes(), 72))
        .collect();
    let rest = pointers.len().saturating_sub(SHOWN);
    if rest > 0 {
        paths.push(format!("{rest} more"));
    }
    Some(format!(
        "worktree for {commit} at {} contains {} tracked file{} with Git LFS pointer text: {}",
        path_preview(
            crate::output::path(checkout).to_string().as_bytes(),
            CHECKOUT_LIMIT,
        ),
        pointers.len(),
        if pointers.len() == 1 { "" } else { "s" },
        paths.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::{Pointer, candidate, inspect, parse};
    use std::path::Path;

    fn git(console: &crate::output::ConsoleSession, dir: &Path, args: &[&str]) {
        let out = crate::output::child::command_output(
            console,
            crate::process::spawn::ChildPolicy::plain_command("git")
                .args(["-c", "user.email=t@example.invalid", "-c", "user.name=t"])
                .args(args)
                .current_dir(dir),
        )
        .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A committed file whose content is a pointer is found whatever the
    /// attributes say; ordinary files, large files and symlinks are not.
    #[test]
    fn inspect_finds_pointer_content_in_tracked_files() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("worktree_lfs", "inspect");
        git(console, &root, &["init", "-q"]);
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid {OID}\nsize 9\n");
        std::fs::create_dir_all(root.join("data")).expect("mkdir");
        std::fs::write(root.join("data/feed.csv"), &pointer).expect("write");
        std::fs::write(root.join("plain.txt"), "hello\n").expect("write");
        std::fs::write(root.join("big.bin"), vec![b'x'; 4096]).expect("write");
        std::os::unix::fs::symlink("data/feed.csv", root.join("link")).expect("symlink");
        git(console, &root, &["add", "-A"]);
        git(console, &root, &["commit", "-q", "-m", "fixture"]);
        assert_eq!(
            inspect(console, &root).expect("inspect"),
            vec![Pointer {
                raw_path: "data/feed.csv".into(),
                path: "data/feed.csv".into(),
                oid: OID.into()
            }]
        );
        std::fs::remove_file(root.join("plain.txt")).expect("rm");
        let missing = inspect(console, &root).expect_err("missing tracked file");
        assert!(format!("{missing}").contains("full checkout"), "{missing}");
    }

    const OID: &str = "sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";

    #[test]
    fn a_pointer_parses_to_its_oid() {
        let text = format!("version https://git-lfs.github.com/spec/v1\noid {OID}\nsize 12345\n");
        assert_eq!(parse(text.as_bytes()).as_deref(), Some(OID));
        let legacy = format!("version https://hawser.github.com/spec/v1\noid {OID}\nsize 1\n");
        assert_eq!(parse(legacy.as_bytes()).as_deref(), Some(OID));
        let ext = format!(
            "version https://git-lfs.github.com/spec/v1\next-0-foo sha256:{}\noid {OID}\nsize 3\n",
            "0".repeat(64)
        );
        assert_eq!(parse(ext.as_bytes()).as_deref(), Some(OID));
    }

    #[test]
    fn other_content_is_not_a_pointer() {
        assert_eq!(parse(b"hello\n"), None);
        assert_eq!(parse(b"version https://git-lfs.github.com/spec/v1\n"), None);
        let no_size = format!("version https://git-lfs.github.com/spec/v1\noid {OID}\n");
        assert_eq!(parse(no_size.as_bytes()), None);
        let bad_oid = "version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 1\n";
        assert_eq!(parse(bad_oid.as_bytes()), None);
        let unknown = format!("version https://example.com/v9\noid {OID}\nsize 1\n");
        assert_eq!(parse(unknown.as_bytes()), None);
        let extra = format!("version https://git-lfs.github.com/spec/v1\noid {OID}\nsize 1\nx y\n");
        assert_eq!(parse(extra.as_bytes()), None);
    }

    #[test]
    fn ls_tree_records_keep_only_regular_blobs() {
        let blob = b"100644 blob 0123abcd     130\tdata/a b.csv";
        assert_eq!(
            candidate(blob).expect("record"),
            Some((&b"data/a b.csv"[..], 130))
        );
        assert_eq!(
            candidate(b"120000 blob 0123abcd      9\tlink").expect("record"),
            None
        );
        assert_eq!(
            candidate(b"160000 commit 0123abcd       -\tsub").expect("record"),
            None
        );
        assert!(candidate(b"garbage").is_err());
    }
}
