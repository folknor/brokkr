#![allow(
    clippy::unwrap_used,
    clippy::unwrap_in_result,
    clippy::panic,
    clippy::print_stderr
)]

use super::*;
use std::os::fd::FromRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

fn target(path: &std::path::Path, mode: CacheMode) -> Target {
    Target {
        paths: vec![path.display().to_string()],
        mode,
        file: File::open(path).unwrap(),
    }
}

#[test]
fn warm_reads_a_file_whole_and_cold_advises_it_out() {
    let dir = crate::test_scratch::SCRATCH.dir("bench-cache", "modes");
    let file = dir.join("input");
    std::fs::write(&file, vec![7u8; 3 * 4096 + 17]).unwrap();
    let never = || false;
    let (files, from, to) = prepare(&[target(&file, CacheMode::Warm)], &never).unwrap();
    assert!(from <= to);
    assert_eq!(files[0].bytes, 3 * 4096 + 17);
    assert_eq!(files[0].resident, files[0].bytes);
    match prepare(&[target(&file, CacheMode::Cold)], &never) {
        Ok((files, _, _)) => assert_eq!(files[0].resident, 0),
        // A filesystem that keeps file pages in memory cannot be made cold;
        // the refusal says what stayed.
        Err(Failure::Failed(why)) => assert!(why.contains("stayed resident"), "{why}"),
        Err(Failure::Interrupted) => panic!("interrupted"),
    }
}

#[test]
fn an_empty_file_is_both_cold_and_warm() {
    let dir = crate::test_scratch::SCRATCH.dir("bench-cache", "empty");
    let file = dir.join("empty");
    std::fs::write(&file, b"").unwrap();
    let never = || false;
    for mode in [CacheMode::Cold, CacheMode::Warm] {
        let (files, _, _) = prepare(&[target(&file, mode)], &never).unwrap();
        assert_eq!((files[0].bytes, files[0].resident), (0, 0));
        prerequisites(&File::open(&file).unwrap(), mode).unwrap();
    }
}

#[test]
fn a_stop_ends_a_preparation() {
    let dir = crate::test_scratch::SCRATCH.dir("bench-cache", "stop");
    let file = dir.join("input");
    std::fs::write(&file, vec![1u8; 4096]).unwrap();
    let stopped = || true;
    assert_eq!(
        prepare(&[target(&file, CacheMode::Warm)], &stopped).err(),
        Some(Failure::Interrupted)
    );
}

/// `path`, of `bytes` bytes, passes the prerequisites, is prepared warm
/// whole, and is prepared cold or refused for the pages that stayed.
fn accepted(path: &Path, bytes: u64) {
    let never = || false;
    for mode in [CacheMode::Cold, CacheMode::Warm] {
        prerequisites(&File::open(path).unwrap(), mode).unwrap();
    }
    let (files, _, _) = prepare(&[target(path, CacheMode::Warm)], &never).unwrap();
    assert_eq!((files[0].bytes, files[0].resident), (bytes, bytes));
    match prepare(&[target(path, CacheMode::Cold)], &never) {
        Ok((files, _, _)) => assert_eq!(files[0].resident, 0),
        Err(Failure::Failed(why)) => assert!(why.contains("stayed resident"), "{why}"),
        Err(Failure::Interrupted) => panic!("interrupted"),
    }
}

/// `path` is refused in both modes because its residency is withheld, by
/// the prerequisites and by a preparation, which goes no further.
fn withheld(path: &Path) {
    const WHY: &str =
        "cannot establish that its page-cache residency is observable: the probe page";
    let never = || false;
    let next = std::env::current_exe().unwrap();
    for mode in [CacheMode::Cold, CacheMode::Warm] {
        let refused = prerequisites(&File::open(path).unwrap(), mode).unwrap_err();
        assert!(refused.contains(WHY), "{refused}");
        match prepare(&[target(path, mode), target(&next, mode)], &never) {
            Err(Failure::Failed(why)) => {
                assert!(why.contains(WHY), "{why}");
                let skipped = format!("{}: not attempted", next.display());
                assert!(why.contains(&skipped), "{why}");
            }
            other => panic!("{other:?}"),
        }
    }
}

/// The errno of asking whether this process may write through `file`, as an
/// open for writing would be judged; `None` when it may.
fn write_refusal(file: &File) -> Option<i32> {
    // SAFETY: a valid descriptor and a NUL-terminated empty path, which
    // AT_EMPTY_PATH makes name the descriptor itself.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_faccessat2,
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::W_OK,
            libc::AT_EMPTY_PATH | libc::AT_EACCESS,
        )
    };
    if rc == 0 {
        None
    } else {
        std::io::Error::last_os_error().raw_os_error()
    }
}

fn euid() -> u32 {
    // SAFETY: geteuid cannot fail.
    unsafe { libc::geteuid() }
}

#[test]
fn an_owned_file_without_write_permission_is_accepted() {
    let dir = crate::test_scratch::SCRATCH.dir("bench-cache", "owned-0444");
    let file = dir.join("input");
    std::fs::write(&file, vec![1u8; 4096 + 5]).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
    accepted(&file, 4096 + 5);
}

/// The mount alone refuses the write here: the file's mode allows it.
#[test]
fn an_owned_file_on_a_read_only_mount_is_accepted() {
    const NAME: &str = "an_owned_file_on_a_read_only_mount_is_accepted";
    let Some(dir) = namespaced(NAME, &["--map-root-user", "--mount"], || {
        let dir = crate::test_scratch::SCRATCH.dir("bench-cache", "owned-read-only-mount");
        let file = dir.join("input");
        std::fs::write(&file, vec![1u8; 4096 + 5]).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o664)).unwrap();
        dir
    }) else {
        return;
    };
    if !bind_read_only(NAME, &dir) {
        return;
    }
    // Opened after the bind, so through the read-only mount.
    let file = dir.join("input");
    assert_eq!(
        write_refusal(&File::open(&file).unwrap()),
        Some(libc::EROFS)
    );
    accepted(&file, 4096 + 5);
}

/// A nonempty file every process may read and only its owner may write.
const FOREIGN: &str = "/etc/passwd";

#[test]
fn an_unowned_file_whose_residency_is_withheld_is_refused() {
    const NAME: &str = "an_unowned_file_whose_residency_is_withheld_is_refused";
    let foreign = Path::new(FOREIGN);
    if !is_foreign(NAME, foreign) {
        return;
    }
    withheld(foreign);
}

/// In a user namespace without a map, this process and a file it does not
/// own both show the overflow UID: comparing them would accept the file.
#[test]
fn an_unowned_file_whose_uid_compares_equal_is_refused() {
    const NAME: &str = "an_unowned_file_whose_uid_compares_equal_is_refused";
    let foreign = Path::new(FOREIGN);
    if !is_foreign(NAME, foreign) {
        return;
    }
    if namespaced(NAME, &[], || PathBuf::from(FOREIGN)).is_none() {
        return;
    }
    assert_eq!(foreign.metadata().unwrap().uid(), euid());
    withheld(foreign);
}

/// Whether `path` suits as a file the kernel withholds from this process,
/// judged without `mincore` so that a broken scan fails a test and does not
/// skip it: its mode or ACL refuses the write (`EACCES`, where a read-only
/// mount is `EROFS`), and so is opening it `O_NOATIME`, which the owner and
/// a process capable over the file may. On an ordinary filesystem those are
/// the kernel's conditions; a stacked one or FUSE can judge otherwise.
fn is_foreign(test: &str, path: &Path) -> bool {
    let write = File::open(path).ok().and_then(|file| write_refusal(&file));
    let owner = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOATIME)
        .open(path);
    let foreign =
        write == Some(libc::EACCES) && owner.is_err_and(|e| e.raw_os_error() == Some(libc::EPERM));
    if !foreign {
        skip(
            test,
            &format!(
                "it needs {}, readable, and a caller with no claim to it",
                path.display()
            ),
        );
    }
    foreign
}

/// A directory opens but maps nowhere, so the probe itself fails. The size
/// is any nonzero one, which is what asks for a probe.
#[test]
fn a_file_that_cannot_be_mapped_is_refused_with_the_error() {
    let dir = crate::test_scratch::SCRATCH.dir("bench-cache", "unmappable");
    let refused = observable(&File::open(&dir).unwrap(), 1).unwrap_err();
    let Failure::Failed(why) = refused else {
        panic!("interrupted");
    };
    assert!(
        why.contains("cannot establish") && why.contains("cannot map it"),
        "{why}"
    );
}

/// The filesystem gate alone, given a size the empty file does not have:
/// it refuses before anything is mapped, so this needs no huge page.
#[test]
fn a_file_on_hugetlbfs_is_refused() {
    // SAFETY: a NUL-terminated name.
    let fd = unsafe {
        libc::memfd_create(
            c"brokkr-hugetlb".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_HUGETLB,
        )
    };
    if fd < 0 {
        skip(
            "a_file_on_hugetlbfs_is_refused",
            &format!("no hugetlbfs file: {}", std::io::Error::last_os_error()),
        );
        return;
    }
    // SAFETY: a new descriptor nothing else owns.
    let file = unsafe { File::from_raw_fd(fd) };
    let Err(Failure::Failed(why)) = observable(&file, 1) else {
        panic!("accepted");
    };
    assert!(why.contains("hugetlbfs"), "{why}");
}

/// Set in a namespaced child to the path its parent made for it.
const INNER: &str = "BROKKR_TEST_CACHE_USERNS";

/// Set on a host that grants user namespaces and mounts in them, a refused
/// one fails.
const STRICT: &str = "BROKKR_TEST_REQUIRE_USERNS";

fn skip(test: &str, why: &str) {
    eprintln!("{test}: skipped, {why}");
}

/// Run `test` again, alone, in its own test process inside a user namespace
/// made with `flags`. `Some(path)`, what `setup` made outside, in that
/// process, which runs the body; `None` outside, once it has passed there or
/// the host refused the namespace.
fn namespaced(test: &str, flags: &[&str], setup: impl FnOnce() -> PathBuf) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(INNER) {
        // The marker alone authorizes nothing: an inherited one would mount
        // in the caller's own namespace.
        let map = std::fs::read_to_string("/proc/self/uid_map").unwrap();
        let fields: Vec<&str> = map.split_whitespace().collect();
        let made = if flags.is_empty() {
            fields.is_empty()
        } else {
            fields.len() == 3 && fields[0] == "0" && fields[2] == "1"
        };
        assert!(
            made,
            "{INNER} is set outside the namespace (uid_map {map:?})"
        );
        return Some(PathBuf::from(path));
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let out = match std::process::Command::new("unshare")
        .arg("--user")
        .args(flags)
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}")])
        .args(["--nocapture", "--test-threads", "1"])
        .env(INNER, setup())
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            refused_namespace(test, "no unshare on PATH");
            return None;
        }
        Err(e) => panic!("{test}: cannot run unshare: {e}"),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Only the kernel refusing the namespace or its ID map is the host's
    // answer; any other launcher error fails.
    let refused = [
        "unshare failed",
        "/proc/self/uid_map",
        "/proc/self/gid_map",
        "/proc/self/setgroups",
        "root filesystem propagation",
    ];
    if !out.status.success()
        && stderr.starts_with("unshare: ")
        && refused.iter().any(|r| stderr.contains(r))
    {
        refused_namespace(test, &format!("the host refused the namespace: {stderr}"));
        return None;
    }
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{test} in a user namespace: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    // A body the host kept from running says so on its stderr, which only
    // this process can pass on.
    for line in stderr.lines().filter(|l| l.contains("skipped")) {
        eprintln!("{line}");
    }
    None
}

fn refused_namespace(test: &str, why: &str) {
    assert!(
        std::env::var_os(STRICT).is_none(),
        "{test}: {why}, and {STRICT} is set"
    );
    skip(test, why);
}

/// Bind `dir` onto itself and make that mount read-only. `mount_setattr`
/// leaves the flags a user namespace may not clear as they are. `false`
/// where the host refuses either call.
fn bind_read_only(test: &str, dir: &Path) -> bool {
    #[repr(C)]
    struct MountAttr {
        set: u64,
        clear: u64,
        propagation: u64,
        userns_fd: u64,
    }
    const MOUNT_ATTR_RDONLY: u64 = 1;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
    // SAFETY: NUL-terminated strings that outlive the call.
    let rc = unsafe {
        libc::mount(
            path.as_ptr(),
            path.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    };
    if !granted(test, "a bind mount", rc.into()) {
        return false;
    }
    let attr = MountAttr {
        set: MOUNT_ATTR_RDONLY,
        clear: 0,
        propagation: 0,
        userns_fd: 0,
    };
    // SAFETY: a NUL-terminated path and a live struct of the size passed.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            path.as_ptr(),
            0,
            &raw const attr,
            size_of::<MountAttr>(),
        )
    };
    granted(test, "a read-only mount", rc)
}

/// Whether the call that just returned `rc` succeeded; `false` where the
/// host does not allow it or its kernel lacks it. Any other error fails.
fn granted(test: &str, what: &str, rc: libc::c_long) -> bool {
    if rc == 0 {
        return true;
    }
    let error = std::io::Error::last_os_error();
    assert!(
        matches!(
            error.raw_os_error(),
            Some(libc::EPERM | libc::EACCES | libc::ENOSYS)
        ),
        "{test}: {what}: {error}"
    );
    refused_namespace(test, &format!("the host refused {what}: {error}"));
    false
}
