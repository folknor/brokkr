# Defects in brokkr check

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

## CHK-038 - A glob in a package-mode sweep's packages runs as one cargo run over several packages

Reported from: work on reading package operands as cargo does.

**Waits for the user's decision.** The fix changes what a config that passes today runs, so no agent starts on it without the user's word.

A sweep with `feature_unification = "package"` and `packages = ["foo-*"]` gets one cargo run over every member the glob selects. `Resolutions::for_selection` in `src/check_cmd/selection.rs` makes one resolution per entry, not per package. The guides promise one per package: "feature_unification" in `docs/brokkr.toml.sweeps.md`, and "Package mode" in `docs/commands/check.test-lanes.md`, which says "never a batched multi-`-p`". Nothing refuses or reports the glob. A `-p` glob on the command line is already split into one run per member, so `brokkr check -p 'foo-*'` runs such a sweep differently from the full check.

What goes wrong in the shared run:

- **It can fail on code that is fine.** Cargo, read at its master branch, still resolves each package's features apart in this mode, so they don't donate features to each other. But it shares compiled units across the run. "member_check" in `check.test-lanes.md` records what that did in a real workspace: type errors between identical types that no single package's build gives. The module comment of `src/check_cmd/dependency_graphs.rs` rules out a batched run for the same reason, and a `[[dependency_rule]]` on such a sweep gets one.
- **A configured target can go unbuilt.** One of the members may lack the target the sweep names in `tests` or `lib_tests`, so `project_selections` in `src/check_cmd/prepare.rs` has a parallel or isolated lane build with `--tests` alone when the glob selects more than one member. That leaves out a target whose manifest sets `test = false`. The page says that a package with a matching target gets the selector even then. A complete run does enumerate the target, so its tests show up as run by no lane. Another run just doesn't run them.

The choice:

- **Split the glob into one run per member**, as `PackageRules::admit_members` does for `-p`. This fixes both, and makes the guides true. A sweep that passes today then does more cargo runs, and it also runs the targets it left out before, which can fail.
- **Keep one run and say so** in the guides. The second problem then needs its own fix.

No `brokkr.toml` under `/home/folk/Programs` on this host has a glob in `packages`, so splitting would change none of those.
