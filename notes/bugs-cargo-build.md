# Defects in how brokkr drives cargo and describes builds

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

## BLD-005 - Clippy can silently ignore an explicit environment override

Reported from: cargo-build.

**High.** `docs/commands/clippy.md` says `--env` wins over every other source, explicitly including the sweep's composed rustflags. There are two independent ways the apparent winner can lose.

- **Encoded flags.** Use a sweep with `rustflags = ['--cfg', 'hooks', '--check-cfg=cfg(mode, values("a"))']` and pass `--env 'RUSTFLAGS=--cfg probe'`. Even with an empty inherited environment, `composed_rustflags_env` calls `RustflagsEnv::process().compose` and the space in the last token forces `CARGO_ENCODED_RUSTFLAGS`. `run_one_diagnostic_cargo` calls `merged_env`, which only resolves equal keys. Both variables survive and Cargo reads the encoded sweep flags. Code behind `cfg(probe)` goes unchecked. An inherited encoded variable has the same precedence problem even without a space-bearing token.
- **Computed variables.** Set `[cargo_env] MODE = "printf configured"` and request `--env MODE=probe`. `check_cmd/activation.rs::resolve_sweeps` puts the CLI value in the sweep. `src/process/spawn.rs` sets the pairs on the command before `cargo_env::apply_unsetting`. `src/cargo_env.rs::prepare` then sets MODE to the computed value. A skipped conditional entry removes MODE altogether. The config conflict check looks for Cargo config definitions, so this collision passes through.

The first case needs precedence over a logical flag source, including removal of a shadowing encoded value. The second needs an explicit policy at the boundary between the two documented promises. Preserve mandatory evaluation and make an incompatible request visible if a computed input must remain authoritative. Test the final child environment and the observed cfg or build-script value, beyond asserting that the sweep map contains the CLI pair.

## BLD-007 - A diagnostic launch error loses the command and its generated environment

Reported from: cargo-build, check-core.

**Medium.** `docs/commands/check.md` and `docs/commands/clippy.md` promise the failing command beside the error, including spawn failures. The command display names environment overrides so the operator can supply their values.

For an isolated rustflags sweep, `src/check_cmd/diagnostics.rs::run_one_diagnostic_cargo` constructs a command with `env_owned`, including the target pin, normally the intermediate directory pin and the composed flag variable. If `output::run_cargo` returns an error, `run_one_clippy` rebuilds the display from the initial args and only `sweep.env.keys()`. For a sweep with no explicit env that list is empty. A normal nonzero Cargo exit retains the full display. A launch failure on the same recipe loses all three names. The shape cannot tell the operator which flags variable was used.

Keep the prepared command display with the launch result on both paths. Test a failure after composition, for example a failing computed environment command, and compare the displayed override names with those on an ordinary failure.

From check-core:

The failures section promises each failing sweep's shape and command. `run_one_diagnostic_cargo` can propagate a spawn error before creating a SweepResult. `run_one_clippy` calls `Reporter::failed_invocation`, which does nothing for check, and the rustdoc closure has no equivalent. `diagnostic_job_error` adds a label and resolution, without the command. In default check output the earlier command went only to the log. On standalone Clippy, a package-mode replay with one clean and one linting package also loses the clean package's command. `command_after_success` runs only if the entire phase passed, and failure rendering selects only failed results. Keep each attempted command with its outcome and apply the reporter policy per invocation.

## BLD-008 - Text build failures can report zero errors and discard the actual cause

Reported from: cargo-build.

**Medium.** `src/cargo_filter.rs` promises raw fallback for unexplained build failures. `src/test_cmd/plan.rs::build_failed_report` relies on this reader for both captured builds, using `json-render-diagnostics` with the diagnostics on stderr.

Consider this stderr from a failed compilation with a warning and a compiler process that then died.

```text
warning: unused variable: x
 --> src/main.rs:2:9
error: could not compile `app` (bin "app")

Caused by:
  process didn't exit successfully: rustc ... (signal: 9, SIGKILL: kill)
```

`parse_clippy` removes the failure summary before grouping. The cause becomes a continuation of the warning. The warning projection keeps its location and discards the process failure. One warning makes `sorted.is_empty()` false, so the raw fallback never runs. The operator gets zero errors, one warning and BUILD FAILED. With no warning the summary alone would have triggered raw replay. A nonempty stream with no recognized header also disappears behind the generic empty message.

For a known failed build, retain raw stderr when no error survived, and preserve Cargo cause chains separately from compiler summaries. Test the stream above both with and without the warning and a wrapper-only stderr failure.

## BLD-011 - Reading a build stamp accepts a missing final newline

Reported from: cargo-build.

**Stamp format boundary.** `crates/build-stamp/src/lib.rs::file_stamp` uses the same optional-LF parser as the server identity line. An ELF section missing just its final LF reads as valid even though the install documentation specifies the LF and says malformed stamps are unreadable. Install's exact read-back check catches this during publication. The discrepancy is in later reads. Separate the two framing checks or document that readers accept both historical spellings.
