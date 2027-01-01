//! Clap command and argument definitions.
//!
//! Every subcommand with arguments gets its own `#[derive(Args)]` struct,
//! named `VariantCmd` after its variant, never inline fields in a struct
//! variant. With inline variants the one enum-level function clap generates
//! builds every argument of every subcommand; its unoptimized frame was
//! estimated above 2 MB by clippy's `large_unopt_stack_frames`, and building
//! the command tree overflowed a libtest thread's 2 MiB stack. With separate
//! structs each `Args` impl builds its own arguments in its own frame.

use super::validation::{
    parse_param_filter, validate_env_kv, validate_key_value_filter, validate_since,
    validate_test_name,
};
use clap::{ArgGroup, Args, Parser, Subcommand};

/// Version banner: semver plus the short git hash (with a `-dirty` suffix for
/// an unclean tree) and the UTC build time, stamped at compile time by
/// `build.rs`. e.g. `0.1.0 (abc123def 2026-07-12 12:34:56 UTC)`. The first
/// line `--version` prints (`crate::version_cmd`), which answers the flag
/// before clap parses; clap keeps it for the flag's place in help.
pub(crate) const LONG_VERSION: &str = env!("BROKKR_LONG_VERSION");

brokkr_policy::declare! {
    pub(crate) CLI_DEFAULT_POLICIES in "src/cli/schema.rs" {
        /// `brokkr outline --depth` when the flag is absent; clap renders it in the
        /// help text, so the doc comment does not repeat it.
        const DEFAULT_OUTLINE_DEPTH: Count(usize) = 4;
        "Litehtml outline depth" => "outline --depth";
        const DEFAULT_RESULTS_LIMIT: Count(usize) = 20;
        "Results listing count" => "results -n";
        const DEFAULT_HISTORY_LIMIT: Count(usize) = 25;
        "History listing count" => "history -n";
    }
}

#[derive(Parser)]
#[command(name = "brokkr", about = "Shared development tooling", version = LONG_VERSION)]
#[command(arg = directory_option())]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

/// `-C DIR`, for clap's help and its error on a missing DIR. Startup takes the
/// option off argv and acts on it before clap parses
/// (`crate::startup::enter_directories`), so no parsed value exists to read.
fn directory_option() -> clap::Arg {
    clap::Arg::new("directory")
        .short('C')
        .value_name("DIR")
        .help(
            "Run as if brokkr had been started in DIR. Goes before the command; \
             each further -C is relative to the one before",
        )
}

// What `check --textlint` / `--script` refuse: everything that shapes the build,
// certifies a run, or runs a phase the selection skips.
const SELECTION_CONFLICTS: [&str; 10] = [
    "features",
    "no_default_features",
    "package",
    "profile",
    "gate",
    "force_rust",
    "json",
    "timings",
    "commands",
    "args",
];

// What `check --audit` refuses: it runs no phase, so every flag that acts on a
// run (timing, logging, a verdict trailer, a selection). The flags
// that shape a run - profile, gate, features, `-p`, `--force-rust`, forwarded
// args - are accepted: they name the check the audit's plan explains.
const AUDIT_CONFLICTS: [&str; 6] = [
    "graph",
    "json",
    "timings",
    "commands",
    "textlint_names",
    "script_names",
];

// What `check --graph` refuses: it describes the configured sweeps, so every
// flag that shapes a run or acts on one.
const GRAPH_CONFLICTS: [&str; 14] = [
    "features",
    "no_default_features",
    "package",
    "group",
    "alone",
    "profile",
    "gate",
    "force_rust",
    "json",
    "timings",
    "commands",
    "textlint_names",
    "script_names",
    "args",
];

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Run the convention checks, clippy, rustdoc and tests
    #[command(
        display_order = 0,
        long_about = "\
Phases in order: the convention checks (gremlins, header, textlint,
manifest, script checks, dependency rules, publish cycle), then clippy,
rustdoc and tests - plus coverage, member-check and fixture-lint where the
profile and config ask for them. A failing phase stops the run before the next one
starts. For a test name use `brokkr test -p PKG NAME` (omit -p PKG if the
project sets a default package). To run other phases too, use
`brokkr check -p PKG -- NAME` only if every selected sweep has a match.
Put NAME before any second `--`. Arguments after that separator go to
libtest and nextest sweeps refuse them.

Output (default text mode, no flags):
  - Gremlins: every check first rewrites the ones with a built-in
    replacement in place and names the files. What is left prints one line
    per banned codepoint or invalid UTF-8 byte. Opt out in `[gremlins]`.
  - Clippy and rustdoc: one line per diagnostic in the form
    `error[CODE] file:line:col message`. Cargo runs with
    `--message-format=json` so every diagnostic carries its lint code,
    not just the first occurrence per rule.
  - Tests: one line per failure on failure, compact summary on pass.
    The run ends with the whole message of every failed test.
    Never capped - every failing test in every suite is listed.

Which diagnostics are shown (every diagnostic phase):
  1. Everything is an error, except a warning from a dependency outside
     the workspace, which neither fails nor prints.
  2. Errors in files with unstaged changes (git diff, plus untracked
     files) come first; the rest follow. Diagnostics are sorted by
     (lint code, file, line) so every hit of a rule clumps together.
  3. Nothing is capped: every error is printed, every time.

Examples:
  brokkr check                                     # configured checks and test sweeps
  brokkr check -- --test read_paths                # run one test file
  brokkr check -- --bin app NAME                   # filter one binary by test name
  brokkr check -- --test read_paths -- --ignored   # libtest only, ignored tests
  brokkr check --no-default-features               # check without default features
  brokkr check --features commands                 # check with specific features
  brokkr check --package pbfhogg-cli               # check only the CLI crate
  brokkr check -p crate-a -p crate-b               # check two crates
  brokkr check --package pbfhogg-cli -- --test cli # one test file in the CLI crate

In depth: `brokkr man check` (one section at a time, e.g. `man check clippy`)."
    )]
    Check(CheckCmd),
    /// Find shorter checks and explain command times and rebuilds.
    Profiling(ProfilingCmd),
    /// Show this project's check runtime history by host.
    CheckHistory(CheckHistoryCmd),
    /// Run ONLY the clippy phase against an ad-hoc target (investigative).
    #[command(
        display_order = 0,
        long_about = "\
Run ONLY clippy - no gremlins/style/textlint/manifest/dependency/test.
An investigative probe, not a gate: it allows a real `--all-features` and
free feature sweeps a `[[check]]` gate never would, run under brokkr's env
and toolchain discipline (disable_toolchain honoured, [[check]] env applied,
global lock held) so a differential lint hunt no longer forces raw
`cargo +nightly clippy` (which drops HIGH_PRECISION=1 and the toolchain pin).

Two modes:
  - Ad-hoc: `-p` (repeatable) + `--all-features` / `--features` /
    `--no-default-features`. Env is the union of every [[check]] entry's env
    (a project invariant a probe must not drop); a key two entries set to
    different values is a config error unless `--env` picks one.
  - `--sweep NAME`: borrow one [[check]] or [[lint_sweep]] entry's
    packages/features/env/target verbatim, whatever its `when`.

`--env KEY=VALUE` (repeatable) overrides either env source and wins last.
Output matches `brokkr check`'s clippy phase: one uncapped line per
diagnostic.
Exit 0 iff zero diagnostics; 1 on any lint or build error.

Examples:
  brokkr clippy                              # default selection, default features
  brokkr clippy -p mycrate --all-features    # one crate, all features
  brokkr clippy --features a,b -p mycrate    # a virtual workspace needs -p
  brokkr clippy --sweep ffi                  # replay the 'ffi' [[check]] entry
  brokkr clippy --sweep ffi --env HIGH_PRECISION=0
  brokkr clippy -p mycrate --lib             # lib-only lint surface (cfg(test) dead code)

In depth: `brokkr man clippy`."
    )]
    Clippy(ClippyCmd),
    /// Run `cargo fmt`. All arguments are forwarded raw.
    #[command(display_order = 0)]
    Fmt(FmtCmd),
    /// Run a configured program, bin or executable example.
    ///
    /// Targets are discovered from cargo metadata across the whole workspace:
    /// every bin and every example is runnable by its target name. The bare
    /// form runs `[bin] default` (or the sole runnable); with several
    /// candidates and no default it lists them. Trailing arguments are
    /// forwarded raw to the program after `--`. Flags for brokkr
    /// (`--debug`/`--release`, `--features`) go before the name.
    ///
    /// A configured program forwards everything after its name to the
    /// program. See `[program.NAME]` in `brokkr man config program`.
    ///
    /// In depth: `brokkr man run`.
    #[command(display_order = 0)]
    Run(RunCmd),
    /// Serve a program, bin or example in the background, without the lock.
    ///
    /// Bare lists the live serves, all projects. `serve TARGET` builds it as
    /// `run` would (same flags, `--with` included); a configured command
    /// program needs no build and runs in place. Either replaces a serve of the
    /// same name in this project, starts it detached under a brokkr
    /// supervisor and returns. The global lock is then released.
    /// Script-bench runs and `brokkr crit` baseline sampling refuse while a
    /// serve is live. Other commands that take the lock proceed with a
    /// warning. `--stop` stops a serve.
    ///
    /// In depth: `brokkr man serve`.
    #[command(display_order = 0)]
    Serve(ServeCmd),
    /// Bring a declared development stack up, restart it or take it down.
    ///
    /// A stack (`[stack.NAME.MEMBER]` in brokkr.toml) runs once steps and
    /// serves in order. Bare lists every stack of this user, all projects,
    /// with each member's state and the `key:KEY` selector that reaches a
    /// stack whose checkout or config is gone. `up`, `restart` and `start`
    /// build under the lock, and only `start` turns on a member declared
    /// optional; `down` and `stop` take only the stack's own lock, read no
    /// config, and `down` cancels an operation in flight.
    ///
    /// In depth: `brokkr man stack`.
    #[command(display_order = 0)]
    Stack(StackCmd),
    /// Build one bin or example target and print a stable path to it.
    ///
    /// Resolves NAME to a Cargo target, builds it under the lock, copies
    /// the executable to `.brokkr/artifacts/<xxh128>/<name>` and prints that
    /// path - the only line on stdout; all narration goes to stderr. The copy
    /// never changes under a later build, so a script can run it as long as
    /// it likes: `bin=$(brokkr build dellingr --release)`. A name that does
    /// not pick one target is an error, not an index.
    ///
    /// In depth: `brokkr man run`.
    #[command(display_order = 0)]
    Build(BuildCmd),
    /// Install the project's binaries (`cargo install --path ...`).
    ///
    /// Installs the packages named by `[bin] install`, then the bin-carrying
    /// members `[bin] install_paths` selects, less `[bin] install_except`;
    /// or the workspace's sole bin-carrying package when neither selects
    /// anything. `[bin] debug =
    /// true` installs with `--debug` and `[bin] profile` with `--profile`;
    /// `--debug`/`--release`/`--profile` override them.
    ///
    /// Installs with `--locked`, so what ships is what `check` validated.
    /// `--unlocked` restores cargo's default re-resolution.
    ///
    /// Then runs the project's `[[install]]` steps in order: `copy` publishes
    /// a file or directory brokkr owns exclusively, `run` a shell command.
    ///
    /// In depth: `brokkr man run`.
    #[command(display_order = 0)]
    Install(InstallCmd),
    /// List Rust source files above a line-count threshold.
    ///
    /// Scans tracked and untracked-not-ignored `.rs` files and prints those
    /// with more than THRESHOLD lines, largest first. Counts lines by LF and
    /// includes a final unterminated line. Reports incomplete reads once.
    #[command(display_order = 0)]
    Wc(WcCmd),
    /// Read the bundled documentation (`brokkr man` lists the topics).
    ///
    /// The `docs/**.md` files are compiled into the binary and rendered to the
    /// terminal. The list leaves out other projects' topics, and project-agnostic
    /// ones (such as check, clean, crit, config and measure) are listed
    /// everywhere. Every topic opens by name in any tree. A long topic lists its
    /// sections instead of dumping the file: `brokkr man conventions script_check`
    /// reads one, `--full` reads the lot.
    #[command(display_order = 0)]
    Man(ManCmd),
    /// Run a criterion bench target, or compare two stored baselines.
    ///
    /// Bare lists the workspace's bench targets. A measuring run saves a
    /// baseline named for the commit; `--compare A B` diffs two stored
    /// baselines without sampling anything.
    ///
    /// In depth: `brokkr man crit`.
    #[command(display_order = 0)]
    Crit(CritCmd),
    /// Run a script bench (`[bench.NAME]` in brokkr.toml) and store its run.
    ///
    /// Bare lists the benches. brokkr's options go before NAME; everything
    /// after NAME belongs to the bench (`NAME --help` describes it). Every
    /// attempted run is stored in the per-user bench store, which `brokkr
    /// results` reads.
    ///
    /// In depth: `brokkr man bench`.
    #[command(display_order = 0)]
    Bench(BenchCmd),
    /// Audit Cargo.lock for dependency smells (duplicate versions, etc.).
    ///
    /// Phase-based; each phase emits zero or more findings. Duplicate-version
    /// findings include blame attribution (which direct dependency anchors
    /// an old version).
    ///
    /// --metadata stands in for `cargo metadata --no-deps`, and --package-list
    /// for `cargo package --list`.
    ///
    /// In depth: `brokkr man deps`.
    #[command(display_order = 0)]
    Deps(DepsCmd),
    /// Show host facts, tool versions and the project config, if any
    ///
    /// Show the brokkr.toml path and project name. If neither the working
    /// directory nor its parent has a brokkr.toml, print "project cfg: none found"
    /// and exit successfully. A config that fails to load is still an error.
    #[command(display_order = 1)]
    Env(EnvCmd),
    /// Query benchmark results
    #[command(
        display_order = 3,
        long_about = "\
Query this project's script-bench runs in the bench store: the configured
results server, else the per-user bench.db.

Examples:
  brokkr results                                    # last 20 runs
  brokkr results --command read                     # last 20 of benches matching 'read'
  brokkr results 0b74fb6f                           # look up by UUID prefix
  brokkr results --commit a65a                      # filter by commit prefix
  brokkr results --command check                    # substring: check-refs, check-ids, ...
  brokkr results --param dataset=denmark            # runs with that param
  brokkr results --command cat --param dataset=eu   # combine filters
  brokkr results --compare a65a 911c                # compare two commits
  brokkr results --compare a65a 911c --command cat  # compare, filtered
  brokkr results --retire old-cat --reason \"replaced by cat\"  # hide a bench's runs
  brokkr results --unretire old-cat                 # show them again
  brokkr results --invalidate 3f2a --reason \"noisy host\"  # hide one run
  brokkr results --revalidate 3f2a                  # undo that
  brokkr results --rename cat concat                # cat's runs list as concat
  brokkr results --rename concat cat                # undo that
  brokkr results --hidden                           # list hidden runs too

In depth: `brokkr man results`."
    )]
    // A mark is a write, one per command, and no query option means anything
    // to it.
    #[command(group(
        ArgGroup::new("mark")
            .args(["retire", "unretire", "invalidate", "revalidate", "rename"])
            .multiple(false)
            .conflicts_with_all([
                "query", "commit", "compare", "command", "env", "param", "grep", "grep_v",
                "limit", "top", "hidden", "invocation",
            ])
    ))]
    // The marks that carry a reason.
    #[command(group(ArgGroup::new("reasoned").args(["retire", "invalidate"])))]
    Results(ResultsCmd),
    /// Query sidecar /proc timelines, markers, and phase summaries
    #[command(
        display_order = 4,
        long_about = "\
Query sidecar data from script-bench runs. Use `brokkr results` to find a
UUID prefix. Supply the prefix or use `--compare UUID_A UUID_B`.

`--run N|all` selects iterations and `--child N` selects a child. The
default iteration is the result's iteration, or the last iteration if the
run has no result.

Examples:
  brokkr sidecar <uuid>                               # per-phase summary (default view)
  brokkr sidecar <uuid> --human                      # same, as a fixed-width table
  brokkr sidecar <uuid> --samples                     # raw /proc sample stream (JSONL)
  brokkr sidecar <uuid> --samples --phase STAGE2      # samples within a marker phase
  brokkr sidecar <uuid> --markers                     # raw marker events (JSONL)
  brokkr sidecar <uuid> --durations                   # START/END pair timings
  brokkr sidecar <uuid> --counters                    # application counters
  brokkr sidecar <uuid> --stat rss                    # min/max/avg/p50/p95 for a field
  brokkr sidecar --compare a65a 911c                  # two results, phase-aligned

In depth: `brokkr man measure`.",
        group(ArgGroup::new("sample_view").args(&["samples", "stat"]).multiple(false)),
        group(ArgGroup::new("phased_view").args(&["samples", "stat", "counters"]).multiple(false)),
        group(ArgGroup::new("counter_view").args(&["counters"])),
    )]
    Sidecar(SidecarCmd),
    /// Clean build artifacts and scratch data.
    ///
    /// Removes only what brokkr created, identified by a brokkr-designated
    /// directory or a constructed canonical name. Stored history (history.db,
    /// the retired results.db and sidecar.db, and a gate.db left in
    /// `.brokkr/ratatoskr/`) is permanently out of scope.
    ///
    /// In depth: `brokkr man clean`.
    #[command(display_order = 5)]
    Clean(CleanCmd),
    /// Show lock status, or run any command under the lock (`lock run -- COMMAND`)
    ///
    /// Bare sums up the holder, the queue and the live serves. `--full` adds
    /// the holder's processes and a row per queued command. `--json` prints the holder and the queue as one JSON object. `--live`
    /// keeps running and prints a JSON line for each change.
    ///
    /// In depth: `brokkr man lock-run`, and `brokkr man hygiene lock`.
    #[command(display_order = 6)]
    Lock(LockCmd),
    /// List eligible cargo-family processes running outside brokkr (--kill reaps them)
    #[command(
        display_order = 6,
        long_about = "\
List eligible same-user cargo-family processes (cargo, rustc, rustdoc,
clippy-driver, build scripts) across the visible PID namespace, with the
process that started each one.

--kill sends SIGKILL to the listed processes and eligible descendants,
leaves first, and exits 1 if one could not be signalled. rust-analyzer,
cargo metadata and formatters are spared. A locked brokkr command reaps
on its own only strays that hold its build directories or the compile
lease; this host-wide form is by hand."
    )]
    Strays(StraysCmd),
    /// Manage the rustc-wrapper fence that blocks cargo outside brokkr while the lock is held
    #[command(
        display_order = 6,
        long_about = format!("\
Manage the rustc-wrapper fence (`{guard}`).

When cargo selects the enrolled `build.rustc-wrapper` in its home config,
the guard checks each rustc invocation. BROKKR_CARGO=1 passes, and so does
a capability from the current hold. Otherwise a held brokkr lock refuses
the compile with exit 1, before anything builds. Admitted compilation holds
a shared lease on ~/.brokkr/compile.lock, which a new hold drains before
it measures.
The stray reap removes blocking offenders after the fact - this prevents them.

The guarantee is conditional: it covers compilation that participates in
the lease protocol. Overrides can select a different wrapper. A guard that
cannot reach compile.lock can overlap measured work.

Bare shows enrollment and the wrappers cargo selects from the current
directory and environment. --install needs a UTF-8 path to the guard and refuses
to overwrite a foreign wrapper such as sccache. --remove unsets it.
Enrollment invalidates cargo's compile fingerprint once per target dir.",
            guard = crate::build_info::companions::GUARD,
        )
    )]
    Guard(GuardCmd),
    /// Sync and trim filesystems under the lock (FITRIM, ext4), through the installed helper
    #[command(
        display_order = 6,
        long_about = format!("\
Sync and trim each filesystem holding a PATH, one at a time, under the
brokkr lock, so no bench measures while a trim runs. Each PATH is a
directory on ext4; with none, the project's resolved scratch directory,
else the current directory. Every PATH is checked before the first trim.

The privileged step is the {fstrim} helper, installed once
root-owned with cap_sys_admin at {fstrim_path}. No
sudo or polkit is involved. The free-space gate does not apply.

In depth, including the install: `brokkr man fstrim`.",
            fstrim = crate::build_info::companions::FSTRIM,
            fstrim_path = crate::build_info::companions::FSTRIM_PATH,
        )
    )]
    Fstrim(FstrimCmd),
    /// Stop this project's brokkr commands: the queued ones and the lock holder
    #[command(
        display_order = 6,
        long_about = "\
Stop this project's brokkr commands: cancel the ones queued for the lock,
then ask the lock holder to wrap up cleanly when it is this project's.

The scope is the project key in brokkr.toml, so another checkout or a
--commit worktree of the same project is the same scope. Without a
brokkr.toml the scope is this state root's unconfigured commands; with a
brokkr.toml that does not load, bare kill refuses. --project NAME takes
another project's commands, --all every project's. A holder outside the
scope is left alone, and kill names it and the form that would stop it.

A queued command is cancelled through its queue record, without a
signal: it gives up its wait, never runs, and exits 130. It covers every
command that had printed its wait line before kill started.

Default for the holder: it is asked over its control socket and sends
itself SIGTERM. During a run, brokkr forwards SIGTERM to its direct child
and waits up to 1.5s before SIGKILLing it. Plain run and run --commit
launch through cargo. With --with, the child is the outer snapshot.
Run descendants receive no direct signal from brokkr. Bench children
receive SIGTERM as a process group. The group receives SIGKILL after
the leader exits or 1.5s passes.
This gives a directly run program a bounded graceful stop; completion
of shutdown output is not guaranteed.

Brokkr discards the stopped attempt's own scratch output and releases
the lock. No project clean follows, so diagnostics and kept run
directories stay.

--hard: sends SIGKILL to an in-scope holder and its descendants
without any cleanup. Use when the default path is wedged; follow up
with `brokkr clean` manually. Queued commands are cancelled the same
way with or without it.

A `brokkr serve` server is not the lock holder once its start has
returned, so kill does not stop it; it lists the scope's live serves
as left running, each with the `brokkr serve --stop` that stops it
(SIGTERM to its process group, its grace, then SIGKILL). A serve
still starting holds the lock and is stopped like any holder.

Exits 0 when everything in scope was stopped or cancelled, including
when nothing was; 1 when a stop failed, or a holder or queued command
could not be placed in or out of the scope."
    )]
    Kill(KillCmd),
    /// Browse command history
    #[command(
        display_order = 7,
        long_about = "\
Browse the global command history log in brokkr's XDG data directory.

brokkr tries to record timing and exit status after dispatch. Early exits
such as help and version skip recording. So do history, check-history,
profiling show, check --audit, clean dry runs, lock status, kill and guard inspection.

Each line
starts with the entry's id, which `brokkr history <id>` takes. Timestamps
are UTC, and so are the --since/--until dates they are compared against.

Examples:
  brokkr history                        # last 25 entries
  brokkr history 1234                   # detail view for a single entry
  brokkr history -n 50                  # last 50
  brokkr history --all                  # everything
  brokkr history --command bench        # filter by command substring
  brokkr history --project pbfhogg      # filter by project
  brokkr history --failed               # only non-zero exit
  brokkr history --status 130           # filter by exit code (e.g. 130 = interrupt)
  brokkr history --since 2026-03-01     # from date (YYYY-MM-DD)
  brokkr history --until 2026-03-05     # through the end of that day
  brokkr history --slow 10000           # commands that took >10s"
    )]
    History(HistoryCmd),
    /// Run visual tests against reference artifacts.
    ///
    /// In depth: `brokkr man visual`.
    #[command(display_order = 50)]
    Visual(VisualCmd),
    /// Run the cargo tests matching a name (release by default; --debug for dev)
    ///
    /// Every test harness of the package holding a match runs, each as its
    /// own process after one build, so a failing or crashing harness never
    /// hides the ones after it; every failure is listed, tagged with its
    /// harness.
    /// Matching tests run one at a time: always --include-ignored,
    /// --nocapture and --test-threads=1. A profile's `test_threads` does not
    /// apply.
    /// Adds --release unless dev profile is selected. Profile precedence,
    /// per sweep: `--debug` / `--release` on the CLI, then the sweep's
    /// `[[check]] profile`, then `[test] debug` in brokkr.toml (default
    /// release). A sweep with `profile_required` is left out of a run whose
    /// flag asks for the other profile, rather than overridden.
    /// Sweep selection follows the configured profile or [[check]] entries,
    /// and defaults to one --all-features sweep when none are configured.
    /// Streams the test's own stdout/stderr live and prints a [test]
    /// PASS/FAIL footer with wall time per harness that ran it. Libtest's own framing
    /// (`running N tests`, `test foo ... ok`) is dropped - the test's
    /// output is the signal.
    ///
    /// The package passed to `cargo test -p` is resolved in order:
    ///   1. `-p/--package` on the command line
    ///   2. `[test] default_package` in brokkr.toml
    ///   3. The detected project's built-in package default, if it has one
    ///
    /// Projects without any of these (e.g. a workspace) must pass -p.
    ///
    /// Env vars exported to the test process:
    ///   BROKKR_TEST_BIN_DIR=<target>/{release,debug} - directory of any
    ///     `build_packages` artefacts rebuilt for this sweep. Tests that
    ///     spawn the just-rebuilt binary should read this rather than
    ///     guessing via `cfg!(debug_assertions)` (which lies under
    ///     `[profile.test]` overrides). Tracks --debug.
    ///
    /// Without a name, `brokkr test -p PKG` runs every test of the package
    /// the way `brokkr check -p PKG` does, and none of check's other phases:
    /// the same sweeps, filters and dev builds, ignored tests left out, and
    /// output shown for failures only. Of the flags it takes --timings.
    ///
    /// Example:
    ///   brokkr test -p calendar
    ///   brokkr test merge_basic_create_modify_delete_uring
    ///   brokkr test -p calendar extract_tag_value_flattens_nested_text
    ///   brokkr test roundtrip_uring_tiny_output -N 5
    ///   brokkr test some_unit_test --debug
    ///
    /// In depth: `brokkr man test`.
    #[command(display_order = 10)]
    Test(TestCmd),
    /// List fixtures/snapshots and approval state
    #[command(display_order = 50)]
    List,
    /// Record current output as accepted baseline (requires clean git tree)
    #[command(display_order = 50)]
    Approve(ApproveCmd),
    /// Show detailed results for a past run
    #[command(display_order = 50)]
    Report(ReportCmd),
    /// Show current state of all fixtures/snapshots
    #[command(name = "visual-status", display_order = 50)]
    VisualStatus,

    // ----- litehtml-only commands (display_order = 51) -----
    /// Normalize raw email HTML into a self-contained fixture
    #[command(display_order = 51)]
    Prepare(PrepareCmd),
    /// Extract a sub-fixture from a prepared HTML file
    #[command(name = "html-extract", display_order = 51)]
    HtmlExtract(HtmlExtractCmd),
    /// Print structural outline of a prepared HTML file
    #[command(display_order = 51)]
    Outline(OutlineCmd),
}

// ---------------------------------------------------------------------------
// Per-command arguments: each subcommand's clap builder and extractor run
// in their own frame rather than inline in `Command`'s generated functions.
// ---------------------------------------------------------------------------

// `brokkr check`'s arguments; see `Command::Check`.
#[derive(Args, Default)]
pub(crate) struct CheckCmd {
    /// Cargo features to enable
    #[arg(long, value_delimiter = ',')]
    pub(crate) features: Vec<String>,

    /// Disable default Cargo features
    #[arg(long)]
    pub(crate) no_default_features: bool,

    /// Target specific workspace packages (repeatable). Each sweep runs
    /// the subset its config admits; packages a sweep rules out are
    /// dropped with a note, and a sweep admitting none is skipped.
    #[arg(long, short)]
    pub(crate) package: Vec<String>,

    /// Check that the packages given with `-p` work together with no help from
    /// the rest of the workspace. Runs one sweep of exactly them, in place of
    /// the configured ones, with the features given by `--features`.
    #[arg(long, requires = "package", conflicts_with_all = ["alone", "profile", "gate"])]
    pub(crate) group: bool,

    /// Check that each package given with `-p` works without its siblings: like
    /// `--group`, with a build of its own for each.
    #[arg(long, requires = "package", conflicts_with_all = ["profile", "gate"])]
    pub(crate) alone: bool,

    /// Validation profile from `[test.profiles]` in brokkr.toml.
    /// Selects sweeps, libtest filters (--include-ignored, --skip,
    /// --test-threads, etc.), and env vars for the test phase.
    /// Falls back to `[test] default_profile` if unset, then to
    /// today's single-sweep behaviour. Conflicts with `--features` /
    /// `--no-default-features` (those override the sweep set).
    #[arg(long, conflicts_with_all = ["features", "no_default_features"])]
    pub(crate) profile: Option<String>,

    /// Run the gate profile named by `[test] gate_profile` (validated
    /// at load time to certify "complete"). The stable pre-commit
    /// invocation: docs and hooks can say `brokkr check --gate` and
    /// survive profile renames. Conflicts with every flag that would
    /// narrow the run.
    #[arg(long, conflicts_with_all = ["profile", "features", "no_default_features", "package"])]
    pub(crate) gate: bool,

    /// Run the Rust phases (clippy, tests) even when the working tree
    /// holds nothing but markdown edits. Without it, such a tree runs
    /// the gremlins, textlint, bench and script_check phases only -
    /// documentation cannot change how the code builds, so clippy and
    /// the tests would be re-proving what the last full run already
    /// established on the same code. Implied by `--gate`, by a
    /// profile, and by any flag that shapes the build.
    #[arg(long)]
    pub(crate) force_rust: bool,

    /// Append one machine-readable summary line (a JSON object) as
    /// the last line of stdout: `schema`, `certifies`, `verdict`,
    /// `profile`, `sweeps`, `failed_phase`, `termination`, and under a
    /// complete profile `policy_coverage` and `execution_accounting`,
    /// then `elapsed_ms`. The object is versioned (`schema`) and
    /// additive within a version - consumers must tolerate unknown
    /// fields. Human output is unchanged; parse the final stdout line.
    #[arg(long)]
    pub(crate) json: bool,

    /// After the check is otherwise done, print every test that ran in
    /// descending order by wall-clock time. Build time is excluded - timing
    /// starts when libtest emits the per-test start marker, or on a nextest
    /// sweep when the test's process starts.
    #[arg(long)]
    pub(crate) timings: bool,

    /// Log the full `cargo clippy` / `cargo test` command for every
    /// sweep instead of the collapsed `<phase> <name>: <shape>` form.
    /// The default collapses because the command is mostly profile
    /// boilerplate repeated identically per sweep. A failing sweep's
    /// command also prints beside its diagnostics; without the flag it
    /// goes to the run log.
    #[arg(long)]
    pub(crate) commands: bool,

    /// Run only the named `[[textlint]]` rule (repeatable, or
    /// comma-separated), skipping every other phase. For iterating on
    /// one failing rule - the run is not a gate, so it refuses every
    /// flag that shapes or certifies one. Combines with `--script`.
    /// The run gets up to 10s to finish without waiting when another
    /// command holds the lock.
    #[arg(long = "textlint", value_name = "NAME", value_delimiter = ',',
        conflicts_with_all = SELECTION_CONFLICTS)]
    pub(crate) textlint_names: Vec<String>,

    /// Run only the named `[[script_check]]` entry (repeatable, or
    /// comma-separated), whatever its stage or `when`, skipping every
    /// other phase.
    /// For iterating on one failing script - not a gate. Combines with
    /// `--textlint`. When another command holds the lock, the run gets up
    /// to 10s to finish without waiting, unless an entry needs the lock
    /// (`brokkr man conventions script_check-needs_lock`).
    #[arg(long = "script", value_name = "NAME", value_delimiter = ',',
        conflicts_with_all = SELECTION_CONFLICTS)]
    pub(crate) script_names: Vec<String>,

    /// Explain the check plan and report configuration findings. Runs no
    /// check phases or builds. May query Git, Cargo metadata, and compiler
    /// target information. The plan covers the profile, lanes and their
    /// shapes, each phase's disposition and textlint rule file counts. The
    /// findings cover dead selector globs, `[[check]]` entries no profile references,
    /// `[[dependency_rule]]` and `[[quarantine]]` package selectors
    /// naming no workspace package, `allow_exact` paths that are absent.
    /// Accepts the flags that shape a run. Exits 0
    /// whatever it finds.
    #[arg(long, conflicts_with_all = AUDIT_CONFLICTS)]
    pub(crate) audit: bool,

    /// Print what each configured sweep builds and stop: for clippy, rustdoc,
    /// the tests and the doctests, every crate with its features and what it
    /// depends on, and the programs that would run. Compiles nothing. The
    /// output has no paths or hashes, so two versions of a config or a
    /// workspace can be compared with `diff`.
    #[arg(long, conflicts_with_all = GRAPH_CONFLICTS)]
    pub(crate) graph: bool,

    /// Raw arguments forwarded to the test phase. Tokens before a
    /// literal `--` are passed to `cargo test` (before cargo's own
    /// `--`); tokens after the second `--` are passed to libtest
    /// (after brokkr's default `--test-threads=1`, which a profile's
    /// `test_threads` replaces). Examples:
    /// `brokkr check -p PKG -- NAME` or `brokkr check -- --test read_paths NAME`.
    /// Choose a name that matches in every selected sweep.
    /// Nextest sweeps refuse arguments after the second `--`. Rejected
    /// under a `certifies = "complete"` profile: they narrow the test
    /// run but not the plan, which would then expect tests that never
    /// ran.
    ///
    /// The leading `--` is required: tokens after it are raw values
    /// for this positional either way, so neither `trailing_var_arg`
    /// nor `allow_hyphen_values` is needed - and without them an
    /// unrecognised brokkr flag is a clap error instead of being
    /// silently forwarded to cargo.
    pub(crate) args: Vec<String>,
}

impl CheckCmd {
    /// How `--group` or `--alone` resolves the packages.
    pub(crate) fn resolve(&self) -> Option<crate::config::Resolve> {
        match (self.group, self.alone) {
            (true, _) => Some(crate::config::Resolve::Group),
            (_, true) => Some(crate::config::Resolve::Alone),
            _ => None,
        }
    }
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct ProfilingCmd {
    /// Plan this check profile instead of the default.
    #[arg(long)]
    pub(crate) profile: Option<String>,
    /// Show lane times, longest tests and all planned test outputs.
    #[arg(long)]
    pub(crate) details: bool,
    #[command(subcommand)]
    pub(crate) action: Option<ProfilingAction>,
}

#[derive(Subcommand)]
pub(crate) enum ProfilingAction {
    /// Explain elapsed time for a command in this checkout.
    Show(ShowCmd),

    /// Rank compiler outputs exposed by a change in one workspace package.
    Fanout(FanoutCmd),
}

#[derive(Args)]
pub(crate) struct ShowCmd {
    /// Recording ID. Omit for the latest command.
    pub(crate) id: Option<String>,
    /// Include every interval, in microseconds from command entry.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Args, Default)]
pub(crate) struct FanoutCmd {
    /// Workspace package or unique suffix after a hyphen. Omit to rank by dev-only exposure times recent commits.
    pub(crate) package: Option<String>,
    /// Plan this check profile instead of the default.
    #[arg(long)]
    pub(crate) profile: Option<String>,
    /// Change one target, e.g. test:calendar_hidden or bin:server.
    #[arg(long, requires = "package")]
    pub(crate) target: Option<String>,
    /// List each output with its target, mode, sweep and operation.
    #[arg(long)]
    pub(crate) details: bool,
}

#[derive(Args)]
pub(crate) struct CheckHistoryCmd {
    /// Show only this hostname.
    #[arg(long)]
    pub(crate) host: Option<String>,

    /// Number of recent checks to show per host.
    #[arg(short = 'n', long, default_value = "30")]
    pub(crate) limit: std::num::NonZeroU32,

    /// Include phase and sweep walls, test counts and parallel lane tails.
    #[arg(long)]
    pub(crate) details: bool,
}

// `brokkr clippy`'s arguments; see `Command::Clippy`.
#[derive(Args)]
pub(crate) struct ClippyCmd {
    /// Target package (repeatable). No `-p` uses cargo's default package
    /// selection: every member of a virtual workspace, or the root package
    /// of a package-rooted one.
    #[arg(long, short, value_name = "PKG")]
    pub(crate) package: Vec<String>,

    /// Enable all Cargo features. Allowed here because clippy is a probe,
    /// not a gate (the `[[check]]` `features = "all"` ban still stands).
    #[arg(long, conflicts_with_all = ["features", "no_default_features", "sweep"])]
    pub(crate) all_features: bool,

    /// Cargo features to enable (comma-separated).
    #[arg(long, value_delimiter = ',', conflicts_with = "sweep")]
    pub(crate) features: Vec<String>,

    /// Disable default Cargo features.
    #[arg(long, conflicts_with = "sweep")]
    pub(crate) no_default_features: bool,

    /// Borrow one `[[check]]` or `[[lint_sweep]]` entry's shape and run
    /// just its clippy invocation. Conflicts with the ad-hoc target flags.
    #[arg(long, value_name = "NAME", conflicts_with = "package")]
    pub(crate) sweep: Option<String>,

    /// Lint the library target alone (`--lib`) instead of the default
    /// `--all-targets`. Reproduces the lint surface of a plain `cargo
    /// build` / `cargo doc`, where an import used only from
    /// `#[cfg(test)]` code is dead - under `--all-targets` the test
    /// target keeps it alive and `unused_imports` never fires, so a
    /// tree the doc build rejects lints clean. Composes with `--sweep`.
    #[arg(long)]
    pub(crate) lib: bool,

    /// Extra env var KEY=VALUE (repeatable, non-empty KEY). Overrides the
    /// merged `[[check]]` env (ad-hoc) or the entry env (`--sweep`).
    /// Only the first equals sign separates KEY from VALUE.
    #[arg(long, value_parser = validate_env_kv)]
    pub(crate) env: Vec<String>,
}

// `brokkr fmt`'s arguments; see `Command::Fmt`.
#[derive(Args)]
pub(crate) struct FmtCmd {
    /// Raw arguments forwarded to `cargo fmt`
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
}

// `brokkr run`'s arguments; see `Command::Run`.
#[derive(Args)]
pub(crate) struct RunCmd {
    /// Program, bin or example name (bare form: `[bin] default`)
    // `value_terminator`: a `--` reached while NAME is still unfilled ends
    // NAME empty and starts ARGS, so `run -- ARGS` is the bare form and every
    // later `--` is forwarded literally.
    #[arg(value_terminator = "--")]
    pub(crate) name: Option<String>,

    /// Run this Cargo bin directly, bypassing configured programs
    #[arg(long, value_name = "NAME", conflicts_with = "name")]
    pub(crate) bin: Option<String>,

    #[command(flatten)]
    pub(crate) program: ProgramArgs,

    /// Raw arguments forwarded to the program (after `--`)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
}

// `brokkr serve`'s arguments; see `Command::Serve`.
#[derive(Args)]
pub(crate) struct ServeCmd {
    /// Program, bin or example to serve. Omit to list the live serves.
    #[arg(value_name = "TARGET", conflicts_with = "stop")]
    pub(crate) target: Option<String>,

    #[command(flatten)]
    pub(crate) program: ProgramArgs,

    /// The instance name, so one target can be served twice (two
    /// datasets on two ports). Default: the program's name, else the
    /// target's executable name. A start
    /// replaces the live serve of this name in this project.
    #[arg(long, value_name = "NAME", requires = "target")]
    pub(crate) name: Option<String>,

    /// Wait for non-empty TEXT in the server's output (stdout or stderr).
    /// Fail and stop the serve if it exits first or the wait runs out.
    /// A server that buffers its output may print TEXT late.
    #[arg(long, value_name = "TEXT", requires = "target",
        value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub(crate) ready: Option<String>,

    #[arg(
        long,
        value_name = "SECS",
        requires = "ready",
        help = format!(
            "How long --ready waits, in seconds (default {})",
            crate::serve::DEFAULT_READY_TIMEOUT.as_secs()
        )
    )]
    pub(crate) ready_timeout: Option<u64>,

    #[arg(
        long,
        value_name = "SECS",
        requires = "target",
        value_parser = clap::value_parser!(u64).range(..=crate::serve::MAX_GRACE_SECS),
        help = format!(
            "Seconds the server gets to exit after SIGTERM before its process \
             group is SIGKILLed on a stop or replacement (default {})",
            crate::serve::DEFAULT_GRACE.as_secs()
        )
    )]
    pub(crate) grace: Option<u64>,

    /// Where a stop's first SIGTERM goes: group, the server's whole process
    /// group, or mixed, the server alone, so children it drains keep running
    /// until it exits. The grace and the final group SIGKILL are the same.
    #[arg(long, value_enum, value_name = "MODE", requires = "target")]
    pub(crate) kill_mode: Option<crate::serve::KillMode>,

    /// Stop a live serve: bare, this project's only one; or the one
    /// named WHICH in this project, or whose listed id starts with
    /// WHICH in any project.
    #[arg(long, value_name = "WHICH", num_args = 0..=1, default_missing_value = "")]
    pub(crate) stop: Option<String>,

    /// With --stop id:TOKEN: retire a serve whose supervisor is gone but
    /// which was started in another PID namespace, typically an exited
    /// sandbox. A process visible here that carries its token refuses it;
    /// beyond that you assert none survive outside this command's view.
    /// It releases the serve's worktree pins and files.
    #[arg(long, requires = "stop")]
    pub(crate) forget: bool,

    /// Raw arguments forwarded to the program, after `--`
    #[arg(last = true, requires = "target")]
    pub(crate) args: Vec<String>,
}

// `brokkr stack`'s arguments; see `Command::Stack`.
#[derive(Args)]
pub(crate) struct StackCmd {
    #[command(subcommand)]
    pub(crate) action: Option<StackAction>,
}

#[derive(Subcommand)]
pub(crate) enum StackAction {
    /// Start the stack, heal a complete one, or start an incomplete one afresh
    Up {
        /// The stack's name in this project's brokkr.toml
        stack: String,
    },
    /// Restart the whole stack, or MEMBER and every member restarting with it
    Restart {
        /// The stack's name in this project's brokkr.toml
        stack: String,
        /// A serve member; omit to restart the whole stack
        member: Option<String>,
    },
    /// Turn on optional serve MEMBER of a running stack; one already up is
    /// left as it is
    Start {
        /// The stack's name in this project's brokkr.toml
        stack: String,
        /// An optional serve member
        member: String,
    },
    /// Stop every member and release the stack's identities
    Down {
        /// A stack name in this project, or `key:KEY` from the listing
        stack: String,
    },
    /// Stop serve MEMBER and every member restarting with it; the stack
    /// keeps its identities and `up` starts them again
    Stop {
        /// A stack name in this project, or `key:KEY` from the listing
        stack: String,
        /// The serve member to stop
        member: String,
    },
    /// Account for the once steps of operation OPID as gone, where they ran
    /// in another PID namespace (an exited sandbox) and no operation can
    /// sweep them. A process visible here carrying OPID refuses it; beyond
    /// that you assert none survive. A later down or replacement may then
    /// reclaim the instance's pinned peer files and replay once steps.
    Forget {
        /// A stack name in this project, or `key:KEY` from the listing
        stack: String,
        /// The operation id the listing names
        #[arg(value_name = "OPID")]
        operation: String,
    },
}

impl StackCmd {
    /// Whether this mode reads no config: the listing, down, stop and
    /// forget work from recorded state alone, so a broken brokkr.toml or a
    /// deleted checkout cannot strand a stack. Every mode is named, so a
    /// new one has to choose.
    pub(crate) fn reads_no_config(&self) -> bool {
        match self.action {
            None
            | Some(
                StackAction::Down { .. } | StackAction::Stop { .. } | StackAction::Forget { .. },
            ) => true,
            Some(
                StackAction::Up { .. } | StackAction::Restart { .. } | StackAction::Start { .. },
            ) => false,
        }
    }
}

// `brokkr build`'s arguments; see `Command::Build`.
#[derive(Args)]
pub(crate) struct BuildCmd {
    /// Bin or example target name (bare form: `[bin] default`)
    pub(crate) name: Option<String>,

    /// Dev profile (overrides `[bin] debug`)
    #[arg(long, conflicts_with = "release")]
    pub(crate) debug: bool,

    /// Release profile (overrides `[bin] debug = true`)
    #[arg(long)]
    pub(crate) release: bool,

    /// Cargo profile by name: `dev`, `release` or a custom
    /// `[profile.<name>]` (overrides `[bin] profile`/`debug`)
    #[arg(long, value_name = "NAME", value_parser = crate::build::RustProfile::parse,
          conflicts_with_all = ["debug", "release"])]
    pub(crate) profile: Option<crate::build::RustProfile>,

    /// Cargo features to enable. Forwarded verbatim to `cargo build`,
    /// which validates them - comma- or space-separated, repeatable.
    #[arg(long, short = 'F', value_name = "LIST")]
    pub(crate) features: Vec<String>,

    /// Enable all Cargo features.
    #[arg(long, conflicts_with = "features")]
    pub(crate) all_features: bool,

    /// Disable default Cargo features.
    #[arg(long)]
    pub(crate) no_default_features: bool,

    /// Build this commit in a persistent worktree instead of the live
    /// tree. Remove the worktrees with `brokkr clean --worktrees`.
    #[arg(long, value_name = "REF")]
    pub(crate) commit: Option<String>,

    /// Copy the executable into this directory and print the copy's path.
    /// brokkr deletes its own snapshot a day after it last handed it out, and
    /// never deletes the copy.
    #[arg(long, value_name = "DIR")]
    pub(crate) to: Option<std::path::PathBuf>,
}

// `brokkr install`'s arguments; see `Command::Install`.
#[derive(Args)]
pub(crate) struct InstallCmd {
    /// Install with `--debug` (overrides `[bin] debug`)
    #[arg(long, conflicts_with = "release")]
    pub(crate) debug: bool,

    /// Install release (overrides `[bin] debug = true`)
    #[arg(long)]
    pub(crate) release: bool,

    /// Cargo profile by name: `dev`, `release` or a custom
    /// `[profile.<name>]` (overrides `[bin] profile`/`debug`)
    #[arg(long, value_name = "NAME", value_parser = crate::build::RustProfile::parse,
          conflicts_with_all = ["debug", "release"])]
    pub(crate) profile: Option<crate::build::RustProfile>,

    /// Re-resolve dependencies instead of honouring Cargo.lock
    #[arg(long)]
    pub(crate) unlocked: bool,

    /// Print the bin names install would install, one per line, and stop:
    /// no build, and the lock only when the tree has a policy or interrupted
    /// edit to apply or recover
    #[arg(long, conflicts_with_all = ["debug", "release", "profile", "unlocked"])]
    pub(crate) names: bool,

    /// In brokkr's checkout, preview build reuse and queue safety against
    /// the installed brokkr. No build or lock.
    #[arg(long, conflicts_with_all = ["names", "debug", "release", "profile", "unlocked"])]
    pub(crate) preview: bool,

    /// Preview a local Git commit by full object ID instead of the working tree
    #[arg(long, requires = "preview", value_name = "ID")]
    pub(crate) commit: Option<String>,

    /// Print the install preview as one JSON object
    #[arg(long, requires = "preview")]
    pub(crate) json: bool,
}

// `brokkr wc`'s arguments; see `Command::Wc`.
#[derive(Args)]
pub(crate) struct WcCmd {
    /// Only list files with more than this many lines.
    #[arg(default_value_t = crate::wc::DEFAULT_THRESHOLD)]
    pub(crate) threshold: usize,
}

// `brokkr man`'s arguments; see `Command::Man`.
#[derive(Args)]
pub(crate) struct ManCmd {
    /// Topic to read; omit to list the topics available here.
    pub(crate) topic: Option<String>,
    /// Sections of the topic to read; omit to list the topic's sections.
    /// Each is matched exactly, then by prefix, then as a substring.
    /// Several are rendered together in document order.
    pub(crate) sections: Vec<String>,
    /// Render the whole topic even when it is long enough to be indexed.
    #[arg(long)]
    pub(crate) full: bool,
}

// `brokkr crit`'s arguments; see `Command::Crit`.
#[derive(Args)]
pub(crate) struct CritCmd {
    /// Bench target to run, or PACKAGE/TARGET when several packages share
    /// the name. Omit for the index.
    #[arg(value_name = "TARGET")]
    pub(crate) target: Option<String>,

    /// Measure this commit in a persistent worktree rather than the
    /// working tree.
    #[arg(long, value_name = "REF")]
    pub(crate) commit: Option<String>,

    /// Compare two stored baselines, reading B against A. Samples
    /// nothing - both sides come from disk.
    #[arg(long, num_args = 2, value_names = ["A", "B"])]
    pub(crate) compare: Option<Vec<String>>,

    /// List the baselines recorded for this project.
    #[arg(long)]
    pub(crate) baselines: bool,

    /// Name for the baseline this run saves. Required when the tree is
    /// dirty, since no commit identifies what was measured.
    #[arg(long, value_name = "LABEL")]
    pub(crate) name: Option<String>,

    /// Compare baselines whose build environments differ, warning
    /// instead of refusing.
    #[arg(long)]
    pub(crate) lenient: bool,

    /// Start the baseline afresh with this run's measurements alone,
    /// replacing what it held once the run has saved something.
    #[arg(long, conflicts_with_all = ["compare", "baselines"])]
    pub(crate) replace: bool,

    /// Arguments forwarded verbatim to the criterion harness
    /// (`--sample-size`, `--measurement-time`, `--noise-threshold`, ...).
    #[arg(last = true)]
    pub(crate) args: Vec<String>,
}

// `brokkr bench`'s arguments; see `Command::Bench`.
#[derive(Args)]
pub(crate) struct BenchCmd {
    /// Build and run this commit, in a persistent worktree, with the
    /// working tree's benches. With --rounds, given more than once, the
    /// commits are the competitors.
    #[arg(long, value_name = "REF")]
    pub(crate) commit: Vec<String>,

    /// Iterations to run; defaults to the bench setting, otherwise 3.
    /// The result is the fastest. With --rounds, per cell, default 1.
    #[arg(long, value_name = "N")]
    pub(crate) iterations: Option<std::num::NonZeroU32>,

    /// Fail an iteration still running after SECONDS (fractions
    /// allowed), from its Lua state's setup through bench()'s return,
    /// killing any child it has running. Overrides the bench's deadline.
    #[arg(long, value_name = "SECONDS", value_parser = parse_deadline)]
    pub(crate) deadline: Option<std::time::Duration>,

    /// A/B: run the competitors N times as interleaved rounds, the order
    /// reversed every other round, each cell its own run. The
    /// competitors are --versus's values, several --commit, or NAME as
    /// a comma list of benches.
    #[arg(long, value_name = "N")]
    pub(crate) rounds: Option<std::num::NonZeroU32>,

    /// With --rounds: the param whose values are the competitors; any
    /// other param that fans out is the workload.
    #[arg(long, value_name = "PARAM", requires = "rounds")]
    pub(crate) versus: Option<String>,

    /// Profile: build with the bench's hotpath_features and require
    /// every call marked hotpath to capture its report.
    #[arg(long, conflicts_with = "alloc")]
    pub(crate) hotpath: bool,

    /// Profile allocations: build with the bench's alloc_features and
    /// require every call marked hotpath to capture its report.
    #[arg(long)]
    pub(crate) alloc: bool,

    /// Check the invocation and stop: bind and validate every arm,
    /// resolve the commit, check scratch placement and the inputs and
    /// their pins, then print each arm. Takes no lock, so a queue of
    /// benches can be checked while one runs.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Run the project's contract tests, the Lua files under
    /// bench_tests, against scripted fixtures: no build, no data, no
    /// lock. `brokkr check`'s bench phase runs them too.
    #[arg(long, conflicts_with_all = ["dry_run", "hotpath", "alloc", "commit", "rounds"])]
    pub(crate) test: bool,

    /// Replay a pending remote run from the bench outbox using its full UUID.
    #[arg(long, value_name = "UUID", conflicts_with_all = [
        "bench", "commit", "iterations", "deadline", "rounds", "versus", "hotpath", "alloc",
        "dry_run", "test"
    ])]
    pub(crate) replay: Option<String>,

    /// The bench to run, then its own params; clap reads nothing after
    /// NAME, `--help` included. Omit for the index.
    #[arg(value_name = "NAME [PARAMS]", trailing_var_arg = true)]
    pub(crate) bench: Vec<String>,
}

/// `--deadline`: the bench `deadline` key's rule on the command line.
fn parse_deadline(text: &str) -> Result<std::time::Duration, String> {
    let seconds = text
        .parse::<f64>()
        .map_err(|_| format!("{text:?} is not a number of seconds"))?;
    crate::config::bench::deadline(seconds)
}

impl From<&BenchCmd> for crate::bench::runner::BenchArgs {
    fn from(command: &BenchCmd) -> Self {
        Self {
            name: command.bench.first().cloned(),
            commits: command.commit.clone(),
            iterations: command.iterations,
            deadline: command.deadline,
            rounds: command.rounds,
            versus: command.versus.clone(),
            hotpath: command.hotpath,
            alloc: command.alloc,
            params: command.bench.iter().skip(1).cloned().collect(),
            dry_run: command.dry_run,
            test: command.test,
            replay: command.replay.clone(),
        }
    }
}

// `brokkr deps`'s arguments; see `Command::Deps`.
#[derive(Args)]
pub(crate) struct DepsCmd {
    /// Emit NDJSON events on stdout (one JSON object per line).
    /// Operator messages go to stderr.
    #[arg(long)]
    pub(crate) json: bool,

    /// Let a completed audit exit 0 even when findings exist.
    /// Errors still fail the command.
    #[arg(long)]
    pub(crate) no_fail: bool,

    /// Print the workspace as `cargo metadata --no-deps` does: Cargo's
    /// format 1 JSON document, unchanged. Resolves nothing and needs no
    /// lockfile. Doesn't wait for the lock unless brokkr has an edit to make
    /// or recover in the checkout.
    #[arg(long, conflicts_with_all = ["no_fail", "focus"])]
    pub(crate) metadata: bool,

    /// List the files `cargo package` would put in each default member's
    /// archive, or in PKG's. PKG is then a Cargo package spec or glob.
    /// Uncommitted files count.
    #[arg(long, conflicts_with_all = ["no_fail", "metadata"])]
    pub(crate) package_list: bool,

    /// Optional package spec (`name` or `name@version`). When set,
    /// suppress the other phases and print every Normal-kind chain
    /// from a workspace member down to the named package. Useful
    /// for answering "who is pulling in this crate?" and for
    /// disambiguating one specific version of a duplicate.
    #[arg(value_name = "PKG")]
    pub(crate) focus: Option<String>,
}

// `brokkr env`'s arguments; see `Command::Env`.
#[derive(Args)]
pub(crate) struct EnvCmd {
    /// Hash dataset inputs that have no cached digest. Reads each in full. Without a project there is nothing to hash.
    #[arg(long, conflicts_with = "policies")]
    pub(crate) hash: bool,

    /// Print the built-in policy defaults in a Markdown table.
    #[arg(long)]
    pub(crate) policies: bool,

    /// Also show host values and, when a project exists, its resolved values.
    #[arg(long, requires = "policies")]
    pub(crate) effective: bool,

    /// List the space of every root in the build store, not only the largest.
    #[arg(long, conflicts_with = "policies")]
    pub(crate) builds: bool,
}

/// Keep the literal field name below record.kv, including any dots.
fn metric_key(value: &str) -> Result<String, String> {
    value
        .strip_prefix("kv.")
        .filter(|key| !key.trim().is_empty() && !key.contains(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| "expected kv.NAME, for example kv.warm_record_avg_us".to_owned())
}

// `brokkr results`'s arguments; see `Command::Results`.
#[derive(Args)]
pub(crate) struct ResultsCmd {
    /// UUID prefix to look up specific result(s)
    #[arg(conflicts_with_all = ["commit", "compare"])]
    pub(crate) query: Option<String>,

    /// Show results for a specific commit (prefix match)
    #[arg(long, conflicts_with = "compare")]
    pub(crate) commit: Option<String>,

    /// Compare two commits side-by-side
    #[arg(long, num_args = 2, value_names = ["COMMIT_A", "COMMIT_B"])]
    pub(crate) compare: Option<Vec<String>>,

    /// Summarize one `brokkr bench --rounds` invocation by its id
    /// prefix: each competitor's median and per-round sign, and every
    /// planned cell without a result. Takes no filter, limit or --hidden.
    #[arg(long, value_name = "ID", conflicts_with_all = [
        "query", "commit", "compare", "command", "env", "param", "grep", "grep_v", "top",
        "limit", "hidden",
    ])]
    pub(crate) invocation: Option<String>,

    /// Compare a numeric field from the result iteration's record.kv in
    /// its original units. Defaults to wall time without --metric.
    #[arg(long, requires = "invocation", value_name = "kv.NAME", value_parser = metric_key)]
    pub(crate) metric: Option<String>,

    /// Filter by bench name (substring match, e.g. "check" matches
    /// "check-refs")
    #[arg(long)]
    pub(crate) command: Option<String>,

    /// Filter by captured env var KEY=VALUE (multiple allowed, AND
    /// semantics). VALUE may contain equals signs. Keys are bare env var names, e.g.
    /// `--env PBFHOGG_USE_NEW_PATH=1`. Runs without the key are excluded -
    /// use an explicit baseline value (e.g. `=0`) on the off runs rather
    /// than relying on absence.
    #[arg(long, value_parser = validate_key_value_filter)]
    pub(crate) env: Vec<String>,

    /// Filter by a bound param, NAME=VALUE (multiple allowed, AND
    /// semantics). Use a key or JSON string for a scalar, and
    /// comma-separated keys or a JSON array for an ordered collection.
    #[arg(long, value_parser = parse_param_filter)]
    pub(crate) param: Vec<(String, brokkr_bench_store::ParamMatch)>,

    /// Substring match against the run's invocation: brokkr's argv, a
    /// child's argv or environment additions, or a captured env var as
    /// `NAME=VALUE`. Repeatable - each `--grep` must match (AND).
    /// `git log --grep` style. E.g. `--grep zstd:1 --grep uring` finds runs
    /// that used both, and `--grep LAYER_STATS=1` an env-gated arm. Use
    /// `--env` for an exact key=value match.
    #[arg(long)]
    pub(crate) grep: Vec<String>,

    /// Inverse of `--grep`: exclude runs whose invocation contains the
    /// term, across the same sources. Repeatable - a run is excluded if it
    /// matches ANY term. Composes with `--grep`. The A/B case: `--grep zstd
    /// --grep-v uring` selects the arm distinguished only by an absent
    /// flag, which `--grep` alone cannot express.
    #[arg(long = "grep-v")]
    pub(crate) grep_v: Vec<String>,

    /// Print the one script-bench run the UUID prefix names as a
    /// versioned JSON document on stdout, for a tool to read. Takes no
    /// filter, and the whole run is printed, so `--top` and `--limit` are
    /// refused too (clap ignores their defaults when checking conflicts).
    #[arg(long, requires = "query", conflicts_with_all = [
        "command", "env", "param", "grep", "grep_v", "hidden", "top", "limit",
    ])]
    pub(crate) json: bool,

    /// Maximum runs or comparison pairs shown
    #[arg(long, short = 'n', default_value_t = DEFAULT_RESULTS_LIMIT)]
    pub(crate) limit: usize,

    /// Maximum number of functions shown in hotpath reports (0 = all)
    #[arg(long, default_value_t = crate::hotpath_fmt::DEFAULT_TOP)]
    pub(crate) top: usize,

    /// List and compare script-bench runs that marks hide (a retired
    /// bench's) too, each marked. A uuid lookup shows them regardless.
    #[arg(long)]
    pub(crate) hidden: bool,

    /// Retire a script bench: its runs, and any published under the
    /// name later, are left out of listings and --compare. Stored in the
    /// bench store, so the bench may then leave brokkr.toml. Needs
    /// --reason.
    #[arg(long, value_name = "NAME", requires = "reason")]
    pub(crate) retire: Option<String>,

    /// Undo --retire NAME.
    #[arg(long, value_name = "NAME")]
    pub(crate) unretire: Option<String>,

    /// Invalidate one script-bench run, named by a uuid prefix that
    /// names exactly one run of this project: it is left out of listings
    /// and --compare. Needs --reason.
    #[arg(long, value_name = "UUID", requires = "reason")]
    pub(crate) invalidate: Option<String>,

    /// Undo --invalidate UUID.
    #[arg(long, value_name = "UUID")]
    pub(crate) revalidate: Option<String>,

    /// Rename a script bench: runs stored under OLD, or under any name
    /// renamed to it, list, filter, pair and compare as NEW, so the
    /// bench's table may be renamed in brokkr.toml. OLD is the name
    /// runs resolve to now, the end of its chain; NEW must be a name the
    /// store does not know yet, or one renamed into OLD, which undoes
    /// that path: renaming back is the undo.
    #[arg(long, num_args = 2, value_names = ["OLD", "NEW"])]
    pub(crate) rename: Option<Vec<String>>,

    /// Why, for --retire or --invalidate.
    #[arg(long, requires = "reasoned")]
    pub(crate) reason: Option<String>,
}

// `brokkr sidecar`'s arguments; see `Command::Sidecar`.
#[derive(Args)]
pub(crate) struct SidecarCmd {
    /// UUID prefix to look up (required; use `brokkr results` to find one)
    #[arg(required_unless_present = "compare")]
    pub(crate) query: Option<String>,

    /// Raw /proc samples as JSONL (one record per 100ms sample)
    #[arg(long, conflicts_with_all = ["markers", "durations", "counters", "stat", "compare"])]
    pub(crate) samples: bool,

    /// Raw marker events as JSONL
    #[arg(long, conflicts_with_all = ["samples", "durations", "counters", "stat", "compare"])]
    pub(crate) markers: bool,

    /// START/END marker-pair durations
    #[arg(long, conflicts_with_all = ["samples", "markers", "counters", "stat", "compare"])]
    pub(crate) durations: bool,

    /// Application-level counters
    #[arg(long, conflicts_with_all = ["samples", "markers", "durations", "stat", "compare", "stalls"])]
    pub(crate) counters: bool,

    /// Roll up cumulative `*_wait_ns` counters by category.
    ///
    /// Convention: a target accumulates blocking time per category into a
    /// strictly-monotonic counter named `<category>_wait_ns` (one atomic add
    /// per blocking event). This view takes the max per name, strips the
    /// `_wait_ns` suffix for the category, and reports total stall time as a
    /// fraction of run wall-clock - which can exceed 100% for waits summed
    /// across concurrent threads (it's the avg threads parked in that
    /// category). Runs with no `*_wait_ns` counters produce an informative
    /// empty result.
    #[arg(long, conflicts_with_all = ["samples", "markers", "durations", "counters", "stat", "compare"])]
    pub(crate) stalls: bool,

    /// Compute min/max/avg/p50/p95 for a /proc field (e.g. `--stat rss`)
    #[arg(long, conflicts_with_all = ["samples", "markers", "durations", "counters", "compare"])]
    pub(crate) stat: Option<String>,

    /// Compare two results phase-by-phase (no UUID argument). A
    /// script-bench side may name its iteration and child,
    /// `UUID/ITER/CHILD`; bare, it is the result's iteration and its only
    /// child.
    #[arg(long, num_args = 2, value_names = ["UUID_A", "UUID_B"],
          conflicts_with_all = ["query", "samples", "markers", "durations", "counters", "stat"])]
    pub(crate) compare: Option<Vec<String>>,

    /// Render the default view, --durations, --counters, --stalls and
    /// --compare as fixed-width tables. --samples and --markers use JSONL.
    /// --stat always prints a text summary.
    #[arg(long)]
    pub(crate) human: bool,

    /// Show a specific iteration (0-based), or "all" for every iteration.
    /// Defaults to the result's iteration, or the last one for a run without
    /// a result. Refused with --compare.
    #[arg(long, conflicts_with = "compare")]
    pub(crate) run: Option<String>,

    /// The child (0-based, launch order) of each selected iteration.
    /// Defaults to the iteration's only child; needed when it launched
    /// several.
    #[arg(long, value_name = "N", conflicts_with = "compare")]
    pub(crate) child: Option<usize>,

    /// Filter to a marker phase (e.g. "STAGE2"), every occurrence of it.
    /// Requires --samples, --stat, or --counters.
    #[arg(long, requires = "phased_view")]
    pub(crate) phase: Option<String>,

    /// Only the Nth occurrence of --phase, counted from 1 in time order.
    #[arg(long, requires = "phase", value_name = "N")]
    pub(crate) occurrence: Option<std::num::NonZeroUsize>,

    /// Keep only counters whose name contains this substring (e.g.
    /// `--grep s1a_`). Requires --counters. A run emitting a progress
    /// counter every 64 blobs otherwise buries the ~30 lines that
    /// matter under a full dump.
    #[arg(long, requires = "counter_view", value_name = "SUBSTR")]
    pub(crate) grep: Option<String>,

    /// Restrict the view to one call stream of a library-harness run
    /// (the `%<call_id>` tag on its FIFO lines). With --samples or
    /// --stat it needs --phase, resolved in that call's markers; the
    /// samples stay process-wide.
    #[arg(long, value_name = "CALL_ID", conflicts_with = "compare")]
    pub(crate) call: Option<String>,

    /// Filter samples by a finite, ordered time range in seconds (e.g. "10.0..82.0").
    /// Requires --samples or --stat.
    #[arg(long, requires = "sample_view")]
    pub(crate) range: Option<String>,

    /// Filter samples where a field meets a condition (e.g. "majflt>0"). Requires --samples or --stat.
    #[arg(long, name = "COND", requires = "sample_view")]
    pub(crate) r#where: Option<String>,

    /// Output only these fields (comma-separated, e.g. "t,rss,anon,majflt"). Only with --samples.
    #[arg(
        long,
        value_delimiter = ',',
        requires = "samples",
        conflicts_with = "stat"
    )]
    pub(crate) fields: Vec<String>,

    /// Output every Nth sample, with N greater than zero. Requires --samples or --stat.
    #[arg(long, requires = "sample_view")]
    pub(crate) every: Option<std::num::NonZeroUsize>,

    /// Output only the first N samples. Requires --samples or --stat.
    #[arg(long, requires = "sample_view")]
    pub(crate) head: Option<usize>,

    /// Output only the last N samples. Requires --samples or --stat.
    #[arg(long, requires = "sample_view")]
    pub(crate) tail: Option<usize>,
}

#[cfg(test)]
mod sidecar_args_tests {
    use super::Cli;
    use clap::{Parser, error::ErrorKind};

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(
            ["brokkr", "sidecar"]
                .into_iter()
                .chain(args.iter().copied()),
        )
    }

    #[test]
    fn sidecar_views_are_mutually_exclusive() {
        let views: &[&[&str]] = &[
            &["--samples"],
            &["--markers"],
            &["--durations"],
            &["--counters"],
            &["--stalls"],
            &["--stat", "rss"],
        ];
        for (index, view) in views.iter().enumerate() {
            let mut single = vec!["uuid"];
            single.extend_from_slice(view);
            assert!(parse(&single).is_ok(), "{single:?}");
            for other in &views[index + 1..] {
                let mut both = single.clone();
                both.extend_from_slice(other);
                assert!(
                    matches!(parse(&both), Err(err) if err.kind() == ErrorKind::ArgumentConflict),
                    "{both:?}"
                );
            }
            let mut compare = vec!["--compare", "aaa", "bbb"];
            compare.extend_from_slice(view);
            assert!(
                matches!(parse(&compare), Err(err) if err.kind() == ErrorKind::ArgumentConflict),
                "{compare:?}"
            );
        }
    }

    #[test]
    fn sidecar_compare_uses_operand_selectors() {
        let compare = ["--compare", "aaa/0/1", "bbb"];
        assert!(parse(&compare).is_ok());
        for selection in [
            &["--run", "0"][..],
            &["--run", "all"],
            &["--child", "1"],
            &["--call", "work"],
            &["uuid"],
        ] {
            let mut args = compare.to_vec();
            args.extend_from_slice(selection);
            assert!(
                matches!(parse(&args), Err(err) if err.kind() == ErrorKind::ArgumentConflict),
                "{args:?}"
            );
        }
        assert!(parse(&["uuid", "--run", "all", "--markers"]).is_ok());
    }

    #[test]
    fn sidecar_filters_require_their_views() {
        for filter in [
            &["--where", "majflt>0"][..],
            &["--range", "0..1"],
            &["--every", "2"],
            &["--head", "0"],
            &["--tail", "0"],
        ] {
            let mut args = vec!["uuid"];
            args.extend_from_slice(filter);
            assert!(matches!(
                parse(&args),
                Err(err) if err.kind() == ErrorKind::MissingRequiredArgument
            ));
            let mut samples = vec!["uuid", "--samples"];
            samples.extend_from_slice(filter);
            assert!(parse(&samples).is_ok(), "{samples:?}");
            let mut stat = vec!["uuid", "--stat", "rss"];
            stat.extend_from_slice(filter);
            assert!(parse(&stat).is_ok(), "{stat:?}");
        }
        assert!(matches!(
            parse(&["uuid", "--samples", "--every", "0"]),
            Err(err) if err.kind() == ErrorKind::ValueValidation
        ));
        assert!(parse(&["uuid", "--samples", "--fields", "t,rss", "--phase", "work"]).is_ok());
        assert!(parse(&["uuid", "--stat", "rss", "--fields", "rss"]).is_err());
        assert!(parse(&["uuid", "--counters", "--grep", "work", "--phase", "work"]).is_ok());
        assert!(parse(&["uuid", "--markers", "--phase", "work"]).is_err());
        let nth = |n| parse(&["uuid", "--samples", "--phase", "work", "--occurrence", n]);
        assert!(nth("2").is_ok());
        assert!(nth("0").is_err());
        assert!(parse(&["uuid", "--samples", "--occurrence", "2"]).is_err());
        assert!(parse(&["uuid", "--samples", "--grep", "work"]).is_err());
    }
}

// `brokkr clean`'s arguments; see `Command::Clean`.
#[derive(Args)]
pub(crate) struct CleanCmd {
    /// Also remove this project's persistent worktrees and their isolated
    /// build artifacts.
    #[arg(long)]
    pub(crate) worktrees: bool,

    /// Also run `cargo clean -p` - wipe first-party build artifacts in
    /// Cargo's selected profile, dev, release and each custom profile table,
    /// for the default target and each configured sweep target, while
    /// keeping dependency artifacts cached. The fix for stale-incremental linker
    /// failures. With no PKG, every workspace member is cleaned; pass a
    /// value to clean just that package (e.g. `--cargo pbfhogg-cli`).
    #[arg(long, num_args = 0..=1, value_name = "PKG")]
    pub(crate) cargo: Option<Option<String>>,

    /// Retired with elivagar's commands: refused with a pointer to
    /// elivagar-devkit, which prunes its archive store now.
    #[arg(long, hide = true)]
    pub(crate) archives: bool,

    /// Retired with --archives, refused the same way.
    #[arg(long, hide = true)]
    pub(crate) keep: Option<usize>,

    /// Everything: --worktrees + --cargo (every workspace member unless --cargo names a PKG).
    #[arg(long)]
    pub(crate) all: bool,

    /// List what would be removed without deleting anything.
    #[arg(long)]
    pub(crate) dry_run: bool,
}

// `brokkr strays`'s arguments; see `Command::Strays`.
#[derive(Args)]
pub(crate) struct StraysCmd {
    /// SIGKILL the strays instead of only listing them.
    #[arg(long)]
    pub(crate) kill: bool,
}

// `brokkr fstrim`'s arguments; see `Command::Fstrim`.
#[derive(Args)]
pub(crate) struct FstrimCmd {
    /// Directories whose filesystems to trim.
    pub(crate) paths: Vec<std::path::PathBuf>,
}

// `brokkr guard`'s arguments; see `Command::Guard`.
#[derive(Args)]
pub(crate) struct GuardCmd {
    /// Write build.rustc-wrapper to $CARGO_HOME/config.toml.
    #[arg(long)]
    pub(crate) install: bool,

    /// Remove the guard's build.rustc-wrapper entry.
    #[arg(long)]
    pub(crate) remove: bool,
}

// `brokkr lock`'s arguments; see `Command::Lock`.
#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct LockCmd {
    /// List the holder's root, nested steps and processes, each queued command
    /// and each live serve.
    #[arg(long, conflicts_with_all = ["json", "live"])]
    pub(crate) full: bool,
    /// Print the holder and the queue as one JSON object on stdout.
    #[arg(long)]
    pub(crate) json: bool,
    /// Print a JSON line whenever a command enters the queue, takes the lock,
    /// releases it or leaves without it, until stopped.
    #[arg(long, conflicts_with = "json")]
    pub(crate) live: bool,
    #[command(subcommand)]
    pub(crate) action: Option<LockAction>,
}

#[derive(Subcommand)]
pub(crate) enum LockAction {
    /// Wait for the lock, then run COMMAND and hold the lock until it exits.
    ///
    /// COMMAND may not be cargo, and a script it runs may not compile. Use
    /// `brokkr check`, `test`, `clippy`, `build` or `run` for that.
    ///
    /// COMMAND keeps brokkr's stdin, stdout and stderr, and brokkr's own
    /// lines go to stderr. brokkr exits with COMMAND's status, 128+N when
    /// signal N killed it, 125 when brokkr failed or was stopped before
    /// COMMAND started, 126 when COMMAND could not be executed and 127 when
    /// it was not found.
    ///
    /// In depth: `brokkr man lock-run`.
    Run(LockRunCmd),
}

#[derive(Args)]
pub(crate) struct LockRunCmd {
    /// The command and its arguments, after `--`.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub(crate) argv: Vec<String>,
}

// `brokkr kill`'s arguments; see `Command::Kill`.
#[derive(Args)]
pub(crate) struct KillCmd {
    /// SIGKILL an in-scope holder immediately (brokkr + child) without graceful cleanup.
    #[arg(long)]
    pub(crate) hard: bool,
    /// Stop the commands of the project with this brokkr.toml key instead.
    #[arg(long, value_name = "NAME", conflicts_with = "all")]
    pub(crate) project: Option<String>,
    /// Stop every project's commands.
    #[arg(long)]
    pub(crate) all: bool,
}

// `brokkr history`'s arguments; see `Command::History`.
#[derive(Args)]
pub(crate) struct HistoryCmd {
    /// Look up a single history entry by id (shown in the leftmost column of the default view)
    pub(crate) id: Option<i64>,

    /// Filter by command (substring match)
    #[arg(long, conflicts_with = "id")]
    pub(crate) command: Option<String>,

    /// Filter by project name
    #[arg(long, conflicts_with = "id")]
    pub(crate) project: Option<String>,

    /// Show only failed commands (non-zero exit)
    #[arg(long, conflicts_with_all = ["id", "status"])]
    pub(crate) failed: bool,

    /// Filter by exact exit status code
    #[arg(long, conflicts_with = "id")]
    pub(crate) status: Option<i32>,

    /// Show entries from this UTC date onward (YYYY-MM-DD or YYYY-MM-DD HH:MM:SS)
    #[arg(long, value_parser = validate_since, conflicts_with = "id")]
    pub(crate) since: Option<String>,

    /// Show entries up to this UTC date (YYYY-MM-DD, inclusive of that
    /// whole day, or YYYY-MM-DD HH:MM:SS)
    #[arg(long, value_parser = validate_since, conflicts_with = "id")]
    pub(crate) until: Option<String>,

    /// Show commands that took at least this many milliseconds
    #[arg(long, conflicts_with = "id")]
    pub(crate) slow: Option<i64>,

    /// Maximum number of entries to show
    #[arg(long, short = 'n', default_value_t = DEFAULT_HISTORY_LIMIT, conflicts_with_all = ["all", "id"])]
    pub(crate) limit: usize,

    /// Show all entries (ignores -n)
    #[arg(long, conflicts_with = "id")]
    pub(crate) all: bool,
}

// `brokkr visual`'s arguments; see `Command::Visual`.
#[derive(Args)]
pub(crate) struct VisualCmd {
    #[command(flatten)]
    pub(crate) args: VisualArgs,
    #[command(flatten)]
    pub(crate) litehtml: LitehtmlVisualArgs,
}

// `brokkr test`'s arguments; see `Command::Test`.
#[derive(Args)]
pub(crate) struct TestCmd {
    /// Exact test name to run (substring filter, case-sensitive).
    /// Leave it out, with -p, to run every test of the package. A name
    /// matching every test in the package (blank, `_`, ...) is refused.
    #[arg(value_parser = validate_test_name, required_unless_present = "package")]
    pub(crate) name: Option<String>,
    /// Cargo package to test (`cargo test -p <pkg>`). Overrides the
    /// project default and any `[test] default_package` in brokkr.toml.
    #[arg(short = 'p', long = "package")]
    pub(crate) package: Option<String>,
    /// Repeat the test this many times per sweep (flaky-test hunting)
    #[arg(short = 'N', long = "repeat", default_value_t = std::num::NonZeroU32::MIN)]
    pub(crate) repeat: std::num::NonZeroU32,
    /// Parallel cargo compile jobs (`cargo test -j N`)
    #[arg(short = 'j', long = "jobs")]
    pub(crate) jobs: Option<u32>,
    /// Build and run the test in dev profile instead of release.
    /// BROKKR_TEST_BIN_DIR points at <target>/debug accordingly.
    /// Overrides `[test] debug` and a sweep's `profile` from brokkr.toml;
    /// a sweep requiring release (`profile_required`) is skipped.
    #[arg(long, conflicts_with = "release")]
    pub(crate) debug: bool,
    /// Force the release profile, overriding `[test] debug = true` and a
    /// sweep's `profile` from brokkr.toml; a sweep requiring dev
    /// (`profile_required`) is skipped. Mutually exclusive with --debug.
    #[arg(long)]
    pub(crate) release: bool,
    /// Override the per-test watchdog ceiling, in seconds. Without this
    /// flag the ceiling is the standard per-test cap.
    ///
    /// This is the ONLY exception to brokkr's per-test cap, and the
    /// parser enforces the runner's supported maximum. Exceeding the cap - raised
    /// or not - fails the run and stops it. The flag also makes
    /// attribution exact: `<name>` is resolved to every full test name
    /// it matches, and each runs as its own process with libtest
    /// `--exact`, so the process is the unit of one test. Note it bounds
    /// that whole process - startup, the test, teardown - not the test
    /// body alone. If any eligible sweep is doc-only, brokkr refuses
    /// --timeout before building. Use --sweep to select a non-doc sweep.
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..=crate::test_runner::ceilings::MAX_TEST_TIMEOUT.as_secs()))]
    pub(crate) timeout: Option<u64>,
    /// Run only the sweep with this exact label (e.g. `--sweep all` or
    /// `--sweep serial/all`), instead of every sweep the default profile,
    /// or the [[check]] entries without one, resolve to. An unknown label
    /// is an error that lists the available ones.
    #[arg(long, value_name = "LABEL")]
    pub(crate) sweep: Option<String>,
    /// After the run, print every test that ran in descending order by
    /// wall-clock time, as `brokkr check --timings` does. Build time is
    /// excluded - timing starts when libtest emits the per-test start
    /// marker. This includes doctests when rustdoc reports start and result events.
    #[arg(long)]
    pub(crate) timings: bool,
}

impl TestCmd {
    /// The first flag given that only a run of named tests has a use for.
    pub(crate) fn focused_flag(&self) -> Option<&'static str> {
        [
            ("-N", self.repeat.get() > 1),
            ("-j", self.jobs.is_some()),
            ("--debug", self.debug),
            ("--release", self.release),
            ("--timeout", self.timeout.is_some()),
            ("--sweep", self.sweep.is_some()),
        ]
        .into_iter()
        .find_map(|(flag, given)| given.then_some(flag))
    }
}

// `brokkr approve`'s arguments; see `Command::Approve`.
#[derive(Args)]
pub(crate) struct ApproveCmd {
    /// Fixture/snapshot IDs (or unique prefixes). Repeatable.
    #[arg(required_unless_present = "all")]
    pub(crate) fixture: Vec<String>,

    /// Approve every configured fixture/snapshot
    #[arg(long, conflicts_with = "fixture")]
    pub(crate) all: bool,
}

// `brokkr report`'s arguments; see `Command::Report`.
#[derive(Args)]
pub(crate) struct ReportCmd {
    /// Run ID or unique prefix, such as the ID shown by visual
    pub(crate) run_id: String,
}

// `brokkr prepare`'s arguments; see `Command::Prepare`.
#[derive(Args)]
pub(crate) struct PrepareCmd {
    /// Input HTML file (raw email), relative to the working directory after -C
    pub(crate) input: String,
    /// Output HTML file (self-contained fixture), relative to the working directory after -C
    pub(crate) output: String,
}

// `brokkr html-extract`'s arguments; see `Command::HtmlExtract`.
#[derive(Args)]
pub(crate) struct HtmlExtractCmd {
    /// Input HTML file (already prepared), relative to the working directory after -C
    pub(crate) input: String,
    /// CSS selector to extract (single element)
    #[arg(long, conflicts_with_all = ["from", "to"])]
    pub(crate) selector: Option<String>,
    /// Start of sibling range to extract (inclusive)
    #[arg(long, requires = "to", conflicts_with = "selector")]
    pub(crate) from: Option<String>,
    /// End of sibling range to extract (inclusive)
    #[arg(long, requires = "from", conflicts_with = "selector")]
    pub(crate) to: Option<String>,
    /// Output HTML file (extracted sub-fixture), relative to the working directory after -C
    pub(crate) output: String,
}

// `brokkr outline`'s arguments; see `Command::Outline`.
#[derive(Args)]
pub(crate) struct OutlineCmd {
    /// Input HTML file (prepared), relative to the working directory after -C
    pub(crate) input: String,
    /// Maximum nesting depth before collapsing
    #[arg(long, default_value_t = DEFAULT_OUTLINE_DEPTH)]
    pub(crate) depth: usize,
    /// Show full tree with no depth limit
    #[arg(long)]
    pub(crate) full: bool,
    /// Print suggested CSS selectors for top-level sections
    #[arg(long)]
    pub(crate) selectors: bool,
}

// ---------------------------------------------------------------------------
// Shared program arguments
// ---------------------------------------------------------------------------

/// How `run` and `serve` build their program, and an optional second target
/// handed to it.
#[derive(Args, Clone, Default)]
pub(crate) struct ProgramArgs {
    /// Dev profile (overrides `[bin] debug`)
    #[arg(long, conflicts_with = "release")]
    pub(crate) debug: bool,

    /// Release profile (overrides `[bin] debug = true`)
    #[arg(long)]
    pub(crate) release: bool,

    /// Cargo profile by name: `dev`, `release` or a custom
    /// `[profile.<name>]` (overrides `[bin] profile`/`debug`)
    #[arg(long, value_name = "NAME", value_parser = crate::build::RustProfile::parse,
          conflicts_with_all = ["debug", "release"])]
    pub(crate) profile: Option<crate::build::RustProfile>,

    /// Cargo features to enable. Forwarded verbatim to cargo, which
    /// validates them - comma- or space-separated, repeatable.
    #[arg(long, short = 'F', value_name = "LIST")]
    pub(crate) features: Vec<String>,

    /// Enable all Cargo features.
    #[arg(long, conflicts_with = "features")]
    pub(crate) all_features: bool,

    /// Disable default Cargo features.
    #[arg(long)]
    pub(crate) no_default_features: bool,

    /// Build this commit in a persistent worktree, then run it from the
    /// current directory - the A/B partner of a plain `run`. Remove the
    /// worktrees with `brokkr clean --worktrees`.
    #[arg(long, value_name = "REF")]
    pub(crate) commit: Option<String>,

    /// Also build this target. Hand the program its launcher in
    /// `BROKKR_WITH_EXE` and its raw snapshot in `BROKKR_WITH_ARTIFACT`.
    #[arg(long, value_name = "TARGET")]
    pub(crate) with: Option<String>,

    /// Build the `--with` target at this commit (the program's own
    /// `--commit` is separate)
    #[arg(long, value_name = "REF", requires = "with")]
    pub(crate) with_commit: Option<String>,

    /// Cargo features for the `--with` target, forwarded verbatim
    #[arg(long, value_name = "LIST", requires = "with")]
    pub(crate) with_features: Vec<String>,

    /// Enable all Cargo features of the `--with` target
    #[arg(long, requires = "with", conflicts_with = "with_features")]
    pub(crate) with_all_features: bool,

    /// Disable default Cargo features of the `--with` target
    #[arg(long, requires = "with")]
    pub(crate) with_no_default_features: bool,
}

impl ProgramArgs {
    pub(crate) fn peer_flag(&self) -> Option<&'static str> {
        [
            (self.with_commit.is_some(), "--with-commit"),
            (!self.with_features.is_empty(), "--with-features"),
            (self.with_all_features, "--with-all-features"),
            (self.with_no_default_features, "--with-no-default-features"),
        ]
        .into_iter()
        .find_map(|(set, flag)| set.then_some(flag))
    }

    /// Whether any flag was given: `serve --stop` and bare `serve` take none.
    pub(crate) fn is_empty(&self) -> bool {
        !self.debug
            && !self.release
            && self.profile.is_none()
            && self.features.is_empty()
            && !self.all_features
            && !self.no_default_features
            && self.commit.is_none()
            && self.with.is_none()
            && self.peer_flag().is_none()
    }
}

/// Arguments shared by the litehtml and sluggrs visual runners.
#[derive(Args)]
pub(crate) struct VisualArgs {
    /// Fixture or snapshot ID (or unique prefix)
    #[arg(value_name = "ID")]
    pub(crate) fixture: Option<String>,
    /// Run all fixtures/snapshots
    #[arg(long)]
    pub(crate) all: bool,
}

/// Flags accepted only by the litehtml visual runner.
#[derive(Args)]
pub(crate) struct LitehtmlVisualArgs {
    /// Run all fixtures tagged with this suite name
    #[arg(long, conflicts_with = "all")]
    pub(crate) suite: Option<String>,
    /// Force-regenerate Chrome reference artifacts before comparing
    #[arg(long)]
    pub(crate) recapture: bool,
}

#[cfg(test)]
mod results_args_tests {
    use super::Cli;
    use clap::{Parser, error::ErrorKind};

    #[test]
    fn invocation_metric_requires_a_key_and_invocation() {
        let args = ["brokkr", "results", "--invocation", "abc", "--metric"];
        assert!(Cli::try_parse_from(["brokkr", "results", "--metric", "kv.bytes"]).is_err());
        for bad in ["", "kv.", "bytes", "kv. "] {
            assert!(Cli::try_parse_from(args.into_iter().chain([bad])).is_err());
        }
        assert!(Cli::try_parse_from(args.into_iter().chain(["kv.bytes"])).is_ok());
    }

    #[test]
    fn invocation_rejects_explicit_limits_and_hidden() {
        let args = ["brokkr", "results", "--invocation", "abc"];
        assert!(Cli::try_parse_from(args).is_ok());
        for extra in [
            &["--top", "0"][..],
            &["--top", "10"][..],
            &["--limit", "20"][..],
            &["-n", "20"][..],
            &["--hidden"][..],
        ] {
            let parsed = Cli::try_parse_from(args.into_iter().chain(extra.iter().copied()));
            assert!(matches!(parsed, Err(error) if error.kind() == ErrorKind::ArgumentConflict));
        }
    }
}

#[cfg(test)]
mod serve_args_tests {
    use super::Cli;
    use clap::{Parser, error::ErrorKind};

    #[test]
    fn serve_grace_fits_the_registry_and_ready_text_is_nonempty() {
        let max = crate::serve::MAX_GRACE_SECS.to_string();
        let above = (crate::serve::MAX_GRACE_SECS + 1).to_string();
        assert!(Cli::try_parse_from(["brokkr", "serve", "srv", "--grace", &max]).is_ok());
        assert!(Cli::try_parse_from(["brokkr", "serve", "srv", "--grace", "0"]).is_ok());
        assert!(matches!(
            Cli::try_parse_from(["brokkr", "serve", "srv", "--grace", &above]),
            Err(err) if err.kind() == ErrorKind::ValueValidation
        ));
        assert!(Cli::try_parse_from(["brokkr", "serve", "srv", "--ready", "Listening"]).is_ok());
        assert!(Cli::try_parse_from(["brokkr", "serve", "srv", "--ready", ""]).is_err());
    }

    #[test]
    fn only_stack_up_restart_and_start_read_config_or_take_the_hold() {
        for (args, config_free) in [
            (&["stack"][..], true),
            (&["stack", "down", "dev"][..], true),
            (&["stack", "down", "key:dev-0"][..], true),
            (&["stack", "stop", "dev", "api"][..], true),
            (&["stack", "forget", "dev", "op"][..], true),
            (&["stack", "up", "dev"][..], false),
            (&["stack", "restart", "dev"][..], false),
            (&["stack", "restart", "dev", "api"][..], false),
            (&["stack", "start", "dev", "runner"][..], false),
        ] {
            let parsed = Cli::try_parse_from(["brokkr"].into_iter().chain(args.iter().copied()))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            let super::Command::Stack(stack) = &parsed.command else {
                panic!("{args:?} is not a stack command");
            };
            assert_eq!(stack.reads_no_config(), config_free, "{args:?}");
            assert_eq!(
                crate::cli::CommandSpec::reads_only(&parsed.command),
                config_free,
                "{args:?}"
            );
        }
        assert!(Cli::try_parse_from(["brokkr", "stack", "stop", "dev"]).is_err());
        assert!(Cli::try_parse_from(["brokkr", "stack", "up"]).is_err());
        assert!(Cli::try_parse_from(["brokkr", "stack", "start", "dev"]).is_err());
    }
}
