# Cargo alternatives

Research from 2026-12-25 into tools that replace, extend or work around
cargo, and what replacing cargo's build half would mean for brokkr. The
settings to turn on today are in `notes/cargo-config.md`.

**Conclusion**: adopt none of them whole. If we ever replace part of cargo,
cargo should keep planning and brokkr should take over execution and caching.
Measure first, since `build-analysis` may show there is little to win.

## How far to trust this

The sources were read to different depths:

- **Read directly**: the huacnlee/cargo README, its `shared_units.rs` module
  doc and several of its pull requests; the guppy, hakari and reindeer docs;
  the buck2 README; cargo's unstable, config and profiles pages.
- **Read through a summarizing fetch tool**: the ersc post and the fork's
  "why" page. Treat their details as second-hand.
- **Run or benchmarked by us**: nothing. Every number is its author's claim.

## Buck2

[Buck2](https://github.com/facebook/buck2) is Meta's multi-language build
system, in the same family as Bazel. It replaces cargo's build half.

- You declare targets in `BUCK` files written in Starlark, a small Python
  dialect. The core knows no languages; the Rust rules are Starlark too.
- It calls `rustc` directly, keeps the build graph in memory, and caches each
  step by its inputs, optionally on a shared server.
- It has no stable release. The README recommends tracking `HEAD`.
- Local build steps aren't sandboxed, so an undeclared input can go
  unnoticed. Only remote execution enforces declared inputs.
- The Rust rules support incremental compilation. Those steps run locally and
  their outputs stay out of the shared cache.

### Reindeer

[Reindeer](https://github.com/facebookincubator/reindeer) generates Buck rules
for third-party crates. Cargo still resolves them, from one
`third-party/Cargo.toml`. Each package with a `build.rs` needs a hand-written
`fixups.toml` that says whether and how to run the script.

### The ersc migration

[ersc's post](https://ersc.io/blog/buck2-migration/) describes replacing
Cargo, mise, sccache and pitchfork with Buck2:

| Measure | Before | After |
|---|---|---|
| Median Rust test job | 8 min | 2 min |
| Full CI | 21 min | 13 min |

- Build times have crept back up since, while the codebase doubled.
- About 1,100 dependencies became roughly 60,000 lines of generated Starlark.
- First-party crates have no `Cargo.toml`.
- Features are unified across the whole repository. A tree-sitter build
  script turned on `preserve_order` in `serde_json` and changed JSON output;
  a snapshot test caught it.
- Coding agents did most of the port. `aws-lc-sys` was the hardest crate.
- They use a remote cache but no remote execution.

### Fit for our projects

Poor. Buck2 pays off in one large repository with CI and a team. We have
separate repositories, some of them published, so each would need `BUCK`
files maintained beside its `Cargo.toml`.

## guppy and hakari

[guppy](https://github.com/guppy-rs/guppy) is a library for querying cargo's
dependency graph. It works from `cargo metadata` and can simulate which
packages and features a build would enable. brokkr already links it, because
nextest-runner's API takes its `PackageGraph`.

hakari, in the same repository, fixes one cargo behaviour. Cargo unifies a
dependency's features over the packages you select, so `-p a` and `-p b` can
need different builds of `syn` and of everything above it. hakari finds those
dependencies and writes a `workspace-hack` crate that every member depends
on, which forces one feature set.

- **Claimed gain**: up to 1.7x cumulatively on workspaces with several
  hundred dependencies, and 1.1x to 100x on individual commands.
- **Costs**: publishing gets harder, and a crate can lean on a feature it
  never declared.

### Fit for our projects

Mostly redundant. Cargo's unstable `resolver.feature-unification =
"workspace"` targets the same problem without the extra crate. brokkr can
already pin it per sweep, and broadarrow sets it in its cargo config.

## huacnlee/cargo

[huacnlee/cargo](https://github.com/huacnlee/cargo) is a cargo fork for
machines full of git worktrees and coding agents. It was created on
2026-10-28 and was 70 commits ahead of upstream when we looked.

- **Dependencies**: registry and git dependencies build once per user and are
  shared by every project with the same version, features and profile.
- **Workspace crates**: keyed by file content instead of checkout path, so a
  new worktree or a branch switch reuses earlier builds.
- **Garbage collection**: size and age limits on the shared directories.
- **Changed defaults**: line tables for workspace crates, no debug info for
  dependencies, and Cranelift for local crates on nightly.

The author's benchmark, on a workspace of 525 crates:

| Case | Cargo | Fork |
|---|---|---|
| Five fresh worktrees, time | 8.5 min | 1.6 min |
| Five fresh worktrees, disk | 33.6 GB | 5.1 GB |
| Edit a core crate, stable | 9.1 s | 9.7 s |
| Undo that edit, stable | 8.8 s | 3.4 s |

The gain is in rebuilding what was already built. The edit loop is no faster.

### Why not to install it

It conflicts with brokkr and takes over the machine's cargo:

- It ignores `--target-dir`, `CARGO_TARGET_DIR`, `build.target-dir` and
  `build.build-dir`. brokkr needs those for isolated sweeps and `--commit`
  worktrees.
- It replaces `~/.cargo/bin/cargo`, updates itself daily, and installs a
  systemd user unit that puts it back when something replaces it.
- Several of its fixes are for deadlocks between concurrent cargos. Its pull
  request 31 still lists gaps.

### Ideas worth stealing

- Key a workspace crate by content, and mark it bound to its checkout if it
  read a variable such as `CARGO_MANIFEST_DIR`.
- Mark a unit unverified when its files changed during the build.
- Record what a build script watches, and keep variants side by side.

## Cargo's own shared storage

Upstream is working toward a per-user cache in steps:

- `-Zshared-object-storage`
  ([tracking issue 17453](https://github.com/rust-lang/cargo/issues/17453),
  merged 2026-12-07) stores identical output files once, in
  `~/.cargo/storage`. It saves disk, not compile time. Its pull request
  reports 20% to 50% less disk for 1% to 3% more build time.
- The cache that would skip compiles
  ([issue 5931](https://github.com/rust-lang/cargo/issues/5931)) is still
  open. Its first version covers only registry and git crates that don't
  depend on a build script or proc macro.

ext4 has no reflinks, so on `bygg` the feature would fall back to hardlinks.
An in-place edit of one artifact would then change it in every project. We
haven't checked how brokkr's artifact handling and `clean` cope with that.

## Replacing part of cargo

Cargo does four jobs, and only two are worth replacing:

| Job | Replace? |
|---|---|
| Resolver, lockfile, registry, publishing | No |
| Planning crates, features and profiles | No, `--unit-graph` prints it as JSON |
| Running rustc and build scripts, judging staleness | Yes |
| Storing and reusing outputs | Yes, the main gain |

brokkr already has the global lock, a rustc wrapper, process supervision and
direct test execution. With one locked build at a time, most of the
cross-process deadlocks the fork had to fix would not arise.

The hard parts:

- **Staleness**: a wrong cache hit gives a green check on stale code, which
  is worse than a slow build.
- **Build scripts and proc macros**: they can read anything undeclared.
- **Matching cargo's rustc calls**: the unit graph is unstable and doesn't
  include the arguments or environment.
- **Consumers of cargo's output**: clippy, doctests, nextest and brokkr's own
  parsers.
- **rust-analyzer**: it would keep using real cargo.

## Next steps

In order, stopping when the gain runs out:

1. Turn on `build-analysis` and see how much time goes to rebuilding crates
   whose inputs didn't change.
2. Try workspace feature unification in ratatoskr and jaerlogg.
3. Cache registry dependencies through the existing rustc wrapper, with cargo
   in charge. Leave out build scripts, proc macros and their dependents.
4. Build a shadow executor from `--unit-graph` and compare its results with
   cargo's before it decides any check.

If upstream's per-user cache arrives first, steps 3 and 4 lose most of their
value.
