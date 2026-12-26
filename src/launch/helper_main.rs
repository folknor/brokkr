//! `brokkr-launch`: the last hop between cargo, or brokkr, and a program.
//!
//! It must have no ELF interpreter and no shared-library dependency. A
//! dynamically linked helper would run inside the target's launch environment,
//! where an `LD_PRELOAD` from cargo `[env]` can interpose `execve` and launch
//! the program with a changed environment after every check here passed. So
//! this file is `no_std` and `no_main`: raw Linux syscalls, no libc, no
//! allocator. It is not a cargo target. `build.rs` compiles it on its own
//! with rustc, `-C panic=abort` and a static link with no start files, since
//! a `no_std` executable cannot link under the package's unwinding profiles.
//! brokkr embeds the result and writes it out on first use
//! (`crate::launch::helper`). The contract is `docs/commands/run.md` ("How a
//! program is launched").
//!
//! Three modes. The executable's own file name (`/proc/self/exe`) decides
//! first, never `argv[0]`: a copy under any other name is a peer launcher
//! whatever its arguments. So every mode needs `/proc/self/exe` readable.
//! Under its own name, the first argument chooses:
//!
//! - `brokkr-launch --plan PLAN EXE ARGS...`: cargo's runner for a launch cargo
//!   performs, with cargo's launch environment. After finding its mode and
//!   plan path, records arrival in `PLAN.receipt`. Then applies the plan's `set`
//!   entries over the inherited environment and, when the plan names a `cwd`,
//!   makes `EXE` absolute against the starting directory and changes to it.
//!   Execs the plan's runner with `EXE ARGS...` as its arguments, or `EXE`
//!   itself with `argv[0]` as cargo gave it. The receipt records entry into the
//!   exec phase. On failure the helper reports the phase over a local socket
//!   as well as in the receipt.
//! - `brokkr-launch --probe OUT EXE ARGS...`: cargo's runner for a probe.
//!   Opens and hashes the executable cargo selected. Writes its identity and
//!   digest, the working directory, the executable path and the raw envp
//!   entries to `OUT`, then exits 0 without running anything.
//!   The parent validates the entries before using them as a map.
//! - any other name (a copy placed as a `--with` peer's `BROKKR_WITH_EXE`):
//!   reads `SELF.brokkr-plan` beside its own path and execs the plan's `exe`,
//!   passing its own arguments through, with the plan's `set` environment
//!   (the peer's record) merged with its caller's changes: see
//!   [`helper::compose_merge`].
//!
//! Plan format: the magic in `protocol.rs`, then NUL-terminated `TAG VALUE`
//! pairs. Tags: `cwd DIR`, `env inherit|merge`, `set
//! KEY=VALUE` and `base KEY=VALUE` (each key at most once per tag), `keep
//! KEY` and `pin KEY` (each key at most once, in one of the two), `runner
//! ARG` (repeatable, in order) and `exe PATH`. brokkr writes it
//! (`crate::launch`).
//!
//! A runner program with no `/` is searched on the `PATH` of the environment
//! being launched, relative entries against the starting directory, as
//! cargo's own spawn of it would. Every failure exits 127 after one
//! `brokkr-launch:` line on stderr.

#![no_std]
#![no_main]

// The ABI this file implements, as `protocol::helper_supported` states it for
// `build.rs`'s gate. The gate keeps an unsupported target from reaching here;
// this keeps a gate that admits one from building a wrong helper.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_pointer_width = "64",
    target_endian = "little"
)))]
compile_error!("brokkr-launch implements only 64-bit little-endian Linux on x86_64 or aarch64");

// Store names are used by the parent and its cleaner.
#[allow(dead_code)]
mod protocol;

mod helper {
    use core::arch::{asm, naked_asm};

    use crate::protocol::{self, EXEC_BUDGET, PLAN_MAX};

    // -----------------------------------------------------------------------
    // Syscalls
    // -----------------------------------------------------------------------

    #[cfg(target_arch = "x86_64")]
    mod nr {
        pub const READ: usize = 0;
        pub const WRITE: usize = 1;
        pub const CLOSE: usize = 3;
        pub const FSTAT: usize = 5;
        pub const SOCKET: usize = 41;
        pub const CONNECT: usize = 42;
        pub const SENDTO: usize = 44;
        pub const EXECVE: usize = 59;
        pub const FTRUNCATE: usize = 77;
        pub const GETCWD: usize = 79;
        pub const CHDIR: usize = 80;
        pub const EXIT_GROUP: usize = 231;
        pub const OPENAT: usize = 257;
        pub const READLINKAT: usize = 267;
    }

    #[cfg(target_arch = "aarch64")]
    mod nr {
        pub const GETCWD: usize = 17;
        pub const FTRUNCATE: usize = 46;
        pub const CHDIR: usize = 49;
        pub const OPENAT: usize = 56;
        pub const CLOSE: usize = 57;
        pub const READ: usize = 63;
        pub const WRITE: usize = 64;
        pub const FSTAT: usize = 80;
        pub const READLINKAT: usize = 78;
        pub const EXIT_GROUP: usize = 94;
        pub const SOCKET: usize = 198;
        pub const CONNECT: usize = 203;
        pub const SENDTO: usize = 206;
        pub const EXECVE: usize = 221;
    }

    /// `AT_FDCWD` (-100) as the register value the kernel reads.
    const AT_FDCWD: usize = (-100_isize).cast_unsigned();
    const O_RDONLY: usize = 0;
    const O_WRONLY: usize = 1;
    const O_CREAT: usize = 0o100;
    const O_EXCL: usize = 0o200;
    const O_NONBLOCK: usize = 0o4000;
    const O_CLOEXEC: usize = 0o2_000_000;
    const EINTR: isize = -4;
    const ENOENT: isize = -2;
    const EACCES: isize = -13;
    const ENOTDIR: isize = -20;
    const ENODEV: isize = -19;
    const ETIMEDOUT: isize = -110;
    const ESTALE: isize = -116;

    #[cfg(target_arch = "x86_64")]
    unsafe fn syscall3(n: usize, a: usize, b: usize, c: usize) -> isize {
        let ret: isize;
        // SAFETY: the caller passes a valid syscall and arguments.
        unsafe {
            asm!("syscall", inlateout("rax") n.cast_signed() => ret, in("rdi") a, in("rsi") b,
                 in("rdx") c, lateout("rcx") _, lateout("r11") _, options(nostack));
        }
        ret
    }

    #[cfg(target_arch = "x86_64")]
    unsafe fn syscall4(n: usize, a: usize, b: usize, c: usize, d: usize) -> isize {
        let ret: isize;
        // SAFETY: the caller passes a valid syscall and arguments.
        unsafe {
            asm!("syscall", inlateout("rax") n.cast_signed() => ret, in("rdi") a, in("rsi") b,
                 in("rdx") c, in("r10") d, lateout("rcx") _, lateout("r11") _, options(nostack));
        }
        ret
    }

    /// A four-argument syscall whose fifth and sixth arguments are zero.
    #[cfg(target_arch = "x86_64")]
    unsafe fn syscall4z(n: usize, a: usize, b: usize, c: usize, d: usize) -> isize {
        let ret: isize;
        // SAFETY: the caller passes a valid syscall and arguments.
        unsafe {
            asm!("syscall", inlateout("rax") n.cast_signed() => ret, in("rdi") a, in("rsi") b,
                 in("rdx") c, in("r10") d, in("r8") 0usize, in("r9") 0usize,
                 lateout("rcx") _, lateout("r11") _, options(nostack));
        }
        ret
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn syscall4z(n: usize, a: usize, b: usize, c: usize, d: usize) -> isize {
        let ret: isize;
        // SAFETY: the caller passes a valid syscall and arguments.
        unsafe {
            asm!("svc 0", in("x8") n, inlateout("x0") a.cast_signed() => ret, in("x1") b,
                 in("x2") c, in("x3") d, in("x4") 0usize, in("x5") 0usize, options(nostack));
        }
        ret
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn syscall3(n: usize, a: usize, b: usize, c: usize) -> isize {
        let ret: isize;
        // SAFETY: the caller passes a valid syscall and arguments.
        unsafe {
            asm!("svc 0", in("x8") n, inlateout("x0") a.cast_signed() => ret, in("x1") b,
                 in("x2") c, options(nostack));
        }
        ret
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn syscall4(n: usize, a: usize, b: usize, c: usize, d: usize) -> isize {
        let ret: isize;
        // SAFETY: the caller passes a valid syscall and arguments.
        unsafe {
            asm!("svc 0", in("x8") n, inlateout("x0") a.cast_signed() => ret, in("x1") b,
                 in("x2") c, in("x3") d, options(nostack));
        }
        ret
    }

    fn exit(code: usize) -> ! {
        loop {
            // SAFETY: exit_group takes one integer and does not return.
            unsafe { syscall3(nr::EXIT_GROUP, code, 0, 0) };
        }
    }

    fn write_all(fd: usize, mut bytes: &[u8]) -> bool {
        while !bytes.is_empty() {
            // SAFETY: the pointer and length describe a live slice.
            let n = unsafe { syscall3(nr::WRITE, fd, bytes.as_ptr() as usize, bytes.len()) };
            if n == EINTR {
                continue;
            }
            match usize::try_from(n) {
                Ok(0) | Err(_) => return false,
                Ok(n) => bytes = bytes.get(n..).unwrap_or(&[]),
            }
        }
        true
    }

    /// A NUL-terminated string's bytes, without the NUL.
    ///
    /// # Safety
    /// `p` points at a NUL-terminated string that outlives the result.
    unsafe fn cstr<'a>(p: *const u8) -> &'a [u8] {
        let mut len = 0;
        // SAFETY: the caller promises termination within the allocation. The
        // read is volatile so the loop is not turned into a `strlen` call,
        // which nothing here provides.
        while unsafe { p.add(len).read_volatile() } != 0 {
            len += 1;
        }
        // SAFETY: `len` bytes from `p` were just read.
        unsafe { core::slice::from_raw_parts(p, len) }
    }

    fn decimal(mut n: usize, buf: &mut [u8; 20]) -> &[u8] {
        let mut i = buf.len();
        loop {
            i -= 1;
            buf[i] = b'0' + u8::try_from(n % 10).unwrap_or(0);
            n /= 10;
            if n == 0 || i == 0 {
                break;
            }
        }
        &buf[i..]
    }

    /// The receipt's descriptor once created, so a failure can be recorded.
    static mut RECEIPT: Option<usize> = None;
    static mut FAILURE_SOCKET: Option<[u8; protocol::FAILURE_SOCKET_LEN]> = None;
    static mut FAILURE_PHASE: u8 = protocol::SETUP_FAILURE;

    fn report_failure() {
        // SAFETY: the single-threaded plan mode initializes the socket name
        // before creating the receipt, and changes phase before any exec.
        let Some(name) = (unsafe { FAILURE_SOCKET }) else {
            return;
        };
        const AF_UNIX: u16 = 1;
        const SOCK_STREAM: usize = 1;
        const SOCK_NONBLOCK: usize = 0o4000;
        #[repr(C)]
        struct Address {
            family: u16,
            abstract_name: [u8; protocol::FAILURE_SOCKET_LEN + 1],
        }
        let mut addr = Address {
            family: AF_UNIX,
            abstract_name: [0; protocol::FAILURE_SOCKET_LEN + 1],
        };
        addr.abstract_name[1..].copy_from_slice(&name);
        // SAFETY: Linux socket takes a family, flags and protocol.
        let fd = unsafe {
            syscall3(
                nr::SOCKET,
                usize::from(AF_UNIX),
                SOCK_STREAM | SOCK_NONBLOCK | O_CLOEXEC,
                0,
            )
        };
        let Ok(fd) = usize::try_from(fd) else {
            return;
        };
        // The leading NUL selects the abstract namespace. No trailing NUL
        // or struct padding belongs to the name the kernel looks up.
        let len = core::mem::size_of::<u16>() + addr.abstract_name.len();
        // SAFETY: the address is initialized through len and fd is our socket.
        if unsafe { syscall3(nr::CONNECT, fd, (&raw const addr) as usize, len) } == 0 {
            // SAFETY: single-threaded, as above.
            let phase = [unsafe { FAILURE_PHASE }];
            // MSG_NOSIGNAL: a listener gone away must not kill the helper
            // with SIGPIPE before its stderr line. EAGAIN stays best effort,
            // so the report never blocks.
            const MSG_NOSIGNAL: usize = 0x4000;
            loop {
                // SAFETY: a connected socket; no destination address.
                let n =
                    unsafe { syscall4z(nr::SENDTO, fd, phase.as_ptr() as usize, 1, MSG_NOSIGNAL) };
                if n != EINTR {
                    break;
                }
            }
        }
        // SAFETY: fd is ours and never inherited by the target.
        unsafe { syscall3(nr::CLOSE, fd, 0, 0) };
    }

    /// The length of the printable character `bytes` starts with, or 0 when
    /// its first byte has to be escaped: a control character, a backslash or
    /// anything that is not well-formed UTF-8. Written out so the helper
    /// links nothing from core's text handling.
    fn printable(bytes: &[u8]) -> usize {
        let Some(&first) = bytes.first() else {
            return 0;
        };
        // The second byte's range excludes the C1 controls, overlong forms,
        // surrogates and values past the last code point.
        let (len, low, high) = match first {
            b'\\' => return 0,
            b' '..=b'~' => return 1,
            0xc2 => (2, 0xa0, 0xbf),
            0xc3..=0xdf => (2, 0x80, 0xbf),
            0xe0 => (3, 0xa0, 0xbf),
            0xed => (3, 0x80, 0x9f),
            0xe1..=0xef => (3, 0x80, 0xbf),
            0xf0 => (4, 0x90, 0xbf),
            0xf1..=0xf3 => (4, 0x80, 0xbf),
            0xf4 => (4, 0x80, 0x8f),
            _ => return 0,
        };
        let mut at = 1;
        while at < len {
            let (low, high) = if at == 1 { (low, high) } else { (0x80, 0xbf) };
            match bytes.get(at) {
                Some(&byte) if byte >= low && byte <= high => at += 1,
                _ => return 0,
            }
        }
        len
    }

    /// Write `detail` on one line. Printable text stays readable, as in
    /// brokkr's own path renderer, and the rest is escaped byte by byte. No
    /// allocator, so it goes out in fixed-size batches, however long it is.
    fn write_detail(mut detail: &[u8]) {
        const HEX: &[u8] = b"0123456789abcdef";
        let mut buf = [0u8; 256];
        let mut used = 0;
        while let Some(&byte) = detail.first() {
            // No character or escape takes more than four bytes.
            if used + 4 > buf.len() {
                if !write_all(2, &buf[..used]) {
                    return;
                }
                used = 0;
            }
            let plain = printable(detail);
            if plain > 0 {
                buf[used..used + plain].copy_from_slice(&detail[..plain]);
                used += plain;
                detail = &detail[plain..];
                continue;
            }
            detail = &detail[1..];
            let short = match byte {
                b'\n' => b'n',
                b'\r' => b'r',
                b'\t' => b't',
                b'\\' => b'\\',
                _ => 0,
            };
            buf[used] = b'\\';
            if short != 0 {
                buf[used + 1] = short;
                used += 2;
                continue;
            }
            buf[used + 1] = b'x';
            buf[used + 2] = HEX[usize::from(byte >> 4)];
            buf[used + 3] = HEX[usize::from(byte & 15)];
            used += 4;
        }
        write_all(2, &buf[..used]);
    }

    /// Record the failure where possible, explain it on stderr and exit 127.
    ///
    /// The receipt and the socket report come before any stderr write: a
    /// full stderr pipe could block the helper, or a closed one kill it with
    /// SIGPIPE, before the records the parent relies on were made. stderr
    /// writes stay best effort, since nothing is left to report their
    /// failure to.
    fn die(what: &[u8], detail: &[u8], errno: isize) -> ! {
        let mut repair: Option<&[u8]> = None;
        // SAFETY: single-threaded; read once on the way out.
        if let Some(fd) = unsafe { RECEIPT }
            && !write_all(fd, protocol::RECEIPT_FAILED)
        {
            // Invalidate the receipt if we cannot record a failure. If this
            // also fails, only the independent report can disprove a stale
            // exec marker. An exit code cannot do that: the target can exit
            // with any code the helper could use.
            // SAFETY: the receipt descriptor was opened for writing.
            let result = unsafe { syscall3(nr::FTRUNCATE, fd, 0, 0) };
            repair = Some(if result == 0 {
                b": cannot record the failure; receipt cleared\n"
            } else {
                b": cannot record the failure or clear the receipt\n"
            });
        }
        report_failure();
        if let Some(message) = repair {
            write_all(2, protocol::HELPER_NAME.as_bytes());
            write_all(2, message);
        }
        write_all(2, protocol::HELPER_NAME.as_bytes());
        write_all(2, b": ");
        write_all(2, what);
        if !detail.is_empty() {
            write_all(2, b": ");
            write_detail(detail);
        }
        if errno < 0 {
            let mut buf = [0; 20];
            write_all(2, b" (errno ");
            write_all(2, decimal(errno.unsigned_abs(), &mut buf));
            write_all(2, b")");
        }
        write_all(2, b"\n");
        exit(127)
    }

    // -----------------------------------------------------------------------
    // Fixed storage: no allocator, so every buffer is static and bounded by
    // what its input can hold, and untouched pages of bss cost nothing. The
    // total address space stays modest, since a process under an
    // address-space limit must still start the helper. About 66 MiB in all,
    // sized by the exec budget so no plan or envp the kernel accepts
    // overflows it; a process still starts under a 128 MiB address-space
    // limit. Shrinking it would refuse launches the kernel allows, and the
    // statics are this way, not an allocator, by the no-libc design above.
    // -----------------------------------------------------------------------

    const PATH_MAX: usize = 4096;
    /// Pointers in argv or envp, or entries of a live environment: each costs
    /// an 8-byte pointer and at least one string byte of the exec budget, so
    /// no exec this helper receives or makes can hold more.
    const VEC_MAX: usize = EXEC_BUDGET / 9 + 1;
    /// `set` and `base` entries together: each costs at least seven plan
    /// bytes (`set\0K=\0`).
    const ASSIGN_MAX: usize = PLAN_MAX / 7;
    /// `keep` and `pin` keys: brokkr writes a handful.
    const KEY_LIST_MAX: usize = 4096;

    /// One environment entry or key: `ptr` a NUL-terminated token in the
    /// plan or envp, `key` the length of its key, `idx` its position, which
    /// breaks ties so a sort keeps the first of equal keys first.
    #[derive(Clone, Copy)]
    struct Ent {
        ptr: *const u8,
        key: u32,
        idx: u32,
    }

    const NO_ENT: Ent = Ent {
        ptr: core::ptr::null(),
        key: 0,
        idx: 0,
    };

    impl Ent {
        fn key(&self) -> &'static [u8] {
            // SAFETY: `key` bytes from `ptr` lie inside its token.
            unsafe { core::slice::from_raw_parts(self.ptr, self.key as usize) }
        }

        fn whole(&self) -> &'static [u8] {
            // SAFETY: `ptr` is a NUL-terminated token that outlives the run.
            unsafe { cstr(self.ptr) }
        }

        fn new(ptr: *const u8, key: usize, idx: usize) -> Self {
            Self {
                ptr,
                key: u32::try_from(key)
                    .unwrap_or_else(|_| die(b"a variable name is too long", b"", 0)),
                idx: u32::try_from(idx).unwrap_or_else(|_| die(b"too many entries", b"", 0)),
            }
        }
    }

    struct Storage {
        plan: [u8; PLAN_MAX],
        exe: [u8; PATH_MAX * 2],
        candidate: [u8; PATH_MAX * 3],
        plan_path: [u8; PATH_MAX + 16],
        start_cwd: [u8; PATH_MAX],
        envp: [*const u8; VEC_MAX + 1],
        argv: [*const u8; VEC_MAX + 1],
        live: [Ent; VEC_MAX],
        /// `set` entries fill from the front, `base` entries from the back.
        assigns: [Ent; ASSIGN_MAX],
        keeps: [Ent; KEY_LIST_MAX],
        pins: [Ent; KEY_LIST_MAX],
        runner: [*const u8; VEC_MAX],
    }

    static mut STORAGE: Storage = Storage {
        plan: [0; PLAN_MAX],
        exe: [0; PATH_MAX * 2],
        candidate: [0; PATH_MAX * 3],
        plan_path: [0; PATH_MAX + 16],
        start_cwd: [0; PATH_MAX],
        envp: [core::ptr::null(); VEC_MAX + 1],
        argv: [core::ptr::null(); VEC_MAX + 1],
        live: [NO_ENT; VEC_MAX],
        assigns: [NO_ENT; ASSIGN_MAX],
        keeps: [NO_ENT; KEY_LIST_MAX],
        pins: [NO_ENT; KEY_LIST_MAX],
        runner: [core::ptr::null(); VEC_MAX],
    };

    /// One field of [`STORAGE`], borrowed alone, so borrows of two fields
    /// never alias. Each field has one user at a time: the process is
    /// single-threaded and no borrow of a field outlives the next one taken.
    macro_rules! field {
        ($name:ident) => {
            // SAFETY: see the macro's doc; the field pointer is valid for the
            // program's lifetime.
            unsafe { &mut *(&raw mut STORAGE.$name) }
        };
    }

    /// The plan's `set` entries, to sort while parsing.
    fn sets_mut(plan: &Plan) -> &'static mut [Ent] {
        &mut field!(assigns)[..plan.sets]
    }

    /// The plan's `base` entries, to sort while parsing.
    fn base_mut(plan: &Plan) -> &'static mut [Ent] {
        &mut field!(assigns)[ASSIGN_MAX - plan.base..]
    }

    /// The shared table, read only: once parsing has sorted it, both halves
    /// are read together, so no `&mut` to it may be live.
    // Clippy's `&STORAGE.assigns` is a reference to a `static mut`, which
    // the edition refuses; the raw pointer is the sanctioned route.
    #[allow(clippy::deref_addrof)]
    fn assigns() -> &'static [Ent; ASSIGN_MAX] {
        // SAFETY: after parsing nothing writes the table again.
        unsafe { &*(&raw const STORAGE.assigns) }
    }

    fn sets(plan: &Plan) -> &'static [Ent] {
        &assigns()[..plan.sets]
    }

    fn base(plan: &Plan) -> &'static [Ent] {
        &assigns()[ASSIGN_MAX - plan.base..]
    }

    /// Store one `set` (front) or `base` (back) entry of the shared table.
    fn push_assign(plan: &mut Plan, base: bool, ent: Ent) {
        if plan.sets + plan.base == ASSIGN_MAX {
            die(b"the plan has too many entries", b"", 0);
        }
        let table = field!(assigns);
        if base {
            plan.base += 1;
            table[ASSIGN_MAX - plan.base] = ent;
        } else {
            table[plan.sets] = ent;
            plan.sets += 1;
        }
    }

    // -----------------------------------------------------------------------
    // The plan
    // -----------------------------------------------------------------------

    #[derive(PartialEq, Eq, Clone, Copy)]
    enum EnvMode {
        Inherit,
        Merge,
    }

    /// The parsed plan. Values point into the plan buffer, whose tokens are
    /// NUL-terminated, so each is already a C string; the entry lists live in
    /// [`Storage`], each sorted by key once parsed.
    struct Plan {
        cwd: Option<*const u8>,
        exe: Option<*const u8>,
        env: EnvMode,
        sets: usize,
        base: usize,
        keeps: usize,
        pins: usize,
        runner: usize,
    }

    fn read_file(path: *const u8, buf: &mut [u8]) -> usize {
        // SAFETY: `path` is NUL-terminated.
        let fd = unsafe { syscall4(nr::OPENAT, AT_FDCWD, path as usize, O_RDONLY | O_CLOEXEC, 0) };
        let Ok(fd) = usize::try_from(fd) else {
            // SAFETY: as above.
            die(b"cannot open the plan", unsafe { cstr(path) }, fd);
        };
        let mut len = 0;
        let mut probe = [0u8; 1];
        loop {
            // A full buffer is refused only when the file has a further byte.
            let full = len == buf.len();
            let room = if full {
                &mut probe[..]
            } else {
                &mut buf[len..]
            };
            // SAFETY: `room` is a live, writable slice.
            let n = unsafe { syscall3(nr::READ, fd, room.as_mut_ptr() as usize, room.len()) };
            if n == EINTR {
                continue;
            }
            match usize::try_from(n) {
                Ok(0) => break,
                Ok(_) if full => die(b"the plan is too large", b"", 0),
                Ok(n) => len += n,
                Err(_) => die(b"cannot read the plan", b"", n),
            }
        }
        // SAFETY: `fd` is open.
        unsafe { syscall3(nr::CLOSE, fd, 0, 0) };
        len
    }

    /// Inherit mode also replaces a bare entry whose bytes match a set key.
    /// Other raw entries pass through without map validation.
    fn key_of(entry: &[u8]) -> &[u8] {
        match entry.iter().position(|&b| b == b'=') {
            Some(i) => &entry[..i],
            None => entry,
        }
    }

    fn push<T>(list: &mut [T], count: &mut usize, item: T) {
        if *count == list.len() {
            die(b"the plan has too many entries", b"", 0);
        }
        list[*count] = item;
        *count += 1;
    }

    /// A `KEY=VALUE` plan value as an entry; the key must not be empty.
    fn assignment(tag: &[u8], value: &'static [u8], idx: usize) -> Ent {
        match protocol::split_env_assignment(value) {
            Some((key, _)) => Ent::new(value.as_ptr(), key.len(), idx),
            _ => die(b"a plan assignment is not KEY=VALUE", tag, 0),
        }
    }

    fn before(a: &Ent, b: &Ent) -> bool {
        (a.key(), a.idx) < (b.key(), b.idx)
    }

    /// Heapsort by key, then position: no allocation, `O(n log n)`.
    fn sort(list: &mut [Ent]) {
        fn sift(list: &mut [Ent], mut root: usize, end: usize) {
            loop {
                let mut child = 2 * root + 1;
                if child >= end {
                    return;
                }
                if child + 1 < end && before(&list[child], &list[child + 1]) {
                    child += 1;
                }
                if !before(&list[root], &list[child]) {
                    return;
                }
                list.swap(root, child);
                root = child;
            }
        }
        let n = list.len();
        for root in (0..n / 2).rev() {
            sift(list, root, n);
        }
        for end in (1..n).rev() {
            list.swap(0, end);
            sift(list, 0, end);
        }
    }

    /// Sort a plan list and refuse a key it names twice.
    fn sort_unique(list: &mut [Ent], what: &[u8]) {
        sort(list);
        for pair in list.windows(2) {
            if pair[0].key() == pair[1].key() {
                die(what, pair[0].key(), 0);
            }
        }
    }

    /// The entry for `key` in a list sorted by key.
    fn find(list: &[Ent], key: &[u8]) -> Option<Ent> {
        list.binary_search_by(|e| e.key().cmp(key))
            .ok()
            .map(|i| list[i])
    }

    /// Parse strictly: the magic, then whole `TAG VALUE` pairs, every token
    /// NUL-terminated, no tag empty or unknown, each key once per list and
    /// never both kept and pinned. Every entry list comes back sorted by key.
    fn parse(buf: &'static [u8]) -> Plan {
        let mut plan = Plan {
            cwd: None,
            exe: None,
            env: EnvMode::Inherit,
            sets: 0,
            base: 0,
            keeps: 0,
            pins: 0,
            runner: 0,
        };
        let mut tokens = match protocol::tokens(buf, protocol::PLAN_MAGIC) {
            Ok(tokens) => tokens,
            Err(protocol::RecordError::Magic) => die(b"not a brokkr-launch plan", b"", 0),
            Err(protocol::RecordError::Truncated) => die(b"the plan is truncated", b"", 0),
        };
        let mut explicit_env = false;
        let mut idx = 0;
        while let Some(tag) = tokens.next() {
            let Some(value) = tokens.next() else {
                die(b"a plan entry has no value", tag, 0);
            };
            idx += 1;
            let ptr = value.as_ptr();
            match tag {
                protocol::CWD if plan.cwd.is_none() => plan.cwd = Some(ptr),
                protocol::EXE if plan.exe.is_none() => plan.exe = Some(ptr),
                protocol::ENV if !explicit_env => {
                    explicit_env = true;
                    plan.env = match value {
                        b"inherit" => EnvMode::Inherit,
                        protocol::MERGE => EnvMode::Merge,
                        _ => die(b"unknown env mode", value, 0),
                    };
                }
                protocol::CWD | protocol::EXE | protocol::ENV => {
                    die(b"a plan entry is repeated", tag, 0)
                }
                protocol::SET => push_assign(&mut plan, false, assignment(tag, value, idx)),
                protocol::BASE => push_assign(&mut plan, true, assignment(tag, value, idx)),
                protocol::KEEP | protocol::PIN if !protocol::valid_env_key(value) => {
                    die(b"a plan key is empty or contains `=`", tag, 0)
                }
                protocol::KEEP => {
                    push(
                        field!(keeps),
                        &mut plan.keeps,
                        Ent::new(ptr, value.len(), idx),
                    );
                }
                protocol::PIN => {
                    push(
                        field!(pins),
                        &mut plan.pins,
                        Ent::new(ptr, value.len(), idx),
                    );
                }
                protocol::RUNNER => push(field!(runner), &mut plan.runner, ptr),
                _ => die(b"unknown plan entry", tag, 0),
            }
        }
        sort_unique(sets_mut(&plan), b"the plan sets a variable twice");
        sort_unique(base_mut(&plan), b"the plan's base names a variable twice");
        sort_unique(
            &mut field!(keeps)[..plan.keeps],
            b"the plan keeps a variable twice",
        );
        sort_unique(
            &mut field!(pins)[..plan.pins],
            b"the plan pins a variable twice",
        );
        for keep in &field!(keeps)[..plan.keeps] {
            if find(&field!(pins)[..plan.pins], keep.key()).is_some() {
                die(b"the plan both keeps and pins a variable", keep.key(), 0);
            }
        }
        plan
    }

    fn write_field(fd: usize, tag: &[u8], value: &[u8]) -> bool {
        write_all(fd, tag) && write_all(fd, b"\0") && write_all(fd, value) && write_all(fd, b"\0")
    }

    // -----------------------------------------------------------------------
    // Modes
    // -----------------------------------------------------------------------

    fn getcwd(buf: &mut [u8]) -> &[u8] {
        // SAFETY: the buffer is live and writable for its length.
        let n = unsafe { syscall3(nr::GETCWD, buf.as_mut_ptr() as usize, buf.len(), 0) };
        if n < 0 {
            die(b"cannot read the working directory", b"", n);
        }
        // SAFETY: getcwd wrote a NUL-terminated path.
        unsafe { cstr(buf.as_ptr()) }
    }

    fn create(path: *const u8, what: &[u8]) -> usize {
        let flags = O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC;
        // SAFETY: `path` is NUL-terminated.
        let fd = unsafe { syscall4(nr::OPENAT, AT_FDCWD, path as usize, flags, 0o600) };
        match usize::try_from(fd) {
            Ok(fd) => fd,
            // SAFETY: as above.
            Err(_) => die(what, unsafe { cstr(path) }, fd),
        }
    }

    /// Linux's native fstat layout on the two helper architectures. The
    /// unused regions include access time, which a read may change.
    #[repr(C)]
    struct ProbeStat {
        device: u64,
        inode: u64,
        #[cfg(target_arch = "x86_64")]
        _nlink: u64,
        mode: u32,
        #[cfg(target_arch = "x86_64")]
        _to_size: [u8; 20],
        #[cfg(target_arch = "aarch64")]
        _to_size: [u8; 28],
        size: i64,
        _to_times: [u8; 32],
        modified_and_changed: [u64; 4],
        #[cfg(target_arch = "x86_64")]
        _tail: [u8; 24],
        #[cfg(target_arch = "aarch64")]
        _tail: [u8; 8],
    }

    const _: () = {
        #[cfg(target_arch = "x86_64")]
        assert!(core::mem::size_of::<ProbeStat>() == 144);
        #[cfg(target_arch = "aarch64")]
        assert!(core::mem::size_of::<ProbeStat>() == 128);
        assert!(core::mem::offset_of!(ProbeStat, size) == 48);
        assert!(core::mem::offset_of!(ProbeStat, modified_and_changed) == 88);
    };

    fn probe_stat(fd: usize, path: &[u8]) -> ProbeStat {
        let mut stat = core::mem::MaybeUninit::<ProbeStat>::zeroed();
        // SAFETY: native fstat writes to a buffer with its exact layout.
        let result = unsafe { syscall3(nr::FSTAT, fd, stat.as_mut_ptr() as usize, 0) };
        if result < 0 {
            die(b"cannot inspect the probe executable", path, result);
        }
        // SAFETY: fstat succeeded and all fields are integer types.
        unsafe { stat.assume_init() }
    }

    fn probe_identity(exe: *const u8) -> protocol::ProbeIdentity {
        // SAFETY: exe is a NUL-terminated argv string.
        let path = unsafe { cstr(exe) };
        let flags = O_RDONLY | O_CLOEXEC | O_NONBLOCK;
        // SAFETY: exe is a NUL-terminated path and flags require no mode.
        let result = unsafe { syscall4(nr::OPENAT, AT_FDCWD, exe as usize, flags, 0) };
        let Ok(fd) = usize::try_from(result) else {
            die(b"cannot open the probe executable", path, result);
        };
        let before = probe_stat(fd, path);
        if before.mode & 0o170000 != 0o100000 || before.size < 0 {
            die(b"the probe executable is not a regular file", path, 0);
        }
        let mut remaining = before.size.cast_unsigned();
        let mut hash = protocol::sha256::Sha256State::new();
        let mut buf = [0; 65536];
        while remaining > 0 {
            let count = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            // SAFETY: the buffer is writable for count bytes and fd is open.
            let read = unsafe { syscall3(nr::READ, fd, buf.as_mut_ptr() as usize, count) };
            if read == EINTR {
                continue;
            }
            match usize::try_from(read) {
                Ok(0) => die(b"the probe executable shrank while being read", path, 0),
                Ok(read) => {
                    hash.update(&buf[..read]);
                    remaining -= u64::try_from(read).unwrap_or(u64::MAX);
                }
                Err(_) => die(b"cannot read the probe executable", path, read),
            }
        }
        let after = probe_stat(fd, path);
        if before.size != after.size || before.modified_and_changed != after.modified_and_changed {
            die(b"the probe executable changed while being read", path, 0);
        }
        // SAFETY: fd is open and no code uses it again.
        unsafe { syscall3(nr::CLOSE, fd, 0, 0) };
        protocol::ProbeIdentity {
            device: before.device,
            inode: before.inode,
            digest: hash.finish(),
        }
    }

    /// `--probe OUT EXE ARGS...`: record what cargo handed over, run nothing.
    fn probe(out: *const u8, exe: *const u8, envp: *const *const u8) -> ! {
        let cwd = getcwd(field!(start_cwd));
        let identity = probe_identity(exe).encode();
        let fd = create(out, b"cannot create the probe record");
        let mut ok = write_all(fd, protocol::PROBE_MAGIC)
            && write_field(fd, protocol::CWD, cwd)
            // SAFETY: argv strings are NUL-terminated.
            && write_field(fd, protocol::EXE, unsafe { cstr(exe) })
            && write_field(fd, protocol::PROBE_IDENTITY, &identity);
        let mut i = 0;
        loop {
            // SAFETY: envp is a NULL-terminated array of C strings.
            let entry = unsafe { *envp.add(i) };
            if entry.is_null() || !ok {
                break;
            }
            // SAFETY: as above.
            ok = write_field(fd, protocol::ENV, unsafe { cstr(entry) });
            i += 1;
        }
        if !ok || !write_all(fd, protocol::PROBE_END) || !write_all(fd, b"\0") {
            die(b"cannot write the probe record", b"", 0);
        }
        // SAFETY: `fd` is open.
        let result = unsafe { syscall3(nr::CLOSE, fd, 0, 0) };
        if result < 0 {
            die(b"cannot close the probe record", b"", result);
        }
        exit(0)
    }

    /// `dir/name` (a relative `dir` taken against `base`), NUL-terminated, in
    /// `out`; `None` when it does not fit.
    fn join(out: &mut [u8], base: &[u8], dir: &[u8], name: &[u8]) -> Option<*const u8> {
        let mut len = 0;
        let mut put = |bytes: &[u8]| -> Option<()> {
            let end = len + bytes.len();
            out.get_mut(len..end)?.copy_from_slice(bytes);
            len = end;
            Some(())
        };
        if dir.first() != Some(&b'/') && !base.is_empty() {
            put(base)?;
            put(b"/")?;
        }
        put(dir)?;
        // Every nonempty entry gains a `/`, even one ending in `/`, as glibc
        // builds its candidates.
        if !dir.is_empty() {
            put(b"/")?;
        }
        put(name)?;
        put(&[0])?;
        Some(out.as_ptr())
    }

    /// The value of `KEY` in a NULL-terminated envp, if present.
    fn env_value(envp: *const *const u8, key: &[u8]) -> Option<&'static [u8]> {
        let mut i = 0;
        loop {
            // SAFETY: envp is a NULL-terminated array of C strings.
            let entry = unsafe { *envp.add(i) };
            if entry.is_null() {
                return None;
            }
            // SAFETY: as above.
            let bytes = unsafe { cstr(entry) };
            if let Some((name, value)) = protocol::split_env_assignment(bytes)
                && name == key
            {
                return Some(value);
            }
            i += 1;
        }
    }

    /// Append one entry to the exec's envp.
    fn emit(n: &mut usize, entry: *const u8) {
        if *n == VEC_MAX {
            die(b"too many environment entries", b"", 0);
        }
        field!(envp)[*n] = entry;
        *n += 1;
    }

    /// The environment of an `inherit` exec: every live entry, exactly as
    /// cargo gave it, whose key the plan does not set, then the plan's sets.
    fn compose_inherit(plan: &Plan, live: *const *const u8) {
        let sets = sets(plan);
        let mut n = 0;
        let mut i = 0;
        loop {
            // SAFETY: envp is a NULL-terminated array of C strings.
            let entry = unsafe { *live.add(i) };
            if entry.is_null() {
                break;
            }
            i += 1;
            // SAFETY: as above.
            if find(sets, key_of(unsafe { cstr(entry) })).is_none() {
                emit(&mut n, entry);
            }
        }
        for set in sets {
            emit(&mut n, set.ptr);
        }
        field!(envp)[n] = core::ptr::null();
    }

    /// Model the caller's variable lookups for the peer merge. Skip malformed
    /// tokens and keep the first assignment for each key, sorted by key.
    fn live_map(live: *const *const u8) -> usize {
        let table = field!(live);
        let mut n = 0;
        let mut i = 0;
        loop {
            // SAFETY: envp is a NULL-terminated array of C strings.
            let entry = unsafe { *live.add(i) };
            if entry.is_null() {
                break;
            }
            // SAFETY: as above.
            let bytes = unsafe { cstr(entry) };
            if let Some((key, _)) = protocol::split_env_assignment(bytes) {
                if n == table.len() {
                    die(b"too many environment entries", b"", 0);
                }
                table[n] = Ent::new(entry, key.len(), i);
                n += 1;
            }
            i += 1;
        }
        sort(&mut table[..n]);
        // Keep the first of each run of equal keys: ties sort by position.
        let mut kept = 0;
        for j in 0..n {
            if kept == 0 || table[kept - 1].key() != table[j].key() {
                table[kept] = table[j];
                kept += 1;
            }
        }
        kept
    }

    /// The environment of a peer exec: the peer's record (`set`), with what
    /// the caller changed relative to the outer program's starting
    /// environment (`base`) applied over it. Per key:
    ///
    /// - a `keep` key: the caller's value, or absent;
    /// - a `pin` key: the record's value, or absent;
    /// - else the caller's value when it differs from `base` or `base` lacks
    ///   the key; absent when `base` has the key and the caller dropped it;
    ///   otherwise the record's value, or absent.
    ///
    /// A key the caller set to exactly its `base` value reads as untouched.
    fn compose_merge(plan: &Plan, live: *const *const u8) {
        let live_n = live_map(live);
        let (live, base, sets) = (&field!(live)[..live_n], base(plan), sets(plan));
        let (keeps, pins) = (&field!(keeps)[..plan.keeps], &field!(pins)[..plan.pins]);
        let (mut l, mut b, mut s) = (0, 0, 0);
        let mut n = 0;
        loop {
            let heads = [live.get(l), base.get(b), sets.get(s)];
            let Some(key) = heads.iter().flatten().map(|e| e.key()).min() else {
                break;
            };
            let take = |list: &[Ent], at: &mut usize| {
                let e = list.get(*at).filter(|e| e.key() == key).copied();
                if e.is_some() {
                    *at += 1;
                }
                e
            };
            let (lv, bv, sv) = (take(live, &mut l), take(base, &mut b), take(sets, &mut s));
            let chosen = if find(keeps, key).is_some() {
                lv
            } else if find(pins, key).is_some() {
                sv
            } else {
                match (lv, bv) {
                    (Some(lv), Some(bv)) if lv.whole() == bv.whole() => sv,
                    (Some(lv), _) => Some(lv),
                    (None, Some(_)) => None,
                    (None, None) => sv,
                }
            };
            if let Some(e) = chosen {
                emit(&mut n, e.ptr);
            }
        }
        field!(envp)[n] = core::ptr::null();
    }

    /// Exec `path` with the composed argv and envp, returning the error if it
    /// does not replace this process. A file the kernel will not execute as
    /// a binary (`ENOEXEC`: a script with no `#!` line) is run with
    /// `/bin/sh`, as execvp does, and as cargo's own launch therefore does:
    /// argv becomes `/bin/sh PATH ARGS...`. When the shell cannot be run
    /// either, argv is restored and the shell's error returned, so a PATH
    /// search goes on to the next entry as glibc's does.
    fn exec_file(path: *const u8) -> isize {
        const ENOEXEC: isize = -8;
        let argv = field!(argv);
        let envp = field!(envp).as_ptr() as usize;
        // SAFETY: argv and envp are NULL-terminated arrays of C strings.
        let r = unsafe { syscall3(nr::EXECVE, path as usize, argv.as_ptr() as usize, envp) };
        if r != ENOEXEC {
            return r;
        }
        let len = argv.iter().position(|p| p.is_null()).unwrap_or(argv.len());
        if len + 1 >= argv.len() {
            return r;
        }
        // Shift ARGS one right over the old argv[0] and the terminator.
        let arg0 = argv[0];
        argv.copy_within(1..len + 1, 2);
        let shell = b"/bin/sh\0";
        argv[0] = shell.as_ptr();
        argv[1] = path;
        // SAFETY: as above; the shifted array keeps its NULL terminator.
        let r = unsafe {
            syscall3(
                nr::EXECVE,
                shell.as_ptr() as usize,
                argv.as_ptr() as usize,
                envp,
            )
        };
        // Undo the shift so the next candidate sees the argv it was given.
        argv.copy_within(2..len + 2, 1);
        argv[0] = arg0;
        r
    }

    /// Change directory if the plan says so, then exec `program` with the
    /// composed argv and envp: directly when it names a path, else searched
    /// on the composed `PATH` as execvp does, a relative entry taken against
    /// the starting directory.
    ///
    /// `start_cwd` is the directory cargo started the helper in, read before
    /// the change and only when a relative PATH entry needs it.
    fn exec(plan: &Plan, program: *const u8, start_cwd: &[u8]) -> ! {
        // SAFETY: argv strings and plan values are NUL-terminated.
        if unsafe { cstr(program) }.is_empty() {
            die(b"cannot execute an empty program name", b"", ENOENT);
        }
        if let Some(dir) = plan.cwd {
            // SAFETY: plan values are NUL-terminated.
            let r = unsafe { syscall3(nr::CHDIR, dir as usize, 0, 0) };
            if r < 0 {
                // SAFETY: as above.
                die(b"cannot change directory", unsafe { cstr(dir) }, r);
            }
        }
        // SAFETY: argv strings and plan values are NUL-terminated.
        let name = unsafe { cstr(program) };
        // SAFETY: single-threaded; plan mode set the descriptor at entry.
        if let Some(fd) = unsafe { RECEIPT }
            && !write_all(fd, protocol::RECEIPT_EXEC)
        {
            die(b"cannot write the exec marker to the receipt", b"", 0);
        }
        // SAFETY: single-threaded; only plan mode has a failure socket name.
        unsafe { FAILURE_PHASE = protocol::EXEC_FAILURE };
        if name.contains(&b'/') {
            let r = exec_file(program);
            die(b"cannot execute", name, r);
        }
        // glibc's execvpe, which cargo's own spawn of the runner goes
        // through (Rust's Unix exec calls execvp), as a chosen policy whatever
        // libc the cargo in use has: `/bin:/usr/bin` for an unset PATH, an
        // entry of PATH_MAX bytes or more skipped, the errors below moving on
        // to the next entry, EACCES taking priority at the end and otherwise
        // the last candidate's error. Runner lookup tests candidates by
        // executing them: a missing interpreter moves on, and ENOEXEC takes
        // the shell fallback.
        let search = path_search(field!(envp).as_ptr());
        let mut last = ENOENT;
        let mut denied = false;
        // Without a directory change a relative entry stays relative, as glibc
        // passes it (a script runner sees it in $0), an empty one the bare
        // name; with one, both are anchored to the directory cargo started
        // the helper in. That anchoring is brokkr's, not glibc's: the helper
        // changes directory where cargo would not.
        let base: &[u8] = if plan.cwd.is_some() { start_cwd } else { b"" };
        for dir in search.split(|&b| b == b':') {
            if dir.len() >= PATH_MAX {
                continue;
            }
            let Some(candidate) = join(field!(candidate), base, dir, name) else {
                continue;
            };
            let r = exec_file(candidate);
            match r {
                EACCES => denied = true,
                ENOENT | ENOTDIR | ESTALE | ENODEV | ETIMEDOUT => {}
                _ => die(b"cannot execute", name, r),
            }
            last = r;
        }
        die(
            b"cannot find on PATH",
            name,
            if denied { EACCES } else { last },
        )
    }

    /// The PATH a bare program name is searched on: the composed
    /// environment's, or glibc's default when it has none.
    fn path_search(envp: *const *const u8) -> &'static [u8] {
        env_value(envp, b"PATH").unwrap_or(b"/bin:/usr/bin")
    }

    /// Whether launching `program` after the plan's directory change needs
    /// the starting directory: a bare name searched on a PATH with an empty
    /// or relative entry.
    fn search_needs_start(program: &[u8], envp: *const *const u8) -> bool {
        !program.contains(&b'/')
            && path_search(envp)
                .split(|&b| b == b':')
                .any(|dir| dir.len() < PATH_MAX && dir.first() != Some(&b'/'))
    }

    fn sibling_path(path: &[u8], suffix: &str) -> *const u8 {
        let suffix = suffix.as_bytes();
        let len = path.len() + suffix.len();
        let buf = field!(plan_path);
        let Some(slot) = buf.get_mut(..=len) else {
            die(b"the launch record path is too long", path, 0);
        };
        slot[..path.len()].copy_from_slice(path);
        slot[path.len()..len].copy_from_slice(suffix);
        slot[len] = 0;
        slot.as_ptr()
    }

    fn begin_receipt(plan: &[u8]) {
        // SAFETY: single-threaded and only initialized in plan mode. A setup
        // failure can now be reported even if the receipt cannot be created.
        unsafe { FAILURE_SOCKET = protocol::failure_socket_name(plan) };
        let path = sibling_path(plan, protocol::RECEIPT_SUFFIX);
        let receipt = create(path, b"cannot create the receipt");
        if !write_all(receipt, protocol::RECEIPT_ARRIVED) {
            // SAFETY: sibling_path wrote a NUL-terminated path.
            die(
                b"cannot record arrival in the receipt",
                unsafe { cstr(path) },
                0,
            );
        }
        // SAFETY: single-threaded; set once.
        unsafe { RECEIPT = Some(receipt) };
    }

    /// `--plan PLAN EXE ARGS...`.
    fn plan_mode(
        plan_path: *const u8,
        exe: *const u8,
        args: &[*const u8],
        live: *const *const u8,
    ) -> ! {
        let len = read_file(plan_path, field!(plan));
        let plan = parse(&field!(plan)[..len]);
        if plan.exe.is_some()
            || plan.env != EnvMode::Inherit
            || plan.base + plan.keeps + plan.pins > 0
        {
            die(
                b"a --plan plan takes its executable from cargo and inherits",
                b"",
                0,
            );
        }
        // SAFETY: argv strings are NUL-terminated.
        let given = unsafe { cstr(exe) };
        if given.is_empty() {
            die(b"cannot execute an empty program name", b"", ENOENT);
        }
        compose_inherit(&plan, live);
        // The starting directory is read only when a directory change would
        // lose it and a relative path needs it, before the change, so a
        // deleted or overlong cwd fails only a launch that depends on it.
        let program_name = if plan.runner > 0 {
            let first = field!(runner)[0];
            // SAFETY: plan values are NUL-terminated.
            unsafe { cstr(first) }
        } else {
            given
        };
        let needs_start = plan.cwd.is_some()
            && (given.first() != Some(&b'/')
                || search_needs_start(program_name, field!(envp).as_ptr()));
        let start_cwd: &[u8] = if needs_start {
            getcwd(field!(start_cwd))
        } else {
            b""
        };

        // A directory change would break a path relative to cargo's: make it
        // absolute first. Without one, everything stays exactly as cargo gave.
        let target = if plan.cwd.is_some() && given.first() != Some(&b'/') {
            match join(field!(exe), start_cwd, b"", given) {
                Some(p) => p,
                None => die(b"the executable path is too long", given, 0),
            }
        } else {
            exe
        };
        let mut n = 0;
        let mut add = |arg: *const u8| {
            if n == VEC_MAX {
                die(b"too many arguments", b"", 0);
            }
            field!(argv)[n] = arg;
            n += 1;
        };
        let program = if plan.runner > 0 {
            for i in 0..plan.runner {
                add(field!(runner)[i]);
            }
            add(target);
            field!(runner)[0]
        } else {
            add(if plan.cwd.is_some() { target } else { exe });
            target
        };
        for &arg in args {
            add(arg);
        }
        field!(argv)[n] = core::ptr::null();
        exec(&plan, program, start_cwd)
    }

    /// Peer mode: the plan sits beside this copy, `NAME.brokkr-plan`.
    fn peer_mode(me: &[u8], args: &[*const u8], live: *const *const u8) -> ! {
        let path = sibling_path(me, protocol::PEER_PLAN_SUFFIX);
        let len = read_file(path, field!(plan));
        let plan = parse(&field!(plan)[..len]);
        let Some(exe) = plan.exe else {
            die(b"a peer plan names no executable", b"", 0);
        };
        // SAFETY: plan values are NUL-terminated.
        let name = unsafe { cstr(exe) };
        if name.first() != Some(&b'/') {
            die(b"a peer plan requires an absolute executable", name, 0);
        }
        if plan.env != EnvMode::Merge || plan.cwd.is_some() || plan.runner > 0 {
            die(
                b"a peer plan merges and runs its executable directly",
                b"",
                0,
            );
        }
        // No directory change and an absolute executable: the starting
        // directory is never needed, so it is never read.
        compose_merge(&plan, live);
        let mut n = 0;
        for &arg in core::iter::once(&exe).chain(args) {
            if n == VEC_MAX {
                die(b"too many arguments", b"", 0);
            }
            field!(argv)[n] = arg;
            n += 1;
        }
        field!(argv)[n] = core::ptr::null();
        exec(&plan, exe, b"")
    }

    /// The path this process was executed as, from `/proc/self/exe`, in the
    /// candidate buffer.
    ///
    /// Not `AT_EXECFN` or `argv[0]`: those are the caller's spelling, so a
    /// symlink named `brokkr-launch` would turn a peer into plan mode. The
    /// kernel's resolved path cannot be respelled that way, and it names the
    /// sibling plan. A host without procfs fails here, loudly, at launch.
    fn self_path() -> &'static [u8] {
        let link = b"/proc/self/exe\0";
        let buf = field!(candidate);
        let room = buf.len();
        let out = buf.as_mut_ptr() as usize;
        // SAFETY: the link name is NUL-terminated and the buffer is writable.
        let n = unsafe { syscall4(nr::READLINKAT, AT_FDCWD, link.as_ptr() as usize, out, room) };
        match usize::try_from(n) {
            Ok(n) if n < room => &field!(candidate)[..n],
            _ => die(b"cannot read /proc/self/exe", b"", n),
        }
    }

    /// The process entry, with the initial stack pointer: `argc`, then the argv
    /// pointers and a NULL, then the envp pointers and a NULL.
    unsafe extern "C" fn entry(sp: *const usize) -> ! {
        // SAFETY: the kernel lays out the initial stack this way.
        let argc = unsafe { *sp };
        // SAFETY: as above.
        let argv = unsafe { sp.add(1) }.cast::<*const u8>();
        // SAFETY: as above.
        let envp = unsafe { argv.add(argc + 1) };
        // SAFETY: argv holds `argc` valid pointers.
        let args: &[*const u8] = unsafe { core::slice::from_raw_parts(argv, argc) };

        // SAFETY: argv strings are NUL-terminated.
        let first = args.get(1).map(|&a| unsafe { cstr(a) });
        // The executable's own file name picks the mode, before any argument
        // is read: a peer is exactly a copy not named brokkr-launch, and its
        // caller chooses argv[0] and every argument, so neither may turn a
        // peer into the probe or plan mode and skip its plan. A plan's
        // failure channel can only be identified after this check.
        let me = self_path();
        if me.rsplit(|&b| b == b'/').next() != Some(protocol::HELPER_NAME.as_bytes()) {
            peer_mode(me, args.get(1..).unwrap_or(&[]), envp);
        }
        if first == Some(protocol::PROBE_MODE.as_bytes()) {
            let (Some(&out), Some(&exe)) = (args.get(2), args.get(3)) else {
                die(b"usage: brokkr-launch --probe OUT EXE [ARGS...]", b"", 0);
            };
            probe(out, exe, envp);
        }
        if first == Some(protocol::PLAN_MODE.as_bytes()) {
            let Some(&plan) = args.get(2) else {
                die(b"usage: brokkr-launch --plan PLAN EXE [ARGS...]", b"", 0);
            };
            // SAFETY: argv strings are NUL-terminated.
            begin_receipt(unsafe { cstr(plan) });
            let Some(&exe) = args.get(3) else {
                die(b"usage: brokkr-launch --plan PLAN EXE [ARGS...]", b"", 0);
            };
            plan_mode(plan, exe, args.get(4..).unwrap_or(&[]), envp);
        }
        die(
            b"usage: brokkr-launch --plan PLAN EXE [ARGS...] | --probe OUT EXE [ARGS...]",
            b"",
            0,
        )
    }

    #[cfg(target_arch = "x86_64")]
    #[unsafe(naked)]
    #[unsafe(no_mangle)]
    unsafe extern "C" fn _start() -> ! {
        naked_asm!("mov rdi, rsp", "and rsp, -16", "call {entry}", "ud2", entry = sym entry)
    }

    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    #[unsafe(no_mangle)]
    unsafe extern "C" fn _start() -> ! {
        naked_asm!("mov x0, sp", "and sp, x0, #-16", "bl {entry}", "brk #0", entry = sym entry)
    }

    // -----------------------------------------------------------------------
    // What libc would otherwise supply
    // -----------------------------------------------------------------------

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        die(b"internal error", b"", 0)
    }

    use core::ffi::c_void;

    /// core is precompiled with unwind tables that name this symbol. With
    /// `panic=abort` nothing unwinds, so it is never called.
    #[unsafe(no_mangle)]
    extern "C" fn rust_eh_personality() {}

    // Volatile accesses keep the compiler from recognizing these loops as the
    // very functions they implement and calling them recursively.

    #[unsafe(no_mangle)]
    unsafe extern "C" fn memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
        let (d, s) = (dst.cast::<u8>(), src.cast::<u8>());
        for i in 0..n {
            // SAFETY: the caller guarantees both ranges.
            unsafe { d.add(i).write_volatile(s.add(i).read_volatile()) };
        }
        dst
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn memmove(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
        let (d, s) = (dst.cast::<u8>(), src.cast::<u8>());
        if d.addr() < s.addr() {
            for i in 0..n {
                // SAFETY: the caller guarantees both ranges.
                unsafe { d.add(i).write_volatile(s.add(i).read_volatile()) };
            }
        } else {
            for i in (0..n).rev() {
                // SAFETY: as above.
                unsafe { d.add(i).write_volatile(s.add(i).read_volatile()) };
            }
        }
        dst
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn memset(dst: *mut c_void, c: i32, n: usize) -> *mut c_void {
        let d = dst.cast::<u8>();
        let byte = c.to_le_bytes()[0];
        for i in 0..n {
            // SAFETY: the caller guarantees the range.
            unsafe { d.add(i).write_volatile(byte) };
        }
        dst
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
        let (a, b) = (a.cast::<u8>(), b.cast::<u8>());
        for i in 0..n {
            // SAFETY: the caller guarantees both ranges.
            let (x, y) = unsafe { (a.add(i).read_volatile(), b.add(i).read_volatile()) };
            if x != y {
                return i32::from(x) - i32::from(y);
            }
        }
        0
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
        // SAFETY: same contract as memcmp.
        unsafe { memcmp(a, b, n) }
    }
}
