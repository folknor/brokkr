# Defects in config, the CLI, startup and dispatch

1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.

These come from hunters who read the source and ran nothing. The examples are
cases derived from the code, not observed failures.

## CFG-001 - Install can publish from a checkout that has turned installation off

Reported from: config-cli, run-serve-stack.

`docs/commands/run.md` promises that install refuses a changed config across
the lock wait so the plan agrees with the checkout being stamped.
`docs/brokkr.toml.md` says `[bin] install_enabled = false` refuses before
building. The location rule gives the working directory precedence over
its immediate parent.

Consider a single-bin repo without a config in either location. Queue
`brokkr install` behind another command, then switch the checkout to a
revision containing this file before releasing the lock.

```toml
project = "demo"
[bin]
install_enabled = false
```

In `src/main_parts/dispatch.rs::run`, the opt-out is checked against the
original detection before acquiring the lock. In
`src/main_parts/bootstrap.rs::run_install`, the entire recheck is conditional
on having had a detection. This invocation skips it, hands no bin config or
steps to `cmd_install`, and can install the sole package at the new revision.
The same problem occurs with a parent config at startup. Create a nearer
config while the command waits and it recomposes the old parent by absolute
path, which can still compare equal. In that case it can even run the
parent's old post-install steps against a checkout now governed by the
child. Re-entering the lock calls `detect_roots`, but nothing compares the
result with the original decision or uses it to refresh the plan.

There's a second gap even at a stable root. Composition consumes `include`
and discards shadowed values. Changing the include list from one file to an
identical copy, or editing a shadowed value, passes the table comparison.
That breaks the documented file-change check even when the plan is equivalent.

Revalidate the discovery result under the hold, including absence and root
precedence, before applying the old tree policy. Compare the selected project
sources with the originals, retaining path and content identity from the
first read. Refuse a changed selection instead of mixing a newly discovered
root with the old command context. Test all three transitions above and an
unchanged parent. Assert no build, publication or post-install step on drift.

From run-serve-stack:

**High.** The build stamp section of `docs/commands/run.md` promises refusal when config changes during the lock wait. The install opt-out is supposed to prevent publication.

Start with a sole-bin workspace without a config, or with the governing config one level above it. While install waits, switch the checkout to one with a local `brokkr.toml` setting `[bin] install_enabled = false`. Startup has already run detection and `install_opt_out`. Under the hold, `run_install` in `src/main_parts/bootstrap.rs` skips revalidation entirely for an initially unconfigured tree. For parent detection it recomposes only the old parent file. The parent still compares equal. `context::reenter_command_lock` rediscovers roots but reuses the held lock and never checks the old selection against the new one.

The new checkout's packages can therefore be installed and stamped with the old policy and steps. Recheck the winning config location, including absence, before using the original plan under the hold. Test both transitions above. Separately, the current equality check compares composed TOML values, so the literal promise about any changed file is stronger than the check even at a stable location.

## CFG-002 - Install can wait forever for a second config writer under the global lock

Reported from: config-cli.

The include contract explicitly supports FIFOs in the project, included
and user files. `src/config_parts/user.rs` also describes one read per
invocation. A regular project config with `include = ["shared.toml"]` and a
FIFO at that path suffices. Have one writer supply a valid table and close
the pipe. Detection finishes normally. Even with no lock contention,
`run_install` calls `config::compose` a second time after the blocking hold
is acquired. `Walk::enter` opens the FIFO again. The first writer is gone,
so this open can block indefinitely while other projects queue. A user FIFO
has the same problem through `load_user_table`, including when all it supplied
was a user-only results server removed before merging.

Retain the first read of stream inputs as invocation data. Recheck path
identity and revalidate ordinary files without asking a one-shot source to
replay. Include a bounded test with one writer, a regular project root and a
FIFO include, plus the user override case. Check that a waiting second
command can acquire the lock. Rejecting FIFOs at load would break the config
contract.

## CFG-003 - Retired project sections corrupt reserved stdout

Reported from: config-cli.

`reference/output.md` says startup applies the stdout policy before reporting
detection warnings. In a piners checkout with this valid config, inspect
stdout alone from `brokkr lock --json`.

```toml
project = "piners"
[piners]
```

`run_cli` in `src/main_parts/bootstrap.rs` calls `project::detect_optional`
before `parse_cli` and `reserve_stdout`. The retired arm of
`src/config_parts/project_config/mod.rs::ProjectConfig::parse` calls
`console.warn` immediately. In `src/output/console.rs`, that goes through
`emit_tag` to `Stream::Out`. The fresh renderer has no reservation yet.
The warning therefore precedes the JSON. It also contaminates a successful
`brokkr build` path, a child's inherited stdout and results exports. With
`[bin] install_enabled = false`, even the promised empty `install --names`
listing contains a line. The same branch handles mogwai, ratatoskr and
dellingr.

Use the existing startup diagnostic channel as the user config reader and
visual threshold warning do, or collect all detection warnings and route
them after parsing. Keep the retirement notice and the raw section. Test
the actual startup sequence with separate stdout and stderr captures. A
test of `reserves_stdout` alone cannot see this ordering failure.

## CFG-004 - Serve skips live tree policy for a configured peer under --commit

Reported from: config-cli, run-serve-stack.

`docs/commands/serve.md` promises the same configured program resolution as
run. The config reference promises pin suppression and rustflag edits on
the tree Cargo uses. Take a checkout with a pinned toolchain and two bins.

```toml
project = "demo"
disable_toolchain = true
[program.api]
bin = "server"
with = ["helper"]
```

Compare `brokkr serve --commit HEAD api` with the same invocation adding
`--with helper`. The peer is live in both, since neither supplies
`--with-commit`. The explicit matching peer is accepted by
`RunRequest::resolve_parts`.

Dispatch resolves only `Command::Run` before deciding whether to call
`lock.edit_tree` for the live build root. For serve,
`src/cli/visibility.rs::CommandSpec::uses_worktree` sees a commit and a
missing CLI `program.with` and returns true. Dispatch skips the live edit.
It resolves the program later in the serve arm, where the configured peer
finally appears. In `ProgramTrees::with_build_roots`, the peer's
`with_root(None)` passes the live root straight through. Only the outer
commit goes through `context::with_worktree` and gets its own edit.
`build_peer` now runs with the live pin still in place. It can fail on an
unavailable toolchain or compile with different flags. Spelling out the
identical peer makes the early decision false and changes that outcome.
A peer selected by `command.SUB` has the same issue.

Resolve both start modes once before lock policy selection, reuse the
resolved request for launch and apply `uses_worktree_only` to its actual
peer list. Test implicit, explicit, subcommand-selected and cleared peers,
including both commits supplied. Observe both trees during the build and
restoration after failure.

From run-serve-stack:

**High for mixed builds.** `docs/brokkr.toml.md` promises toolchain disabling and rustflag filtering in the tree Cargo uses. The program and peer choose commits independently.

Let `[program.api]` select a bin and `with = ["worker"]`. With `serve api --commit REF` and no explicit peer flags, the server is historical and the worker is live. Dispatch resolves programs early only for `run`. For serve, `CommandSpec::uses_worktree` in `src/cli/visibility.rs` sees a commit and no CLI `with`, declares the invocation entirely historical, and dispatch skips the live `lock.edit_tree`.

Later `RunRequest::resolve_parts` adds the configured peer. `ProgramTrees::with_build_roots` calls `with_root(None)` for it, which directly uses the live tree. Only the historical checkout receives an edit. The worker can use the disabled toolchain pin or flags the project explicitly strips. Spelling the same peer explicitly changes the result. A peer selected by `command.SUB` has the same problem.

Resolve the serve request before selecting tree policy and reuse `uses_worktree_only` on that request. Compare implicit and explicit peers, including a subcommand that adds or clears the peer.

## CFG-005 - A comma in profiling features lets instrumented timing runs pass

Reported from: config-cli.

`docs/brokkr.toml.bench.md` describes each profiling entry as one package
feature. The Build section of `docs/commands/bench.md` promises a timing arm
fails if Cargo resolved any profiling feature, even through defaults.

```toml
[bench.sample]
script_file = "sample.lua"
hotpath_features = ["trace,metrics"]
```

Use a package with features `trace` and `metrics` that enables both by
default. `src/config_parts/bench.rs::check_recipe` rejects whitespace,
slashes and colons but accepts the comma. It compares whole strings for
overlap. `src/build_purpose.rs::Features::values` passes one value to
`--features`, which Cargo splits on commas. A hotpath build therefore asks
for two features. The timing guard in `src/bench/runner/mod.rs` searches
`built.unit_features` for the literal string `trace,metrics`. Cargo reports
the two individual names, so neither triggers the refusal. Even a trailing
comma in `["trace,"]` defeats the comparison. The allocation list has the
same issue, including the subtraction of shared features for hotpath runs.

Compare resolved names with the feature tokens Cargo actually sees. Cover
both lists, the shared-feature difference and older `before` recipes. Retain
the authored strings and the ability to load them. Tightening the schema
or changing the outcome of existing combined entries needs a compatibility
decision. An audit diagnostic can identify affected recipes first.

## CFG-006 - Unchanged NaN values make install report a fictitious config edit

Reported from: config-cli.

`run_install` uses ordinary TOML table inequality. This file loads in a
generic project because `bench::parse` only requires `data` to be a table.

```toml
project = "demo"
[data]
missing = nan
```

A full install reads it twice and refuses with the changed-while-waiting
message even on an idle machine. The nested float is unequal to itself.
This also affects explicitly preserved nonfinite visual thresholds, as in
`src/config_parts/project_config/sluggrs.rs::historical_dimensions_and_thresholds_still_load`.
The stored config comparison in `src/bench/config_snapshot.rs::Value::equal`
already acknowledges this property. Comparing original project file bytes
as in CFG-001 handles this case too. Test an unchanged NaN, a change from
NaN to a number and a real install plan change. Do not ban NaNs in opaque
project data.

## CFG-007 - Exact environment matching cannot express values containing equals

Reported from: config-cli.

`docs/commands/results.md` offers exact matching of captured variables and
`docs/commands/clippy.md` allows overriding the merged environment.
`capture_env_entries` in `src/config_parts/invocation.rs` preserves a UTF-8
value like `mode=fast`. Both `results --env APP_OPTS=mode=fast` and
`clippy --env APP_OPTS=mode=fast` fail in clap. The two validators in
`src/cli/validation.rs` count every equals sign and insist on exactly one.
Quoting the argument does not change the count. A substring grep cannot
provide the same exact filter.

The downstream results arm and `command_args::parse_env_overrides` already
use `split_once`. Use that same rule at the CLI boundary, preserving the
existing empty-value and command-specific key rules. Exercise a value with
multiple separators, an empty value and a missing separator through clap
and dispatch.

## CFG-008 - Include errors stop naming the including file

Reported from: config-cli.

The Include section promises errors naming the including file for malformed
includes and refuses reaching a file twice.

- With `brokkr.toml -> common.toml -> bad.toml` and invalid TOML in the
  leaf, `Walk::enter` uses `named_by` for canonicalization and read errors,
  then switches to `at` for syntax errors, a forbidden project key or a bad
  include list. That names only the leaf. The direct parent disappears
  precisely when the operator needs to locate the edge in a shared graph.
  Keep both names and the existing source-free line diagnostic.

## CFG-009 - The include repeat guard misses hard links to one file

Reported from: config-cli.

The walk's `seen` and `active` sets contain canonical paths. Two hard links
in one directory to the same file have different canonical paths.
Including both admits both copies of an unnamed `[[dependency_rule]]`
and joins them in `merge_entries`. The repeat guard's stated reason is
preventing exactly this duplication. Preserve existing accepted layouts
pending a decision on identity. Document the actual canonical-path rule
and consider an audit warning for repeated regular-file identities.
Replacing the rule with inode-based rejection would break loading, and
hard links in different directories can also have different include bases.

## CFG-010 - Bundled project topics leak across projects

Reported from: config-cli.

`src/man.rs` describes project-scoped topics and its
`scoped_topics_stay_in_their_project` test explicitly claims isolation.
`TOPICS` assigns pbfhogg to `Bench`, whose visibility is `Any`. It is
therefore listed even without detection. Both litehtml and sluggrs use
`Visual`, which admits both projects. Each can open the other's project
page. The test checks the positive cases and just one unrelated negative
case. The same predicate powers listing and opening.

Give project pages their own project applicability using the existing
visibility type. Keep the shared visual page available to both. Check the
full project-by-topic matrix including an unknown project and no detection,
and review generic links to project pages before narrowing availability.

## CFG-011 - The README's dataset hash examples are rejected

Reported from: config-cli.

The README says `sha256` is an alias. `hosts::refuse_retired_sha256`
explicitly rejects that pin and the datasets page explains migration.
The README's quoted `xxhash` placeholders also fail the required 32-hex
parser. Omit optional hashes in the example or supply valid examples.

## CFG-012 - Focused tests need a config the guide says they do not

Reported from: config-cli.

`docs/commands/test.md` promises focused tests in any Cargo project.
`Test` has `ConfigNeed::Required` and dispatch calls `require_detection`
even with an explicit package. A Cargo checkout with no config cannot
follow that introduction. Clarify the prerequisite if deliberate.

## CFG-013 - install_feature_check accepts path-only configs the docs exclude

Reported from: config-cli.

The core config page says `install_feature_check` requires an explicit
`install` list. `programs::parse_bin` uses `selects_install()`, which also
accepts just `install_paths`. `member_check::parse` builds the implied
gate for that case too. Correct the page and the refusal text without
invalidating path-only configs.

## CFG-014 - The core include rule omits the bench paths that resolve beside their file

Reported from: config-cli.

The core Include section says every path except `include` and
`script_file` resolves against the project root. The bench reference and
`parse_lib`, `parse_tests` and `parse_registry` resolve `bench_lib`,
`bench_tests`, `bench_scripts` and the exemption list beside their own
declaring files. A shared file in a sibling directory gives observably
different paths. Document these exceptions in the core rule.

## CFG-015 - A policy names a CLI path that does not exist

Reported from: config-cli.

`CLI_DEFAULT_POLICIES` advertises `litehtml outline --depth`. The command
catalogue exposes only top-level `outline`. The broken override reaches
both `env --policies` and the generated reference. The index test compares
two copies of the same metadata, so it cannot catch a nonexistent CLI
path. Check CLI overrides against the clap command tree.

## CFG-016 - Config provenance rescans every earlier key on each insertion

Reported from: config-cli.

`ConfigSources::forget` scans both complete provenance maps even for each
first insertion into an empty destination table. A flat `[data]` table
with N scalar keys incurs roughly N(N-1)/2 prior value visits on every
detection, including help. Skip invalidation on vacant entries and
index descendants by prefix for actual replacements. Preserve the tests
for table-to-scalar changes, bench script alternatives and user presets.

## CFG-017 - The bench reference check recurses once per chained param

Reported from: config-cli.

`bench::check_references` recursively calls `visit` and linearly searches
the current path on each edge. A flat series of zero-padded params
`p00000` through `pNNNNN`, each `from` referencing the next and the last
free, consumes stack proportional to the chain and quadratic path
comparisons. A sufficiently deep chain can abort detection before help
can fail open. Use an explicit traversal stack and active positions,
retaining cycle paths and the completed set. This avoids an arbitrary
new depth limit on accepted configs.
