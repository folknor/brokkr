# Defect hunt for run, build, install, serve and stack

Static reading only. The examples below describe inputs and execution paths. I ran no builds, installs, servers, stacks or tests. The most consequential findings concern interruption during stack startup, replacement of a working server, and authorization of install cleanup across crashes.

## 1. Ctrl-C during stack readiness can leave the replacement running

**High.** The failure and exit contracts in `docs/commands/stack.md` promise cleanup of launches after disruption and exit 130 on interruption. The serve start contract also says Ctrl-C while waiting takes the starting server down.

Take a stack of command programs with a server waiting for ready text. Once its supervisor has spawned, interrupt the foreground stack command. The supervisor has its own session from `process::spawn::spawn_detached`. The server dies with that supervisor, which survives the foreground interrupt.

Plain `serve::start` installs a `shutdown::SigtermGuard` around the replacement and launch. Stack operations go straight from `Op::disrupt` in `src/stack/ops.rs` to `Pending::launch`. Neither the stack dispatch path nor the stack operation nor this method installs that guard. A build or once step's child guard has already gone out of scope. As `src/shutdown.rs` explains, outside a guard the signal can terminate brokkr directly. The polls of `should_unwind` in `wait_started` and `wait_ready` then get no chance to return an error. Neither the pending launch's stop nor `Op::clean_up` runs. The generation stays live and uncommitted, blocking measurements until something else settles it. Earlier members of this replacement can stay live too.

Cover the entire disruptive operation with cooperative signal handling. Check both the process shutdown state and the stack cancel marker between steps and before commit. A guard alone would leave `once::cancelled` polling only the marker. Test the signal during a ready wait after a prior member has launched, checking both generations and the recorded failure. Keep hard-kill recovery as a distinct test.

## 2. A valid command path containing `..` fails only after the old server stops

**High.** `docs/commands/run.md` and `docs/commands/serve.md` allow relative command executables from the project root. Stack preparation promises to catch preparation failures before stopping old members.

Consider `command = ["../tools/server"]` with an existing executable there. The same case arises with a bare executable found through a relative `../tools` entry on PATH. `lookup_executable` checks the joined path, and both `serve_command` in `src/main_parts/bootstrap.rs` and `MemberStart::command` in `src/stack/ops.rs` use `std::path::absolute`. On Unix this retains parent components. `serve::prepare` accepts the path and builds a pending generation. Only `registry::publish` calls `Intent::valid`, whose `valid_absolute` rejects every parent component, including in `exec`.

A plain replacement has already stopped its predecessor. A whole stack restart can have stopped every old server, retired the old instance and run setup steps before failing with `invalid serve intent`. The failure is determined entirely by a value known in preparation.

Make the prepared value contain an already validated, encodable intent. Preserve filesystem resolution of command paths, including symlinks before a parent component. The external command path has a different role from paths used to derive directories for deletion. Test direct and PATH-based lookup with a parent component and verify any rejection precedes disruption.

## 3. Recovery can delete the evidence for an exchange before its cleanup decision is durable

**High under repeated failure.** The transaction module promises that each phase is durable before the operation it authorizes. `reference/atomic-replacement.md` explicitly distinguishes a visible rename from confirmed directory sync.

1. A replacement reaches durable `Prepared`, exchanges the payload, syncs both directories and verifies the displaced tree.
2. `finish_cleanup` in `src/install_step/transaction.rs` stores `Retiring`. The registry rename succeeds, then the process dies before the directory sync or the sync fails. The visible record says `Retiring`, while the durable record can still say `Prepared`.
3. A second install reads the visible record through `Registry::all`. That read does no directory sync. Recovery calls `finish_cleanup` with the same phase, so the condition `record.pending.as_ref() != Some(&phase)` skips the durable store. It clears the displaced payload and removes the container.
4. A machine crash after those removals persist but before the registry update persists can restore `Prepared` with no container. This ordering is especially clear with the registry and destination on different filesystems. `prepared_side` explicitly refuses a missing container. The destination now needs manual recovery even though the transaction had all the evidence it needed.

The same problem applies when resuming `Aborting` from a prepared transaction. Confirm the visible registry phase durably under the hold before resuming irreversible cleanup, even when its contents already match. The existing filesystem fault sweep injects failures before effects and excludes the atomic registry writer. Add a model with separate visible and durable registry snapshots and a second failure during recovery.

## 4. Install can publish under a config that became ineligible while queued

**High.** The build stamp section of `docs/commands/run.md` promises refusal when config changes during the lock wait. The install opt-out is supposed to prevent publication.

Start with a sole-bin workspace without a config, or with the governing config one level above it. While install waits, switch the checkout to one with a local `brokkr.toml` setting `[bin] install_enabled = false`. Startup has already run detection and `install_opt_out`. Under the hold, `run_install` in `src/main_parts/bootstrap.rs` skips revalidation entirely for an initially unconfigured tree. For parent detection it recomposes only the old parent file. The parent still compares equal. `context::reenter_command_lock` rediscovers roots but reuses the held lock and never checks the old selection against the new one.

The new checkout's packages can therefore be installed and stamped with the old policy and steps. Recheck the winning config location, including absence, before using the original plan under the hold. Test both transitions above. Separately, the current equality check compares composed TOML values, so the literal promise about any changed file is stronger than the check even at a stable location.

## 5. A configured live peer misses tree policy under historical serve

**High for mixed builds.** `docs/brokkr.toml.md` promises toolchain disabling and rustflag filtering in the tree Cargo uses. The program and peer choose commits independently.

Let `[program.api]` select a bin and `with = ["worker"]`. With `serve api --commit REF` and no explicit peer flags, the server is historical and the worker is live. Dispatch resolves programs early only for `run`. For serve, `CommandSpec::uses_worktree` in `src/cli/visibility.rs` sees a commit and no CLI `with`, declares the invocation entirely historical, and dispatch skips the live `lock.edit_tree`.

Later `RunRequest::resolve_parts` adds the configured peer. `ProgramTrees::with_build_roots` calls `with_root(None)` for it, which directly uses the live tree. Only the historical checkout receives an edit. The worker can use the disabled toolchain pin or flags the project explicitly strips. Spelling the same peer explicitly changes the result. A peer selected by `command.SUB` has the same problem.

Resolve the serve request before selecting tree policy and reuse `uses_worktree_only` on that request. Compare implicit and explicit peers, including a subcommand that adds or clears the peer.

## 6. Serve stop can accept forbidden build flags and stop a generation

**High because a malformed request acts.** The CLI's stop path explicitly promises to reject build flags. The run documentation also requires a peer for peer flags.

With a program named `api`, consider `serve --stop api --with-features tracing`. In `src/cli/run_programs.rs`, `names_served_program` treats any matching token before the separator as a program name, including the value of `--stop`. It removes clap's peer requirements. In `src/cli/schema.rs`, `ProgramArgs::is_empty` omits `with_commit`, `with_features`, `with_all_features` and `with_no_default_features`. With only those flags it returns true. The stop branch in `src/main_parts/dispatch.rs` therefore proceeds to `cmd_stop` without ever running program resolution. A matching plain serve is stopped. A peer flag value matching a configured name can trigger the same relaxation even for an unrelated selector.

Check all fields when deciding whether any build flag was supplied. Restrict relaxation to a parsed start target. Exercise the complete preparation and dispatch validation path with each peer option and a stop selector equal to a configured name.

## 7. A naturally ended plain serve survives same-name cleanup on disk

**Medium.** The Files section in `docs/commands/serve.md` says the next successful start of the same name removes ended generations.

Let a plain server start successfully and later exit with no remaining carriers. Its supervisor records the ending and releases ownership. The registry entry remains. `serve::holders` calls `collect_matching`, which drops `Assessment::Quiescent` without retiring it. Consequently `start` has no old token to stop. After the new launch, `sweep_retired_generations` removes a directory only if `registry::read_entry` finds no entry at all. It skips the old directory. Even exact stop lookup treats the quiescent generation as absent.

Repeated exits and starts accumulate logs, executable links, private launch files and registry entries until another path such as measurement or clean reconciles them. Each future listing can perform two full process censuses per released generation. Reconcile quiescent generations of the selected identity under the hold before the successful-start sweep. Test two successive natural exits without intervening clean or measurement and retain a separate unrelated generation as a control.

## 8. Copy ownership misses a nested destination under a directory alias

**Medium.** Post-install steps in `docs/commands/run.md` forbid nesting with any live managed destination and describe checking aliases of the protected directory itself.

Suppose one step owns a directory at `A`. A second spelling `B` is a bind mount of that exact directory. A later step targets an absent `B/extra` using a source elsewhere. Canonical paths retain the bind spelling. `Plan::identities` has the object of `A` in the parent chain, but `refuse_aliases` checks that chain only against brokkr state and the step's source. `refuse_aliased_claim` compares existing final objects and unresolved sibling claims. Here the new leaf is absent and the old record is settled. `refuse_claims` uses textual path prefixes for nesting, so it admits the write.

The second step changes the first step's installed tree. The first step subsequently refuses its own destination as edited. No fingerprint walk crosses a mount inside the tree, and the alias is of the destination itself, outside the documented limitation about aliases of its subdirectories. Compare managed directory identities against the proposed parent chain and check the reverse containment direction as well. The existing user-namespace fixtures can cover this case.

## 9. Gone copy destinations can block unrelated future layouts

**Medium.** The last paragraph on post-install steps promises a gone destination holds no claim even though its receipt remains.

- Install a directory at `A`, remove that step and artifact, then target `A/new`. Preflight sees `A` missing and passes. During execution `create_parents` creates `A`. The second call to `judge` sees the directory brokkr just made, treats the old record as a live claim based on existence alone and refuses. The empty directory remains and blocks subsequent preflight too.
- Install at `A/old`, remove the entire directory and retire that step from config. Install a regular file at `A`. That first install passes. On the next invocation `symlink_metadata(A/old)` returns `ENOTDIR`. `refuse_aliased_claim` handles this as absent, but `refuse_claims` handles only `NotFound` as absent and refuses the same file it just installed.

Both are deterministic without concurrent mutation. Distinguish a returning artifact from parents created by the new transaction, preserve the old receipt's restore semantics, and share one absence classification. Test the first install and its unchanged rerun for both layout changes.

## 10. Impossible copy journals can authorize recovery

**Medium, requires damaged state.** The post-install contract says a journal no transaction writes is warned about, blocks copies and is never acted on.

In `src/install_step/registry.rs`, `Pending` is internally tagged and accepts unknown fields. A prepared record whose phase alone incorrectly reads `preparing` still has `staged` and `displaced`, fields that phase never writes. Deserialization silently discards them. The remaining container, id and prior owner satisfy `Record::validate`. For an interrupted exchange that already published, `recover` then takes the preparing branch, clears the container holding the old tree and restores the old receipt over the new destination. It skips the two-sided evidence check in `prepared_side`.

Another concrete mismatch is that `check_owner` checks only the fingerprint, even though a blank step name cannot pass `parse_install_steps`. Reject contradictory phase fields and impossible owners at the decoding boundary. Test malformed serialized bytes through `Registry::all` and recovery, since testing typed records alone misses fields lost in decoding.

## 11. A successful stack commit can retain an earlier failure indefinitely

**Medium under interruption.** The stack listing promises the last failed replacement until a later replacement succeeds. The reference defines success by a single durable commit of the planned generations and startup completion.

`Guard::commit` in `src/stack/state.rs` publishes the tokens and completion bit. Only after `Op::disrupt` returns does `Op::replace` issue a separate `clear_failed_replacement` write. Kill the holder between those writes, or fail the second write before rename. The next acquirer sees committed healthy members and no planned tokens. An ordinary healthy `up` returns early and never clears the failure. The listing continues reporting the earlier failure alongside the successfully replaced members. A failed second write also reports an operation error after all replacements committed.

Clear the previous failure inside the commit update. Test by reopening the store immediately after commit without running any subsequent guard operation.

## 12. Stack peer pins do not sync the whole path they promise

**Medium under power loss.** `src/stack/once.rs` promises a sync of the copy and every directory on the way before handing out the path. The stack docs allow a once step to persist this path for the instance's life.

`Pins::pin` syncs the file, slot, member, instance and named stack directory. It stops there. `ProjectState::store_dir` in `src/clean/layout.rs` creates missing directories using `create_real_dir` without syncing their parents. On a first pin, the entry for the named stack in `.brokkr/stack` and that directory's entry in `.brokkr` can still be unconfirmed. Syncing the named stack directory confirms its contents only. The separate per-user state store can durably certify startup while a crash loses the link to the pins. A heal of the completed instance skips the once step that made them.

Confirm the remaining ancestors up to a durable project anchor, including on retry after interrupted directory creation. Verify the sync sequence with an initially absent stack store.

## 13. Stack age includes time spent waiting to launch

**Low.** The serve listing promises generation age, the registry field says seconds at launch, and the renderer labels the duration `up`.

`serve::prepare` sets `Intent::launched` when constructing `Pending`. Stack operations prepare generations before later builds, old-server shutdown, once steps and earlier readiness waits. A server following a twenty-minute setup step can show twenty minutes of uptime immediately after it spawns. Plain replacements also count the old generation's shutdown grace. Set the timestamp immediately before publication in `Pending::launch` and test with a controlled clock between preparation and launch.

## 14. Different accepted readiness timeouts have the same declaration digest

**Low, extreme inputs.** The plan digest in `reference/stack.md` covers the resolved readiness settings. `config_parts::stacks` caps grace but accepts `ready_timeout` in seconds without the millisecond bound. `stack::Encoder::duration` saturates milliseconds to `u64::MAX`. Both 18446744073709552 and 18446744073709553 seconds fit a TOML integer and collapse to the same encoding. Changing between them passes the unchanged-declaration check. Use a distinguishable encoding for the overflow range while retaining ordinary declaration bytes.

## 15. Named build errors omit the promised index

**Low.** The build section of `docs/commands/run.md` promises the same index as run when NAME fails to pick exactly one target. In `src/runnables.rs`, `cmd_build` propagates the error from `resolve_target` immediately for a typo, a library-only example or an ambiguous explicit name. Only the bare multiple-candidate branch prints the index. A typo in a workspace with two binaries prints a suggestion to run another command to see the list. Share the index renderer with build's refusal path and keep stdout empty.

## Additional discrepancy to verify against the host Cargo

The install path has two competing interpretations of the same publication directory. `check_install_publication` explicitly models Cargo's bin path as `lexical_normalize(root.join("bin"))`. Both the stamp stage sweep and `stamp_installed` use the original `root.join("bin")` through ordinary filesystem lookup. `src/user_dirs.rs` even has a fixture for a link to `storage/nested` with `CARGO_HOME=linked/../registry`. The two bin paths then resolve to `registry/bin` and `storage/registry/bin` respectively.

If Cargo publishes to the modeled normalized path, stamping can fail after publication or stamp a different existing same-named executable. If Cargo uses the preserved spelling, the capacity check can probe the wrong mount. The disagreement in brokkr is visible statically. I did not establish which Cargo versions use which publication path. Resolve the publication directory once per package and use the same decision for capacity, sweeping and binding. Keep the ledger path separate.

## Structural priorities

- Resolve a typed launch request before tree policy, then make preparation produce a publishable generation. Keep time-dependent facts such as launch time at publication. This removes the two different interpretations of peers and the late deterministic intent refusal.
- Give the entire stack replacement one cancellation scope and one durable success transition. A per-child signal guard and a follow-up success write leave gaps at both ends of that operation.
- Model the copy journal's visible and confirmed states separately in recovery tests. Test ownership across layout changes as well as retries of the same path. A fingerprint of the final object alone cannot settle whether a parent is another step's managed tree.
