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
