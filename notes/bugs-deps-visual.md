# Defects in deps, the visual projects and informational commands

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

## VIS-001 - A failed smoke setup can stage the caller's entire checkout

Reported from: deps-visual.

**High.** The header of `scripts/smoke-certifies.sh` promises a disposable crate under scratch. The script enables only `set -u`. It ignores failures from removal, creation, fixture writes, `cd "$smoke"` and Git setup. If scratch is an ordinary file, for example, creation and the change of directory fail. The next two commands are `git init -q` and `git add -A` in the caller's working directory. In the documented invocation that is brokkr itself. This can replace a carefully prepared partial index with every local change. The jq availability check comes later. With jq present, even the relative backup, append and restore operations on brokkr.toml can run in the caller's directory. A failed Git init inside a successfully created fixture can also leave Git searching the enclosing checkout.

Make fixture setup fail immediately on every error. Give each run a directory it created exclusively, check the repository root before staging, and handle expected nonzero statuses explicitly in the assertion helpers. Test a refused scratch creation and a failed init with a disposable enclosing repository whose index and config must stay byte-identical.

## VIS-002 - Concurrent smoke drivers share fixed fixture directories

Reported from: deps-visual.

The fixed directory names also let two invocations of any of the four smoke drivers delete or rewrite each other's live fixtures. Cleanup and fixture edits happen outside the child command lock. In `smoke-nextest-lane.py` and `smoke-parallel-direct.py`, `rmtree(..., ignore_errors=True)` even continues into an existing tree after a cleanup failure. Per-run directories address both cases.

## VIS-003 - Litehtml can approve scores measured against different Chrome artifacts

Reported from: deps-visual.

**High.** The Chrome reference and approval sections of `docs/commands/visual.md` require the recorded reference to be the one scored and make artifact edits invalidate the reference. In `src/litehtml/reference.rs`, `inspect` opens and checks the files, then drops them and returns an ID. In `src/litehtml/cmd.rs`, `ensure_reference` retains only that ID and a directory. After the renderer runs, `score_fixture` reconstructs the two names. The pixel and element comparators open them independently with no digest comparison.

Take a managed reference A. Replace its PNG with another valid PNG during rendering, leaving the marker alone. The run can score B's pixels and A's layout and store A's ID. Restore A before approval and `prepare_approval` sees a valid A with exactly the recorded ID. The HTML fingerprint does not cover the Chrome files. Even without restoration the live run can pass against invalid bytes. The global lock serializes brokkr writers, but an editor or a fixture checkout can change files independently. Pinning the directory only protects its location.

Make a validated reference own the actual data used for comparison. Decode and parse from bounded snapshots whose digests were checked against the marker, including immediately after publication. A second pathname check after scoring still misses a replacement followed by restoration. Test by changing one leaf between inspection and comparison, then restoring it before the approval check. Either score the original pair or fail the item.

## VIS-004 - A stop during scoring can produce a completed run

Reported from: deps-visual.

**High.** The completion contract says an interrupted run never gets the completion stamp. Visual dispatch installs a `SigtermGuard` in `src/main_parts/dispatch.rs`. The guard turns a stop into a pending request. Neither `src/visual/engine.rs::run` nor either runner's `finish` checks that request. In particular, `visual_checkout_changed` returns immediately for an initially dirty checkout. There is then no final Git child to observe the stop.

Send a stop after the last renderer exits, during a large diff on a dirty checkout. The score, result and `completed = 1` can all be written and a passing summary returned. The row replaces the last completed result in status and can displace a previously approvable clean result. Dropping the guard ignores the return from `release` in `src/shutdown.rs`. The same gap spans multiple items if the remaining items fail setup before spawning a child.

Have the engine check cancellation between items and at a shared completion boundary after the optional checkout check. Poll long comparison and sampling loops too. Test with a pending stop injected by the last item on a dirty run. Its rows should remain visible only through report.

## VIS-005 - A stop during the deps focus walk can be lost

Reported from: deps-visual.

There is a related gap in `src/deps/mod.rs::run_for_target`. Its comment promises interruption, but after the probes, focus can enumerate exponentially many routes in `visit_normal_paths_to_members`, sort and emit them without polling. A stop during this walk can be lost altogether. Make the route visitor fallible and propagate cancellation through collection and rendering.

## VIS-006 - Clock rollback selects an older result for approval

Reported from: deps-visual.

**High.** Both commands promise the latest eligible result. In `src/visual/db.rs`, `latest_result_for_subject` orders by `runs.timestamp DESC, runs.rowid DESC`. The first field defaults to SQLite's wall clock. The second breaks ties only.

Run a clean passing comparison at 12:10, correct the clock to 12:00 and complete another run of the same item with ERROR. Both status and approval still select the pass. With unchanged commit and inputs, approval can publish the older image or scores despite the newer failed result. This affects both stores and needs no concurrent writers.

Give new runs a durable monotonic insertion order under the existing command lock. Preserve historical ordering explicitly during migration and use timestamps for display. Test equal and decreasing timestamps, an intervening incomplete run, and a newer completed error.

## VIS-007 - Chrome and the pipeline can open different HTML files

Reported from: deps-visual.

**High.** The fixture path is supposed to identify the input both sides render. `run_fixture`, `inputs::fingerprint` and `run_pipeline` use the joined filesystem path. `src/litehtml/capture.js` passes it to `pathToFileURL`, which resolves dot segments lexically. Linux resolves a parent component after following the preceding symlink.

For `link -> nested/dir` and `path = "link/../mail.html"`, the filesystem reads `nested/mail.html`. The URL points to the root's `mail.html`. If both exist, capture can succeed with the wrong document. The fingerprint checks only the former file. This case passes the fixture config validation and the existence check.

Resolve the input consistently before handing it to either renderer. Preserve the intended base directory for relative resources when choosing how to handle a final symlink. Test with distinct text in those two files and verify the capture URL names the same input as the pipeline.

## VIS-008 - Rounding changes pass and regression decisions at inclusive boundaries

Reported from: deps-visual.

**Medium.** The comparison policy permits a difference equal to the tolerance. Two independent calculations violate this at ordinary values.

- In `src/visual/compare.rs::compare_decoded`, 7 different pixels out of 1,000 yield `0.7000000000000001` from division followed by multiplication by 100. A pixel threshold of 0.7 therefore fails. With a higher absolute threshold, an approved 2 out of 1,000 gives 0.2 and the default 0.5 slack gives 0.7. `src/visual/status.rs::determine_status` reports REGRESSION for exactly the allowed increase.
- In `src/litehtml/compare.rs::geometry_deltas`, a root at x = 2.4 in Chrome and x = 4.4 in the pipeline yields `2.0000000000000004`. The default 2px position tolerance rejects it. The offender prints +2.0. This can fail the entire fixture at a 100% element threshold.

Keep counts through threshold comparisons where possible and use a consistent, precision-aware boundary rule for stored percentages, improvement annotations and coordinate differences. Test equality and genuine excess on each side. Rounding to the dashboard's one decimal would lose real differences.

## VIS-009 - Publication checks can silently lose a local dependency edge

Reported from: deps-visual.

**Medium.** `docs/commands/deps.md` includes symlink aliases in publication cycles and says partial enumeration cannot affect gating. In `src/deps/publish_cycle.rs::same_directory`, both canonicalization errors become cached None values. A failed lookup is treated exactly like two different directories.

Consider A with a versioned local dev-dependency on an alias of B and B depending normally on A. If the alias becomes unavailable after metadata loads, the walk skips the closing edge and can report no cycle. The manifest reread for an ambiguous wildcard and even the unknown-kind check are downstream of that skip. Both deps and check share this path. This is separate from the documented DFS pruning.

Return a fallible identity comparison and name the unresolved paths when a same-name local candidate cannot be classified. Test a metadata snapshot with a valid symlink, then remove the link before analysis. A distinct, successfully resolved directory should still be ignored.

## VIS-010 - The publish-cycle check picks one of two equivalent target tables

Reported from: deps-visual.

There is another ambiguity in `dev_spec`. It chooses one target table before looking for the dependency key. Given tables spelled `cfg(unix)` and `cfg( unix )` with different dev-dependencies, a normalized metadata selector of `cfg(unix)` always selects the former, even for a key only present in the latter. That produces a spurious missing-declaration error. Search equivalent tables for the declaration, and handle conflicting version evidence explicitly. This case can be tested directly against the manifest lookup with normalized metadata.

## VIS-011 - Duplicate blame drops an actionable workspace dependency

Reported from: deps-visual.

**Medium.** The duplicate phase promises workspace-direct dependencies leading to a pin through a transitive picker. `normal_workspace_anchors` finds package IDs, but `src/deps/duplicate_version.rs::via_workspace` discards every anchor whose name occurs anywhere in `picked_by`.

Use Normal routes `app -> bridge 2 -> helper -> leaf 1` and `app -> other -> bridge 1 -> leaf 1`, plus a route to leaf 2. For leaf 1 the pickers are helper and bridge 1. The anchors are bridge 2 and other. The name filter removes bridge 2 even though it is a different package and the only editable anchor for the helper route. The remaining picker label points at a version the workspace does not directly select.

Classify the immediate picker and anchor by package ID on the route before reducing the resulting anchors to names. Add the graph above and a case with identical labels from separate sources.

## VIS-012 - ccu loses distinct manifest locations

Reported from: deps-visual.

**Medium.** The outdated phase promises a record per outdated direct dependency with its source file and line. `src/deps/ccu.rs::events_from_output` deduplicates by crate, installed, latest and target. Two members independently declaring the same outdated requirement at different locations yield one event naming whichever file came first. Reversing the response changes which edit the user sees. Both text and NDJSON lose the other location.

Deduplicate identical observations including source file and line, or preserve every location on a grouped upgrade. Extend the existing repeated-check test with a second source file and a second line in the same file. Keeping one stale event per release is a separate decision.

## VIS-013 - Text audit delivery can fail with successful exit

Reported from: deps-visual.

**Medium.** The usage section of `docs/commands/deps.md` says failed output still fails under `--no-fail`. `src/deps/render.rs::render_json` propagates writes. Text audit and focus use `deps_msg` through `src/output/console.rs::render`, which drops write errors with `.ok()`. A full output device can receive no report while a clean audit, a focus lookup or an advisory audit returns success.

`reference/output.md` explicitly lists the JSON form for checked delivery. The broader command documentation overpromises. Give audit text a fallible tagged writer or specify the narrower guarantee consistently. Test both forms against a failing writer.

## VIS-014 - Prepared HTML can retain remote images and corrupt CSS

Reported from: deps-visual.

**Medium.** The prepare contract promises self-contained placeholders, removal of external background images, and preservation of author font priority. In `scripts/litehtml-prepare/prepare.js`:

- `cmdPrepare` skips an img with only `srcset="https://example.org/banner.png 1x"` before the srcset removal. The same happens with a relative fallback src and remote srcset. The browser can still fetch and render the remote image. Uppercase HTTPS and surrounding URL whitespace also miss the literal prefix tests.
- `stripBackgroundImages` matches one url immediately after the property name. A valid `background-image: linear-gradient(red,blue), url(https://example.org/a.png)` survives intact. In inline CSS a quoted URL containing a closing parenthesis can instead be cut in the middle.
- `rewriteFontFamilies` matches declaration-like text inside strings. In `.x::before { content: "font-family: Arial"; }` it consumes the closing quote and corrupts the rule. A valid `font-family: Arial ! important` loses its priority. The same pattern can rewrite part of a custom property name.

Handle responsive image candidates before early returns. Use CSS tokens and declaration boundaries for the style rewrites, with strings, comments, nested functions and priority preserved. Add offline cases that inspect the resulting attributes and parsed CSS.

## VIS-015 - Pretty printing adds whitespace around inline comments

Reported from: deps-visual.

**Medium.** `serializeChildren` treats comments as block boundaries. Given `<p><span>A</span><!--marker--><span>B</span></p>`, the original displays AB. The comment makes `isAllInlineContent` false, so the printer puts each span and the comment on separate indented lines. The result displays A B under ordinary whitespace collapse. Both prepare and extraction call this printer. Preserve comments within inline runs and compare the intervening text nodes after reparsing.

## VIS-016 - Outline filtering drops visible elements

Reported from: deps-visual.

Separately, `isHiddenElement` accepts any max-height starting with zero. A visible container with `max-height:0.9em; overflow:hidden` loses its entire subtree from `outline --full --selectors`, including a nested section. The display test also treats `--display:none` as a real display declaration. Match complete property names and values before pruning descendants.

## VIS-017 - env reports the config root's Git revision

Reported from: deps-visual.

**env, medium.** The location contract in `docs/brokkr.toml.md` puts Git in the build root. `src/env.rs::collect_tools` probes tools in the invocation directory but passes the config root to `read_git_rev`. A parent config over two independent checkouts reports the parent's HEAD for both, or a Git failure when the parent has no repository. Pass the invocation directory to the revision probe. Test with different parent and child commits.

## VIS-018 - version reports an unreadable helper as not installed

Reported from: deps-visual.

**version, low.** `src/version_cmd.rs::helper_lines` uses `Path::exists` before the fallible stamp reader. A symlink loop or a denied lookup reports "not installed" despite the module's promise to identify unreadable stamps. Distinguish absence with a fallible lookup and keep the diagnostic for other errors. Preserve the banner's zero exit.

## VIS-019 - wc prints control characters in file names

Reported from: deps-visual.

**wc, low.** `src/wc.rs::run` prints UTF-8 names verbatim and escapes only invalid UTF-8. A visible file named `a\n99999  fake.rs` with an actual LF in place of the escape produces a second apparent result row, defeating the largest-first table and file count. Quote control-bearing names too. The direct `println!` calls also panic on a failed stdout write. Use a fallible table writer.

## VIS-020 - Smoke drivers resolve a relative binary path after changing directory

Reported from: deps-visual.

**Medium.** The three Python smoke drivers advertise a path argument. Each stores `Path(sys.argv[1])` and launches it with `cwd=SMOKE`. A repo-relative `target/debug/brokkr` can pass the caller-side file check and then fail to launch inside scratch. A single-component path can turn into a PATH lookup. Resolve the supplied path against the caller's directory before changing cwd. The shell driver has the same issue for relative paths with a slash in BROKKR_BIN.

## VIS-021 - Smoke assertions accept unrelated failures

Reported from: deps-visual.

`smoke-parallel-direct.py` accepts any exit 1 after breaking a doctest. The nextest driver's red and foreign-config scenarios do the same. A configuration or build failure satisfies those assertions without the intended test ever running. Also, the deliberately failing nextest assertion fails every attempt, so retries alone cannot mask it as the script claims. Require the intended failure, lane and test in the result, and count attempts if testing retries. Exercise the drivers with a stub returning the expected exit but an unrelated failed phase.

## VIS-022 - Element ID parsing is quadratic

Reported from: deps-visual.

`src/datasets/element_ids.rs::ElementIdList::parse` scans the accumulated vector for every ID. A valid list of 100,000 distinct IDs costs nearly five billion equality checks at config load. Keep the ordered vector and use a set of parsed IDs for membership so n01 still collides with n1. This is a scaling issue. I found no separate error in the registry's base, named snapshot, polygon, PMTiles or plain-path enumeration.

## VIS-023 - The dataset guide misdescribes registration and archive opening

Reported from: deps-visual.

The dataset guide still mentions registration editing the defining file without identifying a current command. Its PMTiles paragraph says no built-in command opens an archive, but inventory opens regular files even for cache lookup and `env --hash` reads their bytes. The useful distinction is between digesting a file and interpreting its format.

## VIS-024 - A failed input sample approves like a historical row without one

Reported from: deps-visual.

The visual reference explicitly permits new litehtml rows with failed or disagreeing input samples to approve like old rows without a digest. This can remove the input check precisely when a change was observed. Distinguish historical absence from failed sampling if that policy is revisited. Likewise, non-UTF-8 sluggrs font paths survive launch but cannot match a string receipt, as the reference acknowledges. Neither is counted above as an undisclosed implementation defect.

## VIS-025 - Approval samples cleanliness only at the start

Reported from: deps-visual.

Both approval paths recheck HEAD after preparing a batch but sample cleanliness only at the start. A same-commit edit during preparation can leave the tree dirty at publication. A final measurement check would narrow this window, especially for a large batch of fonts. It would still be a sample, not a filesystem transaction.
