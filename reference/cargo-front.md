# The cargo front end

`brokkr-cargo` is a program that links cargo as a library and does one build
that a request file describes. This page says why it exists, what it promises
its caller, how it differs from cargo's own command line, and how to move the
cargo it links. Read it before changing `cargo-front/` or `crates/build-plan/`.

brokkr runs the front end from `src/front/` for builds in its build store.
"Builds through the front end" in `reference/check-internals.md` has that
side. The root check builds and tests both programs together.

## Choosing a front end

The two programs share a compatibility ID. The build script in
`crates/build-plan/` hashes its own script, manifest and sources, the
front end's sources and manifest (including the pinned cargo), and the
root Cargo config that sets the release channel. It hashes relative paths
and file contents in sorted order. An unrelated commit leaves the ID alone.

brokkr tries `brokkr-cargo-ID` beside itself and then on `PATH`. It tries
`brokkr-cargo` in the same order if neither has its ID. The receiver
checks `FORMAT` in either case. The rustc guard checks the compile lease
and capability independently of the executable name. The stray scan
accepts the truncated process name as a candidate and checks the full
executable name before signalling.

The root install selection names the front end first. An installer with
its own matching front end uses that for both builds, even after Cargo
replaces the plain name. Without a match, plain Cargo installs the front
end from its directory with `--locked` in release mode. That lets a
manual installation of brokkr alone bootstrap the pair. This build and the
CLI's own plain Cargo self-install each use a fresh directory under the
package's project state for both Cargo output paths. Cargo cannot reuse
another checkout's release files there. Normal exit removes the directory.
A killed bootstrap can leave it behind.

The post-install step runs the newly stamped front end. It publishes a
hard link under its own ID by rename. This also works on the first upgrade
from an installer that only knows the plain name. The link shares the
stamp. Only the plain name belongs to Cargo's install ledger. Under the
install lock the publisher removes abandoned stages before linking a new
one. Stage names include the compatibility ID, process ID and time in
nanoseconds. Cleanup also recognizes stages without the time.

Replacing the plain name drops a link, so inode change time measures
retirement even after a long interval between installs. After a successful
install, brokkr removes single-link generations older than 30 days,
sparing its own ID. Waiters don't postpone retirement.
An interrupted install can leave the new pair with only the plain name.
Run `brokkr install` again to publish the link.

## Why cargo is linked

Two things can't be had from cargo's command line:

- **Compiling part of a graph without changing it**: `cargo -p` resolves
  features for the packages it names, so each selection builds its own variants
  of what they share. Even when the whole workspace is resolved, cargo refuses
  a feature of a package that `-p` doesn't name.
- **Knowing which directories a build uses before it runs**: cargo's messages
  name a unit once it is done, so a failed or killed build leaves directories
  that nothing accounts for.

The front end resolves the whole domain once, drops the roots that weren't
selected and every unit only they needed, writes down where the rest goes, and
lets cargo build it. Cargo still decides what is stale and how to compile it.
It is linked unpatched, so moving it means compiling, not merging.

## Checking both programs

The workspace uses cargo's version of `rusqlite` (0.42). The single
lockfile resolves one native SQLite binding. The workspace trial passed
the front end's comparisons with the toolchain and an upgrade from
7401cf47. A warm root check on bygg took 16.1s with 1,492 fresh artifacts
and none rebuilt.

Run `brokkr check` at the root. The default sweep builds `brokkr-cargo`
as a support package. Unit tests require it in `BROKKR_TEST_BIN_DIR`.
Integration tests verify that directory also contains the CLI they run.
The nested CLI searches only beside itself. The member's `brokkr.toml`
keeps `brokkr -C cargo-front check` available for the front end's tests.

## Its C libraries

Cargo downloads crates and git dependencies with libcurl and libgit2, and both
use OpenSSL. None of the three is optional in cargo's library: running offline
or choosing cargo's other HTTP transport still links them.

So the front end enables cargo's own `all-static` feature, as the releases of
Rust do. OpenSSL, libcurl and libgit2 are then compiled from the sources in
their crates:

- A host needs no OpenSSL headers, and the program doesn't load the system's
  library. It needs a C compiler, `make` and `perl`.
- A release build takes about as long as it did against the system's OpenSSL.
- Certificates still come from the host.
- A security fix in OpenSSL arrives by updating `openssl-src` in
  `Cargo.lock` and installing again, not with the system's updates.

`scripts/cargo-front-network.py` checks that a build can still download a crate.

## Request, plan and outcome

`crates/build-plan/` defines the three files the two programs exchange. Its
module doc and field comments are the contract:

- brokkr writes the **request**: the domain (members, features, platforms,
  profile), the operation, and which roots of the domain to compile.
- The front end writes the **plan** before the first compiler starts: every
  unit, its directory, outputs and dependencies. The file is on disk by then.
- It writes the **outcome** when the build ends, also when it failed: what was
  compiled, and how to start each program and each library's doctests.

What is missing says how far a build came. A request cargo refuses leaves an
outcome without a plan, and a killed build a plan without an outcome. The front
end removes both files of an earlier build before it does anything else.

Each file starts with a format number. A program that reads another number
refuses the file, since the two are installed separately. Raise it with every
change to the format.

For `check --graph` and `profiling`, brokkr requests a plan with
a private target directory and `--locked`. A check can update the same
lockfile across target directories. Inspection visits sweeps in a different
order, so it requires a complete resolution from the start.

A unit's index is its number in the domain, so it is the same whatever was
selected, as long as the domain is the same.

## Optional timings

The build store requests `outcome-timed-v1.json` to opt into timing
observations. Only this basename permits the optional `timings` field.
A front end without the extension writes the ordinary outcome to that
path. A caller that requests the ordinary filename still gets the exact
document it expects, including when it rejects unknown fields.

Planning runs from configuration through writing the plan or returning
an error. The compiler executor collects start, end, optional unit index
and success in completion order. Above 32,768 calls the front end omits
the timing report for that attempt. Both programs use microseconds on
`CLOCK_MONOTONIC`. The CLI joins calls to that attempt's plan. Settlement
doesn't use timings. Change the opt-in filename for incompatible timing
changes. The base documents, build inputs and plan meaning stay the same.

## What it guarantees

The integration tests in `cargo-front/tests/` hold it to these:

- A selection builds the same units as the whole domain would. Building in
  parts runs as many compilers as building at once.
- Each of those units is compiled the same way too. Cargo tells the compiler
  whether a package is primary, which it takes from the roots and doesn't hash.
  So a package that is a root of the domain and needed by the selection stays
  one for cargo, through a unit that is built anyway.
- No unit directory appears that the plan doesn't have, also after a failed or
  killed build. Cargo's own fingerprint records, followed from each root, lead
  to the directories the plan gives it.
- Cargo works out each unit's hash again for the build. If it ever got another
  one than the plan has, the build stops before any compiler, build script or
  rustdoc runs. Cargo creates directories before that point, so empty ones
  outside the plan can be left.
- Everything is written below the request's target directory. The front end
  ignores `build.build-dir`, from cargo config and from the environment, and a
  target path may have braces, which that setting can't express. It refuses
  `-Zshared-object-storage`, which keeps build output in cargo's home.
- The request alone decides which members are resolved together. The front end
  ignores `resolver.feature-unification`.
- The toolchain's cargo finds its work fresh, and the reverse. The
  comparison pins both the target and build directories to the fixture's
  target, even when Cargo config sets a separate build directory.

Two kinds of unit don't have a directory to themselves. Cargo names the
directory of documentation and doctest units by package only, and the plan
marks them as shared. The HTML goes to `doc/` for all of them.
A lint-only documentation check also has a private directory per unit.

## Freshness

For a nightly compiler, brokkr adds `-Zchecksum-freshness` and
`--config build.fingerprint="content"` to the request. The launch probe,
run and install pass the same arguments to the toolchain's cargo.
They stay out of the child environment. Changing methods invalidates
Cargo's fingerprints, including those of registry dependencies. Shared
units pay that cost once for each switch.

Cargo checks the contents of local inputs in rustc's dependency information.
That includes files a macro reports there. Cargo treats registry sources
as immutable. Other compiler channels keep Cargo's timestamp checks, so
restoring an older timestamp can hide an edit there.

For documentation and build script runs of local packages, the front end
also keeps a BLAKE3 digest beside Cargo's fingerprint. Documentation and
scripts without explicit inputs use Cargo's package file list. For explicit
inputs the front end reads the previous fingerprint's `RerunIfChanged`
paths and descends into directories. Cargo checks environment variables.

Within one front-end invocation the digest reuses each file's content
hash across package lists and overlapping watches. The cache key includes
device, inode, status change time and length. Each digest still records
the paths it visits. Separate sweeps start separate front ends.

The front end compares inputs under the planning lock before compilation.
A change invalidates the fingerprint. For a script it also removes the
saved standard output so Cargo marks dependents stale. After success it
records the inputs of new or rebuilt units. The digest includes the
fingerprint file's status change time so a failed build cannot silently
replace the output under an old digest. Documentation uses modification
time because moving a fingerprint changes its status change time.
When adopting a fingerprint without a digest the front end uses file
status change times to detect later edits. Documentation checks require
a digest and never adopt a fingerprint.

Files that neither Cargo nor the compiler tracks can still change unnoticed.
Examples include a macro's private file reads and a script's undeclared
inputs. The checks assume inputs stay fixed during the build. A concurrent
edit or a clock error during initial adoption can defeat that assumption.

## Documentation checks

On nightly, brokkr adds `-Zrustdoc-depinfo` to documentation checks.
Cargo checks the contents of files rustdoc reports, including files
outside the package, and the values of environment variables it reports.
The front end also checks the package digest because Cargo resolves
symlinks when recording dependencies. Retargeting a link can leave the
old file unchanged. The front end forces another run unless the translated
record names the crate root. It always reruns checks with `RUSTDOC` or
Cargo's `build.rustdoc`, since the program can change in place.

The front end removes the raw `.d` before Cargo runs. It checks that
the translated record has the unit's invocation time. Otherwise Cargo
could reuse a previous run's inputs when rustdoc writes none.

Only a diagnostic unit whose effective flags include `--check` gets a
private directory beside Cargo's package directory. The name hashes
Cargo's unit ID and the effective rustdoc flags. Cargo omits the flags
from that ID when any flag remaps paths. Checks that render pages use
Cargo's shared records, so the fingerprint changes with the site.

Before compilation the front end moves the selected records into Cargo's
paths. Each target has its own fingerprint, JSON, timestamp, dependency
information, package digest and cached messages. Moving a set withdraws
the hash first and publishes it last. A killed transfer can cost another
run. After success the front end moves the records back.

Cargo checks that `doc/CRATE/index.html` exists. It compares dependency
times with the unit's `.timestamp` file. Lint-only rustdoc writes no page,
so the front end creates a placeholder only where the index is missing.
A fresh lint leaves a rendered page alone. Cargo removes the crate's
pages before running rustdoc on a stale unit. During a lint the front end
sets aside an existing render's records. It restores them only if the
index still exists and isn't a placeholder. A later render can run again
even when the source hasn't changed.
It drops the shared hash before creating a placeholder for a missing page.
Cargo decides whether a restored unit needs work and replays its cached
messages.

## Where it differs from cargo

These differences are deliberate:

- **Incremental state** goes into the unit's own directory. Cargo passes one
  directory for all units, and rustc picks a name below it that cargo doesn't
  know. The front end changes the argument after cargo's freshness check, so
  cargo's own command line doesn't see a difference.
- **Link-time optimization** makes the front end build the whole domain. What
  cargo asks of a dependency then depends on the roots, and is part of its
  hash, so a selection would build a second variant. The plan says when this
  happened.
- **Tests and doctests** aren't run. Cargo's functions for that compile from
  roots they pick themselves. The outcome has the commands instead.
- **The target directory's last use** isn't recorded in cargo's home. Cargo
  cleans up by that record, and this directory is brokkr's to clean.
- **`-Zrustdoc-mergeable-info`** is refused. Its last step is private to cargo.

## The environment it sets

Cargo is usually started by rustup, and Clippy by `cargo clippy`. The front end
is neither, so it sets what they would have:

- `CARGO` is the toolchain's cargo. Build scripts and tests that start cargo
  would otherwise start the front end.
- `RUSTUP_TOOLCHAIN` is the toolchain that applies in the working directory,
  if rustup manages `rustc` and the variable isn't set. Without it, rustup
  would choose again for each compiler, from the directory of its crate.
- `RUSTC_WORKSPACE_WRAPPER` and `CLIPPY_ARGS`, for Clippy, as `cargo clippy`
  sets them.

The compilers pass through any configured `rustc-wrapper`, so the rustc guard
judges them as it does cargo's.

## Locks

The caller holds brokkr's global lock. Before reading the request, the
front end takes a shared flock on the request directory. It keeps the
lock until it exits, including the gap between Cargo's locks for the
plan and the build. Store recovery can then detect a surviving front end
if the caller dies. The descriptor closes on exec so helpers can outlive
the build.

Live attempts under one hold can overlap. Documentation builds take an
exclusive flock on the target directory before planning and keep it
through saving the records, after Cargo releases its build locks.

## Moving the pinned cargo

The cargo to pin is the one in the toolchain: `cargo -vV` prints its commit. A
new toolchain doesn't force a move, since a cargo that is some weeks older
gives the same directories as long as neither its hashing nor its fingerprints
changed. The tests say whether they did.

1. Change `rev` for the three cargo crates in `cargo-front/Cargo.toml`.
2. Check out that revision of cargo, and run
   `python3 scripts/cargo-front-lto.py CHECKOUT`. It copies the one private
   module the front end needs.
3. Run `brokkr -C cargo-front check`. The compiler reports what changed in
   cargo's API.
4. Run `scripts/cargo-front-trial.py` on a large workspace. It builds one in
   parts and at once, and compares.

Run step 3 after a toolchain update too. `cargo_finds_our_work_fresh` and
`we_find_cargos_work_fresh` compare the two cargos over every operation. That
is the only way to notice a silent difference, where both work and each
rebuilds what the other built.

One such difference is known. Cargo must be built with
`CFG_RELEASE_CHANNEL=nightly` to behave as the nightly it is.
The workspace's `.cargo/config.toml` sets it. The front end refuses to
compile without it.
