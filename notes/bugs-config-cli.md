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
