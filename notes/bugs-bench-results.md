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

These come from hunters who read the source and ran nothing. The examples are
cases derived from the code, not observed failures.

## RES-001 - Replay can say a committed run was never stored

Reported from: bench-results.

The publication contract in `reference/bench-store.md` says that a refusal proves non-application of that attempt alone. The outbox explicitly covers a crash after commit. `docs/commands/bench.md` promises to distinguish an unknown publication from a known failure.

Consider this sequence.

1. The server commits U. The connection fails before the acknowledgement arrives, or the client dies before unlinking U.pending.
2. The operator replays U while the server is down. Each new connection is refused. The same problem occurs if every replay attempt gets a current, well-formed busy reply.
3. `Outbox::replay` in `src/bench/outbox.rs` calls the same `send` as a fresh publication. `Client::publish_bytes` reaches `publication::write` with a new empty uncertainty latch. The new attempts all prove themselves unapplied. The final error says "run U was not stored at ..." even though U is committed. The accompanying outbox warning encourages another replay but does not correct the claim.

The outbox stores the destination and body alone. An entry can represent a write never attempted, a write still running or a settled write whose unlink failed. There is no way to initialize its replay as known absent. Treat a replay as having an unknown prior outcome until acknowledged, or report only what the replay established. Keep the distinction between uncertainty inherited from the file and a numbered attempt in this process. Test the sequence above, then replay against a working store and require AlreadyStored and removal of the entry.

## RES-002 - The importer's success tally can acknowledge the wrong publication

Reported from: bench-results.

`reference/bench-store.md`, On the wire, requires a current protocol header, the expected answer kind and the request UUID to settle a write. `examples/legacy_import/main.rs::post` checks only status 200 and the Published variant. It discards the response headers and returns just ack.outcome. It never receives the expected UUID separately. For a request for U, a valid Stored reply naming V, even without a protocol header, increments U's stored count and stops retries. The import log contains no discrepancy.

The same independent implementation accepts failure envelopes without checking the protocol and forgets earlier transport uncertainty on retry. The dry-run branch counts every store error as refused, including Conflict and CommitUncertain, despite separate conflict and failed columns.

Put acknowledgement verification and the attempt classification shared by both clients in the results client crate. Keep import-specific pacing and reporting separate. Exercise a different UUID, missing and duplicated headers, a lost response followed by a refusal, and a local UUID conflict. None should count as a confirmed import of U.

## RES-003 - Build-phase extensions are silently lost on the wire

Reported from: bench-results.

The strictness rule in `reference/bench-store.md` requires refusal of unknown nested fields in requests and answers. In `crates/bench-store/src/schedule.rs`, Schedule, Plan, Axis and Slot deny unknown fields. Phase only renames variants. Its Build struct variant therefore ignores extra fields inside its payload.

Take a valid failed build at the first slot of build zero, with no iterations. Change its phase to `{"build":{"build":0,"extra":1}}`. The outer Schedule sees its known phase field. Phase reads build zero and skips extra. Schedule validation sees an ordinary build failure. `wire::serve` can acknowledge it and `write::insert_run` reserializes a schedule from which extra has disappeared. Sending the same UUID with a different extra value now compares equal. The same decoder loses the field in a Run answer.

Add this case on both sides of the wire. The existing nested refusal tests cover other variants. The shipped fingerprint covers emitted bytes and cannot detect this decoder change. Apply the documented protocol version rule to the change in accepted input, keeping stored history readable.

## RES-004 - Malformed JSON can supply proof of success or non-application

Reported from: bench-results.

The same wire contract defines an object acknowledgement and an error envelope, says a malformed acknowledgement leaves the outcome unknown, and says a duplicate field makes an envelope unreadable.

In `crates/bench-store/src/wire.rs`, Acknowledgement, Envelope and Failure use ordinary derived struct deserialization. Serde JSON also accepts positional sequences for those structs. With a current header, `{"published":["U","stored"]}` with the actual UUID substituted decodes to the expected acknowledgement in `remote::Client::write_request`. The outbox can then unlink the pending entry. On an error status, `[["refused","reason",false,false]]` decodes as Envelope containing Failure. `classify_refusal` can take this as proof of non-application and end retries. Neither response has the named fields the protocol requires.

There is a second gap in Failure::decode. Derived field tracking rejects duplicate known fields, but unknown extension keys are ignored each time. A refusal with two occurrences of the same extension key alongside the four ordinary fields still supplies proof. The duplicate rule in the reference has no such exception.

Check the object shapes at the wire boundary and track duplicate names while decoding the tolerant envelope, preserving support for unique extensions. Use raw JSON test inputs since constructing a JSON map first loses duplicate names. Test the actual classification and outbox retention as well as the decoder.

## RES-005 - Remote reads accept a different revision or invocation

Reported from: bench-results.

`docs/commands/results.md` promises that a server answering something else fails the command. The revision contract in `reference/bench-store.md` gives both sides of a comparison and both selections of a lookup one history.

In `src/bench/results/mod.rs`, BenchReader::select_at sends the requested revision but checks only the UUID prefix in a Selected reply. Both compare_sides and lookup discard the second selection's revision and marks. For example, A selects at revision R, a retirement becomes effective at R+1, and the second answer erroneously selects at R+1. A run can disappear from B while both sides are displayed under R's marks. Even an explicit differing revision in the reply goes unnoticed. A correct server pins the revision. This is a client contract failure when the response is wrong.

Similarly, invocation requests an invocation prefix but loads the returned UUIDs without checking their schedules against it. `rounds::format_rounds` silently discards unscheduled runs and groups the rest under whatever invocation they name. A request for ab can print a summary for cd. The UUID, project and children checks in check_run_answer all succeed for those documents.

Require equality with the requested revision and one consistent mark view for paired selections. Check the loaded schedules against the requested prefix before grouping. Test wrong but structurally valid answers, including an unscheduled run as the sole match.

## RES-006 - Rounds can compare trimmed and untrimmed cells

Reported from: bench-results.

`docs/commands/bench.md`, Trimming scratch, requires all competitors in one workload to trim alike. Stored runs says a trimmed run pairs only with runs trimmed the same way. `docs/commands/results.md` says different kinds of results are excluded from comparison.

The writer checks the live plan, but the store admits each document separately. Two individually valid completed cells can share an invocation and plan, one with a completed trim-v1 reset and one with no reset. The plan has no reset field. In `crates/bench-store/src/pairing.rs`, Key::class unwraps V4 and drops its procedure. In `src/bench/results/rounds.rs`, Cells::workload checks only this class and the measured-child bit. For two timing blocks both are (Timing, false). The view prints a winner and a paired difference. Ordinary commit comparison correctly keeps the V4 wrapper.

Include recorded reset procedure or absence in the workload comparison check, for both wall and metric summaries. Compare this part of the key independently of the bench and param identities that the competition intentionally varies. Test a mixed pair and an all-trimmed pair.

## RES-007 - Rounds can attribute different commits to one build

Reported from: bench-results.

The build identity in `docs/commands/bench.md`, Rounds, includes the commit. All cells of a build use the same snapshot. `docs/commands/results.md` says the reader refuses different builds recorded for one build index.

Cells::check_builds compares only doc.build. Commit, checkout and dirty state live outside Build. Two rounds of one competitor can record different commits under the same build index with identical Build fields, including an identical artifact when the commits change only documentation. Both documents validate. The header picks the first matching run in newest-first order for the competitor's commit, build_records picks the first cell in map order for the lockfile grouping, and the median includes both. The output can describe the entire series as one commit while using a different one to group its build.

Check the stored snapshot identity together with Build. Test identical bytes under two different commits on one build index and allow them on distinct build indices. This finding concerns inconsistent stored sets, which the reader already checks independently of the runner.

## RES-008 - Metric comparisons can turn a higher value into a tie

Reported from: bench-results.

`docs/commands/results.md` promises lower, higher and tied counts and the median of per-round differences in the metric's units. In `rounds.rs`, metric_value converts every JSON number to f64 before comparison or subtraction. The store can hold exact JSON integers 9007199254740992 and 9007199254740993. They become the same double. One paired round reports a tie and zero difference instead of higher by one. This is demonstrable with stored integer records regardless of the narrower range of some script producers.

A separate case needs no wide integers. Finite values -1e308 and 1e308 yield an infinite difference. A second round in the opposite direction gives an even median of opposite infinities, hence NaN, although the mathematical median is zero.

Preserve integer ordering and use wide arithmetic for integer differences and half units. Define an explicit diagnostic for unrepresentable floating differences. Test both cases through the summary, including the counts.

## RES-009 - Comparison can hide a build arm or point to an unequal build

Reported from: bench-results.

The comparison in `docs/commands/results.md` counts other runs with a different requested build and points to an older pair with equal requested builds. The rounds documentation explicitly includes resolved rustflags in what makes builds distinct.

In `src/bench/results/compare.rs`, requested projects only target, profile, features and default features. same_context uses it for collapsed_line and pointer_line. Consider identical parameters and captured environment, with A's newest run requesting one layout flag, A's preceding run requesting a second layout, and B requesting that second layout. The primary pair gets its rustflags line. The other arm is omitted from the count and the actual equal pair gets no pointer. If an environment mismatch triggers the search, a pair with unequal flag recipes can instead be labelled equal. The pointer prints build_line and host_line only, so the flags difference is invisible there.

Use the resolved requested additions in the shared build comparison, keeping the separate distinction between what was asked for and where it was injected. Test a change confined to those additions with an older equal arm.

## RES-010 - Host differences disappear during formatting

Reported from: bench-results.

`docs/commands/bench.md`, Host state, and `docs/commands/results.md`, Compare, promise differences in the starting gauges and predecessor gap. In `src/bench/results/host.rs`, compare_parts compares the strings returned by gauges and gap_line. Starting Dirty of 1024 and 1028 KiB both produce 1.0 MB. With equal Writeback the change disappears. Two gaps of 10 and 40 ms both print 0.0 s. Predecessor UUIDs are truncated to eight digits before equality is decided. A missing trace on either side suppresses the whole check.

There is also a misleading reason in gap_line. `src/bench/host_trace.rs::gap` discards the device window when counters regress or a reading lacks counters, even with identical device and diskseq. The view then says the device was not shown to be the same instance. The evidence can show exactly that while failing to establish a delta.

Compare the original gauge and gap fields before rendering. Increase precision where the display would obscure a difference and preserve the reason a delta is unavailable. Include a same-device counter regression in the display tests.

## RES-011 - Legacy deduplication can discard an entire side of a comparison

Reported from: bench-results.

`examples/legacy_import/main.rs` explicitly handles a legacy UUID shared by both sides of a compare. Its by_identity key includes project, lowercased UUID, timestamp, command and both wall columns. It omits commit, arm and input. Two sides with the same timestamp and equal recorded wall, particularly millisecond walls, but different commits produce the same identity. At equal score the first row wins. The second is gone before per_legacy counts identities, so the survivor also gets the original UUID and potentially the shared capture that the code says belongs to neither side. No conflict reaches the store.

The reverse mismatch is also possible. The results index lowercases UUIDs while `source.rs::capture_index` keeps original spellings. A results row and its capture with the same uppercase hex UUID fail to join. The capture is treated as an orphan, and document::run_uuid normalizes it back to the already published run's UUID, causing a conflict if dated. With dashed and undashed spellings across results copies, distinct chosen entries can even overwrite one another at chosen.insert after normalization.

Separate canonical UUID identity from source lookup spelling. Match copies using a structured identity that distinguishes simultaneous equal-wall sides, and report unresolved collisions before choosing a winner. Exercise equal-wall different-commit rows plus two copies of the same row and an uppercase capture.

## RES-012 - Legacy import can omit evidence without reporting loss

Reported from: bench-results.

`docs/commands/results.md`, Legacy history, describes sidecar evidence thinned to the run budget with loss flags. In `examples/legacy_import/document.rs::from_result`, the aggregate fallback keeps only the capture at best_run_idx or a sole capture. With two captures and no usable best index it creates one iteration with no children. With a usable best index the other capture disappears. Even the full series path only attaches indices with a corresponding wall. In all cases main.rs has already put the UUID in owned, excluding it from orphan handling. No evidence thinning or loss accounting runs for omitted indices. This occurs even with one sample in each capture.

A related source of silent omission is `source.rs`. staged_files drops directory and entry errors, and Staged::has_table treats a failed schema query as absence. An unreadable staged host can leave an apparently successful import of the other hosts. A failed optional table check can produce a shorter document that conflicts with a complete retry.

Track source capture indices through the mapping and account for each one. Preserve the aggregate wall separately from capture attribution, and explicitly report any unmapped evidence. Propagate discovery and schema inspection failures with their source paths. Test a two-capture aggregate with and without a best index.

## RES-013 - Legacy env parameters join ambiguously

Reported from: bench-results.

The legacy documentation says distinct typed arms never pair and imported history cannot pair with script benches. The importer joins sorted env entries with newlines. A single A value containing `x\nB=y` and two variables A=x and B=y give the same env param. With the other pairing inputs equal, the ordinary pairing key ignores the actual captured environment and the two arms pair. Use a structured encoding and test newline-bearing values.

## RES-014 - Legacy and script runs can pair despite the documented separation

Reported from: bench-results.

Also, `legacy-` is only a name prefix. The pairing projection in `crates/bench-store/src/pairing.rs` includes neither origin nor brokkr_version. A timing script with the same name and bound keys can pair, including after a rename. The guarantee is stronger than the separation provided. Account for existing stored keys and rename behavior before changing this projection.

## RES-015 - Synthetic legacy digests read as observed build identities

Reported from: bench-results.

Finally, document::artifact substitutes the hash of `legacy:UUID` when no valid binary digest exists. The Build field promises a digest of the artifact. The single-run view prints this synthetic value as an artifact and the JSON document exposes it without a synthetic marker. Git::resolve similarly pads unresolved prefixes with zeros, although the legacy record at least flags unresolved commits. A consumer cannot treat these values as observed build identities. Represent unavailable legacy evidence explicitly and distinguish it in the views. Do not rewrite existing measurements based on guesses.

## RES-016 - Deploy misreads a userinfo colon as a port

Reported from: bench-results.

`reference/results-server.md`, Deploy, explicitly accepts userinfo for the full identity URL. In `crates/results-client/src/lib.rs::http_uri`, the explicit port check splits the entire authority at its last colon. For `https://user:example@host/bench` it parses `example@host` as a u16. Adding an explicit :443 makes the same userinfo pass that check. Inspect the host and port portion after userinfo, retaining the separate ban for client base URLs. Test both spellings without printing the URL in diagnostics.

## RES-017 - Deploy forgets a build mismatch when a later probe fails

Reported from: bench-results.

The reference also promises to remember a different build and name it at the deadline. In `src/bin/results_server/deploy.rs::probe_until`, every error overwrites last. A valid answer from build B followed by connection failures while the process restarts reports only the final failure. The manual-clock test in deploy_tests.rs exercises the reverse order. Retain the last observed digest separately and report both facts when convergence fails.

## RES-018 - The rustflags config entry check accepts extra assignments

Reported from: bench-results.

**Rustflags validation.** `reference/bench-store.md` permits one config entry carrying exactly the requested array. In document.rs, Placement::carries parses the suffix after the first equals sign as a TOML document prefixed by `v = `, then inspects only v. An argument consisting of `build.rustflags=["-Copt-level=2"]` followed by a newline and `other=true` passes for that one addition. The parsed table has two entries. Reject extra assignments and test the entire argument.

## RES-019 - Rounds views do not disclose a renamed bench consistently

Reported from: bench-results.

**Rename disclosure.** The marks reference says every view resolves the name and discloses a differing stored name. In rounds.rs, the ambiguous prefix list prints the first run's literal bench. The unique invocation header resolves and deduplicates names but drops their stored spellings. After a rename these two views can disagree about the same invocation. Use the same name projection as the table in both.

## RES-020 - An empty project answers differently depending on whether a store exists

Reported from: bench-results.

**Empty project.** results_cmd.rs handles a missing store and an existing store with no runs for the project differently. A comparison in the first case prints `(no results)` on stdout. In the second, the has_runs shortcut prints the table's first-run notice on stderr and returns. The compare contract promises the former when neither side has runs. A UUID lookup with an empty string also returns success when no store exists because require_prefix is reached only after the missing-store return. Validate operands independently of backend availability.

## RES-021 - The commit filter is documented where the CLI refuses it

Reported from: bench-results.

**Commit filter.** The Filters section claims every filter applies to a UUID lookup and both compare sides. ResultsCmd in src/cli/schema.rs makes --commit conflict with both query and compare. The compare reader also replaces the filter commit with the side prefix. Document the actual exclusions or define the intersection explicitly.

## RES-022 - The results guide states the wrong read deadline

Reported from: bench-results.

**Read deadline.** The results guide describes five minutes plus proxy allowance per attempt. publication.rs sets a shared 20-second read window and remote.rs passes remaining time to timeout_global on each POST. The five-minute connection deadline belongs to the server. The store reference agrees with the client.

## RES-023 - The results server guide misdescribes the outbox and the startup lines

Reported from: bench-results.

**Outbox and startup documentation.** docs/results-server.md says there is no offline spool. Preflight does require a reachable server, but a later failed remote publication leaves a durable replayable request. The same guide promises a startup I/O worker count. main.rs::serve logs the address, protocol, Limits and reservation permits. The blocking driver uses connection threads and the single store worker, with no such count in those lines.

## RES-024 - Comparison loads full evidence for every candidate

Reported from: bench-results.

BenchReader::compare_sides retains full evidence for every candidate on both sides before grouping or applying the cap. A long history under one key can retain thousands of runs to show one pair. pointer_line then searches the Cartesian product if the newest contexts differ. Read compact comparison metadata under the pinned revision, group by resolved key, index the newest member of each context and load full evidence only for displayed pairs and their selected pointers. Preserve the exact counts and newest-first tie break.

## RES-025 - Invocation reads keep a copy of the whole plan per cell

Reported from: bench-results.

Invocation reads also retain every child, sample and duplicated plan. A plan with two competitors, many workloads and one round repeats the entire build matrix in every cell. Both stored plan bytes and decoded plan storage can grow quadratically in workload count. Keep the ability to recover the whole plan from any run, but consider interning the immutable plan and streaming per-cell projections into the summary.

## RES-026 - A mark replay decodes the whole project log to find one row

Reported from: bench-results.

A mark replay in marks.rs::stored looks up its row and then decodes the entire project log through that row just to pop the final request. Share a single row decoder with log and query by UUID directly. Admission still needs the ordered fold for a new request.

## RES-027 - A malformed importer flag widens the import

Reported from: bench-results.

The import CLI's flag lookup treats a trailing --project without a value as no restriction, so a malformed restricted import can publish every project. A trailing --dry-run without a path can likewise fall through to a supplied --server. Parse the documented mutually exclusive destinations and optional project before opening a target or creating the log.
