# TODO

## Maybe: should a focused `brokkr test` skip package-pinned sweeps by default? (2026-10-08)

Ruled "maybe" 2026-10-28: not now, revisit if the cost keeps coming up.

Reported from broadarrow once focused runs stopped paying a cargo invocation per
harness: a focused daemon test still pays a second full build (about 35s) for
its `feature_unification = "package"` install-shape sweep, now most of the run's
wall time. The rebuild is correct - that sweep exists to test that build shape.
Skipping it by default would make a focused run silently cover fewer shapes than
`check` does, so this is a policy question, not a fix. Today `--sweep LABEL`
already narrows a run to one sweep.

## Won't fix

### `brokkr run` releasing the lock while its program runs
Ruled no 2026-10-28. `run` keeps the global lock through the program's whole
run: it serializes against benchmarks, keeps `brokkr lock`/`kill` tracking and
the `disable_toolchain` window, and protects `--commit` worktree artifacts.
A long-lived server is `brokkr serve`'s job instead (brokkr#186).

### A bare `check` naming `--gate` when `gate_profile` is set
Ruled no 2026-10-28. A nag on the high-frequency loop path teaches people to
stop reading output, and the failure it prevents is a documentation error,
which the project's own docs fix.
