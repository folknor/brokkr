# Cargo config on nightly

Which cargo settings to turn on across our hosts and projects, as of
2026-12-25. It covers what we set today, what to add globally, what to try in
one project, and what to skip. The wider research is in
`notes/cargo-alternatives.md`.

Nothing here has been tried yet. Descriptions come from cargo's docs; expected
gains are guesses until measured.

## Toolchain

Bump past `nightly-2026-12-05` first. We checked the cargo revision inside
that nightly against cargo's current docs:

- `shared-object-storage` is missing. It merged on 2026-12-07.
- `mem-stats` still needs `-Zmem-stats`. In newer nightlies, peak memory is a
  stable part of `--timings`.
- Every flag in the global config below exists in both.

## What we set today

The global `~/.cargo/config.toml` on `bygg` has:

- `-Zthreads=16`, `-Ctarget-cpu=native` and the wild linker
- `jobs = 12` and the brokkr rustc guard as `rustc-wrapper`
- `debug = "line-tables-only"` for the dev profile

It has no `[unstable]` table. Among the projects, only broadarrow has one, for
workspace feature unification.

A profile in a config file overrides `Cargo.toml`. The global `debug` value
therefore beats the `debug = 1` in ratatoskr's dev profile.

## Global config to add

Merge this into `~/.cargo/config.toml` on every host:

```toml
[unstable]
build-analysis = true
profile-hint-mostly-unused = true
hint-min-opt-level = true

[build.analysis]
enabled = true

[profile.dev.package."*"]
debug = false
```

### build-analysis

Cargo logs timings and the reason for each rebuild to `~/.cargo/log`. Read
the logs with `cargo report sessions`, `cargo report timings` and
`cargo report rebuilds`, each with `-Zbuild-analysis` if the config doesn't
set it. This is the measurement the other choices depend on.

- The logs have no rotation yet, so watch the directory's size.
- The tracking issue mentions a run ID added to `--message-format=json`
  output. brokkr parses that stream, so run `brokkr check` on one host first.

### No debug info for dependencies

`debug = false` under `[profile.dev.package."*"]` is stable. Dependencies
compile and link with less debug info. Backtraces lose file and line numbers
inside dependencies and keep them for our own crates. The change causes one
full rebuild per target directory.

### hint-min-opt-level

A crate can declare the lowest optimization level it should be built at, and
cargo raises a lower profile level to match. That can replace overrides we
repeat by hand:

| Crate | Level today | Set in |
|---|---|---|
| `roest` | 3 | roest, fylgja, natle |
| `roest-whisper` | 3 | roest, fylgja, natle |
| `straumr-tls` | 2 | whistle |
| `mzstd` | 2 | whistle |

Each crate gets a table like this in its own `Cargo.toml`:

```toml
[hints]
min-opt-level = 3
```

Then remove the overrides from the projects that use it. Three limits apply:

- An explicit `opt-level` in a `package` table wins over the hint, `"*"`
  included. ratatoskr and straumr set `"*"` to 2.
- The hint doesn't reach the crate's own dependencies.
- Without the flag, cargo warns and ignores the hint, so every host needs the
  global config before the overrides go.

### profile-hint-mostly-unused

Marks a dependency as mostly unused, so rustc puts off compiling items nobody
calls. The global flag only allows the setting; nothing changes until a
crate's author or our profile marks a crate:

```toml
[profile.dev.package.wgpu]
hint-mostly-unused = true
```

Candidates are `wgpu`, `naga` and `ash` in ratatoskr and jaerlogg. The hint
slows a build down when the crate is in fact well used, so time each one.

## Try in one project

These need a trial before wider use.

### Workspace feature unification

One feature set per dependency, whichever packages you select, so switching
between `-p` selections stops rebuilding shared dependencies. Add this to the
project's `.cargo/config.toml`, as broadarrow does:

```toml
[unstable]
feature-unification = true

[resolver]
feature-unification = "workspace"
```

Start with ratatoskr and jaerlogg, which have the largest lockfiles. Keep it
out of the global config: it can hide a feature a crate forgot to declare. A
brokkr sweep with `feature_unification = "package"` catches that, and its pin
outranks the project's config.

### Cranelift

A codegen backend that favours compile speed over generated code quality. It
could shorten dev builds of unoptimized crates.

- Install the `rustc-codegen-cranelift-preview` component first.
- Enable `codegen-backend = true` under `[unstable]`, then set
  `codegen-backend = "cranelift"` in a dev profile.
- piners and pbfhogg run tests at `opt-level = 1`, so they are poor first
  candidates.
- Run the whole test suite before trusting it.

### checksum-freshness

Cargo compares file contents instead of modification times, so touching a file
without changing it causes no rebuild. Set `checksum-freshness = true` under
`[unstable]` and `fingerprint = "content"` under `[build]`.

- Files watched by build scripts still use modification times.
- brokkr's rustdoc phase stamps modification times to keep doc units fresh.
  Test that phase before using this with brokkr.

## Not about speed

These are worth having for other reasons:

- **`global-min-publish-age = "3 days"`** under `[registry]`: stable. Cargo
  ignores newer releases unless the lockfile already has them. It would also
  delay our own fresh releases, and `ccu -u` could pick a version cargo then
  refuses. Check both first.
- **Peak memory in `--timings`**: `jobs = 12` rests on an estimate of about
  1.5 GB per heavy rustc. Measure a full ratatoskr build and set `jobs` from
  the result.
- **`trim-paths = "object"`** in release profiles: stable. Keeps home
  directory paths out of shipped binaries. It might also make `--commit`
  benchmarks fairer, since the worktree path no longer reaches the binary.

## Skip

- **`fine-grain-locking`**: brokkr's stray reaper finds cargos by the
  directory lock this feature changes.
- **`shared-object-storage`**: saves disk only, and would use hardlinks on
  ext4. `bygg` has about 1 TB free.
- **`embed-metadata=no`**: already the default on nightly.
- **`gitoxide`, `build-std`, `host-config`**: no clear gain for our setup.

## Order of work

1. Bump the nightly on every host.
2. Enable only `build-analysis` on `bygg` and run `brokkr check`.
3. Work normally for a few days, then read `cargo report rebuilds`.
4. Add the rest of the global config, one change at a time.
5. Try the per-project features where the rebuild reasons point to them.
