# Hygiene: lock, processes, reservations, check and test runners, convention gates, serve, redaction

Findings from the hygiene hunt: values with more than one owner, and assumptions about the host. Sibling files: `hygiene-host.md`, `hygiene-cargo.md`, `hygiene-stores.md`. Defects are in `bugs.md`. Nothing here has been verified.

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

## Redaction

## PROC-001 - The redaction perimeter has many gaps

Sites: `src/run_log.rs`, `src/history.rs`, `src/history_cmd.rs`, `src/lock/hold_protocol.rs`, `src/lock/mod.rs`, `src/lock/collector.rs`, `src/process/spawn.rs`, `src/process/inflight.rs`, `src/check_cmd/watchdog.rs`, `src/cargo_env.rs`, `src/check_cmd/activation.rs`, `src/check_cmd/binaries.rs`, `src/check_cmd/prepare.rs`, `src/check_cmd/conventions.rs`, `src/script_check.rs`, `src/check_cmd/fixture_lint/lock.rs`, `src/check_cmd/diagnostics.rs`, `src/cargo_json.rs`, `src/textlint.rs`, `src/install_step/mod.rs`, `src/launch/mod.rs`, `src/launch/probed.rs`, `src/version_cmd.rs`, `src/env.rs`, `src/crit_cmd/mod.rs`, `src/deps/ccu.rs`, `src/serve.rs`, `src/bin/results_server/deploy.rs`, `src/db/format/single.rs`, `src/db/migrate.rs`, `src/bench/runner/host.rs`, `src/bench/runner/stored_config.rs`, `src/bench/external.rs`, `src/bench/results/host.rs`, `scripts/litehtml-prepare/prepare.js`, `src/sluggrs/cmd.rs`, `src/test_runner/hung.rs`, `src/preflight/digest.rs`.
History and bench records redact classified credentials in argv. Elsewhere:
- The run-log header writes raw argv joined with spaces (boundaries lost) plus the absolute cwd, with no private file mode.
- The holder record (mode 0644 subject to umask), socket and queue carry full argv, roots and Codex ids, and `lock` and `kill` print them.
- The lock collector clips and strips controls from `/proc` cmdlines without redacting, while the watchdog's reader redacts. Its locked path and `comm` fallback skip argv sanitising, and clipping before redaction can expose a partial value.
- `[cargo_env]` logs `NAME=value` on success, and the failing command and up to 16 KiB of stderr on failure. Inline conflicts print the full `--config` assignment, and env conflicts print both values.
- Runtime fingerprint drift prints raw build-script `rustc-env` pairs. Rustdoc command lines include the composed rustdocflags.
- Script pass notes strip some controls and redact, failure replay redacts without that normalisation, and `expect` is printed raw on mismatch.
- Fixture seed, clean and clippy failures and textlint excerpts quote raw input.
- Install prints the whole `sh -c` string. Deploy prints restart argv. Version prints remote stamp text with control characters.
- `env` prints raw mount sources and options.
- Crit echoes harness arguments and stores raw flags. Deps prints Git and registry URLs, absolute manifest paths and raw `ccu` stderr. Serve replays raw log tails, and its log uses ambient permissions.
- Probe, peer and serve environment files are 0600, but a killed writer leaves copies, and the plan file goes through a plain `fs::write`. The nextest env file is the same.
- The typed v25 scrub covers structured `brokkr_args` and `env.*`, but not older strings or `cli_args`, and it calls the live redactor, so a pre-v25 file migrates differently after a policy edit.
- Bench stores composed config, source, param keys, flag placement, Lua prints, stderr tails, records, reports and mark reasons. External lookup reports the full PATH on a miss. The previous history command is copied into the next bench document raw.
- Timeout snapshots persist raw syscall fields and thread names.
- Prepare warnings print full (possibly signed) URLs, sometimes twice, plus data-URI prefixes. Sluggrs replays raw child streams.
- Hash-cache keys hold canonical absolute paths.
The URL credential echo is a defect in `bugs.md`.
Enforcement: sensitivity-typed argv, env, URL and path fields with one redaction and escaping boundary before console, log, persistence and upload, private modes for diagnostic files, and sentinel-secret tests through every sink. Arbitrary child output can't be reliably scrubbed by pattern and needs an explicit capture and retention policy.
Reported by: all thirteen scopes.

## Child environment and launch

## Processes, signals and reaping

## PROC-006 - Process identity verification sits outside the signalling API

Sites: `src/process/reap.rs`, `src/process/mod.rs`, `src/stray.rs`, `src/test_orphans.rs`, `src/shutdown.rs`, `src/lock/collector.rs`, `src/check_cmd/watchdog.rs`, `src/lock_cmd.rs`.
`VerifiedProcess::open` reads `/proc/PID/stat` before and after `pidfd_open`. With procfs mounted from an ancestor namespace, the reads verify one process while the syscall reads the number in the caller's namespace. Stray, orphan and watchdog reaping reach `kill_verified` without the holder verification `kill --hard` uses. The collector sometimes infers the namespace from equality with `getpid`, and the watchdog walks from `getpid`. Missing namespace tokens enable a legacy procfs-only check.
Enforcement: require a verified local PID view before building a signalable identity. Namespace fixtures.
Reported by: process-and-reservations, lock.

## Lock and guard

## PROC-018 - Lock identity and the state directory are taken on trust

A shared home across machines can give the same flock to processes whose PIDs and sockets belong to different kernels.

## Reservations

## fstrim

## Check runner

## Test runner

## Convention gates

## PROC-054 - Gate inputs come from different observations of the tree

Sites: `src/scope.rs`, `src/check_cmd/phase.rs`, `src/gremlins.rs`, `src/git/tree_state.rs`.
Planning reads Git status, `TreeSnapshot` lists files and reads status again, presence is uncached and bytes are read lazily, with canonicalisation on each read or write. An editor or retargeted symlink can change what later gates see, and a changed tree can be scanned under an earlier prose-only decision. Canonical keys leave hard links as separate entries. The cache holds one mutex over blocking reads and writes, accepts absolute paths, follows symlinks and retains everything with no byte budget. Markdown can be compiled into rustdoc or man pages, which the prose shortcut ignores.
Enforcement: one invocation inventory with a content-consistency contract, per-file loading with bounded storage, and blocking I/O outside the cache lock.
Reported by: convention-gates, config-cli-startup.

## Serve
