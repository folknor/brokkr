//! External programs: what a `binary_with({program = NAME})` call runs
//! instead of the built snapshot.
//!
//! A name without a `/` is looked up on the child's own `PATH` (the call's
//! `env` override, else brokkr's), each entry relative to the child's working
//! directory when it is not absolute, an empty entry meaning that directory,
//! as a shell's lookup goes; a name with a `/` is a path, relative to the
//! working directory. The first regular file this process may execute wins,
//! and the child is launched by that absolute path through
//! `crate::process::spawn::spawn_exact`, which calls `execve` itself, so there
//! is no second PATH lookup or shell fallback for a file in no executable
//! format.
//!
//! Its identity is observed once resolved: the file's xxh3-128 digest as read
//! then, or why it could not be read. The open requests nonblocking I/O
//! and the digest reads only regular files. A file replaced between the
//! digest and the exec goes undetected.

use std::ffi::OsStr;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::preflight::digest::{FILE_HASH_BUFFER_BYTES, hash_stream};
use crate::process::spawn::{AbsoluteExecutable, FullEnv, resolve_executable};
use brokkr_bench_store::ExecutableIdentity;

/// Why an external program could not be started: what was being done, and
/// what went wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartError {
    pub(crate) operation: &'static str,
    pub(crate) reason: String,
    pub(crate) errno: Option<i32>,
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.operation, self.reason)
    }
}

/// A resolved program and the inherited environment used to look it up.
pub(crate) struct ResolvedProgram {
    pub(crate) path: AbsoluteExecutable,
    pub(crate) inherited: FullEnv,
}

impl ResolvedProgram {
    pub(crate) fn resolve(
        name: &str,
        cwd: &Path,
        overrides: &[(String, String)],
    ) -> Result<Self, StartError> {
        let inherited = FullEnv::inherited();
        let found = if let Some((_, value)) = overrides.iter().find(|(key, _)| key == "PATH") {
            // The Lua table supplies at most one entry for each name.
            resolve(name, cwd, Some(OsStr::new(value)))
        } else {
            // A byte-valued PATH stays in the child environment. Treat it
            // as absent for bench lookup so existing preflight fallbacks
            // still run and choose the same program.
            let path = crate::startup::lookup_path();
            resolve(name, cwd, path.filter(|p| p.to_str().is_some()))
        }?;
        let path = AbsoluteExecutable::new(found).ok_or_else(|| StartError {
            operation: "resolve",
            errno: None,
            reason: format!("the path to {name} is not absolute"),
        })?;
        Ok(Self { path, inherited })
    }
}

/// Drop `.` so one file reached as `./tool` or `bin/./tool` is recorded
/// as one path. Keep `..` because a preceding link changes its meaning.
fn resolve(name: &str, cwd: &Path, path: Option<&OsStr>) -> Result<PathBuf, StartError> {
    let found = resolve_executable(name, cwd, path).map_err(|error| StartError {
        operation: "resolve",
        errno: error.errno,
        reason: error.reason,
    })?;
    Ok(found
        .components()
        .filter(|c| *c != std::path::Component::CurDir)
        .collect())
}

/// The file at `path` as observed now: its digest, or why it could not be
/// read. Never blocks on a FIFO and never reads past a non-regular file.
/// This observes the named file, including when it is a script. We keep
/// path-based exec because an fd exec would refuse shebang scripts with
/// close-on-exec, or pass /dev/fd/N and retain the fd in the interpreter.
/// It would also leave the interpreter and in-place file changes unverified.
pub(crate) fn observe(path: &Path) -> ExecutableIdentity {
    match digest(path) {
        Ok(digest) => ExecutableIdentity::Digest { digest },
        Err(reason) => ExecutableIdentity::Unread { reason },
    }
}

fn digest(path: &Path) -> Result<String, String> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("cannot open it: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect it: {e}"))?;
    if !meta.is_file() {
        return Err("it is not a regular file".to_owned());
    }
    let hasher = hash_stream(FILE_HASH_BUFFER_BYTES, |buf| {
        file.read(buf).map_err(|e| format!("cannot read it: {e}"))
    })?;
    Ok(format!("{:032x}", hasher.digest128()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn script(path: &Path, mode: u32) {
        std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_name_is_looked_up_on_the_childs_path_and_a_path_is_taken_as_given() {
        let root = crate::test_scratch::SCRATCH.dir("bench_external", "resolve");
        let first = root.join("first");
        let second = root.join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        script(&first.join("tool"), 0o644);
        script(&second.join("tool"), 0o755);
        std::fs::create_dir_all(first.join("dir")).unwrap();

        let path = format!("{}:second", first.display());
        assert_eq!(
            resolve("tool", &root, Some(OsStr::new(&path))).unwrap(),
            root.join("second").join("tool"),
            "a file that is not executable is passed over, a relative entry is the cwd's"
        );
        let missing = resolve("absent", &root, Some(OsStr::new(&path))).unwrap_err();
        assert_eq!(missing.operation, "resolve");
        assert_eq!(missing.errno, None);
        for (name, errno) in [
            ("./absent", libc::ENOENT),
            ("first/tool/child", libc::ENOTDIR),
            ("first/tool", libc::EACCES),
        ] {
            let error = resolve(name, &root, None).unwrap_err();
            assert_eq!(error.errno, Some(errno), "{name}");
        }
        assert!(missing.reason.contains("not on PATH"), "{missing}");
        let only = resolve("tool", &root, Some(first.as_os_str())).unwrap_err();
        assert!(
            only.reason.contains("not executable"),
            "a refusal names what was found: {only}"
        );
        assert!(resolve("tool", &root, None).is_err());
        assert_eq!(
            resolve("second/tool", &root, None).unwrap(),
            root.join("second/tool")
        );
        assert_eq!(
            resolve("./second/./tool", &root, None).unwrap(),
            root.join("second/tool"),
            "one file, one recorded path"
        );
        assert!(
            resolve("first/dir", &root, None)
                .unwrap_err()
                .reason
                .contains("not a regular file")
        );
    }

    #[test]
    fn an_observation_digests_a_regular_file_and_never_reads_a_fifo() {
        let root = crate::test_scratch::SCRATCH.dir("bench_external", "observe");
        let file = root.join("tool");
        script(&file, 0o755);
        let ExecutableIdentity::Digest { digest } = observe(&file) else {
            panic!("a regular file is digested");
        };
        assert_eq!(digest.len(), 32);
        assert_eq!(observe(&file), ExecutableIdentity::Digest { digest });

        let fifo = root.join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid C string for the call's duration.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let ExecutableIdentity::Unread { reason } = observe(&fifo) else {
            panic!("a FIFO is never digested");
        };
        assert!(reason.contains("not a regular file"), "{reason}");
        assert!(matches!(
            observe(&root.join("gone")),
            ExecutableIdentity::Unread { .. }
        ));
    }
}
