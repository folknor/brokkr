# Defects in durable state and filesystem primitives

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

## STO-001 - History and bench argv can retain URL userinfo

Reported from: storage-fs.

`docs/commands/results.md` promises to remove both URL credentials and sensitive URL parameters from stored argv. The two rules interfere in `src/history.rs`.

Consider the single argument `https://example-user:sample@host/path?token=value`. In `redact_secret_argv` the first equals sign splits off a supposed assignment name ending in `?token`. The component matcher recognizes `token`. The assignment branch copies the whole left side verbatim and continues, producing `https://example-user:sample@host/path?token=<redacted>`. The URL scrubber never sees the authority. A URL without the query would have had the userinfo removed.

This reaches `record_history` through `redact_argv`, and `child_evidence` in `src/bench/runner/host.rs` uses the same function. History can also travel as the next run's `previous_command`. The problem therefore extends to remote publications. Another case is a normal env value containing two space-separated URLs. `redact_url_credentials` finds only the first authority, so userinfo in a second URL after the first path survives `redact_env_value`.

Recognize the actual flag or assignment key separately from URL syntax. Scrub every URL in retained values, including positional arguments. Test both cases in the serialized history and child records, plus an ordinary URL with an unrelated query that should survive intact.

## STO-002 - Captured diagnostics miss assignments inside other fields

Reported from: storage-fs.

The contract on `redact_secret_text` includes credential-named fields assigned with `=`. In a line such as `env="API_TOKEN=sample"`, `FIELD_VALUE_RE` consumes the entire quoted assignment for the key `env`. `redact_secret_fields` skips that match because the outer key is ordinary. The iterator resumes after the closing quote. No other pass handles the nested assignment. The same happens for `--env=API_TOKEN=sample`, even though the argv renderer handles that spelling.

This matters on the output paths in `src/script_check.rs`, `src/process/inflight.rs` and `src/check_cmd/conventions.rs`. These callers use the returned text for diagnostics. Find candidate keys first and consume a full value only when the key calls for redaction. Test both spellings alongside a plain assignment and an unrelated quoted diagnostic.

## STO-003 - Credential name matching is quadratic on uppercase runs

Reported from: storage-fs.

A separate cost in both redactors is that `sensitive_name` counts the preceding uppercase run by scanning backwards at every uppercase letter. A long uppercase field takes quadratic work even when it is ordinary. Carrying the run length forward gives the same component boundaries in one pass.

## STO-004 - A writable SQLite handle can be read-only

Reported from: storage-fs.

`crates/sqlite/src/lib.rs` calls `Writable` an explicit write capability. `Store::open_existing` in `crates/bench-store/src/lib.rs` promises an open for writing. Neither disk constructor checks the access SQLite actually obtained.

In bundled SQLite's `unixOpen`, a failed read-write open can retry with `O_RDONLY`. The read-only fallback is a successful open. rusqlite's `InnerConnection::open_with_flags` accepts that success. Consider a readable, mode 0444, already stamped current WAL database in a writable directory, with readable WAL state, opened by an ordinary user. Connection setup changes connection settings, the requested journal mode is already in effect, and `Writable::migrate` returns after inspection. None of these needs to change the main file.

`src/bench/runner/mod.rs` opens the local destination in `prepare` and can now carry out the measurement before discovering at publication that the connection cannot write. The local path has no remote replay outbox. The results server's `owner::own` can likewise hand this connection to the worker at startup.

Check SQLite's main database read-only flag in both disk constructors before constructing `Writable`. Preserve a typed read-only error for the history recorder. Test both constructors on a current WAL file under a nonprivileged account and keep the ordinary read path working. This check establishes the connection's actual access at open time. Later write failures still need their existing handling.

## STO-005 - A FIFO at a database name hangs a reader before the busy timeout

Reported from: storage-fs.

The shared existing-file open promises absence for a missing file and propagation of inspection or SQLite errors. `HistoryDb::at_bench_start` specifically promises a warning and a start time when history cannot be read. A static FIFO at `history.db` without a writer defeats that fallback.

`open_existing` passes the path straight to SQLite. It consults metadata only after an open error. For a fresh read-only connection the bundled Unix VFS uses `O_RDONLY` without `O_NONBLOCK` in `unixOpen` and `robust_open`. Linux waits for a writer. The SQLite busy handler handles database contention and cannot time out that open. The bench start clock is sampled after the attempted open. The same problem reaches `brokkr history`, local results and `VisualDb::open_read_only`. The visual writable path already rejects a nonregular database, as does check runtime history.

Check the resolved file type before opening an existing main file, preserving each caller's symlink policy and the distinction between absence and inspection failure. Do not substitute a procfs descriptor path for SQLite's database name without accounting for side files and locking. Test a static FIFO with no writer in an isolated, time-bounded process. A precheck covers this case under stable names and does not provide exclusion against concurrent replacement.

## STO-006 - Private publications can be impossible to recover

Reported from: storage-fs.

`reference/atomic-replacement.md` accurately says the private seed journal keeps its creation permissions. That choice breaks the recovery promise in `src/check_cmd/fixture_lint/lock.rs` and the replay instructions in `docs/commands/bench.md` under restrictive owner masks.

In an existing accessible directory without a default ACL, a umask of 0277 turns the requested 0600 into 0400. The newly created read-write descriptor still permits writing and locking. `Staged::new` checks only group and other bits, and `Mode::Private` leaves the mode unchanged. The seed journal can be committed and the fixture changed. After a hard exit, `SeedJournal::recover` opens the journal with both read and write access and fails before it can restore the fixture. Resetting the umask does not repair the published inode.

With a mask of 0477 the private file is write-only. An outbox entry can be durably published and left pending after a failed send, but `Outbox::replay` cannot reopen it for reading. Use pre-existing accessible directories in the tests to isolate the file mode effect.

Require the owner access each recovery reader needs before publication. Either establish and verify private owner permissions on the staged descriptor or fail while the old state is intact. Test the recovery open after dropping all original descriptors. For the journal, also check that refusal precedes changing Cargo.lock.

## STO-007 - Some staging failures leave entries before cleanup takes ownership

Reported from: storage-fs.

The atomic replacement reference promises removal of an abandoned stage still identified by its inode. The cleanup guard starts too late in several paths in `src/atomic_write.rs`.

- In `create_stable_stage`, let the exclusive open consume the last available descriptor. The file metadata lookup works, then creating the Unix datagram socket fails with EMFILE. The function returns before constructing `Staged`. The descriptor closes and the empty partial entry remains. A later stable attempt can reclaim it.
- In `replace_symlink`, `symlink_at` can succeed and the following `O_PATH` open fail with EMFILE. Only rename failure has explicit cleanup. The per-process symlink remains. The same gap exists at the metadata and identity checks before rename.
- The ordinary creation-mode probe has no cleanup guard if its metadata lookup fails.

Arrange fallible resource acquisition before namespace mutation where possible. Give the newly created entry cleanup ownership as early as its identity can be established. For stable stages retain the competing claimant rule, since a failed bind due to a live claimant cannot justify unconditional unlink. Exercise failures after creation and check both leftover names and preservation of substituted entries.

## STO-008 - A history end date of 9999-12-31 matches nothing

Reported from: storage-fs.

**Inclusive end date.** `HistoryCmd::until` promises the entire UTC day. `validate_since` accepts `9999-12-31`. `HistoryDb::query` compares timestamps against `datetime(?N, '+1 day')` for bare dates. The following midnight exceeds SQLite's maximum Julian day in `validJulianDay`. The result is NULL, so every comparison fails, even for a row from 2026. The explicit upper bound `9999-12-31 23:59:59` works. Bind that day's inclusive last second for bare dates, matching the stored precision. Extend `until_date_includes_that_whole_day` with the final representable date.

## STO-009 - A long literal command filter exceeds SQLite's pattern limit

Reported from: storage-fs.

**Literal command substring.** `HistoryCmd::command` accepts a string without a length restriction. `contains_pattern` doubles each underscore, percent sign and backslash and adds two wildcards. A term of 25,000 underscores becomes 50,002 bytes. Bundled SQLite's default `SQLITE_MAX_LIKE_PATTERN_LENGTH` is 50,000 bytes and `likeFunc` raises a pattern complexity error when evaluating it. The original term fits comfortably in one Linux argument. The failure applies to both historical joined text and JSON elements. Use a literal substring predicate with ASCII folding on both operands, preserving the existing JSON element boundaries. Test a long match and miss and keep the current wildcard and case tests.

## STO-010 - The trim parser credits noncanonical success lines

Reported from: storage-fs.

`src/fstrim.rs` describes `parse` as requiring each complete line in its exact form and stopping at the first malformed line. The version parser even rejects a leading plus and redundant zeroes. In `src/fstrim_wire.rs`, stage numbers use ordinary Rust integer parsing. After the valid header, lock and target lines from the existing test fixture, the following body with a final newline and exit 0 passes `Trim::completed`.

```text
sync ok +1
trim ok 0002 +3
```

The helper's formatter cannot emit those spellings. Device components also accept redundant zeroes. A different version header still allows stage credit, although the version check in `completed` prevents overall success. `to_reset` omits the protocol, so that particular explanation for incomplete status disappears from the stored record.

Use canonical decimal decoding for live fields and stop crediting stages at a mismatched version. Keep the historical reset decoder separate as the existing compatibility tests require. These are parser-only cases. I found no normal helper emission of those malformed lines.

## STO-011 - History help overstates recording coverage

Reported from: storage-fs.

The long help in `src/cli/schema.rs` and module description in `src/history.rs` say every invocation is recorded. `run_cli` in `src/main_parts/bootstrap.rs` deliberately excludes history itself, check history, check audit, clean dry runs, bare lock, kill and bare guard. Early exits such as version output also bypass recording. A successful history lookup followed by another lookup therefore never shows the first one. The recovery and inspection exclusions have explicit reasons. Describe the best-effort coverage and exclusions in help and keep those commands independent of recording.

## STO-012 - Read-only opens do not check for WAL as the reference says

Reported from: storage-fs.

`reference/bench-store.md` says opening refuses a file where WAL does not take. Only writable preparation requests and verifies WAL. In `crates/bench-store/src/schema.rs`, a current stamped store in DELETE mode passes the read-only fast path without any journal-mode check. This demonstrates the narrower check, without establishing whether that filesystem supports WAL. Clarify that the requirement is enforced on writable opens and migrations if current read-only access is intentional.

## STO-013 - Civil dates render negative years with a short width

Reported from: storage-fs.

`CivilDate::iso` promises ISO YYYY-MM-DD and accepts negative years. The signed width in `Display` includes the sign, so year -1 renders as `-001` before the month. The arithmetic tests cover negative years but only round-trip day counts. Define the supported display range or format a separate sign and padded magnitude. I found no ordinary current-date failure from this discrepancy.
