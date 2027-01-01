#!/usr/bin/env python3
"""Exercise this checkout's guard against isolated records emitted by the guard.

The caller builds the guard and passes its path: the `guard_decision_probe`
integration test does, with the guard of the build under test. The guard and
fixture subprocesses each have a separate short timeout.

Usage: python3 scripts/guard-decision-probe.py GUARD
"""

import contextlib
import fcntl
import json
import os
import pathlib
import selectors
import shutil
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parents[1]
CACHE = ROOT / ".brokkr" / "guard-decision-probe"
CASE_TIMEOUT = 30
SHORT_OUTPUT_CAP = 64 * 1024


def capture(argv, env, owner, *, timeout, cwd=ROOT):
    """Bound retained output without letting bytes on either pipe block the child."""
    with subprocess.Popen(
        argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, pass_fds=(owner,),
    ) as child:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(child.stdout, selectors.EVENT_READ, SHORT_OUTPUT_CAP)
                selector.register(child.stderr, selectors.EVENT_READ, SHORT_OUTPUT_CAP)
                streams = {child.stdout: bytearray(), child.stderr: bytearray()}
                deadline = time.monotonic() + timeout
                while selector.get_map():
                    left = deadline - time.monotonic()
                    if left <= 0:
                        raise subprocess.TimeoutExpired(argv, timeout)
                    for key, _ in selector.select(left):
                        block = os.read(key.fd, 65536)
                        if not block:
                            selector.unregister(key.fileobj)
                            continue
                        retained = streams[key.fileobj]
                        retained.extend(block[:max(0, key.data + 1 - len(retained))])

                left = max(0, deadline - time.monotonic())
                status = child.wait(timeout=left)
        except BaseException:
            child.kill()
            raise

    stdout, stderr = streams[child.stdout], streams[child.stderr]
    if len(stderr) > SHORT_OUTPUT_CAP:
        stderr[SHORT_OUTPUT_CAP:] = b"\n[stderr truncated by guard decision probe]\n"
    if len(stdout) > SHORT_OUTPUT_CAP:
        raise ValueError(f"{argv[0]} exceeded the probe's stdout limit ({SHORT_OUTPUT_CAP} bytes)")
    return status, bytes(stdout), stderr.decode(errors="replace")


def lease_blocks_exclusive(path):
    try:
        probe = path.open("r+b")
    except FileNotFoundError:
        return False
    with probe:
        try:
            fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        return False


def observe_compiler(compile_lock, lease_env):
    # This executable runs after guard exec. A separately opened fd only
    # conflicts if an actual shared flock is still held.
    print(json.dumps({
        "args": sys.argv[1:],
        "marker": bool(os.environ.get(lease_env)),
        "leased": lease_blocks_exclusive(pathlib.Path(compile_lock)),
    }))


def remove_home(home):
    try:
        shutil.rmtree(home)
    except FileNotFoundError:
        pass


def run_case(guard, plan, case, home, owner):
    lock_file = home / plan["lock_file"]
    compile_lock = home / plan["compile_lock"]
    home.mkdir(mode=0o700)
    try:
        if case["state_dir"]:
            lock_file.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            compile_lock.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        if case["record"] is not None:
            lock_file.write_text(case["record"], encoding="utf-8")

        compiler = home / "compiler-observer"
        compiler.write_text(
            "#!/usr/bin/env python3\nimport runpy\n"
            f"runpy.run_path({str(pathlib.Path(__file__).resolve())!r})"
            f"['observe_compiler']({str(compile_lock)!r}, {plan['lease_env']!r})\n",
            encoding="utf-8",
        )
        compiler.chmod(0o700)

        env = dict(os.environ)
        env[plan["home_env"]] = str(home)
        env.pop(plan["lease_env"], None)
        for marker in plan["marker_envs"]:
            env.pop(marker, None)
        if case["marker"] is not None:
            env[case["marker"]] = "1"
        cwd = ROOT
        if case["relative_home"]:
            # The relative spelling reaches the fixture from this cwd.
            env[plan["home_env"]] = home.name
            cwd = home.parent
        for key, value in (
            ("capability_env", case["capability"]),
            ("override_env", case["override_value"]),
        ):
            if value is None:
                env.pop(plan[key], None)
            else:
                env[plan[key]] = value

        with contextlib.ExitStack() as resources:
            if case["held"]:
                holder = resources.enter_context(lock_file.open("r+b"))
                fcntl.flock(holder, fcntl.LOCK_EX | fcntl.LOCK_NB)
            status, stdout, stderr = capture(
                [guard, compiler, *case["args"]], env, owner, timeout=CASE_TIMEOUT,
                cwd=cwd,
            )
            verify_case(case, status, stdout, stderr)
            if lease_blocks_exclusive(compile_lock):
                raise ValueError("compile lease still held after the child exited")
    finally:
        remove_home(home)


def verify_case(case, status, stdout, stderr):
    if status != case["exit"]:
        raise ValueError(f"expected exit {case['exit']}, got {status}\n{stderr}")
    diagnostic = case["diagnostic"]
    if (diagnostic is None and stderr) or (diagnostic is not None and diagnostic not in stderr):
        raise ValueError(f"unexpected stderr: {stderr!r}")
    leased = case["lease"]
    if leased is None:
        if stdout:
            raise ValueError(f"refused compiler produced stdout: {stdout!r}")
        return
    expected = {"args": case["args"], "marker": leased, "leased": leased}
    actual = json.loads(stdout)
    if actual != expected:
        raise ValueError(f"expected compiler observation {expected!r}, got {actual!r}")


FIXTURE_CRATE = "guard_fixture_crate"
# Ancestor Cargo config keys the real-Cargo stage cannot override: the stage
# sets RUSTC and both wrapper variables, which outrank build.rustc and the
# wrapper keys, but no variable can unset build.target. Other keys only add
# flags the classifier reads.
INTRUDING_KEYS = ("target",)


def resolve_tool(name, owner):
    """The executable the real launch would run, a rustup proxy resolved to the
    selected toolchain's file from this checkout, so replacing HOME later
    cannot change it."""
    found = shutil.which(name)
    if found is None:
        raise ValueError(f"{name} is not on PATH")
    found = pathlib.Path(found)
    rustup = found.with_name("rustup")
    if rustup.exists() and os.path.samefile(found, rustup):
        code, stdout, stderr = capture(
            [str(rustup), "which", name], dict(os.environ), owner, timeout=CASE_TIMEOUT,
        )
        if code:
            raise ValueError(f"rustup which {name} failed (exit {code})\n{stderr}")
        found = pathlib.Path(stdout.decode().strip())
    return found.resolve(strict=True)


def refuse_intruding_ancestors(cwd):
    import tomllib
    for directory in [cwd, *cwd.parents]:
        for name in ("config", "config.toml"):
            path = directory / ".cargo" / name
            if not path.is_file():
                continue
            try:
                build = tomllib.loads(path.read_text(encoding="utf-8")).get("build", {})
            except (OSError, ValueError) as error:
                raise ValueError(f"cannot read ancestor Cargo config {path}: {error}") from error
            if isinstance(build, dict) and any(key in build for key in INTRUDING_KEYS):
                raise ValueError(
                    f"ancestor Cargo config {path} sets build compiler or target keys "
                    "the real-Cargo stage cannot unset"
                )


def real_cargo_stage(guard, plan, home, owner):
    """Drive the guard with real Cargo through a nested wrapper chain: the guard
    as rustc-wrapper, a recording pass-through as rustc-workspace-wrapper, under
    an active hold whose capability the child lacks. Cargo's version and
    target-info queries must reach the recorder through the guard; the fixture
    crate's compile must be refused before it."""
    active = next(c for c in plan["cases"] if c["label"] == "active, no capability")
    cargo, rustc = resolve_tool("cargo", owner), resolve_tool("rustc", owner)
    home.mkdir(mode=0o700)
    try:
        lock_file = home / plan["lock_file"]
        compile_lock = home / plan["compile_lock"]
        lock_file.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        compile_lock.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        lock_file.write_text(active["record"], encoding="utf-8")
        crate = home / "fixture"
        (crate / "src").mkdir(parents=True)
        (crate / "Cargo.toml").write_text(
            f'[package]\nname = "{FIXTURE_CRATE}"\nversion = "0.1.0"\nedition = "2021"\n\n'
            "[workspace]\n",
            encoding="utf-8",
        )
        (crate / "src" / "lib.rs").write_text("pub fn fixture() {}\n", encoding="utf-8")
        refuse_intruding_ancestors(crate.resolve())
        log = home / "recorded.jsonl"
        recorder = home / "recorder"
        recorder.write_text(
            "#!/usr/bin/env python3\nimport json, os, sys\n"
            f"with open({str(log)!r}, 'a', encoding='utf-8') as f:\n"
            "    f.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            "os.execv(sys.argv[1], sys.argv[1:])\n",
            encoding="utf-8",
        )
        recorder.chmod(0o700)
        cargo_home = home / "cargo-home"
        cargo_home.mkdir()
        env = {
            "PATH": os.environ.get("PATH", ""),
            plan["home_env"]: str(home),
            "CARGO_HOME": str(cargo_home),
            "CARGO_TARGET_DIR": str(home / "target"),
            "CARGO_BUILD_BUILD_DIR": str(home / "target"),
            "CARGO_CACHE_RUSTC_INFO": "0",
            "RUSTC": str(rustc),
            "RUSTC_WRAPPER": str(guard),
            "RUSTC_WORKSPACE_WRAPPER": str(recorder),
        }
        with lock_file.open("r+b") as holder:
            fcntl.flock(holder, fcntl.LOCK_EX | fcntl.LOCK_NB)
            status, _, stderr = capture(
                [str(cargo), "build", "--offline"], env, owner, timeout=CASE_TIMEOUT * 4,
                cwd=crate,
            )
        recorded = [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()] \
            if log.exists() else []
        tails = [argv[1:] for argv in recorded]
        if status == 0:
            raise ValueError("cargo built the fixture crate under a hold it holds no capability for")
        if not any(tail == ["-vV"] for tail in tails):
            raise ValueError(f"cargo's nested version query never passed the guard: {tails!r}\n{stderr}")
        if not any("--print=cfg" in tail and "-" in tail for tail in tails):
            raise ValueError(f"cargo's nested target-info query never passed the guard: {tails!r}\n{stderr}")
        if any(any(arg.endswith("lib.rs") for arg in tail) for tail in tails):
            raise ValueError(f"the fixture crate's compile reached the compiler: {tails!r}")
        if "carries no brokkr capability" not in stderr or FIXTURE_CRATE not in stderr:
            raise ValueError(f"cargo did not fail on the guard refusing {FIXTURE_CRATE}:\n{stderr}")
        if lease_blocks_exclusive(compile_lock):
            raise ValueError("compile lease still held after cargo exited")
    finally:
        remove_home(home)


def main(argv):
    if len(argv) != 2:
        raise ValueError("usage: guard-decision-probe.py GUARD")
    guard = pathlib.Path(argv[1]).resolve(strict=True)
    cache = CACHE.resolve()
    system_tmp = pathlib.Path("/tmp").resolve()
    if cache == system_tmp or system_tmp in cache.parents:
        raise ValueError("project cache resolves inside /tmp")
    cache.mkdir(mode=0o700, parents=True, exist_ok=True)
    # Keep one scratch name per checkout. A surviving child inherits the
    # ownership flock, so the next probe can recover a hard-stopped run only
    # after its child has let go. Never remove or replace the ownership file.
    with (cache / "run.lock").open("a+b") as owner:
        fcntl.flock(owner, fcntl.LOCK_EX)
        home = cache / "home"
        remove_home(home)
        fd = owner.fileno()
        code, stdout, stderr = capture(
            [guard, "--brokkr-guard-info", "--decision-probe"], os.environ, fd,
            timeout=CASE_TIMEOUT,
        )
        if code or stderr:
            raise ValueError(f"guard fixture generation failed (exit {code})\n{stderr}")
        plan = json.loads(stdout)
        for case in plan["cases"]:
            try:
                run_case(guard, plan, case, home, fd)
            except (OSError, ValueError, subprocess.SubprocessError) as error:
                raise ValueError(f"{case['label']}: {error}") from error
            print(f"[ok] {case['label']}")
        try:
            real_cargo_stage(guard, plan, home, fd)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            raise ValueError(f"real cargo, nested wrapper chain: {error}") from error
        print("[ok] real cargo, nested wrapper chain")
    print("all guard decision paths behaved as specified")


if __name__ == "__main__":
    try:
        main(sys.argv)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"FAILED: {error}")
