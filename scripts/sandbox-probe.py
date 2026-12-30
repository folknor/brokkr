"""Report which confinement calls the current sandbox allows.

Run it on the host and inside an agent's sandbox, and compare. Each line is a
call and its outcome. Every call runs in a forked child, so none affects the
next one.
"""

import ctypes
import os

LIBC = ctypes.CDLL(None, use_errno=True)

CLONE_NEWNS = 0x00020000
CLONE_NEWUSER = 0x10000000
PR_SET_NO_NEW_PRIVS = 38
SYS_LANDLOCK_CREATE_RULESET = 444
SYS_LANDLOCK_RESTRICT_SELF = 446
LANDLOCK_CREATE_RULESET_VERSION = 1
# Every write-like right of ABI 1: write, remove, make.
WRITE_RIGHTS = 0x1FF2


class RulesetAttr(ctypes.Structure):
    _fields_ = [("handled_access_fs", ctypes.c_uint64)]


def checked(result):
    if result < 0:
        errno = ctypes.get_errno()
        raise OSError(errno, os.strerror(errno))
    return result


def unshare(flags):
    checked(LIBC.unshare(flags))
    return "allowed"


def landlock_abi():
    version = LIBC.syscall(
        SYS_LANDLOCK_CREATE_RULESET, None, 0, LANDLOCK_CREATE_RULESET_VERSION
    )
    return f"ABI {checked(version)}"


def landlock_read_only():
    attr = RulesetAttr(WRITE_RIGHTS)
    ruleset = checked(
        LIBC.syscall(
            SYS_LANDLOCK_CREATE_RULESET, ctypes.byref(attr), ctypes.sizeof(attr), 0
        )
    )
    checked(LIBC.prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))
    checked(LIBC.syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset, 0))
    try:
        os.close(os.open("/dev/null", os.O_WRONLY))
        null = "/dev/null opens for writing"
    except OSError as error:
        null = f"/dev/null refused: {error.strerror}"
    return f"enforced, {null}"


def attempt(name, call):
    reader, writer = os.pipe()
    child = os.fork()
    if child == 0:
        try:
            outcome = call()
        except OSError as error:
            outcome = f"refused: {error.strerror} (os error {error.errno})"
        os.write(writer, outcome.encode())
        os._exit(0)
    os.close(writer)
    outcome = os.read(reader, 4096).decode()
    os.close(reader)
    os.waitpid(child, 0)
    print(f"{name}: {outcome or 'killed'}")


def status_fields():
    with open("/proc/self/status", encoding="utf-8") as status:
        for line in status:
            if line.startswith(("Seccomp", "NoNewPrivs", "CapEff", "CapBnd")):
                print(" ".join(line.split()))


def sysctl(path):
    try:
        with open(path, encoding="utf-8") as value:
            print(f"{path}: {value.read().strip()}")
    except OSError as error:
        print(f"{path}: {error.strerror}")


status_fields()
sysctl("/proc/sys/user/max_user_namespaces")
sysctl("/proc/sys/kernel/unprivileged_userns_clone")
print("uid_map:", " ".join(open("/proc/self/uid_map", encoding="utf-8").read().split()))
attempt("unshare user", lambda: unshare(CLONE_NEWUSER))
attempt("unshare mount", lambda: unshare(CLONE_NEWNS))
attempt("unshare user and mount", lambda: unshare(CLONE_NEWUSER | CLONE_NEWNS))
attempt("landlock version", landlock_abi)
attempt("landlock read-only", landlock_read_only)
