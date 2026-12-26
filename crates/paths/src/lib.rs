//! Operator-facing path display.
//!
//! A path inside the project tree prints relative to the directory brokkr was
//! invoked from: `.brokkr/ratatoskr/sync/foo/run-7` when the config sits in cwd,
//! `../.brokkr/...` in the layout where it sits one level up. Other paths
//! keep their spelling outside the absolute-path override.
//!
//! The decision is lexical over [`Path`] components, never over rendered text:
//! a formatted message can carry captured child output or opaque values that
//! merely look like paths, so only a caller that holds a `Path` it means as a
//! location may ask for it. Containment is by spelling, not by resolved target:
//! a symlink inside the project keeps its in-project spelling (which resolves
//! the same from cwd), and a remainder with a `..` keeps its absolute form
//! rather than being simplified across a possible symlink.
//!
//! Non-UTF-8 bytes, control characters and backslashes are escaped so the
//! diagnostic can distinguish filenames and keep them on one line. Data
//! records and argv have their own encodings.

use std::ffi::OsStr;
use std::fmt;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Where relative paths are anchored: the project root, and its spelling from
/// the invocation directory (empty when they coincide, `..` when the config
/// was found one level up).
struct Anchor {
    cwd: PathBuf,
    project_root: PathBuf,
    base: PathBuf,
    /// The invocation directory's own name when it is the root's child.
    cwd_name: Option<PathBuf>,
}

static ANCHOR: OnceLock<Anchor> = OnceLock::new();

/// Fix the anchor once at startup. `project_root` is the detected root (or cwd
/// when none was detected). A root that is neither cwd nor its parent - which
/// project detection never produces - leaves every path absolute.
pub fn set_path_anchor(cwd: &Path, project_root: &Path) {
    if let Some(anchor) = anchor_for(cwd, project_root) {
        ANCHOR.set(anchor).ok();
    }
}

fn anchor_for(cwd: &Path, project_root: &Path) -> Option<Anchor> {
    let (base, cwd_name) = if cwd == project_root {
        (PathBuf::new(), None)
    } else if cwd.parent() == Some(project_root) {
        (PathBuf::from(".."), cwd.file_name().map(PathBuf::from))
    } else {
        return None;
    };
    Some(Anchor {
        cwd: cwd.to_owned(),
        project_root: project_root.to_owned(),
        base,
        cwd_name,
    })
}

/// `path` for an operator line: relative to the invocation directory when it
/// lies inside the project, absolute otherwise.
pub fn path(path: &Path) -> PathDisplay<'_> {
    PathDisplay { path, bare: false }
}

/// An executable as it was asked for. A name with no `/` is looked up on
/// `PATH`, so it stays bare even in stored text; anything else is a [`path`].
pub fn program(program: &OsStr) -> PathDisplay<'_> {
    PathDisplay {
        path: Path::new(program),
        bare: !program.as_bytes().contains(&b'/'),
    }
}

pub struct PathDisplay<'a> {
    path: &'a Path,
    /// Escape only: the text names no location to anchor.
    bare: bool,
}

thread_local! {
    static ABSOLUTE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with every [`path`] it renders printed absolute. For text that
/// becomes a stored value (a run's failure reason, a capture's unreadable
/// reason): `DevError` messages use [`path`] for the operator, but a stored
/// reason must not depend on the directory brokkr happened to be invoked from.
pub fn with_absolute_paths<T>(f: impl FnOnce() -> T) -> T {
    struct RestoreAbsolute(bool);
    impl Drop for RestoreAbsolute {
        fn drop(&mut self) {
            ABSOLUTE.set(self.0);
        }
    }
    let _restore = RestoreAbsolute(ABSOLUTE.replace(true));
    f()
}

impl fmt::Display for PathDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.bare {
            return write_path(f, self.path);
        }
        let anchor = ANCHOR.get();
        if ABSOLUTE.get() {
            if self.path.is_relative() {
                if let Some(anchor) = anchor {
                    return write_path(f, &anchor.cwd.join(self.path));
                }
                if let Ok(cwd) = std::env::current_dir() {
                    return write_path(f, &cwd.join(self.path));
                }
            }
        } else if let Some(rel) = anchor.and_then(|anchor| relative(anchor, self.path)) {
            return write_path(f, &rel);
        }
        write_path(f, self.path)
    }
}

fn write_path(f: &mut impl fmt::Write, path: &Path) -> fmt::Result {
    for chunk in path.as_os_str().as_bytes().utf8_chunks() {
        for ch in chunk.valid().chars() {
            if ch == '\\' || ch.is_control() {
                write!(f, "{}", ch.escape_default())?;
            } else {
                f.write_char(ch)?;
            }
        }
        for byte in chunk.invalid() {
            write!(f, "\\x{byte:02x}")?;
        }
    }
    Ok(())
}

fn relative(anchor: &Anchor, path: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(&anchor.project_root).ok()?;
    if !rest.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    // In the one-level-up layout `base` is `..` and cwd is the root's child
    // named by the remainder's first component: a path under cwd drops that
    // round trip (`target/x`, not `../sub/target/x`).
    let joined = match anchor.cwd_name.as_deref() {
        Some(name) if rest.starts_with(name) => rest.strip_prefix(name).ok()?.to_path_buf(),
        // `join("")` would append a trailing separator (`../`).
        _ if rest.as_os_str().is_empty() => anchor.base.clone(),
        _ => anchor.base.join(rest),
    };
    if joined.as_os_str().is_empty() {
        return Some(PathBuf::from("."));
    }
    // A leading `-` or `~` would read as an option or a home directory when
    // pasted into a shell; `./` keeps it a plain path.
    let lead = joined.as_os_str().as_encoded_bytes().first().copied();
    if matches!(lead, Some(b'-' | b'~')) {
        return Some(Path::new(".").join(joined));
    }
    Some(joined)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn show(cwd: &str, root: &str, path: &str) -> String {
        let anchor = anchor_for(Path::new(cwd), Path::new(root)).unwrap();
        relative(&anchor, Path::new(path))
            .map_or_else(|| path.to_owned(), |p| p.display().to_string())
    }

    #[test]
    fn project_paths_are_relative_to_the_invocation_directory() {
        assert_eq!(show("/p", "/p", "/p/state/run-1"), "state/run-1");
        assert_eq!(show("/p/sub", "/p", "/p/state/run-1"), "../state/run-1");
        assert_eq!(show("/p/sub", "/p", "/p/sub/target/x"), "target/x");
        assert_eq!(show("/p/sub", "/p", "/p/subway/x"), "../subway/x");
        assert_eq!(show("/p", "/p", "/p"), ".");
        assert_eq!(show("/p/sub", "/p", "/p"), "..");
        assert_eq!(show("/p/sub", "/p", "/p/sub"), ".");
    }

    #[test]
    fn everything_else_stays_absolute() {
        // A sibling sharing the root's text as a prefix is not inside it.
        assert_eq!(show("/p", "/p", "/p2/file"), "/p2/file");
        assert_eq!(show("/p", "/p", "/elsewhere/file"), "/elsewhere/file");
        // `..` in the remainder could cross a symlink: keep the spelling.
        assert_eq!(show("/p", "/p", "/p/link/../file"), "/p/link/../file");
        // A relative input is not anchored at the project.
        assert_eq!(show("/p", "/p", "file"), "file");
    }

    #[test]
    fn shell_sensitive_leads_get_a_dot_slash() {
        assert_eq!(show("/p", "/p", "/p/-report"), "./-report");
        assert_eq!(show("/p", "/p", "/p/~u/file"), "./~u/file");
        assert_eq!(show("/p/sub", "/p", "/p/-report"), "../-report");
    }

    #[test]
    fn stored_text_renders_relative_inputs_absolute() {
        let relative = Path::new("state/run-1");
        let absolute = std::env::current_dir().unwrap().join(relative);
        let shown = with_absolute_paths(|| path(relative).to_string());
        assert_eq!(shown, with_absolute_paths(|| path(&absolute).to_string()));
        assert_eq!(path(relative).to_string(), "state/run-1");
    }

    #[test]
    fn a_program_found_on_path_is_never_given_a_directory() {
        let shown = |name: &str| with_absolute_paths(|| program(OsStr::new(name)).to_string());
        assert_eq!(shown("cargo"), "cargo");
        assert_eq!(shown("car\ngo"), r"car\ngo");
        assert!(Path::new(&shown("./tool")).is_absolute());
    }

    #[test]
    fn absolute_path_scope_restores_after_unwinding() {
        with_absolute_paths(|| {
            let panic = std::panic::catch_unwind(|| with_absolute_paths(|| panic!("test unwind")));
            assert!(panic.is_err());
            assert!(ABSOLUTE.get());
        });
        assert!(!ABSOLUTE.get());
    }

    #[test]
    fn operator_paths_preserve_non_utf8_bytes_and_escape_controls() {
        let native = Path::new(OsStr::from_bytes(b"raw-\xff\n"));
        assert_eq!(path(native).to_string(), r"raw-\xff\n");
        assert_eq!(path(Path::new(r"raw-\xff\n")).to_string(), r"raw-\\xff\\n");
    }

    #[test]
    fn an_unrelated_root_anchors_nothing() {
        assert!(anchor_for(Path::new("/a/b/c"), Path::new("/a")).is_none());
    }
}
