# Defects in storing, publishing and showing bench results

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

These were found by reading the source while other findings were resolved. The
examples are cases derived from the code, not observed failures.

## RES-034 - A captured environment value with a newline breaks its line in the results views

Reported from: work on keeping multiline param keys on one line.

A variable that `capture_env` in `brokkr.toml` matches is stored with its value as it is, newlines included: `capture_env_entries` in `src/config_parts/invocation.rs` skips only values that aren't UTF-8. Three views print the value unescaped:

- **The table**: `env_cell` in `src/bench/results/table.rs` joins the values and cuts the cell at 40 characters. A newline within those 40 splits the row, and the env column is padded to the length of the joined text.
- **Compare**: `env_line` in `src/bench/results/compare.rs` prints both values when they differ, uncut. The rest of a value then starts a line of its own under the pair.
- **The view of one run**: `context` in `src/bench/results/single.rs` prints each variable as a field, so the rest of a value starts at the left edge, where the field names are. `params` in the same file does this to a param key with a newline, which the table and compare now escape.

It takes a captured variable whose value has a newline, such as a build label of several lines.

Escape the names and values where these views print them, by the rule `param_key` in `src/bench/results/mod.rs` has for param keys: control characters and literal backslashes. Use it in `params` in `single.rs` too. The stored values stay as they are.
