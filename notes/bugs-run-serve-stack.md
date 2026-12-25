# Defects in run, build, install, serve and stack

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

## RUN-004 - Serve stop can accept forbidden build flags and stop a generation

Reported from: run-serve-stack.

**High because a malformed request acts.** The CLI's stop path explicitly promises to reject build flags. The run documentation also requires a peer for peer flags.

With a program named `api`, consider `serve --stop api --with-features tracing`. In `src/cli/run_programs.rs`, `names_served_program` treats any matching token before the separator as a program name, including the value of `--stop`. It removes clap's peer requirements. In `src/cli/schema.rs`, `ProgramArgs::is_empty` omits `with_commit`, `with_features`, `with_all_features` and `with_no_default_features`. With only those flags it returns true. The stop branch in `src/main_parts/dispatch.rs` therefore proceeds to `cmd_stop` without ever running program resolution. A matching plain serve is stopped. A peer flag value matching a configured name can trigger the same relaxation even for an unrelated selector.

Check all fields when deciding whether any build flag was supplied. Restrict relaxation to a parsed start target. Exercise the complete preparation and dispatch validation path with each peer option and a stop selector equal to a configured name.

## RUN-006 - Copy ownership misses a nested destination under a directory alias

Reported from: run-serve-stack.

**Medium.** Post-install steps in `docs/commands/run.md` forbid nesting with any live managed destination and describe checking aliases of the protected directory itself.

Suppose one step owns a directory at `A`. A second spelling `B` is a bind mount of that exact directory. A later step targets an absent `B/extra` using a source elsewhere. Canonical paths retain the bind spelling. `Plan::identities` has the object of `A` in the parent chain, but `refuse_aliases` checks that chain only against brokkr state and the step's source. `refuse_aliased_claim` compares existing final objects and unresolved sibling claims. Here the new leaf is absent and the old record is settled. `refuse_claims` uses textual path prefixes for nesting, so it admits the write.

The second step changes the first step's installed tree. The first step subsequently refuses its own destination as edited. No fingerprint walk crosses a mount inside the tree, and the alias is of the destination itself, outside the documented limitation about aliases of its subdirectories. Compare managed directory identities against the proposed parent chain and check the reverse containment direction as well. The existing user-namespace fixtures can cover this case.

## RUN-007 - Gone copy destinations can block unrelated future layouts

Reported from: run-serve-stack.

**Medium.** The last paragraph on post-install steps promises a gone destination holds no claim even though its receipt remains.

- Install a directory at `A`, remove that step and artifact, then target `A/new`. Preflight sees `A` missing and passes. During execution `create_parents` creates `A`. The second call to `judge` sees the directory brokkr just made, treats the old record as a live claim based on existence alone and refuses. The empty directory remains and blocks subsequent preflight too.
- Install at `A/old`, remove the entire directory and retire that step from config. Install a regular file at `A`. That first install passes. On the next invocation `symlink_metadata(A/old)` returns `ENOTDIR`. `refuse_aliased_claim` handles this as absent, but `refuse_claims` handles only `NotFound` as absent and refuses the same file it just installed.

Both are deterministic without concurrent mutation. Distinguish a returning artifact from parents created by the new transaction, preserve the old receipt's restore semantics, and share one absence classification. Test the first install and its unchanged rerun for both layout changes.

## RUN-010 - Stack peer pins do not sync the whole path they promise

Reported from: run-serve-stack.

**Medium under power loss.** `src/stack/once.rs` promises a sync of the copy and every directory on the way before handing out the path. The stack docs allow a once step to persist this path for the instance's life.

`Pins::pin` syncs the file, slot, member, instance and named stack directory. It stops there. `ProjectState::store_dir` in `src/clean/layout.rs` creates missing directories using `create_real_dir` without syncing their parents. On a first pin, the entry for the named stack in `.brokkr/stack` and that directory's entry in `.brokkr` can still be unconfirmed. Syncing the named stack directory confirms its contents only. The separate per-user state store can durably certify startup while a crash loses the link to the pins. A heal of the completed instance skips the once step that made them.

Confirm the remaining ancestors up to a durable project anchor, including on retry after interrupted directory creation. Verify the sync sequence with an initially absent stack store.

## RUN-012 - Different accepted readiness timeouts have the same declaration digest

Reported from: run-serve-stack.

**Low, extreme inputs.** The plan digest in `reference/stack.md` covers the resolved readiness settings. `config_parts::stacks` caps grace but accepts `ready_timeout` in seconds without the millisecond bound. `stack::Encoder::duration` saturates milliseconds to `u64::MAX`. Both 18446744073709552 and 18446744073709553 seconds fit a TOML integer and collapse to the same encoding. Changing between them passes the unchanged-declaration check. Use a distinguishable encoding for the overflow range while retaining ordinary declaration bytes.

## RUN-013 - Named build errors omit the promised index

Reported from: run-serve-stack.

**Low.** The build section of `docs/commands/run.md` promises the same index as run when NAME fails to pick exactly one target. In `src/runnables.rs`, `cmd_build` propagates the error from `resolve_target` immediately for a typo, a library-only example or an ambiguous explicit name. Only the bare multiple-candidate branch prints the index. A typo in a workspace with two binaries prints a suggestion to run another command to see the list. Share the index renderer with build's refusal path and keep stdout empty.

## RUN-014 - Additional discrepancy to verify against the host Cargo

Reported from: run-serve-stack.

The install path has two competing interpretations of the same publication directory. `check_install_publication` explicitly models Cargo's bin path as `lexical_normalize(root.join("bin"))`. Both the stamp stage sweep and `stamp_installed` use the original `root.join("bin")` through ordinary filesystem lookup. `src/user_dirs.rs` even has a fixture for a link to `storage/nested` with `CARGO_HOME=linked/../registry`. The two bin paths then resolve to `registry/bin` and `storage/registry/bin` respectively.

If Cargo publishes to the modeled normalized path, stamping can fail after publication or stamp a different existing same-named executable. If Cargo uses the preserved spelling, the capacity check can probe the wrong mount. The disagreement in brokkr is visible statically. I did not establish which Cargo versions use which publication path. Resolve the publication directory once per package and use the same decision for capacity, sweeping and binding. Keep the ledger path separate.

## RUN-015 - Structural priorities across launch, stack replacement and the copy journal

Reported from: run-serve-stack.

- Resolve a typed launch request before tree policy, then make preparation produce a publishable generation. Keep time-dependent facts such as launch time at publication. This removes the two different interpretations of peers and the late deterministic intent refusal.
- Give the entire stack replacement one cancellation scope and one durable success transition. A per-child signal guard and a follow-up success write leave gaps at both ends of that operation.
- Model the copy journal's visible and confirmed states separately in recovery tests. Test ownership across layout changes as well as retries of the same path. A fingerprint of the final object alone cannot settle whether a parent is another step's managed tree.
