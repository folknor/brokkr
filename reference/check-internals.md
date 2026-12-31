# Check and test internals

This page explains how `brokkr check` and `brokkr test` are built, and why,
so you can change the pipeline safely. Usage lives in `docs/commands/check.md`
and its siblings `check.test-lanes.md`, `check.hygiene.md` and `test.md`. The
config schema lives in `docs/brokkr.toml.md`, `docs/brokkr.toml.conventions.md`
and `docs/brokkr.toml.sweeps.md`. The sections cover, in order:

- **Convention inputs**: the Git inventory and per-file observations
- **The early pass**: what a check judges before it queues for the lock
- **Runtime budget**: phase measurements, the history store and comparisons
- **Textlint source and match policy**: source observations and scan limits
- **Invocation selection**: which lanes each phase attempts
- **Time ceilings**: the per-test cap and the clocks behind it
- **Strays** and **The rustc guard**: process hygiene around the lock
- **The lock queue**: how waiters are recorded and cancelled
- **Platform tunables index**: where the constants live
- **Clippy and rustdoc phases**: unexplained failures and lint-only rustdoc
- **The test phase**: lint injection, the failure list and failure reports,
  lanes, the plan and execution accounting
- **Parallel allocator rationale**: why the allocator weighs what it does

## Convention inputs

Planning, convention scans and the audit use one `TreeSnapshot` per
invocation. Git lists project-relative paths with `ls-files`. A single
porcelain parse supplies checkout-wide dirt and project-relative edit
priority. Keeping those Git commands separate preserves clean index paths
and the configured submodule status semantics.

Each path's first use records absence, failure or a resolved target and its
filesystem stamp. Selected symlinks keep their original target for later
uses. The Rust source graph uses the same observation and requires a
regular target inside the scan root. General convention reads also accept
regular targets outside the root and treat a link to `/dev/null` as empty.
Other special files cannot supply bounded, repeatable bytes.

The check thread loads file contents on demand. Device and inode identify
shared bytes, including through hard links. The cache retains up to
128 MiB. When a file does not fit, a later read verifies its filesystem
stamp and content digest. A binary prefix can satisfy textlint without a
full read. Filesystem reads check the inode and its stamp before and after
reading.

Cargo and rustup need the tree policy's edits on disk while a check runs. The
snapshot judges the project's own files, so it reads and repairs through
`tree_policy::View`. A moved toolchain pin and a filtered Cargo config stand
under their own names with their own contents, and brokkr's sidecars don't
exist. These rules keep the view exact:

- It sees through the edits this process's holds recorded and no others. A
  file that only looks like a sidecar is an ordinary file. The unlocked audit
  holds no edits, so it reads the live tree.
- It is keyed by the reserved directory's identity, not its path, and it
  follows links itself. An alias of an edited file resolves like the file.
- A pin recreated during the hold is the project's file from then on, as it is
  when the hold ends.
- Check's Git verdict excuses the worktree changes of the recorded edits only,
  once the moved file is shown to match `HEAD`, or Git ignores the file by its
  own name. A staged change always counts. Measurement and install recognize
  an edit by its shape instead, whoever made it.

Scanning before the edits are applied can't replace the view. Planning
queries Cargo before the first scan, and background script checks read the live
tree beside all of them.

A run repairs gremlins first and plans second (`repair_gremlins`). The plan, the
metadata behind it and the markdown-only answer then describe the tree the
phases judge, and nothing reads a manifest that still has the repair marker.
What the command line and the config refuse on their own is refused before the
repair, so a mistyped profile rewrites nothing. A failed repair is a gremlins
verdict with its trailer, although no plan exists yet.

Repairs write in place to preserve hard links, so an interruption can leave
a file half written. `scope::tree::repair` makes that state recognizable:

1. Lock the target and save the original and intended bytes outside the
   checkout.
2. Append a marker past the end of both versions and sync it. The marker is
   a digest of the backup's contents.
3. Write the intended bytes below the marker and sync them.
4. Reread the whole file, then cut it to the intended length, which removes
   the marker in one step.

Recovery restores the original only for a file whose marker matches the
backup and whose other bytes each belong to one of the two versions, or for
one where the marker itself was cut short. Truncating first would leave a
bare prefix, which looks the same as someone's own edit. Recovery refuses
such a prefix and reports the backup path.

A torn config would stop `check` before the locked run that recovers it.
Config composition therefore reads through an unfinished repair
(`scope::read_repairable_text`): when the text of a regular file is refused, it
asks the same judgement as recovery and composes from the saved original. These
rules hold it together:

- It writes nothing. Composition runs before the lock, in an audit and in the
  early pass.
- It takes no lock on the target. A repair gives up when it finds one, so a
  reader could fail a healthy check.
- It can't tell an interrupted repair from a running one, and needn't: the
  original is a version of the file either way.
- It reads again when the file's stamp moved during the read. A repair that
  starts and finishes between two reads would otherwise supply half of each
  version, as valid TOML. After a few attempts it fails.
- Install's recheck compares the bytes on disk and never the substitute, since
  a repair begun or undone during the wait changes the checkout.

After the cut, a positional reread must match the intended bytes under a
stable stamp. Brokkr checks the selected name against that stamp before
updating the shared observation. Only cooperating writers respect the lock.
Another writer can still lose an edit that falls between a check and the
write after it.

A successful shortened run verifies its original inventory, the stamps
and targets it observed, and checkout-wide dirt after script checks finish.
The recheck can accept a tree made clean by a repair. These are sequential
observations of a live checkout. Transient edits between observations can
escape detection. Cargo and external scripts use the live filesystem.

The markdown shortcut stays an extension policy even for markdown
compiled into help or doctests. Prior depfiles cover only builds that ran,
and source searches miss generated dependencies and macro inputs. A
complete answer would require the build the edit-loop shortcut skips.
`--force-rust` runs that build on demand.

## The early pass

A check that would have to queue for the lock runs its cheap phases once first
(`src/check_cmd/preflight.rs`). The invariant: before the lock, `check` reads
and may reject, and every source write belongs to the locked run.

`Phase::early` in `src/check_cmd/phase_type.rs` decides which phases take part,
in an exhaustive match, so a new phase has to be classified. The early phases
must stay cheap: they run beside whatever holds the lock, a benchmark included,
and in every waiting check at once. `bench` stays locked because its contract
tests run project code. Clippy stays locked because it compiles.

The phases run in a process of their own, started from the same executable:

- **No state crosses over.** The worker loads the config itself and compares
  its fingerprint with the parent's. Within a process `CheckConfig`
  (`src/main_parts/check.rs`) loads it once, and the pass and the locked run
  judge by the same one. Without a `brokkr.toml` it is the user-wide layer, and
  both roots are the working directory without a second search. The metadata
  cache lives for the process, so an answer from before the wait can't reach the
  locked run.
- **It can be ended.** The parent stops the worker at the ceiling whatever it is
  doing. brokkr's own children of the worker stay in its process group, which
  dies with it. At the ceiling or its own stop the parent also takes a census
  of what left the group, as far as it can. While a script runs the worker
  adopts orphans, so they are in the census too. Before that a descendant that
  left the group and lost its parent isn't found.
- **It can't start work.** `src/process/early.rs` judges every launch by its
  argv at the spawn boundary: Git reads, `cargo metadata --no-deps` and
  read-only script checks. What a script starts is limited by its read-only
  view and the rustc guard. A refused launch or lock attempt is recorded, and
  the parent reports it as a brokkr bug.

The parent rejects only on a complete finding record together with the
worker's dedicated exit status. The record has to be the only answer, the last
line and of the kind asked for, so a check can't pass on a selection's answer. A
crash, a cut-off script, a changed config fingerprint or anything malformed says
nothing about the tree, so the check queues. An ordinary check's rejection goes
through `finish_check` like any verdict.

A selection (`check --textlint NAME`, `--script NAME` or both) runs in the same
worker when the lock is taken, under the same restrictions and ceiling. There a
pass is final too:

- An ordinary check is a gate over what it builds, so its early pass earns
  nothing. A selection certifies nothing. It says whether the entries match the
  checkout as it is on disk, and holding the lock doesn't stop an editor. Nor
  does it hold still the tools, services or sibling checkouts a script reads.
- Queueing a pass would cost the wait on exactly the answer someone iterating
  on a rule is after.
- The lock stays the fallback. Never taking it would turn the ceiling into a
  failure for a scan that needs longer.

The worker sends the judgment as data (`SelectionReport`), and the parent prints
it with the functions the locked run uses. The parent accepts it only if it
covers as many rules and scripts as the selection names. A scan or a script
that could not finish leaves no judgment, even if there are findings. When the
lock is free a selection takes it. The names are resolved before the lock,
since that needs only the config.

A selection is answered whole or not at all. Running the scripts that don't
need the lock ahead of the rest would split the verdict, and it would break the
order in which a writer feeds a later reader.

Which scripts may run here is `ScriptCheck::runs_unlocked`, from the
`needs_lock` key. brokkr can't see what a command reads, so the project has to
say it. The stage can't: a `background` entry is kept apart from tests, and a
`pre-test` one may be there only to run after clippy. A read-only `pre-clippy`
entry is the exception, because the promise was documented for that stage.

Before any verdict the worker checks that it read the project's own files
(`require_settled` in `preflight.rs`). A process without the hold has no
`tree_policy::View` through brokkr's edits, so it defers when one stands in the
build root or shows in Git's list, when an interrupted repair of the Cargo
config is owed, when Git lists brokkr's own state, or when the inventory or an
observed file changed since the snapshot. The edit check comes before the change
check, so an edit undone in between is seen as a change.

A script's reads can't be observed. Before the first script the worker
therefore observes every path Git lists (`TreeSnapshot::observe_all`), so an
edit of any of them while a script runs defers the verdict. A script reads the
tree as it is on disk, so the worker also asks `TreePolicy::owed_edit` before
the scripts and before their verdict: a pin or a Cargo config can appear in
between.

After each script the worker ends whatever the script left running
(`early::end_descendants`). Its children have no process group of their own to
kill, so it adopts their orphans as a subreaper and kills until the kernel says
that it has no child left. An empty process walk would prove nothing, since a
walk can miss a process that forks. If there still are children once
the reap grace (`REAP_GRACE`) is over, there is no verdict. Unlike the cleanup
under the lock this also ends a process that left its group. An entry gets no
group here because the parent has to be able to end the whole worker from every
forced ending, and it couldn't find the entry's group in all of them.

Where the locked run would hide a pin or filter the Cargo config, `early.rs`
also refuses `cargo metadata`, because Cargo reads both from disk. A textlint
rule that has to tell test code from production code in a Rust file then can't
finish. A rule that doesn't ask Cargo still can.

This is not a proof that the locked run would agree. Known gaps:

- An untracked pin moved aside by a hold started in a subdirectory, to a name
  Git ignores, is in no list. The lock record doesn't name the holder's build
  root.
- A tracked link into a `.brokkr` that doesn't exist yet resolves only once a
  locked run has created it.
- A script can read what the observation doesn't cover: ignored files, the Git
  index and `HEAD`, the files of a submodule, the spelling of a link, and a file
  that appeared and went while the script ran.

What a later write could change is not judged early. The first sentence of the
first point holds for a selection too, and the rest is about ordinary checks:

- A `.brokkr` that Git doesn't ignore yet defers the whole pass, since dispatch
  hides it before the locked run scans. So does a failed Git status, which
  can't rule out the markdown-only shortcut.
- A pending gremlin repair defers the whole pass. Judging the files as if they
  were repaired could reject what the locked run accepts.
- Pre-clippy scripts run in order up to the first that may write, since a later
  one can depend on it. One before it that needs the lock is left out and holds
  nothing back. Owed tree edits or a background writer defer them all.
- Dependency rules and publish cycle read manifests, so any pre-clippy or
  background writer defers them. A rule that names a sweep is left out and
  always waits, because it makes Cargo resolve.

## Runtime budget

The runtime recorder in `src/check_cmd/runtime_budget.rs` measures work in
the check handler. Phase scopes use their own monotonic timers. Diagnostic
and prepare jobs record each sweep's work inside their workers. The test
loop measures each reached lane. Background scripts record their own walls
and the foreground wait at the first join. Job walls can overlap and do
not add up to the run wall.

The recorder consumes the accounting plan for expected counts and the same
typed events that `LaneTap` journals for observed counts and test times.
It pairs start and completion on a stream and keys comparisons by lane,
resolution, binary identity and test name. When a replacement supersedes a lane's
plan, the recorder drops the old observations and clears the expected count.
It accepts replacement observations with an unknown expected count.
Unattributed test terminals contribute counts. Only attributable passing
tests with both observations contribute durations. Event arrival times
include observer and transport delay. The plan and journal wire formats
and reconciliation rules stay intact.

Cargo compiler-artifact records supply freshness. The sorted set of
filenames identifies a Cargo unit for this measurement. A rebuild wins
over any fresh sighting of the same unit, so a second preparation pass
does not turn an initially cold build warm. Each captured Cargo build
that reports a rebuilt unit contributes its invocation wall. Serial
test commands use their existing build-only measurement.

The parallel test runner records the last binary to finish and clips its
solo wall to the time after the penultimate finish. A one-binary lane
reports the whole binary wall as solo. These measurements use fixed thread
claims and the host's available core budget to show the capacity outside
the last claim. They measure scheduled work and do not sample CPU use.

`src/check_cmd/runtime_budget/store.rs` owns the versioned project-local
SQLite database. It writes the wall row and prunes per-test baseline
samples in one transaction under the check hold. Samples are the latest good
warm runs, over their limit or not. Keeping only runs within the limit, or
the fastest ones, would pin the baseline to a suite that has since grown.
They are kept for every project, so a project that adds the table has a
baseline at once. Retention of per-test
details is independent of the durable timeline. A clean baseline candidate
has the same HEAD at both ends and clean Git status at both observations.
The start HEAD also labels dirty runs. The verdict seal fixes elapsed time
and stop precedence before the store is opened. The comparison can turn a
successful full verdict into exit 1. Storage failures report a warning,
and absolute enforcement still applies when history is unavailable.

`src/check_cmd/runtime_budget/judge.rs` decides, and returns no verdict
without a `[test.check_runtime]` table. Wall time is comparable only between
runs with the same sweeps, scripts, lane counts and test identities. For any
other run it compares per-test times over the shared tests, and the wall of
each phase whose sweeps and scripts match. Scaling the wall by a test count
would be wrong, since tests differ in cost and lanes run in parallel.

## Textlint source and match policy

The executable textlint rule and its authored form are immutable together.
The authored schema declares which preset fields concatenate. Deserialization
runs after preset precedence so overridden malformed values retain their
established behavior. The legacy test scope alias and the four context-window
names keep their existing meanings.

The injected test-code resolver supplies absent, unreadable, unsupported or
present source observations. The graph caches by path, and the tree snapshot
supplies bytes by resolved identity. Each traversal uses the frozen
observations, including alternative walks for a shadowed test attribute.
Both walks and final verdicts count against the graph budget. Within a
crate, resolving an exact macro binding would require rustc expansion and
name resolution, so any plausible shadowing site vetoes the bare attribute
proof for that crate. Differential depfile fixtures check the supported
module and include rules against rustc with and without the test harness.

The matcher indexes physical lines once. Joined imports report byte spans
in that source, and multiline uses a projected line map for newline folding
and region masking. All three modes share admission, context windows and
reporting. Joined exceptions keep their reconstructed input. The lexical
import mode accepts import-shaped macro input to cover imports emitted by
macros. The lexical modes are Rust-only by spelling: compiling a rule
refuses any `paths` glob not ending in `.rs`, so the domain is names ending
in `.rs`, a basename of just `.rs` included, and the check holds the same
in every tree. Structural test-code scoping uses the Rust extension.

The matcher holds the current file's masks and one rule's context index.
The scan retains only admitted sentinel paths and bounded findings. The
input budget counts selected bytes. Each multiline rule has a fresh time
budget per file for regex searches after the first in each eligible span.
The matcher measures thread CPU time and falls back to elapsed time if the
CPU clock is unavailable. Linear passes and the first search in each
disjoint span run within the source byte limits. A limit yields an
incomplete result so partial findings cannot certify the phase.

## Invocation selection

brokkr decides in one place which lanes each phase of `check` (and `brokkr
test`) may attempt, and with which packages (`src/check_cmd/selection.rs`).
A run plans before any phase starts, and plans again only at the points
"Planning again" names. Every consumer reads the current plan and nothing
re-derives it. The consumers are:

- clippy and rustdoc
- the test phase and `prepare`
- the lane runners: serial, parallel, isolated and nextest
- member-check, `brokkr clippy` and `brokkr test`
- the `package rules` and `brokkr test` plan announcements

For `check`, selection is built inside `plan_check`
(`src/check_cmd/check_plan.rs`). That is the one planning prefix that
`cmd_check` executes and `check --audit` renders. Planning's announcements go
through a `Narrator`: a run prints them as they are decided, and the audit
collects them. A refusal mid-plan therefore leaves the same partial narration
in both.

The phase schedule records each skip and its cause. Selection, execution and
the audit read that schedule. A skipped test phase also skips preparation
and coverage. A test selection refusal also skips preparation. A complete
claim schedules the coverage audit. Other claims can still report dead
filters under the `coverage` phase name.

Startup captures the native environment after clearing invocation attachment
keys. The shared command builder uses that snapshot as the child environment
before applying command-specific overrides and removals. For audits, startup
adds the probe defaults to the snapshot. `EffectiveEnv` reads the same
snapshot for Cargo planning.

Planning checks the doc-only rules that depend on selected lanes and command
arguments, and whether a workspace-shaped carrier covers the workspace. Both
are judged against the metadata snapshot the lanes were planned from. The run
reports a refusal after conventions, before anything is built, and judges
every later plan by the same rules. The audit reports the refusal as a
finding.

Selection decides invocations only. It never predicts binaries, tests,
inventory or outcomes; the prepared inventory and the runtime record (journal,
accounting) keep their own models.

### Planning again

A script check runs an arbitrary command in the live tree, and it can edit
the manifests the lanes were planned from. So a plan has three parts, and each
one binds when the phases that use it start:

- **The invocation**: the profile, the claim, the owed scripts and the phase
  schedule. They come from the config and the command line, which brokkr reads
  once, and stand for the whole run.
- **The diagnostic lanes** (`LintedLanes` and the clippy and rustdoc
  selections). They bind when clippy starts.
- **The test lanes** (`TestPlan`). They bind when preparation starts.

A run plans again after the scripts that can move a part:

- After pre-clippy scripts, brokkr plans everything again
  and always takes the new plan. Equal lanes are no reason to keep the old
  one, because the workspace carrier rule judges the snapshot a plan was made
  from. A markdown-only run skips this. Its shortcut stands on the inventory
  the run started with, which it verifies at the end.
- After pre-test scripts, brokkr plans the test lanes alone. The diagnostics
  are done, so nothing here can refuse over a lint lane or report a lane
  clippy never ran. A difference is no refusal: nothing has been built for the
  tests, so a carrier the workspace has come to owe runs like any other.

A complete claim is then held to the workspace once more
(`CheckPlan::hold`), after the warm-up builds and the background join and
before anything is listed. This time brokkr plans the test lanes past the
metadata cache, whether or not a script ran, and refuses if they differ. That
covers the writers no stage stands for: a background script, a build script,
another process. It refuses instead of adopting because the warm-up built the
planned lanes. A run without a complete claim isn't held, as in "Rebuild
path".

Two test plans are compared by what they execute (`tested_lanes`): each lane's
label, origin, doc-only execution and effective build with support builds, in
lane order. Who asked for a request and why a feature was dropped are left
out, so a changed explanation is printed and never refused. The workspace
facts behind an equal request are left out too: the members a bare selection
reaches, the targets a selector finds, the resolutions that owe doctests.
Preparation reads those itself after the hold.

The hold observes the workspace again. It isn't a snapshot of it. The
authoritative builds, the listings, the tests and the post-test scripts all
come later and can write the tree. Neither does a claim promise that every
phase judged one tree. Clippy and rustdoc judge the tree as it stands when
they run, so an edit by a pre-test script, to a source file or to a manifest,
is one they never saw.

`cargo::metadata::load` keys its cache on the root and ancestor manifests, not
on member manifests or discovered targets. A plan made again over a cached
answer would repeat the old one. `metadata::forget` empties the cache after
each foreground script, after the background join, after the gremlin repair and
at the hold. Values taken from an earlier answer don't refresh themselves, so
preparation reads the target directory and the diagnostic owners again for its
authoritative builds. The compiler's identity has a cache of its own and
stands for the run.

### Lanes and their index

Each phase has one entry per lane it covers, in lane order. A `check` run's
lanes are the tested sweeps (configured, then derived doctest carriers), then
the owed `[[lint_sweep]]` lanes. Clippy and rustdoc select over all of them
(`LintedLanes`); the test phase selects over the tested ones only. So a
`LaneIdx` names the same sweep in every phase of one plan. Planning the test
lanes again can add or remove a carrier and shift the lanes after it, so
nothing keeps a `LaneIdx` from the diagnostics into the test phase.

The test machinery gets the tested sweeps and can't see a lint lane. That
machinery is `prepare`, the lanes, the coverage audit, the doc-only rules and
carrier derivation. Lint lanes are planned from the test-free `[[check]]`
entry of their shape after their cadence is decided. An entry the run doesn't
owe is therefore never planned and can't refuse the invocation. The carrier
deriver reserves lint-lane labels as a separate input.

The selection and prepared-lane collections are `Lanes<T>` values, built from
the lanes their phase covers and addressed with `LaneIdx`. A consumer pairing
selections of different phases (`feature_drop_lines`) takes each with its own
lane slice. Persisted lane records keep that same typed index in the journal
and termination labels.

### Selection, resolutions and disposition

Each lane entry records three facts:

- **Selection**: the effective package selection. It is one of the sweep's
  own `packages` list; `--workspace --exclude` from `test_exclude_packages`
  (test phase only, since the exclusions never narrow clippy or rustdoc); no
  package flags at all (cargo's default selection); or an override. An
  override is the CLI `-p` set (`check`, `brokkr clippy`) or `brokkr test`'s
  resolved package (from `-p`, `[test] default_package` or the project
  default), holding the packages the sweep's rules admitted. One function of
  the selection spells the package flags.
- **Resolutions**: one combined resolution, or one per package operand under
  `feature_unification = "package"`. Package mode always yields exactly the
  selection's operands, in order, each once. A configured glob is therefore one
  resolution over several members. That is accepted: splitting it would change
  what a config that passes today runs, and naming the packages gives the split.
  The test lanes page says what the shared resolution costs. Package mode over a
  selection that names no packages is a configuration error raised before
  anything runs (no `--json` trailer). brokkr never repairs it into one unscoped
  resolution.
- **Disposition**: *eligible* (an attempt); *excluded* (the rules admit none
  of the `-p` packages); *deduped* onto an earlier eligible sweep of the same
  phase; *not applicable* (rustdoc's `doc_only` doctest carriers); or
  *disabled*. A phase is disabled by a profile's `skip_phases`, the
  markdown-only shortcut, or, for rustdoc, a missing `[rustdoc]` table.
  Nothing is computed or validated for a disabled phase.

`PhaseSelection::construct` checks the exclusion list before the packages
list. For `brokkr test`, a target selector that leaves nothing comes next.
Only then does a configured `doc_only` test lane under an override check for
a library. Each plan reads workspace metadata under the sweep's declared
environment. A resolution drops out only if every operand matches and no
selected member has a `CargoPackage::doctestable_library`. A combined
resolution stays whole because removing a member can change its features.

The remaining operands determine the selection before `Attempt::build`.
An empty lane gets no support requests and can't refuse a forwarded target
selector. Derived carriers, inline doctests and forwarded `--doc` don't use
this admission rule.

### Package operands

A configured `packages` entry, a `test_exclude_packages` or `build_packages`
entry and a `-p` are cargo operands: a name, a package ID spec or a glob over
member names. A selection keeps them as written, and that is what cargo gets.

Which members an operand selects is asked of `WorkspaceMembers`
(`src/cargo/packages.rs`), the one reading of a metadata snapshot. No other
code compares an operand with a package name. The doctest obligation,
admission, feature and target projection, the diagnostics' coverage tags,
member-check's `-p` and the dependency rules' sweep scopes all ask it. An
operand compared by its spelling fails silently: a lane over `foo@1.2.3` would
owe no doctests, and nothing later could notice.

The answer names the operands that select no member apart from the members.
What cargo makes of such an operand is unknown, so a projection leaves the
request alone and cargo judges it.

Selections never hold resolved members. A plan is an identity that stands
while the workspace facts behind it change, and preparation reads those facts
itself. Equality is by spelling for the same reason. `foo` and `foo@1.2.3` are
two builds, which can cost a redundant doctest pass and never loses one.

The package lists need metadata only when a rule exists and some operand
is more than a plain name. Names compare exactly as strings. An operand
admitted whole stays as you wrote it and isn't
replaced by the sweep's spelling, so sweeps narrowed to one package still
dedupe. Where the rules split a glob, or package mode needs one resolution per
member, brokkr passes each member's package ID. A bare name could be ambiguous
beside a dependency of the same name, which the glob never was. In a combined
resolution an overlapping operand stays, since cargo judges each one. Package
mode drops it, since its resolution would run twice.

### Cargo requests

Each eligible lane also has its cargo **requests**, built with the selection
and stored on it. There is one per resolution: its package selection plus the
sweep's features projected onto it (see
[Feature projection](../docs/commands/check.md#feature-projection)). There is
one more per `build_packages` support build.

Every cargo argv takes its package and feature flags from a request, never
from the sweep. That covers clippy, rustdoc, the pre-builds, the test runs,
the prebuilds and listings, the coverage enumeration and `brokkr test`.

Forwarded Cargo target selectors are classified once, in `ForwardedArgs`.
Each keeps its raw tokens for the resolutions it reaches and a typed
`CargoTargetSelector` projection, which narrows the enumerated binaries. A
valued selector that lost its operand has no projection; Cargo diagnoses it on
the original argv. Every lane builds with its complete argv, `--tests`
included when nothing else names a target, and saves that argv with each
resolution, so a rebuild before the lane runs exactly what the plan built.

`src/check_cmd/targets.rs` owns the rules for projecting target selectors
onto packages, for `check`'s package-mode libtest lanes and for `brokkr test`.
A configured selector is held to the sweep's own packages, so a `-p` that
leaves its package out doesn't make it stale. A forwarded one is held to the
packages the run selected. Selectors match by cargo's own glob grammar, because
cargo gets them too. `exclude_tests` never reaches cargo and keeps the grammar
of brokkr's other globs.

`prepare::lane_selections` then gives each resolution its share, configured and
forwarded together. In a direct lane a package with none of the configured
targets keeps its default prebuild: `packages` lists it, so configs may rely
on that compile, and the binary filters keep its harnesses from running. A
serial lane executes whatever it hands cargo, so there the resolution has no
request. Serial runs replay the saved selection, or use the same projection
when they have no inventory.

A resolution whose operand is a glob can select several packages. It gets every
selector that one of them has. In a direct lane with only configured selectors
it keeps the default prebuild instead: narrowing it would drop the compile of a
package that has none of the targets. When an operand of the lane selects no
member, nothing is projected and cargo judges the lane.

The parallel lane's repro line for a failing binary is the whole request that
built it, its full package selection and projected features, plus the
binary's target selector. The repro therefore resolves the prebuild's exact
graph. Under a multi-package selection, a `--lib` repro runs every selected
package's lib harness.

### Dedupe

Dedupe differs by phase:

- **Clippy and rustdoc** fold a sweep onto an earlier one that compiles the
  same thing. That means the same compile inputs (profile, target, rustflags,
  env and unification) and the same diagnostic requests. Each request compares
  package selection, resolution boundary and projected features without
  selection provenance. Support builds belong to the test phase. Two sweeps
  that a `-p` narrows to the same package and projected features are linted once.
- **`check`'s test lanes** never dedupe: their filters and execution policies
  differ even where their builds don't.
- **`brokkr test`** dedupes on what a lane would execute: the same requests
  and compile inputs, with the effective debug answer in place of the
  profile, plus `doc_only`. The debug answer is `--debug`/`--release` over
  the sweep's pin over `[test] debug`. A sweep and its doctest twin stay two
  runs, and two sweeps narrowed to the same package with the same build fold
  into one.

The same per-sweep answer can instead be a profile conflict: a flag
contradicting a `profile_required` pin (`build_purpose::eligible_sweep_profile`).
That lane is `Excluded` with a profile cause after the package rules and
before any request or dedupe candidate is built. It neither absorbs an
eligible twin nor folds onto one. The journal, built from attempted lanes
only, holds nothing for it.

The coverage audit groups by `DeclaredShape`, which identifies the configured
packages, exclusions and features. Both identities use `CompileInputs` for
the shared settings. Dedupe compares effective requests in memory. The
accounting record uses the stable encoding of the declared shape.

### Derived doctest carriers

A complete claim without a `doctests` quarantine appends lanes before anything
is selected (`derive_doctest_carriers` in `selection.rs`, called wherever the
test lanes are planned). Every phase, the reach ledger, the plan and the
journal see them as lanes like any other.

Each non-doc, non-curated lane whose resolutions reach a doctested member
is keyed on its test-phase effective build with support builds included.
That key is the clippy key plus `build_packages`, since a doctest can run a
support binary through `BROKKR_TEST_BIN_DIR`. The lane gets a carrier unless
a configured `doc_only` lane or an earlier carrier holds that key.

Derivation and preparation of a derived carrier both read workspace
metadata under the sweep's declared environment. The carrier inherits that
environment from its source.

The carrier is a clone of the planned sweep (`PlannedSweep::doctest_carrier`),
typed by `SweepOrigin::DoctestCarrier`:

- doc-only execution under the watchdog
- every libtest filter dropped
- `curated` off
- the invocation's unification answer kept rather than re-resolved

A complete claim refuses `-p` and forwarded args before selection, so the
clone's attempt builds exactly its source's requests. Dedupe is per lane, not
per resolution. A configured `doc_only` entry equal to only some resolutions
of a lane leaves the whole lane's carrier in place: a redundant pass rather
than a narrowed request built outside the selection.

Carriers are `NotApplicable` in clippy and rustdoc, since the source lane
lints the build. A package-mode carrier executes only its resolutions that owe
doctests, because `cargo test --doc` over a bin-only package fails before any
rustdoc runs.

### Lanes that are not eligible

A lane that isn't eligible builds nothing for that phase. In particular,
`prepare` records an excluded test lane as skipped and builds neither its
support binaries nor its shape. An eligible lane keeps the order: support
builds, then its own build and listing, then the support fingerprint. Support
builds always use their own single-package selection (each `build_packages`
entry), never the lane's test selection.

### Nothing reached

When the CLI `-p` set excludes every applicable sweep of an enabled phase,
that phase refuses. The refusal is decided with the selection and reported at
the phase boundary as a failed run, with `failed_phase` set and the `--json`
trailer emitted. Clippy and rustdoc report it as they start:

```text
-p x: every sweep's config rules the selection out (a, b); nothing reached clippy
```

The test phase's refusal is reported **before** `prepare`, under
`failed_phase: "test"`, so a run that will test nothing compiles nothing for
it. That refusal therefore takes precedence over any preparation,
`cargo metadata` or plan-persistence error the run would otherwise have hit.
Its text is:

```text
-p x: no test sweep admits the selection; zero tests ran
```

A disabled phase never refuses. Nor does rustdoc when every sweep is a
doctest carrier.

### Reached sweeps

The trailer's `sweeps` list names every sweep that clippy, rustdoc or the test
phase started work on, in the order of the final test lanes and then the lint
lanes. brokkr records a sweep when a phase starts on it, before cargo returns.
A sweep whose run failed still counts, and a lane an earlier fail-fast never
reached doesn't. The record is kept by label, which is unique in a run, so
planning the test lanes again doesn't disturb what the diagnostics reached.

### Member-check and fixture-lint selection

Member-check has its own selection. It's not applicable when there is no
`[member_check]` and no `[bin] install` implying one, when the cadence rules
the claim out, or when the phase is skipped. Otherwise it's eligible with the
`-p` set.

Which members exist is a `cargo metadata` fact, so brokkr resolves the member
set when the phase runs: workspace members less `skip`, intersected with `-p`,
skipped visibly when that empties it. Which bins are eligible stays cargo's
runtime answer. Fixture-lint's selection is the entries whose `when` admits
the claim, independent of `-p`.

## Time ceilings

This section covers how the per-test cap and its sibling clocks are enforced,
what they can prove, and where each bound is defined. Usage is in
`docs/commands/check.hygiene.md`.

The test and listing runners register the child's group before pinning
its procfs directory or starting the shim acceptor. The runner owns the
reap even when the watchdog sends SIGKILL. If a required worker fails to
start, the runner cancels the workers it started and kills and reaps the
group before it releases registration. It uses the first kill attempt
to start the shared 2s reap budget. The pidfd wakes it on exit when
available. A timed poll covers hosts where the pidfd is unavailable.
A test that leaves background processes after a normal leader exit
gets the pipe drain grace, then the readers close. The run token lets
the next hold find survivors.

Libtest readers reconstruct records and submit typed evidence while
draining. Evidence stays synchronous because a journal acknowledgement
can control whether a harness is admitted. The stdout build gate
boundary and line presentation use a queue in stream order. Stderr
presentation uses its own queue, including the build-finished callback.
Each queue holds 4096 events. Pipe capture continues if a presentation
worker stalls, and the runner reports overflow or incomplete delivery.
If a callback is already blocked when cancellation arrives, it can
finish that call later. The worker drops any queued callbacks before
starting another. Arbitrary callback I/O has no safe thread interruption
mechanism in Rust. The runner also bounds its join of shim admission
and watchdog workers, which can wait on journal or filesystem I/O.

### Deadline precision

These details determine how closely the runner keeps to a deadline:

- **The watchdog wakes on the deadline**, not on a fixed interval. It sleeps
  to the soonest thing it bounds: the oldest in-flight test's ceiling, the
  no-progress clock, the idle window or the caller's wall. Its poll caps the
  sleep, so a test that starts mid-sleep has its deadline read promptly. A
  flat 250 ms poll would make every cap "the ceiling plus up to 250 ms".
- **The end of a run is not a poll away.** The runner waits on the child's
  pidfd, so the child's exit wakes the waiter at once; the poll only bounds
  how late a stop or a sibling's abort is noticed. A pidfd poll failure is
  recorded once per leader in the run log, and that leader's later exit
  waits use timed sleeps. The watchdog sleeps on a
  doorbell (a condvar) that the end of the run rings, so joining it doesn't
  wait out its sleep either. With flat sleeps, a suite of sub-millisecond
  tests would cost up to two polls per run.
- **Diagnosis never sits on the kill path.** At a verdict the owner asks
  for a live pass, sends SIGSTOP when it closes, asks for a
  post-stop-request pass, and sends SIGKILL when that closes. The live pass
  closes 250 ms after the verdict and the second pass at 500 ms. A pass
  closes early once its collector reports the whole tree read. Both
  signals are attempted while the group has a safe target, whether or not
  any collector starts, finishes or publishes. So 500 ms is the ceiling on
  deliberate diagnostic waiting, and the snapshot is written after the
  kill. The owner never reads `/proc` itself. `stat` and `syscall` can
  sleep on a target's exec lock, and `syscall` waits for the target to go
  inactive. So every read is a collector thread's, and each sends its rows
  over its own channel. The owner drains that channel against an absolute
  cutoff. Closing a pass drops its receiver, and late rows go with it.
  Collector threads come from one process-wide dispatcher, started with
  the first watchdog. It drops a request whose cutoff has passed, and it
  caps collectors alive at 8, so one stuck in a kernel read costs a
  permit, never a timeout.
- **The wait channel is read before the stop.** A stopped task's `wchan`
  is `do_signal_stop`, so a snapshot taken after SIGSTOP records the stop,
  never what the test waited on. Every pass makes the same capped,
  best-effort walk of the leader's tree. For each thread it reads the
  wait channel, state, syscall, `schedstat`, context switches and allowed
  CPUs. Only the live pass's wait channels say what a thread waited on.
  The post-stop pass counts how many tasks it read were in `T`. Each
  file is read at its own moment, so a state and a syscall in one row
  need not describe the same instant. A syscall is shown as its number,
  plus the name that number has in the host's native table. The file
  does not say which table the task entered through. A collector reads a baseline when
  the nearest deadline comes within 5 s. It gives each thread's CPU and
  runqueue growth between that read and the live one. A baseline is used
  only if its walk finished, by the stamp on its terminal record, before
  the live pass was requested.
- **Rows cannot mix processes.** Each process is read through a handle
  on its `/proc/<pid>` directory, and each thread through a handle on
  its task directory. Reads through a handle reach that process or fail.
  They never reach a later one reusing the number. The leader's handle
  is opened at spawn, while it is an unreaped child. Opening a directory
  takes no lock of the target's, so this cannot stall the spawn the way
  a `stat` read could. Only the process being walked holds a handle.
  Pids named by a `children` file wait as numbers, bounded by the task
  cap, and each child's handle is opened when its turn comes. A child's
  main thread is read first, whether or not the listing names it, and
  the child is kept only if that thread's `stat` names its parent. No
  other thread of it is read until then. A child whose main thread cannot
  be read is skipped whole. A read that fails for any reason other than
  the target being gone is counted, and a pass with any counted gap reads
  as partial, never complete.
- **The report names threads only of processes brokkr verified.** A
  direct test binary is the harness itself. A shim peer is the harness
  behind the charged verdict, by the pid and start time bound to its
  admission pidfd. Cargo's shared stream maps to no one process, so it
  names no thread. A thread is named when its `comm` bytes equal the
  first 15 bytes of a test name that process's own stream had in flight.
  A shim peer's process must also show its admitted start time in the
  live pass. The leader's rows come through its own handle. If brokkr
  cannot verify that procfs uses local PIDs, it skips opening the leader
  and reports process evidence as unavailable.
  That makes it a candidate, not an identification. The lines are
  observations. No counter can say why a test hung: a thread parked in a
  futex may wait on a starved worker.
- **The watchdog's group signals cannot reach a reused number.** The
  leader's pidfd is opened at spawn, before any reap. When available,
  `pidfd_send_signal` with `PIDFD_SIGNAL_PROCESS_GROUP` (Linux 6.9 and later)
  signals the group of that PID object. The watchdog's numeric fallback
  takes the same lock as every reap and sends only while the leader is
  unreaped. After reap the report records that brokkr skipped the signal.

The shutdown reaper shares the leader's pidfd where the runner already owns
one. The handler walks the registered groups without locking or allocation.
Removing a registration keeps its descriptor open until active readers
leave. If opening or signalling through the pidfd fails, the handler keeps
the numeric group send until the waiter closes it. The waiter observes exit
with `waitid(WNOWAIT)`, closes numeric delivery and waits for earlier sends
before reaping. If the probe fails, it closes delivery around each nonblocking
wait. An empty wait restores delivery, and the waiter itself sends SIGKILL to
the group if a handler was refused meanwhile. A handler refused before a
successful reap stays unsent even if descendants survive, exactly like a
signal arriving after the reap: the number may already name another group.

The shared-stream, shim and parallel libtest watchdogs use one deadline
verdict and one collect, stop, collect, kill sequence. The verdict prefers
per-test expiry, then idle expiry, then wall expiry. The shim measures idle
time across the whole session, including gaps between harnesses. Each
stream publishes accepted progress before the watchdog can retire its
tracker. The last progress still counts if a harness starts and exits
between samples.

Readers retain an expired clock before they apply the next record. The
watchdog makes a final decision at the time the waiter observes exit.
A harness that exits under the shim can leave its last records in the pipe,
so its clocks freeze when brokkr observes that exit and those records are
still held to the cap. After cargo exits, the shim watchdog keeps deciding,
with every clock frozen, until the harness drains settle.
When the waiter reports exit before the verdict, the watchdog records the
timeout and skips both group signals.

Parallel wall expiry has the same snapshot and in-flight context as serial
wall expiry. The shim also honors the caller's `WallShape`: a resolved one-test
invocation uses the caller's name, and a shared wall expiry lists in-flight
names as context only.

### What the cap can prove

The clocks advance on validated libtest JSON records. An accepted suite
start, test start or terminal result refreshes the no-completion clock.
A passing summary must account for every announced test. Libtest's
`--fail-fast` can close a failed suite early, so the reducer checks a failed
summary against all results it received. The reducer rejects duplicate
names, out-of-order events and starts beyond the announced count. A
summary leaves the no-completion clock armed until the process exits.

Libtest shares stdout with test code. Writes to the OS descriptor and output
from subprocesses bypass libtest's capture. When output lacks a trailing
newline, brokkr looks for a complete JSON object at the end of the line and
preserves the preceding bytes as display output. Records that fail schema
or lifecycle checks reach the journal as rejected records, with the cause.

A byte-for-byte valid record in a valid position can still change the clock.
A dedicated libtest descriptor would separate ordinary test output from
events. The sweep wall bounds a shared process even when it prints valid
lifecycle records. An authoritative per-test wall belongs to a process running one
test, as in the isolated lane, nextest and `brokkr test --timeout`.

That limit affects the **name**, not the entitlement to kill. If a test's
terminal event is lost, either that test really has burned its budget, or
brokkr has seen no test complete for longer than the budget. Either way the
run has exceeded what the contract allows, so the cap fires regardless. When
brokkr knows its attribution is a guess, the report says so rather than
presenting a suspect as proven.

Where the process is the unit of exactly one test (`brokkr test --timeout`,
the isolated lane, the nextest lane), the name is the caller's selection
rather than anything parsed, and the attribution is exact as well.

### Missing evidence fails closed

Every verdict path fails closed on missing evidence, because a zero and a
silence look identical in a counter. A `cargo test` that exits 0 having
reported nothing isn't a green run; it's a run brokkr can't vouch for. The
shapes that reach it are ordinary:

- a test that prints and terminates the harness
- an abnormal exit after a suite announced itself
- a custom harness that ignores the flags

So `ParsedTestResults` has a `Completeness`, set by comparing suites that
announced themselves against suites that summarised. They must agree exactly,
and zero of each is `Incomplete` rather than `Complete`: silence isn't
agreement. Every consumer checks it before reading a count as a fact:
`brokkr test`, the `check` sweep report, the isolated lane and the parallel
lane. The parallel lane also can't infer a pass from a clean exit, because it
derives its count from observed completion events.

The same rule governs enumeration. A listing must include an
`N tests, M benchmarks` tally. A cargo artifact stream must contain valid
artifact records and end with `build-finished` reporting `success: true`.
Enumeration fails when either input is invalid because the coverage audit
certifies over exactly those sets. An audit that attests to nothing while printing
`0 pairs, 0 orphaned` is worse than one that refuses, since a green audit is
taken as evidence.

### Clocks per lane

`Ceilings` in `src/test_runner/deadline.rs` holds the cap, an optional wall
backstop, and a `WallShape` saying what a kill may be *called*. The numeric
bounds live in `src/test_runner/ceilings.rs`. Every lane enforces the same
20s cap; lanes differ only in how exactly a kill can be attributed:

| lane | cap | kill named by |
|---|---|---|
| `check` serial sweep | 20s | tracker's best-known suspect |
| `check` parallel sweep | 20s | tracker's best-known suspect |
| `brokkr test NAME` | 20s | tracker's best-known suspect |
| `brokkr test --timeout N` | N, max 280s | caller's resolved test name |
| isolated lane | 20s | caller's selected test name |
| nextest lane | 20s (engine `slow-timeout`, `terminate-after = 1`) | engine, process-per-test |

Direct listings use `LISTING_WALL_TIMEOUT` (20s from launch). Captured Cargo
preparation uses `CARGO_OUTPUT_IDLE_TIMEOUT` (5 min since launch or the last
read from either stream). Nextest enumeration relies on the active phase
watchdog.

Two further clocks bound what the per-test cap can't charge to any test:

- **Idle ceiling** (5 min, `IDLE_TIMEOUT`): no test is in flight at all, so
  there is no budget to spend. The motivating case is cargo parked on
  `Blocking waiting for file lock on build directory` because another cargo
  held the target lock, with no test ever announced. A suite summary leaves
  the no-completion clock armed because a running test can emit the same
  record. The shim retires a harness tracker when it observes process exit
  and owns the idle gap between harnesses.
- **Wall backstop** (30 min, `SWEEP_WALL_TIMEOUT`): a wedge neither clock
  above can attribute. The 15 min `test` phase ceiling always fires first, in
  `check` and in `brokkr test` per sweep and per iteration, so this bound
  applies only to a caller that arms no phase watchdog.

One more bound applies after the clocks stop: **output drain grace** (2s,
`DRAIN_GRACE`). The cargo streams and each isolated harness stream use the
same join policy. After cargo, or a directly run test binary, exits, the
drains get that long to reach EOF. A process the tests left running that
inherited a pipe can keep it open indefinitely. Past the grace, brokkr
cancels and joins the drains. The run log names the executable or shim
stream and the pipe for each drain still open at the cutoff. A direct
listing needs both pipes to reach EOF before brokkr uses it. On a listing
wait error, brokkr cancels and joins both drains before returning the error.

brokkr signals nothing at that point: the run's process group may already be
gone and its id reused. A leaked process with the run token is reaped at the
next hold (see "Orphaned test processes").

`src/test_runner/ceilings.rs` indexes the time limits. `Phase::ceiling`
selects the phase ceilings, and the check watchdog applies the whole-run
bound. Output drain grace stays in `src/test_runner/procgroup.rs`. No config
key or flag sets these limits.

When a check watchdog ceiling fires, the watchdog publishes the expired
clock, requests shutdown and sweeps the descendants for killing. Separate
workers attempt the stop marker write, the process snapshot and the console
output. The snapshot lists every blocked `/proc/locks` request it can
attribute to a process, brokkr included. The request's parent row names the
immediate blocker, either a grant or another queued request. The blocker's
PID is advisory, since an inherited descriptor can keep a flock alive after
the process that took it exits. The snapshot races the kill
sweeps, so some processes or file-lock waits may already be gone. The console
worker waits up to 2s for the snapshot. Forced shutdown errors attempt the
run log and stderr, preserving any JSON trailer on stdout.

The watchdog continues the kill sweeps during the 20s unwind window.
Cooperative exit requires the foreground to disarm and both diagnostic
writers to finish. This keeps the backstop armed while either writer could
still block foreground teardown. The `check-watchdog-backstop` worker times
the window independently of the `/proc` sweep, so a stalled sweep can't hold
the backstop off. If that worker can't start, the watchdog checks the
deadline between sweeps.

At expiry, the backstop sends its final notice on a worker and gives tree
restoration and history recording a shared 5s cleanup window. The procfs
reads that estimate process age for the history row run on that cleanup
worker, inside the window, so a stall there costs the row, not the exit.
The backstop uses the same validated startup argv as normal history. It
then exits with status 124 through `_exit`, bypassing exit hooks and
standard stream flushes. A console or journal write still blocked at that
point is abandoned, not awaited, and can be lost.

Each phase owns its clock and the holder's activity for its span: leaving
the phase closes both, and a failure between phases names no phase. The
watchdog publishes an expired phase and its deadline atomically, without
taking the reporting lock. Closing or replacing a phase checks its outgoing
deadline in the same atomic update. A foreground expiry wakes the worker
and preserves the deadline through later phase changes.

Standalone `clippy` and `test` seal the clock before disarming the worker.
Clippy includes planning errors in that decision and checks for an
interrupt after the join, before printing its summary.

`check` seals its verdict after phase work and reporting such as timings
and status-line teardown. The seal checks for a due deadline and shares
the watchdog's clock word. An expiry that wins this transition keeps its
unwind backstop active while the verdict is written. A seal before expiry
ends the whole-run clock before the verdict line and JSON trailer are
written. Both outputs can expose the decision before a write returns.

### Cargo config recovery

The tree policy reserves a checkout before its first edit: it opens the
checkout and the target of its `.cargo` once, and the `disable_toolchain`
pin moves, the `strip_rustflags` recovery-first step, installation, normal
restore and the watchdog's recovery all act through those descriptors. A
second reservation in the same process of a directory already reserved,
including two checkouts whose `.cargo` resolves to one directory, is
refused, since its recovery would undo the live edit. Every pin and Cargo
config mutation runs under one process-wide fence; the watchdog takes it
over for a bounded time and holds the reservation table while it restores,
so a foreground release, which precedes the lock descriptor's close, waits
for it. Next-run recovery, in a later process, reopens `.cargo` by checkout
path and tries both Cargo config names. When brokkr installs a copy, the first
no-clobber rename checks filesystem support before brokkr writes scratch.
Recovery still recognizes the v1 marker and sidecar names, including partial
scratch at the reserved name.

A gremlin repair of a config with a copy installed rewrites the moved
original, which the copy's marker names by hash. `tree_policy::begin_repair`
replaces the copy first, under the fence and in this order:

1. Plan every affected copy, since hard links can make one file the config of
   several reserved directories. A repair that can't be filtered, or that
   would need a new copy installed mid-run, is refused before anything
   changes.
2. Write the new copy as scratch, move it to the displaced name, and swap that
   name with the live one by `RENAME_EXCHANGE`. Cargo finds a filtered config
   throughout. A filesystem that can't exchange is found out here, after the
   scratch is written, and the repair is refused.
3. Verify what the swap took off the live path, by inode and by contents, and
   remove it only if it is the old copy. Anything else is someone's save and
   stays as a conflict.
4. Sync each `.cargo`. Only then does the in-place repair of the original
   start.

The new copy has a v2 marker. It names the original both before and after the
repair, and a check hash covers both names and the body, so an edit to any
part of it shows. Recovery accepts the copy over either version, whichever
one the repair left. Git cleanliness accepts it only over the version it was
filtered from.

Recovery finishes an interrupted repair of the original before it judges a
copy. The repair's backup only mends contents and is never evidence about a
copy: it belongs to the inode, so a fixer in another checkout can reach it
through a hard link and use it up first. If the original stands alone and
can't be mended, it stays at its reserved name, which is how a later run knows
to retry. The displaced name, not the scratch name, takes part in the swap
because recovery deletes scratch unread.

## Strays

The ceilings bound the damage; the stray reap removes the cause. brokkr's
premise is that every cargo invocation on a development host goes through it.
The global lock serializes on that premise, and the measurement stores assume
it. A cargo running outside brokkr competes for CPU with whatever is being
measured, and takes cargo's build-directory lock, on which brokkr's cargo then
blocks with nothing to time out.

Both hangs the idle ceiling and the reap answer have been seen in practice. A
rust-analyzer `cargo check` (a nightly regression) held the target lock for
over an hour, and four of its build scripts later spun at 100% CPU under it.

Automatic reaping needs positive evidence that a process blocks this hold.
Selecting by name alone killed unrelated same-user Cargo jobs and the editor.
`src/stray.rs` has three `ReapScope`s:

- **The directory reap.** Dispatch passes the live build root only for
  commands with a live stage. Each historical checkout passes its own root
  before its callback. Direct acquisitions with a known root reap on the
  fresh hold. `stray::reap_after_lock` verifies slot placement through
  `worktree::isolated_target_dir` and excludes the worktree namespace
  beneath a live target. Selection requires a granted Cargo directory
  flock or a verified build-script executable inside the selected tree.
- **The drain reap.** Selection requires a shared flock on the compile
  lease's device and inode.
- **`brokkr strays --kill`.** It selects the eligible same-user processes it
  can verify across its visible PID namespace.

Both automatic scopes read grants from the process's own `fdinfo`, which
also names flocks inherited from an exited parent, where `/proc/locks`'
recorded PID can be stale. The reaper kills leaves first and reports on one
`[strays]` line the roots and descendants signalled, targets already gone,
and failed deliveries. The live per-process detail is `brokkr strays`' job.
The starter is the nearest ancestor outside the Cargo family, an attribution
label only. A failed automatic scan sends nothing: the reap is on the way to
the real work, never a gate on it. A partial process table is not a failed
scan: explicit scans warn once on the partial evidence, automatic scans
record it in the run log, and both still act on the candidates whose
ancestry and identity they can verify.

The reaper spares rust-analyzer and the branches rooted at `cargo metadata`
and formatters (`cargo-fmt`, and a `cargo` whose first positional argument
is `fmt`). `brokkr fmt` holds the lock only when the configured tree has an
active policy or an interrupted edit to recover, so its cargo usually has no
verified owner. Neither takes a build-directory lock or compiles anything.

The residue: automatic cleanup misses a blocker whose lock or executable is
unreadable, a detached lease carrier outside the Cargo family, a build
directory known only to Cargo configuration, a Cargo elsewhere on the host
that only competes for CPU, and a rustc left by a dead Cargo that holds no
lease.

### Process-tree boundary

**Both reapers spare the same process-tree boundary: this brokkr, its visible
ancestors, and its visible descendants.** `ReaperExemptions` in
`src/process/reap.rs` defines it, and the orphan selector uses it too. A
token-bearing ancestor of a live brokkr, and a cargo process that launched it,
survive either reap.

An ancestor cargo can hold the target-dir lock. Killing it could release that
lock for a nested cargo, and would also SIGKILL the cargo operation that
launched brokkr. The reapers preserve that caller, so a recursive cargo under
a build script can stay blocked by its caller's target-dir lock.

### Verified ownership

**Stray ownership adds verified identities, never a name.** Exempting any
process with a `brokkr` ancestor by `comm` would be spoofable by naming *any*
executable `brokkr`: a shell copied to that name would exempt every cargo and
rustc beneath it, whether or not it held anything. Beyond the shared boundary,
the stray reaper recognizes **the verified current lock holder** (checked
through the lock file's starttime and boot-id tokens) and its owned subtree.

Every verification by PID first asks whether this `/proc` numbers processes
for the caller's own PID namespace (`process::procfs_is_own_namespace`). That
covers this one, `brokkr kill`'s numeric path, and `brokkr lock`'s fallback
and PID column. The test is that `NSpid` in `/proc/self/status` holds exactly
one entry, our own PID.

The process facts adapter owns the local boot UUID, namespace links, boot
offset, uptime and tick-rate probes. Boot and namespace record decoders
still accept stored tokens. The adapter validates the local boot UUID and
keeps unavailable facts optional. Lock, serve, the watchdog and sidecar
use these readers. The repository's textlint rule restricts the clock tick
selector to the adapter.

A proc stat parser accepts arbitrary task name bytes and replaces invalid
UTF-8 in the display name. Invalid required fields make a row unreadable.
Missing or unusable stat RSS leaves RSS unknown. The watchdog writes zero
elapsed milliseconds when process age is unavailable because command
history requires a numeric duration.

We don't compare `/proc/1/ns/pid` with our namespace instead. Reading init's
namespace link needs ptrace access to it, so for every non-root user the
comparison fails and no holder ever verifies. PIDs would never show, the
fallback and `kill --hard` would refuse, and a hand-run `brokkr strays` would
not protect the holder's subtree.

### Holders in another PID namespace

A holder in **another PID namespace** (a sandboxed command, seen from the
host) can't be verified by PID at all, so its namespace stands in for it.
The reaper recognizes a foreign holder namespace only when procfs shows it
below the caller's namespace. While it holds, every process in that namespace
or nested below it is treated as its own: an `NS_GET_PARENT` walk goes from
each candidate toward the caller's namespace, and only reaching the caller's
own inode proves a process outside it. An unreadable holder, an unverified
namespace or an interrupted walk withholds the affected signals. This applies
only when the holder's namespace differs from the reaper's, since for a holder
sharing it the rule would exempt every process on the host. It guards every
target the reap would signal, descendants included. Without it, a hand-run
`brokkr strays` on the host would kill a sandboxed holder's own cargo.

There is no name fallback. The case that argued for one, never SIGKILLing
brokkr's own build, is covered by the shared boundary, and the reaper can
identify its own process by PID. A hold whose identity can't be verified from
this namespace therefore protects nothing beyond that boundary. A name
fallback would let an executable called `brokkr` shield a foreign compiler
from a drain that then expires for want of killing it.

### Descendant trees

**The reap kills descendant trees, deepest first, and stops at exempt or
owned processes.** Signalling only the classified PIDs would leave a hole:
killing a cargo doesn't kill the rustc wrapper beneath it, so an
already-admitted wrapper would survive and go on to exec a compiler. The
shared boundary prevents selecting the cargo that launched this brokkr, and
stops expansion at brokkr's descendants. A hand-run reap can still meet
another verified holder below a stray cargo; the reap skips that holder and
its subtree and doesn't recurse through them.

The reaper builds a child index from a refreshed snapshot. It checks each
root's recorded generation before expansion, confirms each parent link
(`process::is_child_of`), and cuts off branches protected by ownership,
formatters or `cargo metadata`. A process can still fork after the census.

Hard kill's census walks the same way. A row's parent PID can have been
reused by the time the parent's own row is read, so an age order alone never
proves a link. `is_child_of` pins the parent with a pidfd and reads the child
again.

### Identity-checked signals

**Every signal is identity-checked.** The reaper first verifies that procfs
numbers the caller's own PID namespace, and refuses otherwise. A `Stray`
records the PID and start ticks from the same row as its parent. The reaper
rechecks that generation before selection and signals through a verified
pidfd. A bare PID isn't an identity: between the scan and
the signal the process can exit and the number be reused, and the reaper
would then kill something it never classified. The lock file records the
holder's boot ID and any available start ticks for each PID. The holder reads
a child's start ticks only when procfs numbers processes in the holder's PID
namespace. A child whose start ticks are unavailable keeps its PID and an
empty token.

### Hard kill verification

`brokkr kill --hard` verifies every recorded target before the first signal,
and refuses the whole kill on one it can't verify. The one exception is a
recorded child or mock with positive evidence that its generation is gone,
which brokkr skips with a line saying so. Positive evidence needs all of:

- its PID's stat shows a different starttime, or `pidfd_open` reports no such
  PID
- the record's namespace tokens match
- the record's boot id is this kernel's
- the holder itself is verified

A missing `/proc` entry alone isn't evidence, since `hidepid` hides live
processes. The holder's own slot writers prune by the same positive rule,
never by a zombie state, since a zombie thread-group leader can still have
running threads.

The process running the kill must outlive the holder it freezes. Two checks
run before the first signal:

- Its own process group must be readable and not one that gets a group
  signal. The holder's group gets none.
- Its ancestry must not reach the holder or a recorded target. A parent
  exiting mid-walk breaks one reading, so brokkr walks again.

An ancestry that stays unreadable doesn't refuse the kill, since `hidepid`
hides other users' ancestors permanently. Survival doesn't rest on the walk:
every sweep leaves the killing process out, and only a group signal could
reach it otherwise.

A recorded process-group leader gets a group signal through its verified
pidfd when the kernel and sandbox support that call. The numeric fallback
re-verifies the leader just before `kill(-pgid)`. The kernel keeps the
number allocated while a task uses it as a PGID. Reuse in the fallback
requires the group to disappear and another leader to take the number
between verification and delivery.

Hard kill retains a census of descendant identities before signalling the
recorded children. It combines those identities with the first of two fresh
sweeps, so targets that reparented remain eligible and the sweeps can find
new descendants. The command adds failed pidfd opens and signal sends to
its error report and still attempts later targets. A process that leaves
the tree before a census observes it requires independent evidence, such
as the launch token and group membership described under "Launch token".

A later census takes a retained identity as proven, because the kill itself
breaks the links the first one confirmed. A census reports two kinds of gap.
One that could hide part of the tree fails the kill, since a lost row can
have connected a branch that no later walk finds after reparenting. A row
that provably belongs to another user is only reported: under `hidepid`
every such row is unreadable for good, so failing on it would make the exit
status meaningless on that host, and brokkr couldn't signal the process.

### Where the reap runs

The orphan reap and the stale-guard check below run on every *fresh* hold,
inside the acquisition. A re-entrant acquire runs neither, since its outer
hold already did.

The directory reap runs once per checkout a hold builds in, as soon as that
checkout is known. `lockfile::acquire` knows its build root and reaps on the
fresh hold. Dispatch, `with_worktree` and `lock run` acquire before they
settle the checkout, so each calls `stray::reap_after_lock` itself. A new path
that acquires without a tree owes that call.

The directory reap runs only once the hold is usable, after the drain,
so it can't rescue an acquisition that is itself blocked. That is why the
drain has its own reap on stall (see "The compile lease").

`brokkr strays` is the by-hand form: bare, it lists; with `--kill`, it lists
then kills. It works with no `brokkr.toml`. It exits 1 for an incomplete
delivery and succeeds when every selected process is already gone or the
selection is empty.

### Orphaned test processes

The stray reap handles Cargo-family work, and a test binary is named after its
crate. So a second reap (`src/test_orphans.rs`) runs beside it at every fresh
hold, for the one shape Cargo-family selection can't find: test processes left by a brokkr that died
without running a handler, SIGKILLed by the OOM killer for instance. The
runners' parent-death signal takes their direct child with brokkr. On the
serial lanes that child is cargo, though, and the test binary beneath it (or a
doctest under rustdoc, or anything a test spawned) is reparented and keeps
running.

Every process a test runner starts has `BROKKR_TEST_RUN=TOKEN`, one random
token per brokkr process, and inheritance passes it to everything below. That
covers libtest and nextest lanes alike, and every child that inherits a lease:
a reserved launch, or a script-bench call's borrow. `src/reservations/` also
gives such a child the parent-death signal.

The same brokkr process holds an exclusive flock on
`~/.brokkr/test-runs/TOKEN.lock` for its whole life. The flock is the liveness
proof. The kernel drops it however the process dies, and it reads the same
from every PID namespace sharing the filesystem, where a recorded PID would
mean something else.

The reap works in four steps:

1. It opens each `.lock` as a regular file, without following a final
   symlink. A flock it can take marks a dead registration.
2. It sends SIGKILL through a verified pidfd to processes carrying that
   token (`/proc/PID/environ`), in descendant-before-parent order.
3. It makes up to three signal passes, each with up to 1s for the targets
   to settle, and deletes the file once a census finds no visible carrier.
4. A file whose carriers survive stays for the next reap.

Registration and the sweep of abandoned `.pending` files follow the rule
the lease store shares (`src/pending_lock.rs`, described in
`reference/bench-resources.md`).

A brokkr that exits normally leaves its file too. The next reap finds no
carrier and deletes it, and a process a test leaked past a clean exit goes the
same way as one left by a crash. The reap prints one line when it kills
anything:

```text
SIGKILL sent to 2 orphaned test processes (my_crate-3f2a, sh)
that outlived the brokkr run that started them
```

Every failure leaves processes alone: an unreadable directory, a missing
file, a flock held by anyone, or an environment that can't be read. An
unreadable environment is another user's process, or a test process that made
itself non-dumpable, which the reap therefore misses rather than kills. The
reaping brokkr uses the same `ReaperExemptions` boundary as stray cleanup, and
spares itself, its ancestors and its descendants whatever token they carry.

The mark is inherited, so a brokkr started from inside a test has the outer
run's token, as does every non-test child it starts. Killing happens after
the fact, not when brokkr dies. An orphan can run until the next locked
brokkr command. A rustc or rustdoc left under the dead cargo is reaped then
only if it holds a share of the compile lease during a stalled drain;
otherwise `brokkr strays --kill` clears it. `brokkr strays` doesn't list orphans; any locked brokkr
command reaps them. Unit tests never register a token or run the host reap;
they exercise the mechanism against a scratch directory and a child the test
owns.

### Launch token

A second inherited mark sits beside `BROKKR_TEST_RUN` on every child a hold
spawns: `BROKKR_EXEC=ACQUISITION.SEQUENCE`. `process::spawn::spawn` allocates
and stamps it, as does the nextest engine's generated config once per lane.
Both take it from the same `LockInner` snapshot as the capability, so a child
never has one acquisition's authorization and another's cohort. `brokkr lock`
uses it to find the holder's processes wherever they reparented
(`src/lock/collector.rs`).

The launch token is mostly for reporting. Hard kill uses it when sweeping
survivors of a group whose leader was recorded or seen in the first census
(`src/lock_cmd.rs`). A member must carry the hold's acquisition in its
environment. Brokkr verifies its identity with a pidfd and rechecks its group
before sending SIGKILL. Elsewhere the token is inert:

- neither reaper reads it
- the watchdog doesn't select by it, and `kill --hard` signals a live
  leader's group by its recorded identity, not by the token
- the guard admits by capability, not by it

A process with one mark and not the other is reported or reaped by whichever
mark it has, no more. Its semantics are those of `environ`, the environment
of the last exec, so a process that changed its environment in place is
attributed by what it was exec'd with.

## The rustc guard

The reap removes strays after the fact; the guard stops them compiling at
all. `brokkr-rustc-guard` (`src/bin/rustc_guard/main.rs`) is a second bin target
installed next to `brokkr`. `brokkr guard --install` enrolls it user-wide as
`build.rustc-wrapper` in `$CARGO_HOME/config.toml`. Cargo routes rustc
through the guard when it selects that wrapper setting: PATH-resolved or
absolute-path, rust-analyzer's, an agent harness's, or a hand-typed cargo.
Environment or higher-precedence config can select a different wrapper.
Enrollment refuses a guard path Cargo's TOML config can't represent, rather
than writing a lossy one.

Cargo's startup `rustc -vV` probe goes through the wrapper too. The guard
admits probes (see "Query admission"), since refusing one poisons cargo's
probe cache. A refused build therefore dies at its first real compile: zero
crates completed, one refused.

### Admission capability

Admission is a capability for one acquisition, **not** an inference about the
process tree. We don't admit on a `brokkr` ancestor in `/proc`, for two
reasons:

- It's spoofable: any executable *named* `brokkr` would admit every compiler
  beneath it, and a shell copied to that name is enough.
- It infers from process *shape*, so it fails wherever shape isn't visible: a
  PID namespace, a restricted `/proc`, a child that reparents. Its failure
  direction is the worst available, refusing the one process that must be
  allowed, because for brokkr's own builds brokkr *is* the holder.

The comm walk isn't kept as a fallback either.

Instead, the holder marks its descendants. When a hold begins, brokkr mints a
random per-acquisition **nonce** (`src/lock/hold_protocol.rs`) and
`src/hold.rs` hands it to every child
it starts, through the environment. Inheritance is the point: the nonce
reaches a grandchild cargo spawned by a test binary, without
brokkr having to predict which executables might invoke cargo. The lock file
holds only the nonce's *hash*, so reading the world-readable lock file
doesn't hand a bystander a working capability.

The nonce is per **acquisition**, not per process. An identity built from
PID, starttime and boot id names the process. One long-lived brokkr could take
hold A, spawn a child, release A and later take hold B, and the child's mark
would still match: it would be admitted into a window it was never authorized
for. A nested (re-entrant) acquire shares the nonce; a new hold in the same
process mints a new one.

### The compile lease

Admission alone isn't enough: a guard can be stopped between admission and
`exec`, then start a compiler inside a much later hold. So admitted
compilation holds a **reader lease**, and a brokkr acquisition is the
**writer**, on a second lock file, `~/.brokkr/compile.lock`.

The guard takes a *shared* flock on `compile.lock`, clears `FD_CLOEXEC` so
the lock survives `exec`, and only then reads the published hash. Lock first,
then check: a new hold can't republish the capability without the exclusive
lock that the share excludes, so the value read can't change underneath.
flock records live on the open file description, so the compiler itself holds
the lease, and the kernel releases it when the last holder of that
description exits. A crash leaves nothing to clean up.

The holder and guard use the same `HOME` validation in the lock crate
(`crates/lock/src/home.rs`). An absolute `HOME` lets rustc resolve the lock
files from its package directory. brokkr refuses commands with a relative
`HOME` before config or history I/O. The guard reports a relative `HOME` as
a lease setup failure and runs the compiler outside the exclusion guarantee.

Acquisition does this before the hold is usable:

1. Write the empty `auth` line to the permanent `brokkr.lock` inode and
   publish the draining holder's address beside it. The empty hash stops
   admission of new participating compiles while the lease drains.
2. Take the **exclusive** `compile.lock`, draining earlier leases. Those
   belong to compilers admitted under an earlier hold, and to compilers
   started while no hold existed (an IDE check, a hand-typed `cargo`). After
   a short initial window the stray reap runs once, then the wait resumes
   against the original monotonic deadline. The reap targets Cargo-family
   processes with visible shared flocks on `compile.lock`. Only the
   exclusive flock proves the drain completed.
3. Mint the nonce and publish its hash *while still holding the exclusive
   lease*. A guard paused before taking its share then resumes, reads the new
   hash under its share, and can't turn an earlier hold's nonce into an
   admitted compiler.
4. Release the exclusive lease so the hold's own descendants can take shares.

`compile.lock` is **never unlinked or replaced**. The proof that a drain
succeeded is an exclusive flock on that *inode*, and a fresh inode at the same
path would silently split the exclusion in two.

**Acquisition can fail.** If the budget expires, brokkr releases
`brokkr.lock` and reports that compilation leases didn't drain; it doesn't
proceed into measurement. This isn't a transient busy signal. A lease lives as
long as *any* process keeps the descriptor, and a detached helper can extend
it without bound under a name no cargo-family scan matches, so an unchanged
blocker fails every retry.

The deadline covers opening the lease, interrupted flock retries, sleeps
and the stray reap. The reap checks it during the census, descriptor scan
and signal loop. Synchronous Linux filesystem and procfs calls can
overrun the deadline if the kernel stalls. The hold checks expiry before
accepting a lease, and it keeps ownership through the reap so a worker
cannot signal after the next acquisition starts.

### The decision order

The guard decides in this order:

1. A nonempty `BROKKR_SCRIPT_CHECK` refuses, hold or no hold ("Script
   checks" below).
2. A nonempty `BROKKR_CARGO` passes. The guard checks it before taking any
   lease so the hatch works when the lock infrastructure is unavailable.
3. The guard takes the lease, opens `brokkr.lock` nonblocking, and reads
   through the first `auth` field of a regular file, up to the authorization
   prefix cap (`brokkr_lock::auth`, which also owns the writer). It uses that
   descriptor for the flock probe.
4. A flock probe of `brokkr.lock` has the final word on whether a hold exists
   at all. A verified idle flock passes, whatever the file says, and so does
   a probe that fails to establish a holder; both keep the shared lease
   through `exec` so a later hold drains this compilation. An unusable lock
   file or an exhausted auth read limit leaves the hold unverified, and the
   guard passes silently with the lease.
5. Held with an empty `auth` refuses: a hold is starting up. An unreadable or
   malformed `auth` under a confirmed hold, when the read stays within its
   limit, is a refusal of its own.
6. Held with a non-empty `auth` admits only a matching capability. An empty
   capability nonce counts as missing.

The flock probe is last on purpose. Deciding from the record alone is a bug
that a probe run found. Abnormal termination leaves metadata behind while the
kernel releases the flock, so a crashed brokkr publishes a well-formed
capability that matches nobody. Refusing on it refused every compile on the
machine until something rewrote the file. A leftover record is inert; only a
live flock is a hold. Only `EWOULDBLOCK` demonstrates a holder; `EINTR`,
`ENOLCK` and the like say nothing and fail open.

The two sides fail in **opposite directions**, deliberately, because their
contracts differ:

- **The holder** fails acquisition if it can't take the exclusive lease or
  publish a complete record. brokkr must never run protected work believing it
  has exclusion it never obtained.
- **The guard** fails **open** when the lease infrastructure itself is broken:
  `compile.lock` unopenable, `ENOLCK`, a read-only `$HOME`, or `FD_CLOEXEC`
  unclearable. It says so on stderr. Failing closed there would let brokkr
  brick every build on the machine.

So the guarantee is **conditional**, and it is stated precisely:

> Protected work excludes compilation that successfully participates in the
> lease protocol. Explicit overrides and guard infrastructure failures can
> overlap protected work.

A sandboxed guard denied access to `compile.lock` fails open and compiles
straight through a measurement, with no race required. brokkr can't even
reliably report that the guarantee degraded, since the failing guard may be
elsewhere. After acquisition, the scoped reap can clear visible Cargo locks
and running build scripts in the hold's known build directories; a
non-participating cargo elsewhere keeps running. `cargo metadata` stays
outside compile admission and stray cleanup.

### Query admission

The guard admits compiler-information queries unconditionally, before asking
any lease or lock question (`classify` in `src/bin/rustc_guard/main.rs`). Queries
are `rustc -vV` and the `--print` batteries cargo sends when probing a
toolchain. Two reasons, and the second is the one that forced the rule:

- **A query compiles nothing.** The classifier parses the invocation's option
  grammar and accepts only shapes rustc answers before expansion and codegen:
  version requests, and `--print` requests from an explicit early-print
  allowlist, with no input beyond stdin's `-`. `--print=link-args` and
  `--print=native-static-libs` are compiles wearing a query's hat (rustc
  compiles first to answer them) and stay gated, as does any option or print
  name the parser doesn't know. Misreading a query as a compile costs one
  refusal. The reverse would run real work outside the exclusion guarantee,
  so unknown shapes fail toward `Compile`. A raw `@file` token anywhere,
  an option's value slot included, is a compile before anything else is
  read, since rustc expands it before parsing.
- **A nested chain is read through one operand.** With both
  `rustc-wrapper` (the guard) and `rustc-workspace-wrapper` set, cargo runs
  `guard W rustc ARGS`, and the guard sees the compiler path ahead of the
  query. When the whole argv isn't a query and its first word is a plain
  UTF-8 operand, the rest is classified alone. Cargo never opens a direct
  rustc argv with a bare operand, and either reading leaves a tail rustc
  answers before codegen, so a source file in that slot gains nothing. The
  guard learns the chain from argv only, since a wrapper set in a config
  file reaches it through nothing else, so it trusts the inner wrapper to
  forward a query as it trusts the outer one. brokkr's own compiler probes
  run through the whole chain (`CompilerHost`, under the rustflags layer),
  and they rely on this: guard protocol 3 advertises it as `nested-query-v1`.
- **Refusing a query poisons cargo's cache.** Cargo **persists a failed
  probe**, stderr and all, in `.rustc_info.json` under its target
  directory, keyed by a
  fingerprint that is blind to inherited env vars, and **replays it without
  re-running the probe**. A foreign nonce-less cargo refused at its probe
  during anyone's hold would poison the shared cache. Every later cargo with
  the same fingerprint, brokkr's own correctly-stamped children included,
  would fail with the guard's refusal verbatim while the guard never runs.

Under that poison the nonce is present and useless, and `BROKKR_CARGO=1`
can't cure it, because it only reaches a guard that cargo no longer spawns.
The poison heals only when a concurrent cargo holding a pre-poison in-memory
copy rewrites the file (last writer wins), which makes the failure
intermittent. It has been observed live: a piners `cargo doc` script check
failed two runs with "carries no brokkr capability" despite a
correctly-stamped child, then healed with no external change.

Query admission stops *new* poison at the source. Against *historical* and
*racing* poison, the shared spawn policy stamps `CARGO_CACHE_RUSTC_INFO=0`
(`brokkr_child_env::RUSTC_INFO_CACHE_ENV`), and nextest's generated config passes it to
engine-owned children. You cure a poisoned entry met *outside* brokkr with
this command, where `CARGO_ARGS` stands for the cargo command you were
running:

```sh
CARGO_CACHE_RUSTC_INFO=0 BROKKR_CARGO=1 cargo CARGO_ARGS
```

The first variable makes cargo actually probe; the second makes the guard
admit the probe's compile siblings.

### Reserved environment variables

The `brokkr-child-env` crate (`crates/child-env`) defines the child transport names and the sets each
launch path filters or removes. The standalone guard reads the compile
admission keys from that catalogue. A textlint rule checks for raw key
spellings in production Rust.

Sweep and profile `env` validation rejects `BROKKR_HOLD_NONCE`,
`BROKKR_COMPILE_LEASE` and `CARGO_CACHE_RUSTC_INFO`, including empty values.
It also rejects three Cargo isolation inputs listed in the catalogue.
An owned hold stamps `BROKKR_HOLD_HOME` and `BROKKR_HOLD_CWD` empty to
preserve the child environment. Both keys remain loadable in config and
outside the nextest filter.
Leave transport keys to brokkr in Cargo config, build scripts and shell
commands. The guard decision probe sets the Cargo cache switch to `0` for
its fixture crate's Cargo, which bypasses the spawn policy.

A forced Cargo `[env]` entry can replace an environment value brokkr set
on Cargo's command. The nextest lane filters the keys its policy can
render, then writes that policy through the generated Cargo config.
Nextest applies a test package's `cargo::rustc-env` values after that
config for the package's own tests. A build script that emits a transport
key can replace it there.

The catalogue also lists the names Git obeys over its working directory, such
as `GIT_DIR` and `GIT_INDEX_FILE`. `git_command` in `src/git/command.rs` drops
them from every Git command brokkr runs for itself, and `build.rs` does the
same for the version stamp. brokkr chooses the checkout by directory, so an
answer about another repository is always wrong. Startup doesn't remove the
names from the process, because programs brokkr starts for the caller, `brokkr
lock run -- git` among them, are owed the caller's environment. A textlint rule
refuses a Git command started any other way.

### The version handshake

The guard answers `brokkr-rustc-guard --brokkr-guard-info` with a protocol
number. It recognizes the flag before any lease or lock access, so the answer
comes even when the lock infrastructure is wedged. brokkr compares it against
`guard::GUARD_PROTOCOL` for two different facts. Enrolment is the Cargo-home
`build.rustc-wrapper` `brokkr guard` edits, checked at status and once per
process after acquisition. Routing is any brokkr guard a compiler chain
selects: `guard::check_routed` runs for every wrapper word whenever a
`CargoProbe` is built (each brokkr compiler query, the base chain after every
fresh acquisition, and status). The Cargo launch preflight also runs the
check using the prepared environment and discovered config files. That
covers a lane whose build needs no compiler query of its own. The check
recognises a guard by its name, its resolved target's name or this
install's file. It handshakes the executable from the build root under the
chain's environment. Its warnings name the selection's source and are
deduplicated by text. The
capability list after the number is not read: the number names the
behaviour, so it implies the list.

brokkr warns, and never fails, on a mismatch or on a guard that doesn't speak
the handshake. An old guard treats the flag as the executable to wrap and dies
at exec, which the bounded probe reads as stale. The two binaries install
together, but nothing forces them to stay in step, and a half-upgraded pair
fails in shapes that read as anything but staleness. The number names required
*behaviour*, not wire format: bump it whenever admission semantics change in a
way brokkr depends on.

### Recursive acquisition

A brokkr command started from *inside* an admitted compilation would take
`brokkr.lock`, then wait forever for an exclusive `compile.lock` that its own
waiting parent holds a share of. A proc macro that shells out to cargo is
ordinary Rust, so this case is real. The guard therefore marks the compiler it
admits (`BROKKR_COMPILE_LEASE`), and a brokkr that finds that mark refuses a
*fresh* hold, naming the deadlock.

Nested (re-entrant) acquisition in the same process is unaffected, since that
check comes first. Refusing loses that build; blocking loses the machine. The
mark is a convention, not a kernel fact. Dropping it, as a scrubbed
environment does while the descriptor stays open, can let a fresh
acquisition wait until the compile drain times out. Keeping it after the
last lease descriptor closes can cause a conservative refusal. Closing this
process's descriptor alone can't establish that a waiting ancestor released
its copy.

### Descendants of the holder

The same shape one level up: a locked brokkr started *beneath* a command that
holds the lock would wait on the flock while its ancestor waits for it to
exit. The machine-wide lock then stays held until someone kills both. Examples
are `brokkr run brokkr -- test NAME`, and a test that shells out to brokkr. A
script check has no capability to compare, so its marker decides instead
("Script checks" below).

So a descendant of the holder refuses rather than waits. A waiting
acquisition compares the capability nonce it inherited (`crate::hold`; every
child of a hold has that hold's nonce) against the hash the holder publishes.
On a match it refuses at once, naming the holder and the remedy: run the inner
command outside the outer one. For brokkr itself, that means invoking the
built `target/debug/brokkr`, or an installed one, directly. Process ancestry
plays no part, so this works where a PID namespace hides the parent.

A match proves descent from the live hold, not that waiting would deadlock,
since an ancestor could release and only then wait. The refusal says what it
knows. The acquisition waits as usual for:

- an unrelated holder
- a later hold after the inherited one was released
- a holder still draining, which publishes no hash yet

The wait polls every 100 ms. Each poll checks the acquisition record,
including one that appeared after the holder took the flock. A shutdown
request ends the wait. Same-process re-entry is checked first.

`brokkr run` keeps holding the lock while its program runs: its serialization
against benchmarks and its `brokkr lock` and `kill` tracking are the point. A
locked brokkr can't run beneath it, and that is the case this refusal reports.

### Wrapper stays configured

The wrapper stays configured for brokkr's own builds too, and is never
bypassed by unsetting it. The wrapper's identity is part of cargo's compile
fingerprint (cargo #9348), so a wrapper that came and went per invocation
would ping-pong full rebuilds. Enrollment therefore costs one full rebuild
per target dir, once.

brokkr never grants `BROKKR_CARGO` to its own children. That would let a
descendant keep compiling into later holds it was never authorized for, which
is the failure the per-acquisition nonce exists to prevent.

### Script checks

A script check has to stay cheap, and one that doesn't need the lock
(`ScriptCheck::runs_unlocked`) has to be safe beside another command's hold.
`script_check::run_one` is the one place that runs an entry, and
`spawn_script_check` the one place that starts it, so every stage and `--script` get the same restrictions:

- **No writes by default.** The child enters a user and mount namespace of its
  own, in which `mount_setattr` makes every mount read-only
  (`src/process/read_only.rs`). The mount covers modes, times, attributes and
  inode flags as well as content. Landlock leaves those alone, and `touch` on
  a source file is enough to make cargo rebuild. A step the kernel refuses
  goes back through the launch marker pipe, and the entry doesn't start. There
  is no unrestricted fallback. "Script checks inside a sandbox" has the
  restricted one.
- **No compiles.** Config loading refuses a command that names `cargo` or
  `rustc` (`src/config_parts/command_words.rs`). That is a diagnostic: it
  answers only where the command position is certain, since a wrong hit is a
  config that doesn't load. For a script file, a read-only entry's cargo can't
  open its build directory. Every entry also has `BROKKR_SCRIPT_CHECK`, on
  which the guard refuses, and no capability. The marker has to come before
  the lease: the read-only view makes `compile.lock` unopenable, which is a
  case the guard otherwise fails open on.
- **No lock.** A brokkr beneath a script check refuses a fresh acquisition by
  the same marker, before it opens the lock file.

The command of a `brokkr lock run` gets the same treatment under a marker of its
own, `BROKKR_LOCK_RUN`: no capability, no compiles and no lock for a brokkr
beneath it. The marker has to decide the last one, since without the
capability such a brokkr can't recognise its own ancestor's hold and would wait
for it. `src/lock_run.rs` refuses an argv that names cargo before it queues,
which is a diagnostic like the config rule. The guard can't see a cargo that
starts no compiler, so a script running already built tests passes.

The guard still admits the queries behind `cargo metadata` and `cargo tree`
from a script file. In a read-only entry, cargo fails if it also has to
download something or update the lockfile. A compiler that runs
outside cargo's wrapper is seen by neither the guard nor the config rule. In
a read-only entry it can use processor time but has nowhere to put its output.

The process group is killed once an entry's output settles. A process that left
the group can outlive the entry, and with `writes = true` the lock too. The
early pass cleans up differently (see "The early pass").

### Script checks inside a sandbox

An agent's sandbox can refuse a new mount namespace with a system call filter
of its own. An entry that then couldn't run used to end the check, and agents
worked around brokkr to get past it. Two mechanisms answer that.

**The fallback** (`src/process/landlocked.rs`) pairs a Landlock ruleset with a
system call filter. Landlock covers opening for writing, truncation and names.
The filter covers what Landlock has no say over: modes, owners, times,
attributes, `access` asking for write permission, and ioctls. Its rules:

- Ioctls pass by name. A list of refused ones would miss the requests each
  filesystem adds, such as btrfs's subvolume flags.
- Calls numbered above the last one the file has judged, and the unassigned
  numbers below it, get `ENOSYS`, which programs take for an older kernel.
  Raise that number only after reading what the new calls do.
- `io_uring` is refused, since a ring runs file operations no filter sees.
- brokkr doesn't retry the refused `unshare` in another form. That would evade a
  limit someone else chose. The fallback only gives things up.

Each restriction is tried in a child of its own, since a view refused halfway
leaves its process in a namespace. Only a refusal the child reported through
the marker pipe moves on to the fallback. A bare spawn error can be the
command's own fault, and a failure to close the inherited descriptors would
undo either restriction.

**The ledger** (`src/check_cmd/script_ledger.rs`) records an entry that never
ran, or that ran under the fallback, when its answer is known. Stages don't
fail over it and don't return it, so a later error, a failing sibling or the
second background join can't lose or repeat it. The verdict orders the
outcomes: a stop, a failure, a runtime budget overrun, `incomplete`, then the
claim. An incomplete run is held to the runtime budget and never becomes a
baseline. The early pass leaves an entry it couldn't run to the locked run.

Under a complete claim a pass under the fallback still leaves the check
incomplete. The fallback protects the tree as well as the view does, but a
script can tell them apart by an error number or an owner, and a certificate
shouldn't rest on which branch it took.

`scripts/sandbox-probe.py` prints which of these calls the surrounding sandbox
allows. Run it on the host and inside the sandbox, and compare.

### The spawn choke point

`process::spawn::ChildPolicy` prepares standard child commands in this order:

1. the caller environment
2. `cargo_env`
3. test and service parent-death and orphan policy
4. the hold capability, last

Ordinary and exact spawns restamp the cohort and capability under the
current hold. A frozen program starts with its recorded environment plus
explicit additions, and is restamped at its own spawn; a frozen Cargo
build and probe share the cohort stamped when they were frozen, since they
are one Cargo transaction whose inputs must not change between them. A
reserved spawn stamps the orphan token for both exact and full-environment
commands. The detached serve supervisor and frozen server and peer records
drop the same hold, run, stack operation, harness and jobserver keys, the
records again
after any additions (`launch::probed::FrozenEnv`).

Ordinary and exact spawns adjust the child's OOM score before the final
launch-gate check. A failed adjustment sends its errno through the existing
launch marker pipe. The parent writes the first adjustment failure per process
to the run log only, since an unwritable procfs fails for every child, and
lets the launch proceed. Detached spawns make no adjustment.

The `cargo_env` step returns an `Admission` that travels with the prepared
command, or with the frozen environment of a captured build and its launch.
The spawn checks it under the failure lock, so a failure recorded by another
thread refuses a cargo that has not yet started. A plain child and a direct
snapshot executable carry none.

The first failure's diagnostic, phase and available source error stay in a
shared `FailureRecord`. Admission refusals and the final verdict reuse that
record. The first recorder releases the failure lock before rendering the
diagnostic, which bypasses lane-local capture.

The output runners use that policy, and its rendered environment feeds
nextest's generated config. Direct `Command` construction in other subsystems
is outside this choke point. Don't assume those paths carry the hold
capability or the rest of the policy.

### The nextest lane's capability

The nextest lane (`src/check_cmd/nextest_lane.rs`) launches test processes
through the linked engine's `TestList::new` and `runner.try_execute`. Those
construct their own commands, with no `Command::new` for the choke point to
catch. The capability goes by the engine's documented route instead. Each
`CargoConfigs` discovery owns a private, owner-only generated file with forced
`[env]` entries from the sweep and the shared child policy. The engine applies
them to every process it spawns, including the rustc-info cache disable.

The engine inherits brokkr's process environment and its Cargo `[env]`
overlay can only set values. Startup removes inherited sidecar and harness
attachment keys before any nextest listing or test can inherit them.
Removing keys from brokkr's snapshot alone would leave the engine's child
environment unchanged. Retiring the startup scrub requires nextest to accept
a complete launch environment or remove keys from the inherited one.

brokkr creates each private file exclusively and tries up to 128 names. It
removes both generated files, the env file and the synthesized nextest
profile, after their eager reads, including on failure, and warns if removal
fails. Store maintenance removes generated files left by an abnormal exit.
Concurrent callers without a hold can't replace another reader's
environment.

Nextest reads Cargo config files itself. It anchors relative values at the
canonicalized config path and requires `value` in each `[env]` entry before
merging. It looks for a runner in the process environment only after every
config file, and never in the `[env]` table, so brokkr resolves the host's
runner variable under the sweep's environment and passes it with precedence
over the files. The engine takes everything as `--config` arguments, of which
the last wins, so brokkr's own come after the project's. `NextestPrepared::host_wrapper` hands the engine's answer to
brokkr's own listing of the lane's policy universe, which runs each host
binary under it (`DirectRuntime::with_host_wrapper`). A target sweep's own
binaries take no runner, since preparation refuses one that may apply.

It's a file rather than CLI `--config` expressions because the engine's CLI
parser accepts neither shape that can express `force`. Inline tables are
rejected as not-a-dotted-key. Split dotted keys fail because each argument
deserializes alone, leaving a `force` with no `value`.

### The guard command

`brokkr guard` bare shows status, including a warning when the configured
guard binary is missing. It also reports the general and workspace wrapper
selections from the current directory's Cargo config chain and environment:
the selected spelling and source, explicit disablement, absence, or a lookup
error. The missing-binary and protocol checks apply to the Cargo-home
enrolment only, and a Cargo launch can supply its own `--config` values or
environment. It works with no `brokkr.toml`. The flags:

- **`--install`**: writes the config line, resolving the guard as the binary
  next to the running `brokkr` executable. It refuses to overwrite a wrapper
  brokkr didn't write (sccache, say: chaining wrappers is a human's decision),
  and refuses to replace a guard from another brokkr install.
- **`--remove`**: can also unset another exact-name brokkr guard, including
  one whose install is gone, but still refuses an unrelated wrapper.

### The decision probe

The `guard_decision_probe` integration test runs
`scripts/guard-decision-probe.py` with the `brokkr-rustc-guard` of the build
under test. A later run reclaims the single scratch `$HOME` in the checkout's
`.brokkr/guard-decision-probe/` under an ownership flock. The guard itself generates the cases
(`--brokkr-guard-info --decision-probe`), encoding their lock records with
the holder's own codec, so no case can carry a record the holder would never
write. The cases cover the capability paths:

- an idle machine
- a stale record left by a crash
- a draining hold
- matching, mismatched, stale and missing capabilities
- the `BROKKR_CARGO` hatch
- a script check, idle and with both a capability and the hatch
- query admission against a refusing hold, with a compiler stand-in that
  records the argv and lease state it sees

Each case checks the exact exit code, the forwarded argv, the lease marker,
and real flock contention after `exec` and after exit. Captures are bounded.

The test doesn't depend on the binary `brokkr install` installed. Run it
after any change to `decide()` or `classify()`: it caught the stale-record
refusal described in "The decision order". `brokkr check` covers the admitted
path end to end by compiling anything at all while brokkr holds its own lock;
if that path broke, no build on the machine would work.

## The lock queue

The holder, guard and queue observer share `LockLayout`. Acquisition
opens `$HOME/.brokkr` without following its final component and checks the
owner before restricting the directory to mode `0700`. Observers require
the private directory and open it read-only. Lock and compile lease opens
use that descriptor, refuse symlinks and nonregular files, and verify
ownership and link count. Keep both permanent files and the state directory
in place. A descriptor keeps later lookups on the same directory, but a
same-user unlink or replacement can let a subsequent invocation lock a
different inode. An advisory flock can't prevent that mutation.

The queue directory comes from the same layout. The global lock keeps
`queue`, and scratch locks use their own lock names. Queue operations run
through the private directory descriptor via `/proc/self/fd`. The control
service first binds under `/run/user/UID`, in a private subdirectory named
by the state directory's device and inode. If that fails, it binds in
`$HOME/.brokkr/lock`. Both bind and connect use descriptor-relative
spellings that fit the Unix socket address even under a long home path.

`src/lock/schema.rs` owns the versioned line schema for the holder,
waiters and status replies. The three share one capture of the project
scope, native root, process and available namespace tokens. The holder and
status use a typed acquisition ID. Decoders reject malformed scope,
progress and process fields. A missing child start token stays explicit
and blocks hard-kill preflight while a syntactically malformed child
entry makes the record unreadable. The durable serve intent uses the same
scope and namespace types in its JSON envelope and reads legacy line
records. It retains its own generation token because a serve can outlive
the acquisition that created it.

The lock queue (`src/lock/queue.rs`) records every blocking acquisition so
`brokkr kill` and `brokkr lock` can see it. A blocking acquisition joins the
queue before its first flock attempt, so every waiter is recorded. Each
record holds:

- its PID with starttime and boot
- its namespaces
- its project key, or that it has no `brokkr.toml`
- its state root
- its command line
- for a command that can share a run, its share key and confinement hash

The command catalogue gives each locking command its place in the queue
(`QueuePlace` in `src/cli/visibility.rs`). `clean` goes ahead of the ordinary
waiters, so it can free the space the queued builds are refused for. Ordinary
waiters have no bound on their wait against a steady supply of such commands,
so a command that runs often must not get that place.

The queue uses `src/pending_lock.rs` to flock and fill `TOKEN.pending`,
then rename it to `TOKEN.queued`. The queued name's token is the ID of the
acquisition the command waits for, and the pending name has one of its own.
A sweep that wins the pending file race makes the join retry with a fresh
pending name, up to three attempts. The record
becomes visible to queue readers when its token and numeric sequence
appear together in the atomically replaced order file.

The order file holds at most 1,024 entries. Admission checks predecessors
and prepares the new order outside `admit.lock`. Under the mutex, it
validates the old order's pinned inode, tries the global flock and
publishes the replacement. A successful flock try advances the retirement
sequence in one replacement. A passed waiter rejoins with a new place using the
same record. Cancels and claims remove the waiter from admission at once.
Later joins and rejoins prune the resulting entries after the record is
gone, including entries left by a crashed process.

The record's flock proves liveness across namespaces. Its first eight
bytes hold a heartbeat counter. An observer uses its own monotonic clock
to time how long the counter stays unchanged. A failed heartbeat write
refuses the wait. The mutex covers a fixed number of filesystem operations,
and a stopped caller or a stalled kernel can still hold it. Cancellation
and observation can proceed independently.

Queue listing reads at most 32 MiB per record and 64 MiB in total. An
unreadable live record remains visible as an error. An unreadable order
file fails the listing and admission. Each join sweeps at most 4,096
directory entries and reports cleanup errors. An unlocked pending file
is eligible for removal when its modification time differs from the
current wall time by 60s in either direction. This age protects record
staging and has no role in admission.

Observation never creates lock state. A shared probe of the permanent
`brokkr.lock` inode decides whether the lock is held. It stores only the
compile authorization line. The adjacent owner record and mutable snapshot
are each tagged with the acquisition ID, capped at 32 MiB and replaced
atomically. Each is readable as live metadata while its inode is flocked.
A failed child update drops the mutable record's flock, so both file and
socket readers use the owner record without its previous child census.
Neither file replacement nor invalidation touches the global flock.

The holder limits the number of partial requests on its socket. One worker
streams status with one job queued behind it. A stop commits once per
acquisition, answers before sending the signal and replays the result on
retry.

The holder also opens an acquisition-specific termination file beside its
socket. Its first open file description (OFD) byte lock proves the service
still belongs to that acquisition. The second serializes retirement with
direct signals. Kill takes the second lock without waiting, checks the first
lock and reads the holder record again. It verifies the acquisition ID,
scope and holder generation, then checks the active lock again after
opening the holder's pidfd. Service retirement takes the same exclusion and
closes the active description before releasing the exclusion. A stale
descriptor cannot authorize a subsequent stop. The next acquisition sweeps
files an exited holder leaves behind. When the filesystem lacks OFD locks,
the holder can still accept cooperative stops over its socket.

Hard kill holds the exclusion while it signals the holder and workloads,
then releases the exclusion before writing its report.
It keeps the holder's pidfd across each descendant census and discards a
census if that generation exits during it. For groups without pidfd group
delivery, hard kill signals verified leaders individually and checks group
members for the acquisition's launch token before sending each signal.

### Cancellation

A cancel sends no signal. The handshake has three parts:

- `brokkr kill` renames `TOKEN.queued` to `TOKEN.cancel`.
- The waiter looks for its `.queued` name every poll round, and gives up
  (exit 130) when it is gone.
- The waiter that wins the flock claims its place by unlinking `.queued`.

A rename and an unlink of one name are atomic against each other, so exactly
one side wins, from any PID namespace that shares the filesystem. A waiter
that is stopped when its cancel commits can never run. Only "no such file" is
a verdict on either side. Any other error refuses the acquisition, or the kill
reports it.

### Shared runs

`src/lock/share.rs` lets identical waiters share one run. The rules for what is
identical and who takes which verdict are in `docs/commands/check.hygiene.md`
under "Identical commands". Dispatch limits sharing to `check`, `test` and
`clippy`: all their output goes through the console session, and their result
is a verdict on the tree. Other commands have effects or data each caller asked
for.

The runner enlists waiters right after its claim, under the global flock and
before tree activation. It reads the committed queue, creates one transcript
and links it beside each matching record as `TOKEN.out`. A waiter enlisted
there queued before the run read the tree. The configuration is read before the
wait, so it is part of the key, and so are the files it came from, since equal
tables from other files resolve their paths elsewhere.

The transcript starts at enlistment and ends after the tree edit is undone, so
it has the warnings of the acquisition and of the restoration. The lines about
the runner's own wait are left out. An error between the two is a result like
any other.

These invariants keep a delivery whole:

- **One state per waiter**: an enlisted waiter keeps `TOKEN.queued`, its
  heartbeat and its place. It takes a result by claiming its record, so the
  cancel handshake covers delivery too. It claims before it prints.
- **Commit under the flock**: dispatch writes the transcript's end while it
  holds the global flock. Once the flock is free, a transcript without an end
  never gets one. An interrupted run and a failed acquisition write none.
- **No admission past a result**: a waiter that wins the flock looks for an
  unread end before the order is committed, and gives the flock back if there
  is one. The runner linked it before it released, so the look can't miss it.
- **No lost result**: a later runner leaves a link alone if its transcript has
  a verdict the waiter would take, or can't be read. A waiter that was passed
  loses its place and keeps its verdict.
- **A declined transcript stays open**: the waiter knows it by inode, and an
  open descriptor keeps the inode from being used again.
- **The end is a frame**: a reader accepts it only at a frame boundary that
  ends the file. The admission check compares the last bytes alone, because it
  runs under the admission mutex.

A transcript is a regular file and not a pipe. A stopped reader of a pipe would
block a runner that holds the machine's lock, and a runner that died would
leave its readers with half a result. The runner flocks the transcript while it
writes. The flock keeps the sweep off the staging names and tells `brokkr lock`
that the run is alive, but no delivery depends on it.

Namespace IDs aren't part of the confinement hash. A harness can make new
namespaces for each command, and its commands would never look alike.

### Claim order

The claim follows publication of the draining owner record and a bound
control socket. Until then, the waiter remains cancellable through the
queue. The global flock and the control address require separate kernel
operations. A concurrent status query can see an unknown holder during
bootstrap, and a kill can still cancel that waiter.

The compile drain, tree activation and destination disk checks happen with
the holder address published. brokkr prints the acquired line only after
the drain and any tree activation done by the fresh hold. Release keeps
the control address through cgroup and tree restoration, then retires
the service and closes the record descriptors and the flock.

### Kill coverage

A kill covers every waiter in the queue when the kill read it, plus the
holder it reads afterwards. A command still starting, before it joins, is
concurrent with the kill and may survive it. The holder policy stops the
holder whatever it is, including an acquisition whose cancel just committed:
a cancel guarantees the waiter does no work, not that it has released the
lock.

### Event journal

`brokkr lock --live` prints what the commands write to
`$HOME/.brokkr/brokkr.lock.events`, one line per transition. A hold can be
shorter than any useful poll and a release changes no file, so no observer
could see them all by looking.

`src/lock/flock.rs` owns the lock descriptor from before the queue wait until
it closes, and is the only writer of an acquisition's lines. It notes a win
inside the admission mutex and writes the line after leaving it, also when
the admission then fails. The acquired and released lines are both written
under the global flock, so the journal has the holders in order. A failed
write is reported after the descriptor closes, since a console can block.

`src/lock/journal.rs` coordinates writers with flocks on the journal's inode,
shared for an append and exclusive for a rotation. A writer never waits for
one: after a few tries the line is lost and the command warns. Rotation keeps
one predecessor. It is due at the first append past the size threshold that
finds no other append in progress, so the threshold isn't a hard cap. Readers
take no flock, because a slow reader must not decide how much the commands
keep.

`src/lock/live.rs` keeps a model of the holder and the waiters by ID. It
drains the journal every poll, and once a second also looks at the owner
record and the queue records, which prove who is alive by their flocks. It
drains the journal again after the look and doesn't let the look judge an ID
or a holder those lines touched. It probes the global lock only at startup
and when the holder's record has died, since a shared probe of a free lock
can make an acquirer miss a try.

### Recorded scope

Scope is recorded, not inferred. The lock record, the control-socket status
and the queue record have `configured` beside `project`, since every string,
the empty one included, is a valid project key. Inferring it would let an
unconfigured command record the brokkr project's own key. A serve's registry
intent has the same flag. A record without it, from an older brokkr, reads as
configured.

## Platform tunables index

The index names each policy's owner, default and override. The
`brokkr env --policies` command generates the table from the Rust
declarations and the JSON policy files the browser and prepare scripts read.
Refresh the table when adding or changing a declaration. The index test
compares the generated table with this page.

`brokkr env --policies --effective` appends host and project values to the
generated table. Without a project it appends only the host values and
reports `project cfg: none found`. It uses the same resolvers as worktree retention, test
concurrency and litehtml rendering. The nextest run log records the thread
count passed to the engine after profile resolution. Bench iteration counts
come from the composed benches before any invocation-specific override. The results
server reports the live runtime's worker count at serve startup and the
resolved deployment deadline on successful deploy.

`phase_ceiling` assigns the phase tiers in `src/test_runner/ceilings.rs`.
The focused-test run log records the applied `--timeout` value when supplied.
Listing polls take a monotonic clock and sleeper. The build verifier polls
through an injected timed receive. The check watchdog takes an explicit
timestamp for phase countdowns and uses `WatchdogTiming` for deadline polls
and threaded report, unwind and cleanup waits. The kill loop takes its
clock, wait and process effects through `FireEffects`. Production retains
the timer's unpark on disarm and the channel's wake on a worker result.

Scoped textlint rules flag literal durations, capture and journal byte
caps, and script budgets at call sites covered by the index.

<!-- BEGIN GENERATED POLICY INDEX -->
| Policy | Default | Override | Owner |
| --- | --- | --- | --- |
| Per-test watchdog cap | 20s | `brokkr test --timeout SECS` | `src/test_runner/ceilings.rs` |
| Maximum focused test timeout override | 280s | Fixed | `src/test_runner/ceilings.rs` |
| Direct harness listing wall ceiling, including startup | 20s | Fixed | `src/test_runner/ceilings.rs` |
| Cargo test preparation output idle ceiling | 300s | Fixed | `src/test_runner/ceilings.rs` |
| Libtest idle ceiling with no stricter active clock | 300s | Fixed | `src/test_runner/ceilings.rs` |
| Source phase ceiling | 120s | Fixed | `src/test_runner/ceilings.rs` |
| Build phase ceiling | 300s | Fixed | `src/test_runner/ceilings.rs` |
| Test phase ceiling | 900s | Fixed | `src/test_runner/ceilings.rs` |
| Whole-check ceiling from lock acquisition | 1500s | Fixed | `src/test_runner/ceilings.rs` |
| Shared harness wall backstop | 1800s | Fixed | `src/test_runner/ceilings.rs` |
| Test runner watchdog and harness shim poll interval | 250 ms | Fixed | `src/test_runner/ceilings.rs` |
| Check watchdog unwind grace after firing a ceiling | 20s | Fixed | `src/test_runner/ceilings.rs` |
| Check watchdog deadline poll interval | 1s | Fixed | `src/check_cmd/watchdog.rs` |
| Check watchdog descendant sweep interval during unwind | 100 ms | Fixed | `src/check_cmd/watchdog.rs` |
| Check watchdog console wait for the process report | 2s | Fixed | `src/check_cmd/watchdog.rs` |
| Check watchdog backstop budget for tree restoration and history | 5s | Fixed | `src/check_cmd/watchdog.rs` |
| Direct harness listing exit poll interval | 10 ms | Fixed | `src/test_runner/run.rs` |
| Test stream presentation queue per stream | 4096 | Fixed | `src/test_runner/run.rs` |
| Serial build verifier result poll interval | 10 ms | Fixed | `src/check_cmd/serial_lane.rs` |
| Cargo environment wall ceiling per evaluation | 30s | Fixed | `src/cargo_env.rs` |
| Maximum stdout per Cargo environment evaluation | 4096 bytes | Fixed | `src/cargo_env.rs` |
| Maximum stderr retained per Cargo environment evaluation | 16384 bytes | Fixed | `src/cargo_env.rs` |
| Artifact hash worker cap | 8 | Fixed | `src/test_runner/plan.rs` |
| Test gate pending budget | 30s | Fixed | `src/test_runner/plan.rs` |
| Test gate pending poll | 50 ms | Fixed | `src/test_runner/plan.rs` |
| Per-name test timing retention | 2592000s | Fixed | `src/check_cmd/binary_timings.rs` |
| Test timing file size cap | 16777216 bytes | Fixed | `src/check_cmd/binary_timings.rs` |
| Test timing file read limit | 67108864 bytes | Fixed | `src/check_cmd/binary_timings.rs` |
| Signal crash stderr tail | 40 lines | Fixed | `src/check_cmd/parallel.rs` |
| Diagnostic argument preview count | 8 | Fixed | `src/check_cmd/check_plan.rs` |
| Diagnostic argument preview width | 80 chars | Fixed | `src/check_cmd/check_plan.rs` |
| Partial check result preview count | 6 | Fixed | `src/check_cmd/verdict.rs` |
| Console status width | 100 | Fixed | `src/output/console.rs` |
| Console status columns when the terminal reports none | 80 | Fixed | `src/output/console.rs` |
| Check plan byte cap | 67108864 bytes | Fixed | `src/check_cmd/accounting/journal.rs` |
| Check journal byte cap | 134217728 bytes | Fixed | `src/check_cmd/accounting/journal.rs` |
| Check journal line cap | 1048576 bytes | Fixed | `src/check_cmd/accounting/journal.rs` |
| Check accounting retention byte cap | 536870912 bytes | Fixed | `src/check_cmd/accounting/journal.rs` |
| Check accounting retained run cap | 10 | Fixed | `src/check_cmd/accounting/journal.rs` |
| Test stream drain grace | 2s | Fixed | `src/test_runner/procgroup.rs` |
| Plain child capture cap per stream | 16777216 bytes | Fixed | `src/output/child.rs` |
| Cargo child capture cap per stream | 134217728 bytes | Fixed | `src/output/child.rs` |
| Child deadline poll | 50 ms | Fixed | `src/output/child.rs` |
| Child capture drain settle budget | 2s | Fixed | `src/output/child.rs` |
| Child forwarded SIGTERM budget | 1500 ms | Fixed | `src/output/child.rs` |
| Untimed captured child wall deadline | Unbounded | Fixed | `src/output/child.rs` |
| Plain command output exit poll | 1 ms | Fixed | `src/output/child.rs` |
| Command probe stream drain grace | 250 ms | Fixed | `src/output/child.rs` |
| Harness shim hello deadline | 5s | Fixed | `src/test_runner/harness_shim.rs` |
| Harness shim pending admissions cap | 8 | Fixed | `src/test_runner/harness_shim.rs` |
| Harness shim ancestry traversal cap | 64 | Fixed | `src/test_runner/harness_shim.rs` |
| Harness shim admission poll | 10 ms | Fixed | `src/test_runner/harness_shim.rs` |
| Harness shim settle budget | 250 ms | Fixed | `src/test_runner/harness_shim.rs` |
| Harness shim settle poll | 5 ms | Fixed | `src/test_runner/harness_shim.rs` |
| Harness shim handshake path cap | 65536 bytes | Fixed | `src/test_runner/harness_shim.rs` |
| Hung test evidence task cap | 4096 | Fixed | `src/test_runner/evidence.rs` |
| Hung test evidence per-file read cap | 65536 bytes | Fixed | `src/test_runner/evidence.rs` |
| Concurrent hung test evidence collectors | 8 | Fixed | `src/test_runner/evidence.rs` |
| Hung test evidence presample lead | 5s | Fixed | `src/test_runner/evidence.rs` |
| Live hung test evidence deadline | 250 ms | Fixed | `src/test_runner/evidence.rs` |
| Post-stop hung test evidence deadline | 500 ms | Fixed | `src/test_runner/evidence.rs` |
| Whole-suite filter floor | 5 | Fixed | `src/test_cmd/plan.rs` |
| Minimum config filter length | 4 bytes | Fixed | `src/config_parts/check.rs` |
| Serial script ceiling margin | 10s | Fixed | `src/check_cmd/conventions.rs` |
| Serial script deadline floor | 1s | Fixed | `src/check_cmd/conventions.rs` |
| Check early pass ceiling | 10s | Fixed | `src/check_cmd/preflight.rs` |
| Script check capture cap per stream | 1048576 bytes | Fixed | `src/script_check.rs` |
| Script check diagnostic line cap | 5 lines | Fixed | `src/script_check.rs` |
| Script check diagnostic width | 240 chars | Fixed | `src/script_check.rs` |
| Textlint diagnostic excerpt cap | 200 chars | Fixed | `src/textlint.rs` |
| Textlint binary prefix probe | 8000 bytes | Fixed | `src/textlint.rs` |
| Textlint per-file source limit | 4194304 bytes | Fixed | `src/textlint.rs` |
| Textlint aggregate selected source limit | 134217728 bytes | Fixed | `src/textlint.rs` |
| Textlint multiline repeat search time limit per file and rule | 1s | Fixed | `src/textlint.rs` |
| Textlint retained finding limit | 20000 | Fixed | `src/textlint.rs` |
| Minimum Cargo minor version for cross-target doctests | 89 | Fixed | `src/target_platform.rs` |
| Lock acquisition poll | 100 ms | Fixed | `src/lock/hold_protocol.rs` |
| Compile lease drain budget | 120s | Fixed | `src/lock/hold_protocol.rs` |
| Compile lease drain reap delay | 3s | Fixed | `src/lock/hold_protocol.rs` |
| Compile lease drain poll | 100 ms | Fixed | `src/lock/hold_protocol.rs` |
| Lock queue heartbeat grace | 1s | Fixed | `src/lock/queue.rs` |
| Lock queue join attempts | 3 | Fixed | `src/lock/queue.rs` |
| Lock waiter record byte cap | 33554432 bytes | Fixed | `src/lock/queue.rs` |
| Waiter cancellation confirmation poll | 50 ms | Fixed | `src/lock/queue.rs` |
| Lock event journal rotation threshold | 1048576 bytes | Fixed | `src/lock/journal.rs` |
| Lock event journal append attempts | 5 | Fixed | `src/lock/journal.rs` |
| Lock event journal append retry interval | 1 ms | Fixed | `src/lock/journal.rs` |
| Lock event stream journal poll | 250 ms | Fixed | `src/lock/live.rs` |
| Lock event stream liveness check interval | 1s | Fixed | `src/lock/live.rs` |
| Lock event stream unreadable holder retries | 3 | Fixed | `src/lock/live.rs` |
| Lock event stream unreadable holder retry interval | 100 ms | Fixed | `src/lock/live.rs` |
| Pending lock artifact grace | 60s | Fixed | `src/pending_lock.rs` |
| Lock summary line width | 100 chars | Fixed | `src/lock_cmd.rs` |
| Waiter cancellation confirmation budget | 2s | Fixed | `src/lock_cmd.rs` |
| Unreadable lock record retries | 3 | Fixed | `src/lock_cmd.rs` |
| Unreadable lock record retry interval | 100 ms | Fixed | `src/lock_cmd.rs` |
| Hard kill caller ancestry attempts | 3 | Fixed | `src/lock_cmd.rs` |
| Lock release confirmation budget | 3s | Fixed | `src/lock_cmd.rs` |
| Lock child stop confirmation budget | 1s | Fixed | `src/lock_cmd.rs` |
| Lock status second-request wait margin | 250 ms | Fixed | `src/lock_cmd.rs` |
| Lock release confirmation poll | 100 ms | Fixed | `src/lock_cmd.rs` |
| Lock child stop confirmation poll | 5 ms | Fixed | `src/lock_cmd.rs` |
| Lock status process sampling interval | 250 ms | Fixed | `src/lock/collector.rs` |
| Minimum interval between lock sample starts | 750 ms | Fixed | `src/lock/collector.rs` |
| Lock process environment read cap | 1048576 bytes | Fixed | `src/lock/collector.rs` |
| Lock process command line read cap | 4096 bytes | Fixed | `src/lock/collector.rs` |
| Lock process command display cap | 300 chars | Fixed | `src/lock/collector.rs` |
| Lock control socket request cap | 256 bytes | Fixed | `src/lock/service.rs` |
| Lock control socket pending client cap | 16 | Fixed | `src/lock/service.rs` |
| Lock server socket I/O deadline | 1s | Fixed | `src/lock/service.rs` |
| Lock service poll | 50 ms | Fixed | `src/lock/service.rs` |
| Lock client socket I/O deadline | 2s | Fixed | `src/lock/service.rs` |
| Lock reply allowance | 65536 bytes | Fixed | `src/lock/service.rs` |
| Lock executable text allowance | 25165824 bytes | Fixed | `src/lock/service.rs` |
| Holder lock record size cap | 33554432 bytes | Fixed | `src/lock/record.rs` |
| Rustc guard probe deadline | 3s | Fixed | `src/guard.rs` |
| Lock status extension cap | 24576 bytes | Fixed | `src/lock/report.rs` |
| Lock status process row budget | 16384 bytes | Fixed | `src/lock/report.rs` |
| Lock status activity row budget | 6144 bytes | Fixed | `src/lock/report.rs` |
| Lock status activity row cap | 64 | Fixed | `src/lock/report.rs` |
| Lock status extension reserved space | 2048 bytes | Fixed | `src/lock/report.rs` |
| Lock status activity depth cap | 12 | Fixed | `src/lock/report.rs` |
| Maximum age of a cached lock status sample | 2000 ms | Fixed | `src/lock/report.rs` |
| Lock status launch column width on a terminal | 32 chars | Fixed | `src/lock/report.rs` |
| Tracked lock activity cap | 512 | Fixed | `src/lock/observe.rs` |
| Tracked lock launch cap | 4096 | Fixed | `src/lock/observe.rs` |
| Lock activity label cap | 200 chars | Fixed | `src/lock/observe.rs` |
| Cgroup member PID cap | 65536 | Fixed | `src/lock/cgroup.rs` |
| Cgroup member traversal depth cap | 8 | Fixed | `src/lock/cgroup.rs` |
| Cgroup directory traversal cap | 4096 | Fixed | `src/lock/cgroup.rs` |
| Cgroup leftover traversal depth cap | 5 | Fixed | `src/lock/cgroup.rs` |
| Stray process ancestry cap | 256 | Fixed | `src/stray.rs` |
| Stray process descendant depth cap | 64 | Fixed | `src/stray.rs` |
| Stray process command line read cap | 65536 bytes | Fixed | `src/stray.rs` |
| Stray process fdinfo read cap | 8192 bytes | Fixed | `src/stray.rs` |
| Process descendant row cap | 65536 | Fixed | `src/process/table.rs` |
| Marker reap pass cap | 3 | Fixed | `src/process/reap.rs` |
| Marker reap settle budget | 1s | Fixed | `src/process/reap.rs` |
| Reap diagnostics sample cap | 8 | Fixed | `src/process/reap.rs` |
| Process reap settle poll | 5 ms | Fixed | `src/process/reap.rs` |
| Reservation record cap | 67108864 bytes | Fixed | `src/reservations/store.rs` |
| Reservation lock wait | 120s | Fixed | `src/reservations/store.rs` |
| Borrow release confirmation window | 2s | Fixed | `src/reservations/store.rs` |
| Reservation lock poll | 20 ms | Fixed | `src/reservations/store.rs` |
| Borrow release confirmation poll | 10 ms | Fixed | `src/reservations/store.rs` |
| Trim helper probe deadline | 3s | Fixed | `src/fstrim.rs` |
| Child Linux OOM score adjustment | 1000 | Fixed | `src/oom.rs` |
| Bench result preview cap | 1048576 bytes | Fixed | `src/bench/runner/mod.rs` |
| Bench round cell iteration count | 1 | `bench --iterations` | `src/bench/runner/rounds/mod.rs` |
| Bench round plan round cap | 10000 | Fixed | `crates/bench-store/src/schedule.rs` |
| Bench round plan slot cap | 100000 | Fixed | `crates/bench-store/src/schedule.rs` |
| Lua virtual machine string cap | 16777216 bytes | Fixed | `src/bench/lua.rs` |
| Lua stop poll | 10 ms | Fixed | `src/bench/lua.rs` |
| Bench host trace reading cap | 100000 | Fixed | `src/bench/host_trace.rs` |
| Bench child report stop grace | 30s | Fixed | `src/bench/runner/host.rs` |
| Bench per-child stderr tail cap | 65536 bytes | Fixed | `crates/bench-store/src/document.rs` |
| Bench run-wide stderr tail cap | 16777216 bytes | Fixed | `crates/bench-store/src/document.rs` |
| Run-wide sidecar call census cap | 4096 | Fixed | `crates/bench-store/src/document.rs` |
| Run-wide sidecar sample cap | 100000 | Fixed | `crates/bench-store/src/document.rs` |
| Run-wide sidecar marker cap | 10000 | Fixed | `crates/bench-store/src/document.rs` |
| Run-wide sidecar counter cap | 20000 | Fixed | `crates/bench-store/src/document.rs` |
| Bench per-child report cap | 16777216 bytes | Fixed | `crates/bench-store/src/document.rs` |
| Bench run-wide report cap | 134217728 bytes | Fixed | `crates/bench-store/src/document.rs` |
| Encoded bench JSON byte cap | 16777216 bytes | Fixed | `src/bench/json.rs` |
| Lua exact integer magnitude cap | 9007199254740992 | Fixed | `src/bench/json.rs` |
| Stored bench record depth cap | 64 | Fixed | `crates/bench-store/src/lib.rs` |
| Page residency scan window | 1073741824 bytes | Fixed | `src/bench/cache.rs` |
| Page cache warm-read window | 8388608 bytes | Fixed | `src/bench/cache.rs` |
| SQLite busy wait | 5s | Fixed | `crates/sqlite/src/lib.rs` |
| Bench results cell width | 40 chars | Fixed | `src/bench/results/table.rs` |
| Bench resolved config change preview count | 6 | Fixed | `src/bench/results/config_diff.rs` |
| Bench stderr display excerpt | 2000 chars | Fixed | `src/bench/evidence.rs` |
| Results server whole-connection deadline | 300s | Fixed | `crates/bench-store/src/wire.rs` |
| Results server wire request cap | 268435456 bytes | Fixed | `crates/bench-store/src/wire/server.rs` |
| Results client connect deadline | 10s | Fixed | `src/bench/remote.rs` |
| Results identity client connect deadline | 3s | Fixed | `src/bench/remote.rs` |
| Results identity client attempt deadline | 10s | Fixed | `src/bench/remote.rs` |
| Sidecar clock difference tolerance | 1s | Fixed | `src/sidecar.rs` |
| Sidecar requested FIFO pipe size | 1048576 bytes | Fixed | `src/sidecar.rs` |
| Sidecar tick drain cap | 4194304 bytes | Fixed | `src/sidecar.rs` |
| Sidecar final drain cap | 16777216 bytes | Fixed | `src/sidecar.rs` |
| Sidecar suspend notice threshold | 1s | Fixed | `src/sidecar.rs` |
| Sidecar and bench host sampling interval | 100 ms | Fixed | `src/sidecar.rs` |
| Sidecar marker line byte cap | 1024 bytes | Fixed | `src/sidecar.rs` |
| Build minimum free space | 5% | Fixed | `src/disk_gate.rs` |
| State storage pressure warning threshold | 10% | Fixed | `src/disk_gate.rs` |
| Cargo destination probe deadline | 5s | Fixed | `src/disk_gate.rs` |
| Free space kept by evicting builds | 10% | `build_free_percent` | `src/build_store.rs` |
| Build snapshot retention | 86400s | Fixed | `src/snapshots.rs` |
| Retained worktrees | 6 | `worktree_keep` | `src/worktree_record.rs` |
| Git LFS pointer size cutoff | 1024 bytes | Fixed | `src/worktree_lfs.rs` |
| Git LFS warning path count | 3 | Fixed | `src/worktree_lfs.rs` |
| Git LFS checkout preview width | 160 chars | Fixed | `src/worktree_lfs.rs` |
| Dependency census deadline | 120s | Fixed | `src/deps/ccu.rs` |
| Stale dependency age | 240 days | Fixed | `src/deps/ccu.rs` |
| Abandoned dependency age | 730 days | Fixed | `src/deps/ccu.rs` |
| Serve TERM grace | 5s | `serve --grace` | `src/serve.rs` |
| Serve readiness timeout | 60s | `serve --ready-timeout` | `src/serve.rs` |
| Serve start budget | 15s | Fixed | `src/serve.rs` |
| Serve state publication wait | 5s | Fixed | `src/serve.rs` |
| Serve stop wait margin | 10s | Fixed | `src/serve.rs` |
| Serve kill confirmation wait | 3s | Fixed | `src/serve.rs` |
| Serve cleanup wait | 5s | Fixed | `src/serve.rs` |
| Serve lifecycle poll | 50 ms | Fixed | `src/serve.rs` |
| Serve name length cap | 64 bytes | Fixed | `src/serve.rs` |
| Displayed serve stop ID prefix length | 8 bytes | Fixed | `src/serve/registry.rs` |
| Serve log tail cap | 65536 bytes | Fixed | `src/serve/log.rs` |
| Serve log segment size | 8388608 bytes | Fixed | `src/serve/log.rs` |
| Stack once-step cancel grace | 5s | Fixed | `src/stack/once.rs` |
| Stack down cancel poll | 100 ms | Fixed | `src/stack/ops.rs` |
| Litehtml capture child deadline | 1800s | Fixed | `src/litehtml/cmd.rs` |
| Litehtml prepare child deadline | 3600s | Fixed | `src/litehtml/cmd.rs` |
| Litehtml package install deadline | 600s | Fixed | `src/litehtml/runtime.rs` |
| Litehtml browser install deadline | 600s | Fixed | `src/litehtml/runtime.rs` |
| Litehtml runtime probe deadline | 15s | Fixed | `src/litehtml/runtime.rs` |
| Litehtml placeholder fallback aspect ratio | 2:1 | `litehtml.fallback_aspect_ratio` | `src/config_parts/project_config/litehtml.rs` |
| Litehtml outline depth | 4 | `outline --depth` | `src/cli/schema.rs` |
| Results listing count | 20 | `results -n` | `src/cli/schema.rs` |
| History listing count | 25 | `history -n` | `src/cli/schema.rs` |
| Line count threshold | 800 lines | `wc THRESHOLD` | `src/wc.rs` |
| Man page section index threshold | 8 | Fixed | `src/man.rs` |
| Tree policy takeover poll | 20 ms | Fixed | `src/tree_policy.rs` |
| Watchdog tree restoration takeover budget | 2s | Fixed | `src/tree_policy.rs` |
| Test slot admission poll | 100 ms | Fixed | `src/test_runner/budget.rs` |
| Child reap grace after SIGKILL | 2s | Fixed | `src/process/child_wait.rs` |
| Child reap poll without a pidfd | 50 ms | Fixed | `src/process/child_wait.rs` |
| Cancellable pipe read poll | 100 ms | Fixed | `src/process/pipe_capture.rs` |
| Child stream drain settle tick | 10 ms | Fixed | `src/process/pipe_capture.rs` |
| Child stream cancellation grace | 250 ms | Fixed | `src/process/pipe_capture.rs` |
| Local bench publication admission window | 3600s | Fixed | `src/bench/publication.rs` |
| Remote bench publication deadline | 120s | Fixed | `src/bench/publication.rs` |
| Remote bench read deadline | 20s | Fixed | `src/bench/publication.rs` |
| Remote bench publication initial retry delay | 250 ms | Fixed | `src/bench/publication.rs` |
| Remote bench read initial retry delay | 250 ms | Fixed | `src/bench/publication.rs` |
| Remote bench publication maximum retry delay | 8s | Fixed | `src/bench/publication.rs` |
| Remote bench read maximum retry delay | 4s | Fixed | `src/bench/publication.rs` |
| Bench publication stop poll | 50 ms | Fixed | `src/bench/publication.rs` |
| Local bench publication attempt cap | 4 | Fixed | `src/bench/publication.rs` |
| Remote bench publication attempt cap | 8 | Fixed | `src/bench/publication.rs` |
| Remote bench read retry attempt cap | 6 | Fixed | `src/bench/publication.rs` |
| Script bench iteration count | 3 | `bench.NAME.iterations or bench --iterations` | `src/config_parts/bench.rs` |
| Nextest test retries | 0 | Fixed | `src/check_cmd/nextest_lane.rs` |
| Nextest slow periods before termination | 1 | Fixed | `src/check_cmd/nextest_lane.rs` |
| Nextest test ceiling termination grace | 0s | Fixed | `src/check_cmd/nextest_lane.rs` |
| Nextest failures before a fail-fast lane stops | 1 | Fixed | `src/check_cmd/nextest_lane.rs` |
| Failed test output kept for the closing report | 33554432 bytes | Fixed | `src/check_cmd/report.rs` |
| Rustc guard authorization prefix cap | 8388608 bytes | Fixed | `crates/lock/src/auth.rs` |
| Results server connection cap | 256 | Fixed | `src/bin/results_server/main.rs` |
| Results server admitted request cap | 64 | Fixed | `src/bin/results_server/main.rs` |
| Results server in-flight request byte budget | 1073741824 bytes | Fixed | `src/bin/results_server/main.rs` |
| Results server worker queue cap | 64 | Fixed | `src/bin/results_server/main.rs` |
| Results server request head deadline | 10s | Fixed | `src/bin/results_server/main.rs` |
| Results server request head buffer | 65536 bytes | Fixed | `src/bin/results_server/main.rs` |
| Results server reservation unit | 1024 bytes | Fixed | `src/bin/results_server/main.rs` |
| Results server accept retry delay | 100 ms | Fixed | `src/bin/results_server/main.rs` |
| Results server request body deadline | 120s | Fixed | `src/bin/results_server/main.rs` |
| Results server worker reply wait | 60s | Fixed | `src/bin/results_server/main.rs` |
| Results server egress allowance | 110s | Fixed | `src/bin/results_server/main.rs` |
| Results server deployment deadline | 300s | `timeout_secs` | `src/bin/results_server/deploy.rs` |
| Results server deploy declaration read deadline | 5s | Fixed | `src/bin/results_server/deploy.rs` |
| Results server deploy declaration size cap | 65536 bytes | Fixed | `src/bin/results_server/deploy.rs` |
| Results server deploy identity probe budget | 10s | Fixed | `src/bin/results_server/deploy.rs` |
| Results server deploy identity answer cap | 65536 bytes | Fixed | `src/bin/results_server/deploy.rs` |
| Results server deploy initial probe backoff | 100 ms | Fixed | `src/bin/results_server/deploy.rs` |
| Results server deploy maximum probe backoff | 2s | Fixed | `src/bin/results_server/deploy.rs` |
| Results server deploy restart poll | 50 ms | Fixed | `src/bin/results_server/deploy.rs` |
| Results server deploy stop grace | 1s | Fixed | `src/bin/results_server/deploy.rs` |
| Browser navigation deadline | 30000 ms | Fixed | `src/litehtml/capture.js` |
| Browser target wait deadline | 30000 ms | Fixed | `src/litehtml/capture.js` |
| Browser capture viewport height | 600 px | Fixed | `src/litehtml/capture.js` |
| Image fallback height | 100 px | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Image fallback width | 200 px | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Image socket inactivity timeout | 10000 ms | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Image redirect cap | 5 | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Image transfer deadline | 120000 ms | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Image request user agent | Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36 | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Image response byte cap | 20971520 bytes | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Image cache byte cap | 134217728 bytes | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Image cache entry cap | 512 | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Outline descendant text preview width | 50 chars | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Outline style and text preview width | 60 chars | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Outline tracking placeholder cutoff per edge | 1 px | Fixed | `scripts/litehtml-prepare/prepare.js` |
| SVG fallback height | 100 px | Fixed | `scripts/litehtml-prepare/prepare.js` |
| SVG fallback width | 100 px | Fixed | `scripts/litehtml-prepare/prepare.js` |
| Tracking image cutoff per edge | 3 px | Fixed | `scripts/litehtml-prepare/prepare.js` |
<!-- END GENERATED POLICY INDEX -->

Litehtml requires a project viewport width and accepts a per-fixture
override. The lock service reads `/proc/self/status` without an explicit
byte cap. Shutdown keeps one record per registered process group. The trim
command waits for the helper without a trim deadline.

## Clippy and rustdoc phases

This section covers how the diagnostic phases report a failure their
diagnostics don't explain, and how the rustdoc phase lints without rendering.

### Unexplained failures

A failed clippy or rustdoc run whose failure the diagnostic list doesn't
explain gets its captured streams after the list (`failed_run_streams`). The
streams are narrowed by kind but never capped by line count. Two cases
qualify:

- The run left no `error`-level diagnostic at all: a build script that
  panicked, or an error an allow filtered.
- Its stderr holds an error the list doesn't have. Under `--keep-going`, one
  run can report a rustc error in one crate and a build script's panic in
  another. Hiding the panic until the rustc error is fixed is the
  one-failure-per-run loop `--keep-going` exists to break.

cargo's own summaries of a failure reported elsewhere
(`could not compile ...`, `build failed`) don't qualify.

stdout loses cargo's JSON records, since a workspace emits one
`compiler-artifact` record per unit, the bulk of the stream. The exception is
an error-level `compiler-message` the allow lists removed from the list. It
keeps its formatted diagnostic, since it's still a reason cargo failed. A
cargo line the JSON decoder rejects is already in the list as its line number
and parser error, including when a macro backtrace exceeds serde_json's
nesting limit. The line itself is never echoed: it can carry environment
values or unbounded text.

stderr, when it holds an `error` block, prints every error block the list
doesn't already have, plus a trailer counting the warnings withheld
(`script_check`'s `rustc` rule). The rules for blocks are:

- **A failed build script's `--- stdout`** inside an error block loses its
  `cargo:` directives (one `cargo:rerun-if-env-changed=` per variable a
  `-sys` crate probes). A `(N build-script directives not shown)` line counts
  them. `cargo:warning=` and `cargo::error=` lines and the script's
  `--- stderr` stay whole.
- **Any other block** is withheld only when it is self-contained: every line
  after the header is indented, blank, or a `help:`, `note:` or `=`
  continuation. That test comes first for cargo's bookkeeping lines too.
- **A block that swallowed unindented text** (relayed tool output with no
  header of its own) prints whole, since that text may be the cause.
- **A manifest lint ends at its own lines.** stderr is read through
  `cargo_json::stderr_blocks`, which cuts each manifest lint after the lines
  cargo's ASCII renderer puts under a diagnostic: blank lines, `-->` and
  `:::` origins, gutter rows, numbered source and suggestion rows
  (`9 |`, `9 -`, `9 +`, `10 ~`), `...` folds, `=` notes and column-zero
  `help:` and `note:`. What follows becomes its own block, so a listed lint
  is dropped without it. The lint's arrow and `cargo::` identity are read from
  the lint's own lines only. A cut block prints unless every line is blank or
  a cargo status line (a known verb right-aligned in the 12-column field), and
  one that prints also makes the failure unexplained, so the streams replay.
  The serial and support pre-build reports take the lint out the same way and
  keep everything after it verbatim.
- **The trailer** counts neither listed lints nor cargo's bookkeeping: the
  `generated N warnings` tallies, whatever their suffix, and
  `build failed, waiting for other jobs`.

With no `error` block, stderr prints verbatim apart from the listed manifest
lints. Containment is a heuristic: foreign text that happens to be indented
is still withheld with the block it follows, and a foreign line shaped like a
lint's own (`note: probe failed`, `  | output`) is dropped with the lint.

### Lint-only mode

The rustdoc phase reads rustdoc's diagnostics and never the site it renders,
and rendering (pages, search index, static files) is most of a `cargo doc`'s
time. The first probe in the process (`src/rustdoc_check.rs`) uses the
sweep's explicit `RUSTDOC`, the process's `RUSTDOC`, or `rustdoc` on `PATH`,
in that order. It runs under the phase deadline. If the tool's
`-Z unstable-options --help` lists `--check`, which a nightly does, brokkr
adds `-Zunstable-options --check`, which runs the same analysis and lints and
writes nothing. A toolchain without it renders as before. Probing the tool
selected by `CARGO_BUILD_RUSTDOC` or `build.rustdoc` could activate flag
placement on a sweep that renders today, and placement can refuse a
string-valued `build.rustdocflags`. The lints reported are the same: a probe
with one each of the default-on `rustdoc::` lints got identical warnings
from both modes.

The flags go in cargo's rustdocflags, which cargo resolves by the same
one-source rule as rustflags. brokkr places them with the same decision
(`rustflags::place` with `FlagKind::Rustdoc`; see "Rustflags layer" for the
layer rule):

- A set `CARGO_ENCODED_RUSTDOCFLAGS` or `RUSTDOCFLAGS`, the sweep's `env`
  included, is appended to, never replaced.
- Otherwise they go in as `--config` at `target."cfg(all())".rustdocflags` or
  `build.rustdocflags`, whichever is live, merged after the project's own
  entries.

Cargo 1.96 and later read cfg-table `rustdocflags`. Earlier versions ignore
the `target."cfg(all())".rustdocflags` injection.

Where the layer is a guess and a target table does outrank it, the injection
is inert: the phase renders, slower but correct. `--commands` shows the
placement either way.

The same placement takes the sweep's cfg rustflags (see "Per-sweep
rustflags"), ahead of `--check`. For those, an inert injection isn't "slower
but correct": rustdoc then resolves `cfg` unlike the build, so a guessed layer
warns once per sweep.

### Doc unit freshness

Cargo judges a doc unit up to date by its output,
`target/doc/CRATE/index.html`, which `--check` never writes. On its own,
every run would therefore re-document every member, changed or not.

After a successful Cargo invocation that requested lint-only mode, brokkr
handles non-fresh doc artifacts:

- **Empty `filenames` list**: brokkr infers the `index.html` path and creates
  a placeholder if absent.
- **Reported index inside the target dir**: brokkr refreshes only a regular,
  single-link file containing its exact placeholder.

The scheduler resolves the output directory under each sweep's Cargo
environment even for serial builds. It groups by the canonical path and
passes the original path to the stamp writer. If discovery fails, brokkr
warns and skips stamping that job.

A stamp uses the time before Cargo started, so an unchanged member stays fresh
and a source edited during the run stays newer. Cargo replays cached
diagnostics for fresh units, so a warning keeps failing the phase on an
unchanged rerun.

Artifact records omit the effective rustdoc mode and any output that is
absent. Host
units and ambient `build.target` can put the page elsewhere. An inferred path
can leave a stray placeholder or adjust the mtime of another page with the
same name. The phase shares the sweep's target to reuse compilation under its
deadline.

### Sweep tags

Sweep tags follow coverage, for clippy and rustdoc alike. brokkr tags a
diagnostic with the sweeps that reported it only when some run that selected
its package didn't. A run selects a package by `-p`, or by the default
members for a bare selection, matched through the message's `package_id`. A
shape-specific diagnostic, such as a link that breaks only with a feature off,
keeps its `[run-prep-adapter-free]`; one that every covering sweep reports is
untagged. A dependency member a run compiled without selecting doesn't count
as covered.

Rustdoc output goes through clippy's parser and formatter: one line per
diagnostic in the `error[LINT] FILE:LINE:COL MESSAGE` form, merged across
sweeps, sorted by lint with changed files first, and nothing capped.

### Rustdoc failure rule

**Any diagnostic fails the rustdoc phase, warnings included**, the rule
clippy's gate applies, for the same reason. Rustdoc's lints are
warn-by-default, so a gate that failed only on `error` would pass every broken
link unless the project also set `-D warnings`. brokkr injects no
`-D warnings`. rustdoc takes lint flags only through rustdocflags, where each
change re-fingerprints the doc units, and brokkr's own gate already fails on
warnings.

For the same reason, suppression happens at ingestion, not on argv:

- **`[lints] allow`** drops a diagnostic whose lint code equals an entry
  exactly (`rustdoc::private_intra_doc_links`). A group name matches nothing
  here, since a diagnostic has its member lint's code.
  `test_phase_allow_flags` leaves `rustdoc::` entries out of test rustflags.
- **`[lints] allow_exact`** drops `lint@path` sites, as for clippy. The
  stale-entry notice splits by lint namespace. This phase judges the
  `rustdoc::` entries (`rustdoc: allow_exact ... suppressed nothing`) and
  clippy judges the rest. A clippy-only site that rustdoc never reports isn't
  stale, and neither is a `rustdoc::` site that clippy never reports.

The rustdoc phase is skippable as `rustdoc` in a partial profile's
`skip_phases`, is skipped on a markdown-only tree, and has the same 5 min
ceiling as clippy.

## The test phase

This section covers how the test phase compiles and runs: lint injection, the
failure list and how a failed run is reported, rustflags and direct
execution, the parallel lane, the plan `prepare` writes, and the execution
accounting that audits it.

### Lint suppression

The test phase reads `[lints] allow` and `[lints] allow_exact` too, not only
clippy. It has to. A lint that a project's `-Dwarnings` turns into a compile
error fails the *build*. A suppression that cleared clippy but not the test
build would leave `brokkr check` green on one phase and red on the other for
the identical diagnostic, with no config key that reached the second.

Three things differ from the clippy phase, all forced by the fact that this
phase compiles rather than reads diagnostics:

- **`allow_exact` loses its file scope here.** The build fails during
  compilation, before any diagnostic reaches brokkr to be filtered, and `-A`
  has no path-scoped form. Each entry therefore contributes its lint name
  build-wide, and the run says so on its notice line.
- **Only rustc's own lints reach the build.** A `cargo::` entry isn't passed
  as a rustc flag, since rustc knows no `cargo` lint tool; cargo's manifest
  lints still arrive on stderr and the shared owner path reports them as
  warnings. A `clippy::` or `rustdoc::` entry isn't passed either. See
  "Rustflags layer" for why an inert flag costs rebuilds.
- **The flags go through cargo's rustflags,** since `cargo test` has no
  `-- RUSTC_FLAGS` passthrough. "Rustflags layer" states the full rule;
  [`[lints]`](../docs/brokkr.toml.md#lints-section) states why an injection
  can be deliberately inert.

The rustflags lookup covers matching target entries (including
`CARGO_TARGET_TRIPLE_RUSTFLAGS`), `build.rustflags` (including
`CARGO_BUILD_RUSTFLAGS`), and recursively included cargo config files. brokkr
composes directly into the encoded or plain rustflags environment source, or
uses `--config` at the active target or build layer. The notice line names
inherited rustflags environment sources. If a live environment value isn't
UTF-8, brokkr refuses to compose it, because the launch API can't preserve it.
If cargo config can't be fully read, the sink stays at the potentially inert
build layer, and cargo reports its own config error before compiling.

The flags reach **every call site in the run that compiles**, not only the
`cargo test` invocation:

- the sweep pre-build, which would otherwise fail on the unsuppressed lint
  before `cargo test` is ever reached
- every lane's prebuild
- the `prepare` phase's `cargo test --no-run` builds, each lane's and each
  shape's universe
- `brokkr test`'s own `build_packages` pre-build

Both pre-builds also take the sweep's pinned `feature_unification`, like
every other compiling path, so the binaries a lane's tests spawn come from the
same feature graph as the tests.

A call site missing the injection turns a run whose every lane went green
into a failure with no verdict. From the caller's side that is
indistinguishable from a real failure until you read which phase the error
came from. The universe build is where that showed up. The test that guards
it asserts the property rather than the call site: enumeration is assembled
from the same selection the allows are prepended to.

### Rustflags layer

Only lints rustc itself raises reach the test phase. A `clippy::` or
`rustdoc::` name is never raised by a rustc build, and a `cargo::` name isn't
a rustc lint at all, so their allows stay out of the build. That's
deliberate, not tidiness. rustflags are part of every unit's fingerprint, so
any flag here makes the test phase's artifacts differ from what a plain
`cargo build` or rust-analyzer builds in the same target dir. Each then
rebuilds the whole graph over the other's. An allow for a rustc lint
(`deprecated`, `dead_code`) still pays that cost; where the project can say it
in the manifest's `[lints]` instead, every build shares one fingerprint.

`cargo test` has no rustc-flags passthrough, so the test phase puts the `-A`
flags into cargo's rustflags. brokkr decides the layer per sweep, because
cargo does **not** merge rustflags across kinds of source. It picks exactly
one, and the first match wins:

1. `CARGO_ENCODED_RUSTFLAGS`
2. `RUSTFLAGS`
3. every *matching* `target.TRIPLE.rustflags` or `target.CFG.rustflags`,
   joined together
4. `build.rustflags`

That's why brokkr doesn't export `RUSTFLAGS`. Doing so promotes its own flags
to source 2 and discards the project's `-Dwarnings`, its `-fuse-ld=lld` and
its `relocation-model=pic`, all at once. It's also why `[[check]] rustflags`
isolates a sweep into `target/.brokkr-targets/.rustflags-v1-sweep-HASH` and shouldn't be used for a
lint allow.

Instead, brokkr adds flags at the live layer. A `--config` array appends
within one key, and Cargo joins matching cfg keys in table-name order.
Rustc resolves conflicting lint levels last-wins. For lint allows, brokkr
appends to the final matching cfg key if all targets share it and it accepts
an array. Otherwise the target-layer destination is `target."cfg(all())"`.
A later matching table can override an allow at that fallback key.

Cargo refuses to merge an array with a string, even from `--config`. When a
config file sets the chosen key as a string (`build.rustflags = "-Dwarnings"`),
brokkr refuses the placement, naming the file, rather than emitting an
invocation cargo would fail. Writing a string instead would reorder the
project's flags against env contributions to the key. A string and an array
for one key across files, or for `build.target`, is a merge cargo refuses
too, and leaves the decision undecided on the inert side.

brokkr inspects the whole chain cargo reads. That's every
`.cargo/config.toml` from the build root's physical path upwards (cargo's
`current_dir()`, so a symlinked build root walks its target's ancestors), plus
the cargo home's, and every file they include. Includes are walked as cargo's
loader walks them: an include is the path it was reached through, so two
symlinked spellings of one file are two documents with their own relative
children. A user-level `[target.HOST_TRIPLE] rustflags` is common (a linker
choice, a `-Ctarget-cpu`). It silently decides the winning layer for **every**
project on that machine, including ones whose own flags live in
`build.rustflags` and are therefore already ignored.

An unrecognised `cfg(...)` selector resolves to the inert direction, never the
destructive one. Injecting at `build.rustflags` when a target table actually
wins does nothing. Injecting at `target."cfg(all())"` when `build.rustflags`
was the live layer would demote it and drop the project's flags.

The target layer is judged per triple the invocation builds for: a sweep's
`target`, else `build.target` or `CARGO_BUILD_TARGET`, else the host. A
configured triple is judged on the chain's `--target` answer for it
(`TargetFacts::query`), even one equal to the host's, since Cargo asks a
requested target with `--target` and a wrapper may answer that differently;
a failed query leaves its selectors undecided. Only a build with no
configured target is judged on the host's values. A `host-tuple` entry is
the host Cargo was built for, read from `cargo -vV` only when an entry names
it (`target_platform::cargo_host`); an unanswered read leaves the whole
target list unmodelled, never the remaining entries deciding alone. A scalar
is still split on commas, so the decoding is exact only over the entries it
decodes.

The host is what cargo matches its host tables against, the compiler's own
answer, so brokkr observes it once per decision through the chain cargo
runs (`CompilerHost` in `src/target_platform.rs`): the compiler `RUSTC` or
`build.rustc` selects, behind both wrappers, with cargo `[env]`. Its triple
comes from that chain's `-vV`. Its cfg values come from the chain's stdin
`--print=cfg` with no rustflags, so only what the triple decides is
answered: `target_abi` and every reported `target_family` included,
`target_feature` and other flag-movable names left undecided. A rustflags
`--cfg` that adds a built-in value, allowed under
`-Aexplicit_builtin_cfgs_in_flags`, isn't seen, and cargo's loop that
re-probes cfg with cfg-selected rustflags isn't reproduced. The triple and
the cfg values fail apart: a failed cfg probe still names the bare
`[target.<triple>]` table, and a failed `-vV` leaves a host with no triple
and nothing decided, never brokkr's own build facts. The runner key, the
lint-allow and sweep placement and the rustflags notices share this
observation. `strip_rustflags` attributes no source switch. For `fmt`, `env`
and `install --names` it runs inside lock acquisition, where no compiler may
run under the exclusive compile lease. Other commands apply it once the hold
is live, through the same code.

One `--config` key serves the whole
invocation, so brokkr chooses a target key only when the target layer
is live for every triple; triples that disagree get `build.rustflags`, on the
inert side. A set-but-empty `CARGO_TARGET_TRIPLE_RUSTFLAGS` doesn't make the
target layer live: cargo falls through to `build.rustflags` when the joined
target source is empty.

The run log names each distinct destination once as the test phase reaches
lanes. brokkr reads the destination from the lane's resolved Cargo inputs.
The first reached lane with a potentially inert placement gets a warning.

```text
test: allowing deprecated via --config target."cfg(all())".rustflags ([lints])
```

### The failure list

A sweep's `cargo test` invocation runs several test binaries: the lib unit
tests, then one per `tests/*.rs` integration file, then doctests. Cargo
concatenates their output into one stream. Each binary prints its own pair of
`failures:` sections, the captured detail blocks and then the bare name list.
The parser resets its section state at every `running N tests` line, so the
rendered `cargo test: N failures` list names failures from **every** binary,
not just the first one that failed.

That reset is load-bearing, and a regression test guards it
(`failures_in_every_suite_are_reported_not_just_the_first`). Without it, the
state latches on the first suite and a failing lib test masks every
integration failure behind it. The exit code stays correct, so the run is
honestly red; only the which-tests list is short. That's the worse of the two
shapes, because a fixer who clears every listed failure concludes the run is
understood.

The reset alone isn't enough. Three more rules close the remaining holes, each
in its own section below: "No fail fast", "Failure roster" and "Failure
count". A short list once led two agents in consecutive rounds to
mis-attribute which test covered a mutation.

A failing sweep ends the run before the later `[[check]]` sweeps test at all,
so their results are absent from a red run. That follows from phase ordering,
not from any reporting limit.

### No fail fast

**The sweep passes `--no-fail-fast`.** Without it, cargo stops after the first
test *binary* that fails, so the later binaries never run and no renderer can
report their failures. `brokkr check` is a whole-tree gate, so it enumerates
every failure it can reach in one run. A caller that passes its own
`--no-fail-fast` isn't double-flagged.

`--no-fail-fast` needs **harness isolation** to be safe, and the serial lane
provides it. In one shared libtest stream, a harness that dies mid-test (an
abort or a stack overflow, which is what a mutation produces) leaves its suite
open. The next harness's `suite/started` then arrives inside it and must be
ignored, since a live test can print that record. Meanwhile the per-test
clock keeps billing the dead test until it kills the next, healthy harness as
its hang. Nothing in the shared stream can tell a dead suite from a forged
boundary, so brokkr stops sharing it.

### Harness shim

brokkr installs itself as cargo's host target runner and as rustdoc
(`src/test_runner/harness_shim.rs`). Each harness cargo launches is brokkr
first. The shim connects to brokkr's listener over a Unix socket. The
listener creates a pipe, keeps the read end and sends the write end to the
shim. The shim puts the write end on stdout and execs the real harness,
keeping its PID and parent. The shim inherits cargo's stderr.

Each session has a private `~/.brokkr/harness/PID-NANOS-N/` directory.
If the pathname exceeds the Unix socket address limit or contains non-UTF-8
bytes, brokkr passes paths through an open directory descriptor under
`/proc/PID/fd/`. Cargo and shim clients still receive ordinary filesystem
paths. Setup errors remove the new directory. After a kill, maintenance
asks the shim which directory names to recover under the next fresh hold.

brokkr authenticates each connection from the kernel, once per process
identity. It checks the UID and parent from `SO_PEERCRED` and procfs before
reading the hello. A direct cargo child's executable must be brokkr, and its
process generation is bound to a pidfd. The watchdog bills a harness until
the listener or watchdog observes exit, even if stdout closes early or a descendant
keeps the pipe open after exit. If polling fails, it logs the first error
and checks the process generation in procfs. Exit releases the pidfd.
Once the drain also finishes, the listener folds its timings and outstanding
names into the session totals and joins the drain. A run-level idle clock covers
the gaps between harnesses, including rustdoc compiling doctests after the
last one.

The listener accepts connections independently of their admission work,
with up to eight workers. An admission registers its drain before delivering
the descriptor. Shutdown takes the same registration list. Socket writes
occur outside its mutex, and the drain starts reporting after delivery
succeeds. The session joins its listener and all admission workers before
joining the drains. A listener error or panic and an admission worker panic
go to the run log and, in a strict session, to the attribution journal.

A harness that died with its suite open has that suite closed for it: its
real failures rendered, and the in-flight test printed as a **suspect** only.
Cargo's own signal line becomes a `CRASHED HARNESS (signal: ...)` entry in the
failure list. That closure is display only. It never reaches the execution
accounting, which reads the records the harness actually wrote.

A connection that isn't cargo's direct child (the doctest runtool under
rustdoc, anything nested) runs unisolated. On a strict or gated session that
takes proof: the peer's parent chain must reach the root cargo, by pid and
start time, through at least one other process. Linux reparents a dying
cargo's children before cargo reads as exited, so a parent mismatch alone can
be an orphaned direct child, and a peer without that proof is refused. Any
present `BROKKR_HARNESS_STRICT` value selects strict mode, including empty and
`0`; `BROKKR_HARNESS_GATED`, set when the lane verifies its own build, follows
the same presence rule. When the shim execs the program, it removes the
socket, strictness and gated keys, `RUSTDOC`, and any Cargo target runner
variable whose value contains the shim marker, so the doctest runtool rustdoc
launches after its own admission runs as on an ungated session.

### Shim handshake

Before the shim gets its pipe, it says what it is in a one-message handshake.
The handshake names its role, `harness` or `rustdoc`, and for a harness the
executable cargo asked the runner to run. Cargo runs
`RUNNER EXECUTABLE ARGS`, so the runner argv is the one place cargo states
which test binary a harness process is, and the stream is attributed to that
executable. The header and path share a five-second deadline from accept.
Verdict delivery uses a nonblocking write, and the shim retries an
interrupted receive. The lane watchdog stays active
during the build gate wait and the admission reads of project paths.

An admission worker delegates the strict executable hash or rustdoc package
directory lookup to a read-only thread. When shutdown closes the session,
admission workers stop waiting for these reads within one watchdog poll.
A waiting worker drops its connection and discards any pending result. A
filesystem call can stay blocked in the read-only thread. The admission
worker owns verdict delivery, stream registration, observations and hash
cost reporting, so a late result cannot change them.

The wire format sends Unix path bytes. Rustdoc admission uses those bytes
directly. The executable paths in Cargo's artifact stream and brokkr's
accounting plan are UTF-8. A harness path that can't be represented there
receives an attribution refusal or the permissive shared-stream verdict.

Under a `certifies = "complete"` profile the session is **strict**:

- The executable must resolve against this lane and resolution's planned
  artifacts; a path planned for another lane doesn't satisfy it.
- A cargo child that fails the handshake or names an unplanned executable is
  refused, and the refusal recorded as an attribution error.
- The shim **fails closed**: it exits instead of exec'ing a harness on the
  shared stream.
- After a run cargo reports green, a planned harness with expected executions
  that never presented its stream is an attribution error too.

Outside a complete profile the session stays permissive. brokkr warns when
it sends a harness to the shared stream or when verdict delivery fails. On a
lane that verifies its own build (see "Serial lane entry"), direct cargo
children in either mode wait for that verdict. Strict sessions require a
clean build. A closing or stopped session refuses a direct cargo child in
either mode instead of sending it to the shared stream.

A gated session holds the shared-stream fallback to the gate as well. A
direct child whose isolation fails after its parentage is established waits
the gate out before it is sent to the shared stream. A peer whose ancestry
could not be read is refused, since it may be a direct child the gate holds.
The gated shim, like a strict one, fails closed when no verdict arrives: a
listener that died mid-run, an admission worker that panicked or a dropped
connection would otherwise run a harness ahead of the gate. An ungated
permissive shim keeps the fallback and runs unisolated. The ordering holds
against the published gate verdict, so it is only as strong as the expiry
record the gate publishes behind.

### Rustdoc handshake

A rustdoc handshakes only when it runs doctests: `--test` in its argv, or
inside an `@path` argument file (cargo moves a long rustdoc command line into
one). An argument file the shim can't read counts as running doctests, so it
can never slip past a strict session. The handshake names the package
directory cargo runs rustdoc for (`CARGO_MANIFEST_DIR` in cargo's environment
for the doctest invocation).

A **derived doctest carrier**'s strict session holds a table of every member
library rustdoc can test, by canonical manifest directory, built from
`cargo metadata`. After the usual authentication, it admits rustdoc per
library:

- A library whose manifest leaves `doctest` on gets its pipe.
- A library whose manifest sets `doctest = false` is **declined**. The shim
  exits 0 without running rustdoc after the accounting writer acknowledges
  the decline append. An unavailable or failed append refuses the connection.
  An explicit `cargo test --doc` would otherwise test the library.
- A directory the table doesn't hold, or none at all, is refused as an
  attribution error. Only a positively identified library may be either run
  or declined.

A configured `doc_only` lane holds no table: its author asked for `--doc`, and
gets cargo's meaning of it.

### When the shim can't be installed

Runner installation needs access to host facilities and to Cargo's runner
and rustdoc settings. These conditions prevent installation.

- a runner already configured for the host
- a configured rustdoc
- any ambient target, including the host triple (`CARGO_BUILD_TARGET`,
  `build.target`) on a sweep without its own `target`
- a forwarded `--config` or `--target`
- a procfs whose PID namespace brokkr cannot verify as its own
- unreadable `/proc/self/exe`, an undetermined host triple, or a kernel
  confirmed to lack `pidfd_open`

A sweep with cargo-mediated threads (`test_threads` 0 or above 1) runs
without the shim by design and follows the same rule.

Such a sweep drops `--no-fail-fast` instead, warns why, and stops at the
first failing harness: an honest short list rather than a wrong name. A
complete profile refuses such a lane during `prepare`, with the reason. Every
harness would share one stream, and an unattributable stream can't be
accounted. The pidfd probe treats an unfiltered `ENOSYS` as kernel absence.
Ambiguous errors are handled during admission, where brokkr can report the
error for the actual peer.

The runner names brokkr as `/proc/PID/exe`, not its install path. Cargo
splits a runner string on whitespace. A binary replaced mid-run (a
`brokkr install` elsewhere) reads back as `PATH (deleted)`, which has a space
and no longer exists. The magic link has no whitespace and still execs the
replaced inode, and the shim authenticates its peer by inode rather than by
link text. The threat model is accidents and misbehaving tests; project code
that deliberately attacks this IPC is out of scope.

When the cargo argv names a `--target` other than the host (a
`[[check]] target` sweep), brokkr installs the shim under that triple's runner
variable as well as the host's. Cargo runs the target's test binaries through
one and host units (a proc-macro's test harness) through the other.

### Failure roster

**The `failures:` name list is the authoritative roster.** The captured detail
blocks are best-effort: an aborted suite can truncate the stream, and a detail
block can hide inside another test's captured output. Any name the roster
lists that the detail pass missed is appended bare (name, no location) rather
than dropped.

A suite that never summarised, because its harness crashed after failing some
tests, printed no name list at all. For that one unclosed suite, its
`test NAME ... FAILED` verdicts stand in for one. Only for it: a
verdict-shaped line a passing test prints into a suite that finished adds
nothing.

### Failure count

**libtest's `test result:` tally outranks the parsed roster for the headline
count.** `cargo test: N failures` reports `max(tally, roster.len())`. When
the tally is larger, the report says how many failures couldn't be attributed
to a test name. An empty roster doesn't route to the compact "all passed"
summary when the tally is non-zero.

`the_name_list_completes_a_short_failure_roster`,
`the_rendered_report_names_every_failing_test` and
`an_unattributable_failure_is_counted_not_dropped` pin these rules.

### Whole failure messages

The one-line `FAILED` entries are an index parsed out of reconstructed text,
and their location and message are a guess: a message can quote another
program's panic. The reconstructor indents captured output inside the detail
block, so a quoted test run can't pose as the block's own structure. A panic
on a thread not named after the test doesn't displace one that is.

The whole message never comes from that text. The reconstructor attaches it to
the observation of an accepted failed record (`FailureText`), beside the event
rather than in it, since the journal stores the event. `LaneTap::sink` files
it with the stream's origin, before the journal append. It only collects,
because it runs on the thread that reads the test's pipe: console or log I/O
there would age the tests still running and could outlast the drain grace.

The check's own thread reports what was collected
(`LaneTap::report_failures`): after each serial resolution and each isolated
test, and after every lane however it ended. So a failure ahead of a timeout
or an interrupt is reported, and sequential runs don't accumulate. A record
that a reader brokkr had to abandon files after that point is not reported.

Each failure prints whole on the console once. The closing report holds it
until the verdict, within a byte budget the nextest lane shares. One that
doesn't fit prints at once. The run log gets every failure but is never the
promised copy, since a log at its cap drops its middle.

That output can be longer than what a reader keeps, so the names are held apart
from it (`src/check_cmd/failures.rs`) and close the run. `LaneTap` notes each
failed test from the record it is about to journal, before the write, so a
blocked or failed journal loses none. A deadline and a result that describe one
execution are one entry. A test some other failure stopped is none. The
diagnostic phases note each failed run with its package. Every entry keeps the
phase it was seen in, because a ceiling that ends the run can name another.

A record with no captured output (`--nocapture`) leaves the message on the
process's stderr. The run then reports that whole stream, headed as shared
rather than charged to a test. That decision comes before the verdict, so a
timeout doesn't skip it.

### Serial failure report

A failed serial `cargo test` run cuts stdout just after its first recognised
`build-finished` record. The part up to and including it is cargo's record
stream and feeds the build diagnostics. The part after is what the test
binaries printed. With no terminator, all of stdout is build-side.

The test renderer, raw `FAILED` fallback included, sees only the test part.
As long as the first terminator is cargo's own, it never replays a recognised
cargo record, a build tool's text never drives its summary or fallback, and a
test's own cargo-shaped line is not mistaken for one.

A build tool that prints a well-formed terminator first moves the cut, since
the record can't tell a copy from cargo's ([Serial lane
entry](#serial-lane-entry)). Taking the last terminator fails too, because a
test can print one after cargo's, and no content rule picks cargo's either.
The cut shapes only the report. The sweep is decided by cargo's exit, the
typed record and the build gate's acceptance.

A terminator whose `success` does not decode is named on its own line first.
brokkr selects the test report when the gate accepted the build and either
the terminator reads `success: true` or a test-part line starts with
`test result:`, and a build error prints above it. Otherwise the build
diagnostics and stderr, its manifest lints removed, replace the test report.
Any test part (a tail after a failed or undecodable terminator) follows them
as raw text.

The build part's non-record lines, such as what a proc macro or wrapper
printed during the build, print once whenever the build is unconfirmed or a
build error was found. Unconfirmed means no terminator, one not reading
`success: true`, or a build the gate did not accept. They print after the
build diagnostics and stderr when those replace the test report, otherwise
after the diagnostics and ahead of the test report.

In that excerpt, a line recognised as a record or reported as malformed stays
out whoever wrote it. A broken line the decoder does not take for a record is
ordinary output.

When the build gate fails the sweep (an unverifiable build, a strict refusal,
a failed build cargo exited zero on), the build counts as unconfirmed
whatever its terminator says. The report is then the replacement form above,
with no test summary rendered. No typed signal proves a summary in the tail
came from an admitted harness.

The gate's error then ends the run, after the failing command and that
report. A deadline error takes precedence over a gate error.

A failed support pre-build, in check and in `brokkr test`, and a failed
`brokkr test` harness build replay their non-record stdout the same way,
after their stderr.

### Test renderer routing

The test renderer never reads stderr as a build failure; whether the build
phase ended is the caller's routing decision. The serial lane routes there
under the selection rule in [Serial failure report](#serial-failure-report),
where a lookalike terminator can fake the confirmed build. The parallel and
isolated lanes launch built test binaries directly, so their stdout holds no
cargo records, and a run whose verdict is a test failure goes straight to
the renderer. Timeouts, stops and incomplete records take their own paths.

The renderer never classifies a doctest's or a test tool's error on stderr
as a build failure. When no suite printed a summary and no failure is
attributable, a `FAILED` line in stdout replays both streams raw.
Without one, the renderer headlines a run that failed with no test summary
(never zero failures, a count it did not observe) and replays all of stderr
and the test part.

The renderer has two entry points, by whose stderr it reads. `filter_test`
is the direct launch's: its stderr is the binary's own, so nothing on it is
stripped as cargo chatter or parsed as cargo's crash line (a binary that
prints `process didn't exit successfully` names no `CRASHED` harness), and a
line such as `Running cleanup failed` may be the reason. Only failed launches
reach it, so a passing summary never stands alone: it reads as the run
failed (the lane verdict, not the exit status, decides failure, so it claims
no nonzero exit) and replays all of stderr, as does an unattributed
shortfall. `filter_cargo_test` is the serial lane's, below.

On cargo's stderr, the wrappers `error: test failed` and
`error: doctest failed` both count as a harness failure beside a passing
summary, again headlined as the run failed, since a failed verdict can come
with cargo exiting zero. With no structured cargo evidence (no wrapper and
no unowned `error:` tail), the harness failure or shortfall shows an
excerpt of stderr less cargo's status lines: only the width-12 shape, judged
with colour codes dropped, for `Running`, `Doc-tests` and the build progress
labels, since the stream also carries the targets' own lines; a line with a
carriage return is always kept. On a test
failure the parallel lane adds a signalled binary's nonempty stderr tail,
unless the report already replayed all of stderr; an excerpt does not count.

**On the serial lane, every wrapper cargo printed is shown with its target's
stderr.** Under `--no-fail-fast` a target can fail without putting a failure
on the roster: a rustdoc that dies before its summary after another target's
named failure, or a harness that exits nonzero after a passing summary. Its
only record is the wrapper and the diagnostic before it. So the serial lane
uses a cargo-aware entry point (`filter_cargo_test`, in
`src/test_runner/cargo_stderr.rs`) that cuts stderr at cargo's status banners
(`Running`, `Doc-tests`, right-aligned to width 12) and keeps each region
that ends in a wrapper: banner, the target's stderr, the wrapper and its
`Caused by:` sections. A verbose `Running` line right after `Doc-tests`
stays in the same banner. With no banner (`--quiet`), a wrapper's stderr is
what followed the previous wrapper, and the first wrapper keeps a 4 KiB tail
of everything before it, labelled as unconfirmed because the build is in it.
An `error:` line after the last wrapper that no wrapper owns, such as cargo
failing to start rustdoc, is kept too. Cargo's closing `N targets failed:`
list is dropped. This evidence follows the roster or the passing summary and
replaces the attribution-shortfall excerpt. Bodies share a 32 KiB budget,
each at most 8 KiB, with head and tail kept, and any line over 2 KiB keeps
both ends. Counting summaries against wrappers was rejected: one rustdoc can
print several summaries (merged doctest groups) and the harness shim writes
its own. The parallel and isolated lanes keep `filter_test`, so a direct
binary's cargo-shaped text is never read as cargo evidence.

### Foreign manifest warnings

A passing test sweep and its support pre-builds parse compiler messages from
cargo JSON, and manifest lints from stderr, into `Diagnostic` values.
`OwnerIndex` classifies both package ids and manifest paths, so a warning from
a path dependency outside the workspace is dropped by the same rule clippy
uses. The drop comes before deduplication: the typed identity holds no owner,
so a site-less dependency warning would otherwise stand in for a member's of
the same text and hide it. Workspace member and root-manifest warnings still
print. brokkr renders
the remaining warnings and holds them, once per distinct diagnostic, until
the phase ends.

### Per-sweep rustflags

A `[[check]]` entry may set `rustflags`, a token list such as
`["--cfg", "madsim"]`. brokkr exports it as `RUSTFLAGS` on that sweep's cargo
processes only: clippy, rustdoc, the test-phase pre-build and the test run. It
is **composed** with any inherited `RUSTFLAGS` by appending. brokkr uses
`CARGO_ENCODED_RUSTFLAGS` instead when the environment already has the encoded
form, which cargo would otherwise let shadow `RUSTFLAGS`, or when an argument
holds a space the plain form's split would break. brokkr sets no `RUSTFLAGS`
of its own (`--cap-lints=warn` is a cargo `--` arg, not a rustflag), so this
composes only with what the caller's environment has.

Cargo resolves rustdocflags by the same rule but never hands rustdoc
`RUSTFLAGS`. Its doctest arguments are externs, search paths, features,
check-cfg, build-script cfgs and the unit's rustdocflags. Without more, a cfg
sweep would be documented with the cfg off, and its doctests collected and
compiled with it off against a library built with it on.

So brokkr places the `--cfg` and `--check-cfg` entries in rustdocflags too
(`build_purpose::environment::place_sweep_rustdocflags`).
`rustflags::cfg_args` extracts them, walking the sweep's list by rustc's own
option grammar (`brokkr_rustc_args`, copied from rustc's option table at a named
revision): short clusters end at their first value letter, a value option
takes the next element even when it is `--`, and an option after a `--` that
rustc reads as the end of options is no cfg. So another literal option's
operand is never read as one. The sweep's list is appended to the
environment rustflags source, so the walk reads that source's decoded flags
first, as rustc reads the joined value, and selects only items lying wholly
in the sweep's part. An inherited value option then takes the sweep's first
element, and an inherited cfg the sweep completes stays inherited.

An `@file` is not expanded, since a relative one names a different file in
each rustc unit's working directory. rustc expands every `@` element before
it parses options, so a response file can hide a cfg or swallow a literal
one. A response file, a sweep element holding the 0x1f separator, which the
encoded form splits, or a cfg option with no operand makes the reading
inexact. The selection is forwarded all the same, and the sweep warns once.
Refusing the token would fail a sweep that runs today. Even an exact
selection is a choice of arguments, not a promise about rustdoc's argv,
where Cargo's join decides the option boundaries.

They go:

- in the rustdoc phase, beside `--check`
- in `lane_env`, and `brokkr test`'s `sweep_env`, for every cargo invocation
  of a lane

Uniform placement is safe there because cargo hashes rustdocflags into doc
units only, so a pre-build or a lane running no doctests compiles exactly as
before. An env placement only ever appends to a source that was already set.
A test that launches cargo itself therefore inherits the cfg on a
`RUSTDOCFLAGS` it already inherited; a `--config` placement doesn't reach test
processes. The composed pair replaces its key in `LaneEnv::env`, which every
cargo run of the lane takes as is, so a sweep's own `RUSTDOCFLAGS` can't undo
it.

A global cfg such as `--cfg madsim` reshapes every fingerprint in the build
graph. A sweep with non-empty `rustflags` therefore **auto-isolates** into its
own target dir, `target/.brokkr-targets/.rustflags-v1-sweep-HASH`, keyed by
the ordered flag tokens and claimed through `src/isolated_target.rs` before
Cargo builds there (`reference/clean.md` "Ownership by construction").
Sharing the default `target/` would force a full recompile in both directions
every time the sweep alternated with the plain sweeps. Isolation keeps the two
caches apart, and brokkr recomputes `BROKKR_TEST_BIN_DIR` and
`CARGO_TARGET_DIR` against the isolated dir. brokkr also pins
`CARGO_BUILD_BUILD_DIR` to the isolated dir when Cargo can represent the
path. Explicit sweep and forwarded directory overrides keep their precedence.
Sweeps with *identical* flags
share one dir, so several madsim legs compile the simulator once. Isolation
is automatic, and there is no `target_dir` key. Setting `RUSTFLAGS` or
`CARGO_TARGET_DIR` in the entry's `env` alongside `rustflags` is a parse
error.

An entry may also set its own `tests`, `skip` and `only` libtest filters.
They are **ANDed** with a referencing profile's filters of the same name: they
append, never replace. This expresses a curated per-package subset as several
sibling `[[check]]` entries under one profile. A madsim gate needs that shape:
one crate runs a single named test, another runs a `virtual_time`-filtered
set, all under the same shared isolated target dir. The `sim` worked example
in `docs/brokkr.toml.sweeps.md` shows it.

### Direct execution

Cargo does more than exec a test binary, so brokkr reproduces its launch
contract per binary (`src/check_cmd/direct_runtime.rs`, read against cargo's
`Compilation::fill_env`). The envelope is:

- **cwd**: the owning package's root.
- **Dynamic-loader path**, in cargo's order: the build-script link-search dirs
  inside the output dir, sorted; the output dir; the deps dirs; the toolchain
  libdir; then the inherited value. The output dir is `target/PROFILE`, found
  from where the executable sits, in either the `deps/` or the newer
  `build/PKG/HASH/` layout. The inherited value is used alone when it already
  starts with cargo's entries. A link-search dir outside the output tree is
  left out, as cargo leaves it out, because it's likely to shadow a system
  library.
- **`[env]`** from the cargo config chain with `force` and `relative`
  semantics, merged per key across the chain as cargo merges it. A higher
  table setting only `force` keeps a lower `value`, and `relative` anchors at
  the file that supplied `value`.
- **Package variables**: `CARGO_PKG_*`, `CARGO_MANIFEST_DIR` and
  `CARGO_MANIFEST_PATH` from cargo metadata. Absent manifest fields export as
  empty, matching cargo. The package query runs under the invocation's
  environment, not the lane's.
- **Build-script `rustc-env` values**, from the prebuild's
  `build-script-executed` messages.
- **`CARGO_BIN_EXE_NAME`** at runtime, for the package's own bins. Direct
  execution refuses a package's envelope if one bin target has multiple
  executable paths in the artifact stream.
- **`CARGO`**: the cargo executable itself, resolved through rustup when
  rustup is the `cargo` on PATH, since cargo exports its own path, not the
  proxy's. The lookup probes `PATH` candidates from the project root; with no
  usable candidate it falls back to bare `cargo`.

The layers apply in this order, each over the last: the caller's and the
sweep's environment, `[env]`, Cargo and package values, `rustc-env`, the bin
paths, and the composed loader path. A build script's `rustc-env` can
therefore replace `CARGO`, `CARGO_MANIFEST_*` or `CARGO_PKG_*`, as tests
relying on it expect. The loader path composes over the last explicit
`LD_LIBRARY_PATH` in the lane's environment, or over the inherited value when
there is no explicit value. The direct launch keeps native bytes in both the
loader path and the Cargo config `[env]` overlay.

The envelope hands back the effective overlay those layers produce: one entry
per key, holding the last layer's value, sorted by key. Bins reach the
artifact stream in build completion order, so a layered list would differ
between two builds of the same artifacts. `brokkr test` holds a planned
envelope to a rechecked one by equality, and its drift message names the
working directory and the environment keys added, removed or changed, never a
value.

The prebuild's generated `OUT_DIR` and `CARGO_TARGET_TMPDIR` are compile-time
inputs (`env!`), not launch variables. A value the caller or sweep supplies
for either can still reach the test.

A package whose build script ran more than once in the build with different
`rustc-env` output refuses the envelope: built for two targets, say, or under
two feature sets. The stream doesn't say which run the executable linked
against.

Two refusals keep the direct launch honest. Each refuses every
direct-execution path (this lane, the process-isolated one, and `brokkr test`)
at resolution time:

- a configured target runner, `[target.TRIPLE].runner` or
  `CARGO_TARGET_TRIPLE_RUNNER`: a qemu, wine or valgrind wrapper that direct
  execution would silently bypass
- any ambient build target, `build.target` or `CARGO_BUILD_TARGET`, the
  host's included, since setting one moves the artifacts

brokkr reads both from the environment cargo builds under, so a sweep `env`
setting either counts. A sweep's own `target` key isn't an ambient build
target (see "Target sweeps").

An unreadable or malformed selected cargo config, or a missing required
include, also refuses launch reconstruction. `check` reads the chain once
per lane, when its environment is decided. That one snapshot feeds the
sweep target, the lint-allow and rustdoc flag placements, the runner
refusal, the serial shim decision and the direct runtime, so the lane's plan
comes from one observation of the files, and such a config
fails every lane kind, serial included, before it builds. Missing config
search locations and missing optional includes are accepted as absent.
`brokkr test` reads the chain twice per sweep, each read shared by the
decisions taken at that moment: once before the sweep builds, for the
target and both placements, and once after, for the target and launch
config behind the runner refusal and the direct runtime. The second read is
deliberately fresh, so a runner or `[env]` entry edited while the sweep
built is refused or seen as drift rather than missed.

Forwarded cargo args that direct execution can't honour are rejected:
`--no-run`, `--target`, `--config`, `--manifest-path` and `--target-dir`.
Other forwarded args are handled as follows:

- Other cargo args shape the direct lanes' prebuild, and target selectors
  narrow the prepared plan.
- Libtest args shape listing and selection, and the parallel lane replays
  them for each binary.
- The process-isolated lane keeps `--exact CASE` and `--test-threads=1` on
  each child. It applies positional filters during planning and forwards
  option args to each one-test child.
- A Cargo `TESTNAME` feeds libtest listings and direct selection, becomes a
  nextest substring pattern, and suppresses the auxiliary filter-liveness
  listings. Cargo still validates the original prebuild arguments.
- `--format` and `--test-threads` stay runner-owned. The JSON runner reuses
  an explicit `-Z unstable-options` in any of its spellings rather than
  adding a second.

### Target sweeps

A `[[check]]` entry's `target` is a `TargetSpec` (`src/target_platform.rs`)
in the declaration: a literal triple or a `{host_arch}` template. Config load
validates it for spelling only, since what a template names depends on the
host.

Planning turns it into the concrete triple the `PlannedSweep` holds
(`plan_sweep`, `src/check_cmd/selection.rs`). `plan_sweep` is the one
production path from a declaration to a planned sweep, used by
`resolve_invocation_sweeps` for `check`, by its lint lanes after cadence, by
`brokkr clippy`, and by `brokkr test`'s sweep decision. A template takes the
architecture of the host triple reported by the compiler chain cargo would
run under the sweep's composed env, wrappers and Cargo config `[env]`
included (`CargoProbe::host_triple`). `host-tuple` takes the host line of
`cargo -vV` under that env (`target_platform::cargo_host`), since Cargo
expands it to the host it was built for. Any other literal is itself and
probes nothing. Every consumer reads the concrete triple
through `PlannedSweep::target`. The spelling stays on the declaration
(`SweepDecl::target_spec`, still reachable through the planned sweep's
deref), which nothing past planning reads.

The triple is build shape: `EffectiveBuild` and `DeclaredShape` encode it.
The shape id encoding appends it only when set, so every host shape id is
unchanged, and a template and a literal naming the same triple share an id.
`build_purpose::sweep_args` puts `--target TRIPLE` on every cargo run of the
sweep.

Each test lane resolves the target once, when its environment is decided
(`resolve_sweep_target` in `src/check_cmd/prepare/lane_env.rs`, over
`SweepTarget::resolve` in `src/target_platform.rs`). brokkr finds the
compiler cargo would run by cargo's precedence (`RUSTC`, `CARGO_BUILD_RUSTC`,
`build.rustc`, `rustc`) under the sweep's env. As in Cargo, the config's
`build` is decoded before either override is consulted, so a non-table
`build`, or a `build.rustc` or either wrapper key Cargo cannot read as a
string, refuses the sweep
rather than falling through to a farther file. `CARGO_BUILD_RUSTC` is the
config-env layer of `build.rustc`, so a non-UTF-8 value takes the file's
string, anchored at the working directory, and refuses the sweep when no
file sets one, while a non-UTF-8 `RUSTC` is ignored. The libdir query runs
that compiler directly, without Cargo's wrappers or config `[env]`, since
Cargo never sends a standalone `--print target-libdir` and deriving it from a
wrapped `--print=sysroot` loses the layouts below; so a wrapper that switches
toolchains can make the libdir, and the install check, describe another
toolchain. The cfg query goes through the chain:

- `--print target-libdir --target` gives its libdir, which must exist: rustc
  names it whether or not the standard library is installed, and reading it
  rather than deriving `lib/rustlib/<triple>/lib` from the sysroot keeps a
  `lib64` or relative libdir layout. A missing directory is an install
  instruction; any other failure to inspect it is reported as itself.
- the chain's `- --crate-name ___ --print=cfg --target TRIPLE`, with
  `RUSTC_LOG` removed after `[env]` as Cargo's target-info query removes it,
  gives the triple's cfg facts. A report line that is neither a bare name nor
  `name="value"` refuses. A wrapper that switches compilers only on Cargo's
  full target-info battery answers this subset from another compiler, the
  risk the host probe takes too.

brokkr reads libdir reports as Unix paths, a relative one taken against the
build root, and rejects empty or whitespace-only reports. The embedded nextest engine takes UTF-8 libdirs, so
its adapter retains replacement text for invalid bytes.

`cargo --version` must be 1.89 or newer, since an older cargo builds a cross
target's doctests and doesn't run them. The cfg facts decide only names the
triple alone fixes. Every other name is undecided, and an undecided atom
makes its whole selector undecided.

The two halves are two types:

- **`TargetFacts`** is the triple and its cfg facts, read by
  `TargetFacts::query`, which requires the cfg report to include a target
  architecture. Everything matching cargo's
  `[target.*]` tables takes it: `src/rustflags.rs` and
  `place_sweep_rustdocflags`.
- **`SweepTarget`** is the preflighted lane target, made only by
  `SweepTarget::resolve`. It holds `TargetFacts` plus the libdir, and the
  libdir consumers take it.

The rustdoc phase reads facts alone (`sweep_target_facts`), for tested and
lint lanes alike. It runs no doctest and links no binary, so the preflight's
refusals protect nothing there, and a lint lane keeps the no-preflight rule
its docs state. `place_sweep_rustdocflags` takes the facts as a supplier it
calls once when it has flags to place and never otherwise, so a rustdoc run
with nothing to place queries no target facts.

The facts feed three consumers:

- **Runner discovery** (`CargoLaunchConfig::discover_for`) adds the triple's
  runner: its table, its env spelling, or a `cfg(...)` table not proven false
  for it. The lane refuses it in every lane kind. brokkr executes the sweep's
  binaries itself (the serial lane lists them too), so a runner would be
  bypassed, and emulation through a runner is unsupported. Kernel
  `binfmt_misc` emulation is invisible here and runs like native execution.
  The same discovery drops an ambient `build.target`, which the explicit
  `--target` overrides.
- **The rustflags sink** matches the triple's `target.*` tables against the
  facts.
- **The direct runtime** picks each binary's toolchain libdir by its exact
  output root. `BASE/TRIPLE/PROFILE` is the target's and `BASE/PROFILE` the
  host's, for `BASE` each of the target dir and build dir cargo metadata
  reports under the lane's env. A root matching neither, or both with
  different libdirs, refuses the envelope. The host libdir is asked of the
  compiler selected by the same config read the lane's launch config came
  from, so one child's `[env]` and loader path share an observation. The
  nextest engine instead reads the chain fresh when it builds a shape, after
  the lane's support builds, and keeps that libdir paired with the shape's
  graph and harnesses.

Forwarded `--target`, `--config`, `--manifest-path` and `--target-dir` are
refused on a target sweep in every lane, since each moves something the
resolution fixed.

### Target host differences

brokkr doesn't check before building whether the machine can execute a
target lane's binaries, and nothing refuses a triple on that ground. A probe
binary built ahead of the lane proves nothing about the lane's own files. A
`binfmt_misc` registration can match header bytes such as the ELF type, and
the ELF loader rejects files for reasons beyond the architecture. A refusal on
the triple's cfg facts would refuse emulated hosts that run such lanes.
Executing the lane's binaries decides, and the spawn error names the file and
the OS error.

What brokkr says instead is a fact. `announce_target_hosts`
(`src/check_cmd/prepare/lane_env.rs`) compares one chain's stdin `--print=cfg` with
and without `--target`, wrappers and Cargo config `[env]` included, on `target_os`, `target_arch`,
`target_pointer_width` and `target_endian` (`target_platform::differing_host`).
For each lane the test selection attempts whose facts differ, it narrates one
line naming the sweep, the triple and that chain's host triple.

`plan_check` says it after selection, so the audit shows it, and a disabled
test phase, an excluded lane or a lint lane says nothing. `brokkr test` says
it once its selection is settled. A failed query leaves the line out; it
never fails planning.

### Prebuild feature unification

Direct execution leaves feature unification unchanged on the prebuild side.
The prebuild and enumeration add
`-Zfeature-unification --config resolver.feature-unification="workspace"` on
a sweep whose selection is exactly the whole workspace. That means all of:

- no `packages` and no `test_exclude_packages`
- no CLI `-p`
- no package selector among the args forwarded after `--`, in every spelling
  cargo accepts, the attached `-pfoo` short form included
- `default-members` isn't a subset

That promotion is what the default `feature_unification = "auto"` means, and
it keeps deciding which graph the binaries are *built* from, so existing
configs compile what they compiled before. Direct execution removes any
runner-side need for the pin, so brokkr honours an explicit `selected` on a
promotion-eligible sweep (see
[Feature unification](../docs/commands/check.test-lanes.md#feature-unification)).

A cargo too old for the flag fails the prebuild with a named remedy; there is
deliberately no silent fallback. Consumer workspaces can get the one-graph
property for every cargo invocation, rust-analyzer and ad hoc `-p` builds
included, by committing the equivalent `[unstable]` and `[resolver]` pin in
`.cargo/config.toml`.

### The parallel lane

The parallel lane runs a sweep's test binaries at once under a budget of
in-flight tests. Each binary claims a slice of the budget proportional to its
serial cost for this run. That cost is the sum of the recorded durations of
the names it will execute: `PreparedBinary::executed` under the lane's
`include_ignored`, plus its benchmark functions. The claim is floored at one
slot and capped at that count. Workers hold the queue lock until they
reserve the head claim. Returning slots takes only the budget lock. The
reservation order fixes admission even when the OS runs a later worker
first. No smaller claim can fit while the head waits. Every claim above one
slot is a whole part of the budget, rounded down, so together they fit in
it and are all admitted at once. Only one-slot claims ever wait, and
backfilling behind them would gain nothing. The first watchdog to decide a timeout publishes its binary's
plan index and cause before collecting evidence. That watchdog controls
the timed-out process while siblings observe cancellation.

Costs live in `.brokkr/parallel-timings.toml`, one record per test name
(integer microseconds and the time it was last observed). They're grouped by
`[[check]]` entry, then by a measurement key of resolution, package id and
`kind:target`. A run merges what it completed, interrupted runs included,
and overwrites no other name's record. Only a write removes one: past the
30-day retention, or to fit the file size cap. Per-binary records were overwritten by whichever selection ran
last (brokkr#224). An unrecorded name is priced at the mean over the recorded
names in the plan's inventories. A tree with no history weights by test
count instead, so a budget change measured there takes two runs, not one.
A missing file, one that was read but doesn't parse, and one over the read
limit all merge into empty history. After any other read error the file may
hold good records, so the run records nothing. A write over the size cap
drops the least recently observed names, cheapest first among equals. The
read limit is wider, so a larger file from before the cap is trimmed and not
lost. The write goes to a sibling file renamed over the store, so a failed write
leaves the old store whole. Before the Unix epoch, brokkr keeps the existing
timing store and logs why it skipped the write. The pure allocator returns
claims by plan index, largest first, so two runs sharing a measurement key both launch. Durations
are stored, not wall time, because wall time depends on the slots granted
and feeding it back oscillates (see "Parallel allocator rationale").

Profile resolution and validation keep the configured `LaneBudget`. The
parallel runner resolves the budget when it executes the lane. The budget
forms are:

- **Unset** (`parallel = {}`): the physical cores in one last-level cache
  domain that the calling thread may use. The probe falls back to the physical
  cores in the affinity set when no usable domain is found, then to logical
  parallelism if no usable physical count is available. Both default count
  paths use SMT sibling masks when usable and package and core IDs
  otherwise. The ID fallback can merge cores with reused IDs. It preserves
  the unset budget on hosts with unusable masks. `brokkr env` shows
  the effective budget on `parallel:` and marks an unavailable `l3 domain:`
  as `not detected`.
- **`budget = "cores"`**: every allowed physical core, counted as distinct SMT
  sibling groups restricted to the allowed set. It fails closed to
  `available_parallelism()` when any allowed CPU's sibling list is unreadable
  or two lists overlap without matching.

Visible cgroup v2 quotas cap both host-relative policies. `LaneBudget`
provides the final count and provenance for the plan line, which prints
`budget 12 (cores) in flight`. An explicit count prints bare.

`cpu_topology::current` reads one lazy snapshot per invocation. Online
inventory and both physical-core policies reuse the same sibling-mask reads.
The default uses the first allowed CPU with a usable L3 cache. CPU ID order
gives a deterministic count when domains differ in size. The snapshot keeps
the count and its source. The lane uses that count for slot admission, and
its workers and children inherit the caller's CPU affinity.

The CPU list decoder rejects a malformed or oversized list as a whole. It
stores normalized ranges so sparse IDs take space only for the listed ranges.

`brokkr env` uses the online thread count, with the procfs CPU inventory as
a fallback. Its frequency range comes from the first CPU with readable
limits in the online affinity set. If only the online or affinity list is
available, that list supplies the candidates. Nextest listing, default
nextest execution and test-plan hashing share the snapshot's operating
system logical parallelism, with one as their fallback. The explicit cgroup
quota cap applies when constructing a host-relative libtest budget, including
its logical fallback. Applying that cap to the shared OS count would change
the default concurrency of existing nextest sweeps.

The lane writes two lines to the run log, however many binaries run:

```text
[run]     test fanout: 35 binaries, budget 24 in flight (claims 1-3)
[run]     test fanout: 4210 passed in 31.2s (35 binaries, allocation 8ms,
          slowest broadarrow-worker/ba-worker 28.7s)
```

On stdout its tests fold into the grouped test line, which names the slowest
parallel binary across every sweep, with the sweep it came from.

The `claims N-M` spread describes planned concurrency. Above a budget of
one, all grants wider than one slot fit together. Proportional rounding
down and the test count cap can only reduce their sum. Raising a small
grant to one slot can make that binary wait. A budget of one serializes
by design. Actual overlap depends on worker availability and run times.

A passing binary prints nothing of its own. Thirty-five green lines say only
what the summary says, and a reader who learns to scroll past the normal case
scrolls past the abnormal one too. To watch one run, run it:
`brokkr test NAME` streams a single test's output live.

The parallel summary times allocation (including history lookup) and
fan-out separately. Preparation and any drift rebuild precede both timers. **The slowest binary is
named because it is the sweep's floor**: the sweep finishes when it does, so
it is the one to split, or to move to the serial lane. The grouped line has
the slowest across sweeps; each sweep's own floor is in the run log, which is
where a tuning session reads.

Failures are the exception. A failing binary prints its label, its
copy-pasteable cargo line and its output. The cargo line shell-quotes each
token and ends with the binary's effective libtest argv. It names no
environment values: a sweep or build script can set credentials under any
name, so the line relies on the configured environment. brokkr buffers every binary's output
and reports it after the join, in plan order, so concurrent binaries can't
braid their failures together and two identical red runs produce identical
output.

The parallel lane is mutually exclusive with `isolation = "process"`, refused
before any test runs. Doctests can't run on a parallel sweep, so
`[test] doctests = true` requires at least one entry without `parallel` (a
load error). A `certifies = "complete"` profile runs a parallel sweep's
doctests in the carrier it derives for the sweep's build (see "Derived doctest
carriers").

Cargo target selectors passed after `--` (`brokkr check -- --test read_paths`)
shape which binaries the sweep plans, rather than being appended to each
per-binary command. Cargo unions selection flags, so copying a selector onto
every invocation would run that target once per planned binary. Every
selector kind is honoured with cargo's meaning:

- `--test NAME` or `--test=NAME`, `--bin`, `--example`, `--bench` (names may
  be globs)
- `--lib`, `--bins`, `--examples`, `--benches`, `--tests`, `--all-targets`

Selectors union with the sweep's own `tests` filters: `-- --lib` on a sweep
with `tests = ["cli"]` plans the lib harness and `cli`. The full semantics,
and the rule for partitioning a suite across a parallel and a serial entry,
are in `docs/brokkr.toml.sweeps.md`.

### Identities

The plan and the accounting key on three identities:

- **Binary unit**: (package id, normalized target kind, target name). The kind
  is normalized the way cargo's selectors read it, `lib` for every library
  flavour (`rlib`, `cdylib`, `proc-macro`, ...). The executable path is launch
  metadata, not identity. nextest's binary ids map onto units through the
  lane's artifact index. Reports name a unit by its nextest-style id (`pkg`,
  `pkg::target`, `pkg::bin/name`).
- **Pair**: (build shape, cargo resolution, binary unit, test). There's no
  conditional keying: two binaries of one package defining the same test path
  are two pairs on every lane.
- **Expected execution**: (lane, pair, attempt). The same pair selected by two
  lanes is two executions, each accounted on its own. No lane retries, so the
  attempt is always 1. The harness invocation isn't part of the key but is
  enforced: within a lane a pair must run in exactly one harness process, and
  an execution belongs to the first stream that reports it. A start or
  terminal for it on any other stream is a `duplicate_execution` anomaly, and
  that stream's result (pass or fail) is never taken.

### The plan

The `prepare` phase prepares every lane the test selection attempts before
any test runs. A lane the selection excludes is recorded as skipped and builds
nothing (see "Lanes that are not eligible"). For each prepared lane:

1. Its declared support builds (`build_packages`) run first, so a listing
   whose static constructor or custom harness reads a support binary sees the
   one the lane runs with.
2. Its shape is built with the same `cargo test --no-run` the lane itself
   uses.
3. Every binary is listed under the launch envelope execution will use
   (`DirectRuntime::envelope`: cwd, loader path, `[env]`, `CARGO_PKG_*`,
   build-script env), since a listing is the binary's own code and a custom
   harness may read its environment.

Under a complete claim, each shape resolution's universe is enumerated too:
`cargo test --no-run --tests` plus every explicit target selector (`--lib`,
`--test NAME`) any lane of the shape declares, projected onto a package-mode
resolution's one package. `--tests` alone leaves out a target whose manifest
sets `test = false`, which an explicit selector still builds. Without the
union, a lane running such a target would hold a binary its shape's universe
lacks. A `test = false` target no lane names stays out.

### Plan contents

The plan records:

- per shape resolution under a complete claim, its universe and its
  `#[ignore]`d subset
- per prepared lane, its selected pairs and the executions they imply.
  Ignored names are excluded unless the lane lifts `#[ignore]`; filtered-out
  names and `#[bench]` functions are outside the claim.
- the dead-filter findings (see "Preparation passes")
- a content hash (xxh3) of every test executable
- the fingerprint of the runtime index the launch envelope is built from:
  build-script env, out dirs and link-search dirs, and every support bin
  behind `CARGO_BIN_EXE_NAME` by path and content hash. Every lane kind that
  executes binaries has it, the nextest engine lane included. The
  build-script env component is a hash under a process-local key, so a
  comparison within one run detects a change without exposing a stable
  digest of the values, and drift messages omit it.
- the executables each `build_packages` pre-build produced, by package,
  target, path and content hash, hashed after the lane's own build. A support
  package outside the test selection reaches the tests through
  `BROKKR_TEST_BIN_DIR`, which no test build's artifact stream names.
- an explicit marker for anything that couldn't be prepared

The runtime index records loader search directories by path. It doesn't
hash the shared libraries inside them. Package resolutions can share an
output directory, so a later build can replace a library before brokkr
hashes the final executables. If the recorded inputs match, verification
can pass while an earlier resolution loads the replacement.

A lane's ignored-only listing is its filter argv with `--ignored` in place of
any `--include-ignored`, since libtest refuses the two together.

### Preparation passes

Preparation has a build stage (`build_profile`), followed by lane inventory
and policy passes in `prepare_profile` (`src/check_cmd/prepare.rs`). A listing
is binary execution. The direct-listing deadline and nextest's phase
deadline apply during inventory, and listing never overlaps compilation. The
passes are:

1. **Build (warm-up).** Every attempted lane's builds run, grouped by target
   directory as the clippy phase groups them: one chain per directory in
   configured order, the chains concurrent, so the compile work runs in
   parallel. Under a complete claim a lane's universe builds first, then its
   `build_packages` support builds, then its shape. Nothing is hashed, listed
   or executed in this step. A lane whose build fails here is reported in step
   2 and not built again. Recording the first `[cargo_env]` failure prints
   it during warm-up, even if shutdown skips inventory. Grouping
   keys each lane by the target directory Cargo resolves under its
   environment; forwarded `--target-dir`, `--config` or `--manifest-path`
   makes warm-up one chain. A serial lane's explicit `--target-dir` also
   supplies the support-build argument and the runtime lookup directory. The
   `background` script checks are joined at the end of this step. The final
   verdict reuses the original join failure when it checks the result again.
   A complete claim is then held to the workspace as it stands (see "Planning
   again").
2. **Inventory.** Lane by lane in configured order, with nothing else running.
   See "The lane snapshot" for what this step reads and checks. Each lane ends
   this pass with one inventory disposition: `prepared` (including any
   unlistable binaries), `skipped`, `unavailable`, or `doc_tests` for a
   doctest-only lane. A skipped lane has no selected executions, and an
   unavailable lane has no binary inventory.
   brokkr resolves Cargo inputs after joining background scripts, when it
   builds the authoritative shape. It refreshes that answer after a Cargo
   build, since build scripts and wrappers can change the inputs. If the
   resolved inputs differ, brokkr logs that it used the refreshed answer.
   The listing and execution of its inventory use the same launch snapshot.
   When the lane has no support or shape build, brokkr reuses the build
   step's answer for listing.
3. **Policy (complete claims only).** After every lane's inventory
   disposition is fixed, each shape resolution's universe is built again,
   alone, and snapshotted straight after that build, as a lane's is. brokkr
   then enumerates the universe and its `#[ignore]`d subset, validates that
   the prepared binaries belong to that universe, and judges filter liveness
   across the lanes. Enumeration is preparation's (`enumerate_universes`, in
   `src/check_cmd/prepare/universe.rs`): it says per lane whether the
   evidence is sound, and coverage judges only what it was given
   (`judge_policy_universes`). A skipped or unavailable inventory makes the relevant
   filters unknown, not dead. This pass writes the shape and dead-filter
   records; it doesn't alter the selected pairs. Liveness is judged binary by
   binary (`FilterLedger::judge_lane`), each binary against its own names and
   `#[ignore]`d subset. Every filter of a listed lane is registered before any
   binary is, so a lane holding no binary still reports its filters.
4. **Lane-evidence liveness (every other run).** No universe exists, so pass
   one took a second, unfiltered pair of listings per binary
   (`existence_listing`) on the libtest lanes whose sweep has a filter and that
   forward no libtest args (`wants_existence`). These listings are auxiliary to
   the inventory: a failure leaves the binary without evidence and never fails
   the lane. The same ledger then judges the lanes that gave sound evidence,
   and treats every other lane as unknown (`advisory_dead_filters`). Unknown
   lanes are the unattempted, unavailable, nextest and doc-only lanes, a
   serial lane with doctests, a lane forwarding libtest args, and any binary
   without evidence. Dead filters are kept on `ProfilePrep`, not the plan,
   whose policy universe stays empty. Once the test phase ends they are
   reported, and fail a green phase as `coverage` findings. For each sweep
   left unjudged, the run log names the sweep, its affected filters and the
   reason.

A lane that narrows nothing by name (no filter, skip or forwarded libtest arg)
and names no target explicitly also names, in the run log only and once per
executable, every harness it listed with no tests at all. Such a harness is
built and spawned on every run for nothing, which `test = false` on its
target would spare.

### Required tests

A `[[check]]` entry's `required_tests` become obligations between the warm-up
builds and the inventory pass, and are judged after the test phase
(`src/check_cmd/required_tests.rs`). The two halves read different sources on
purpose:

- **Owed** (`obligations`) comes from the config, the lane selection, the
  forwarded arguments and `cargo metadata`'s member list. It never reads what
  a build held. A test or target that disappears must not excuse the
  requirement that names it.
- **Met** (`unmet`) comes from the plan and the reconciled journal. It lists
  nothing itself.

An obligation is one requirement of one build: entry, declared shape and, in
package mode, resolution. Lanes of one build share the obligation, and builds
never answer for each other. Exemption by forwarded target selectors and
libtest arguments is therefore decided over the whole group: some lane
admitted the name before the arguments, and none does after them. A lane that
never admitted the test must not decide it alone in either direction.

An execution is a witness only with a `Passed` outcome in a closed journal
with no errors, since a hole could hide the record that superseded a lane's
plan. A superseded, unavailable or unlisted lane is unknown, which fails a
green run without a witness and says nothing on a red one. Under a complete
claim only the selection is judged, because execution accounting already
fails on an expected test that didn't pass. Both paths reconcile the journal
once and share the result with the diagnostic continuation.

### The lane snapshot

In the inventory pass, each lane is built again, alone, with its support
builds. That's usually a no-op on what the warm-up left. It re-uplifts or
relinks whatever a later build in its directory replaced in place, and
recompiles where a build script reruns on every build.

Straight after that build, brokkr hashes the executables the lane runs or
hands its tests: test executables, the runtime `CARGO_BIN_EXE_*` bins and the
support executables. That's the lane's **snapshot**. It's both the record of
the lane's own build and the observation just before its listings, since
brokkr runs nothing between that build and the read. A dylib a build script
placed in a link-search directory isn't in it, as no artifact stream names one
(the same limit the rebuild comparison has). Every fact of the plan, support
executables included, comes from the one build it is listed from. Each
support executable uses the package ID reported by cargo. Preparation
refuses if two support identities report the same executable path, since
that path holds only one executable when the harness runs.

The snapshot is checked again after the listings. A file that changed while
the lane's own binaries were being listed fails the lane, since its inventory
would describe other binaries than the ones it runs. Hashing only after the
listings, or only at lane entry, wouldn't do. A file an earlier lane's listing
replaced, and this lane's listing restored, would pass both while the
inventory came from other bytes.

The authoritative builds run one after another, so a later lane's build can
still replace an earlier accepted lane's file: a build script writing outside
its own outputs, or a shared uplift path. The policy pass's universe builds can
too. The lane-entry check finds that, and a lane whose build isn't
reproducible then fails a complete claim.

Listings must not modify the files they are listed from. Hashing either side
of a listing catches a net change, not a file replaced and put back while it
ran.

### Content hashing

Every check is a full content read. No digest is ever served from a file stamp
(inode, size, mtime, ctime). A settled stamp says an ordinary write would have
been noticed, not that the bytes are the same: a store through a live writable
shared mapping changes them with no timestamp update.

A hashed path must open as a regular file, without waiting on a FIFO, and
the read covers exactly the length seen at open: a file that grows or
shrinks during the read gets no digest, so an endless append cannot hold a
hash open.

What brokkr doesn't repeat is a read within one observation. A lane listed
from its snapshot records the snapshot's digests as its inventory's executable
identities, in its runtime-index fingerprint and in its support fingerprint,
nextest lanes included. That's sound because the snapshot was read just before
the listings and is checked again after them, before the inventory is
accepted. A path the inventory names that the snapshot doesn't hold is
refused. Each libtest lane shares one digest per bin across its resolutions.
Each resolution supplies its own runtime index for listing, direct execution
and rebuild verification. A lane prepared at lane entry has no snapshot and
reads its files.

Snapshot workers and the shared permit pool use the logical parallelism
from the CPU snapshot, capped by `MAX_HASH_READERS` in
`src/test_runner/plan.rs`. Each plan hash takes a permit, including individual
reads and harness admission. All snapshot reads finish before the caller
lists a binary. Drift lines stay in path order. A stop during a recheck
interrupts the run. For each hash site, the run log reports files, bytes and
read time summed over readers in each phase.

### The plan record

brokkr writes the plan to `.brokkr/accounting/RUN_ID/plan.json`, under the
config dir, before the first test executes. An accounting ID uses a zero
prefix when the wall clock is before the Unix epoch. The run owns the
writer, and each lane tap keeps a handle to that run. Observations append
to `journal.jsonl` as they happen, one JSON line each. The journal keeps its
first write failure and reports it at close. The closing line completes
the observation frame for coverage and continuation replay. A journal
without that line has an incomplete observation frame, and the audit says
so. The watchdog marker stays armed through the check verdict seal.

A lane build-failure record can name the failed Cargo resolutions. The
reader assigns `build_failed` to unobserved executions in those resolutions.
Older records and focused rebuild failures apply to the whole lane.

A failure to open the record stops a complete claim before tests, with the
error on the console. A partial `check` and `brokkr test` write the cause to
the run log and go on without the record.

### Unpreparable lanes

A lane that can't be prepared, through a build failure or a refusal, is
recorded as unavailable, and preparation goes on with the rest, so every
refusal is reported in one run. A stop (an interrupt or the phase ceiling)
ends preparation at once.

Under a complete claim, either condition leaves an incomplete plan
(`plan_complete = false`), and the test phase doesn't run: a record taken
against an incomplete plan could certify nothing. `failed_phase` is then
`"prepare"`. The audit then says the test phase didn't run and how many
executions were held back. It doesn't reconcile an empty journal into
thousands of `unobserved` executions and unfinished doctest carriers.

Under a profile that doesn't certify, preparation records an unpreparable
lane as unavailable and holds its diagnostics. A serial lane can still run
through Cargo without an inventory (see "Inventory and certification").
Parallel, isolated and nextest lanes replay the held diagnostics. The
report receipt tells the verdict whether that replay reached the renderer.
Preparation keeps a short inventory marker for reports that already
include a build or listing transcript. For a phase whose individual
findings already printed, the phase identity supplies the failure summary.

### Direct lane entry

Before a lane that executes its binaries directly runs (parallel, isolated,
the nextest engine), brokkr hashes its snapshot again, with no cargo
invocation. If every file in it still holds the planned content, the lane runs
its prepared snapshot: the planned binaries under the envelope they were
listed with.

Rebuilding here would only ask whether building again changes anything. A
project whose build scripts rerun on every build answers yes even when nothing
changed: drift the lane never had, and on a complete claim a hard error. What
this check claims is that the lane's snapshotted executables matched the plan
immediately before it ran. Outside it are a test that replaces a support
binary while the lane runs, a detached process a build script left behind,
and a dylib in a link-search directory.

### Serial lane entry

A serial or doc-only lane runs `cargo test`, which builds before it runs
anything, so what it verifies is the build that executes. No build of its own
happens before it, and the lane enters cargo once. Its `cargo test` already
streams `--message-format=json`, and cargo writes its whole build stream,
`build-finished` last, before it spawns its first test runner.

The lane decodes artifact records as they arrive, but no `build-finished`
line ends the build stream. rustc's stdout (a proc macro, a wrapper) shares
it, and the record carries nothing that tells a copy from cargo's, so a
lookalike ahead of cargo's would cut the stream short. The stream ends at a
boundary instead:

- An authenticated shim connects as a test runner or a doctest rustdoc. It
  must be cargo's direct child and brokkr's own executable, and its hello
  must name either role. Cargo spawns either only after its build, so every
  build record is already in the stdout pipe. The drain marks the arrival
  first and only then polls the pipe afresh with no timeout. If that poll
  finds the pipe empty, every byte written before the arrival has been read.
  Nothing else writes until the verdict, since a gated shim holds its
  program.
- Nothing ever connects (a `--no-run` sweep, a doc-only lane with no
  doctests). Then a successful cargo's stdout reaching EOF on a line
  boundary ends the stream. The lane makes the comparison after the run,
  under its stop. A failed cargo, a read error or a cancelled drain leaves
  the gate pending, which the exit decides.

Cargo's terminator is its last build-phase write, so the last terminator read
decides. A stream with none, or with bytes after its last line feed, is
unverifiable. Lines after the boundary never amend the verdict.

The boundary proves cargo's test phase began only if no direct child execs
the shim during the build. A build script or wrapper that execs `$RUSTDOC
--test`, or a host runner set to the shim, connects early. Such a connection
broke a gated lane before as well: it waits on the build it is part of. Now
the drain ends the stream there. With no lookalike that is unverifiable, so
a non-certifying lane fails instead of being superseded. Only with a
lookalike already printed before it can a partial stream pass. The shim's
rehash of each admitted harness still catches a changed harness then, but
not later support or runtime facts.

The captured build-only readers (`cargo build` for support, `cargo test
--no-run` for inventories and nextest) have no writer after cargo's
terminator, so they take the last one and decode every line. A successful
record and valid artifacts permit the same comparison a rebuild would make
for that resolution:

- test executables by path and content hash, under the lane's target
  selectors
- the resolution's own runtime-index fingerprint. Each resolution is its own
  `cargo test`, so brokkr compares each build stream separately.
- the support executables, hashed again from their recorded descriptors

The harness shim waits for that verdict before answering direct cargo
children, including harnesses and rustdoc. The comparison reads live files,
which a test could change if it started early. A strict session then admits
only a clean build. A drifted, unverifiable or failed comparison refuses
every direct child of that resolution before any of its tests runs, and the
lane fails with the reason. A non-certifying session admits whatever the
verdict. A drift there supersedes
the lane, journaled the moment it is found, whether or not anything ever
connects.

A connection that waits 30s with the build stream not yet ended settles the gate as
unverified, and no later verdict overwrites it. A non-certifying lane is
superseded right then, before any connection is answered: the gate publishes
the expiry only once that record is written, so every other waiter is held
until then, and a build stream or verdict arriving meanwhile loses to it. A
stop or a closing session ends every wait, a settled gate included, and the
connection is refused in either mode, since a permissive shim would otherwise
run its program unverified. A reported hash error fails
the lane in either mode.

The barrier is per resolution: a package-mode lane's earlier resolutions have
run, each against its own verified build, when a later one is refused. A
worker compares the artifacts. The stdout drain waits for the result while
Cargo runs, under the phase watchdog, and drain cancellation abandons the
wait. At EOF the lane waits instead, and a stop abandons it. Whichever waits
records any drift before it settles the gate. The prepare build of
such a lane is the run's cargo-side argv exactly, `--tests` or not
(`serial_target_args`), so the two streams describe the same units.

The `build_packages` support builds run again first only when the lane's
snapshot shows a planned file changed, since `cargo test` never rebuilds a
support package outside its selection. A lane whose harnesses can't go
through the shim (see "When the shim can't be installed") has nothing to hold
its harnesses at, and takes the rebuild path.

### Rebuild path

The rebuild path applies when a file no longer matches, for a serial lane with
no shim, and for a lane prepared without a snapshot. The lane's support builds
and its shape are built again, re-uplifting the support binaries a later
lane's build may have replaced. Once **every** resolution of the lane is
rebuilt, brokkr checks three things against the plan:

- the test executables, by path **and** content hash
- the runtime-index fingerprint
- the support builds' executables

brokkr waits for every resolution because one resolution's build can rewrite
another's binary in place. A shape whose difference cargo doesn't hash into
the file name (an env var a build script reads) rebuilds the same path in
place, so only the content can show that the binary there is another shape's.

Under a complete claim any difference is a hard error for the lane,
"artifacts changed since the plan", never a silent re-plan. Nothing builds
between that check and a direct lane's launches. A run that certifies nothing
isn't refused for a plan that went stale. The lane runs what it builds now,
the journal records the lane as superseded, and its inventory reads
unavailable with the reason.

On a strict session, each serial harness is also hashed again at its shim
handshake, after the gate and immediately before it runs, and refused if it
isn't the planned content. The contents of link-search directories (a dylib a
build script dropped there) aren't verified, since no artifact stream names
them.

The lanes then **consume** the prepared selection. The parallel lane claims
slots from the plan's counts, the isolated lane runs the plan's cases, and the
engine lane executes the very `TestList` it was prepared with.

### Unattributable lane shapes

Two lane shapes can't be attributed, so a complete profile refuses them during
`prepare`, with the reason:

- a serial lane whose harness shim can't be installed (see "When the shim
  can't be installed")
- cargo-mediated parallelism (`test_threads` 0 or above 1), which shares one
  stream across tests and harnesses. Use `parallel = { budget = N }`, which
  runs the binaries concurrently and attributably.

The second is config-determined, so config load refuses it first, naming the
profile and entries (`docs/brokkr.toml.sweeps.md`). The `prepare` refusal
stays as the backstop. A profile that certifies nothing keeps both lane
shapes, and their inventory is unavailable.

### Execution accounting

The runners report what they see, typed, as they see it:

- each libtest record: suite started and finished, test started, test
  finished ok, failed or ignored, and libtest's own `test/timeout` slow
  warning
- how each stream ended
- each kill and why
- each directly launched process's exit
- every attribution failure

The runner knows no plan. The lane resolves each stream against its own plan,
by the executable a harness's handshake named or the binary a direct lane
launched, and journals the result. Text the runner synthesizes for display,
such as a dead suite's closure, is never evidence. Each expected execution
ends with one outcome:

| Outcome | Evidence |
|---|---|
| `passed` | a terminal `ok` for that execution |
| `failed` | a terminal `failed`; or an attributable execution failure: a spawn error, the crash of a one-test process |
| `timed_out` | this execution crossed its own deadline, attributed: a one-test process killed by any clock, or the per-test cap naming a watched in-flight test; any engine timeout |
| `interrupted` | started, no terminal, ended by a termination it didn't cause (the phase deadline, a sibling's timeout, fail-fast, an interrupt) or by a stream that ended without its terminal |
| `ignored` | an explicit ignored result |
| `unobserved` | expected, never started, never finished |

Possible details include `assertion`, `signal`, `spawn_error`,
`build_failed`, `per_test_deadline`, `run_deadline`, `phase_deadline`,
`sibling_timeout`, `fail_fast`, `stream_truncated`, `read_error`,
`interrupt`, `missing_terminal` or `engine_error`.

Accounting uses `assertion` for a libtest terminal `failed`. A nextest
stream carries a whole binary, so what happened to one test's process is
journaled with that test's terminal result (`ExecutionEnd`), not on the
stream:

- a signal nothing in the run sent: `failed`, detail `signal`
- a process that never started: `failed`, detail `spawn_error`
- a failed wait or output capture: `failed`, detail `read_error`
- a stop that killed it: `interrupted`, with that stop as the detail

A generic nextest failure has no detail.

Nextest sends SIGKILL for brokkr's zero-grace shutdown. Its finish event
reports the wait status without the sender, so an independent SIGKILL
reported during shutdown also reads as `interrupted`. The record keeps the
raw signal beside that judgement.

`reduce_record` reduces a journal record into a lane's outcome. Replay and
the nextest lane both use it, so a live lane verdict and the replayed one
come from the same reduction.

### Termination rules

Stops can overlap: a timeout keeps a lane from starting more tests, and an
interrupt then kills the ones still running. So two questions have two
answers:

- **What ended this execution?** The stop recorded for it: with its terminal
  result on the nextest lane, or as a kill on its stream on the libtest
  lanes.
- **Why did this execution never start?** The first stop on the record that
  covers its lane, whether it was the lane's or the run's. A lane records a
  stop as it begins, so record order is the order the stops happened in. A
  timeout that arrives after another stop began ends only its own test and
  records no lane stop.

Replay considers lane and run stops for a running test only up to the first
stream end or process exit. The same cutoff applies to open suites and
unclean exits. A recorded stream kill still explains its own stream even
when brokkr records the kill after the pipe closes, and a lane deadline
charged to one execution still explains that execution. brokkr always
records a kill of the serial lane's Cargo group after the harness pipe
closes, so it counts as a kill of the last harness that Cargo started.

An engine that fails can lose a running test without finishing it. That test
is `interrupted` with `engine_error`, whatever stop came first. An
interruption with no stop on the record has no detail.

Each kind of termination resolves the executions it touches:

- **Phase deadline**: a run failure. Active executions are `interrupted`,
  queued ones `unobserved`.
- **Per-test timeout**: the attributed execution is `timed_out`, and the test
  phase ends. Executions the timeout's stop kills are `interrupted`
  (`sibling_timeout`): the others in its process, the parallel lane's running
  siblings, and a fail-fast nextest lane's tests in flight. With
  `fail_fast = false` a nextest lane's tests in flight run on and keep their
  own results. Executions never started because of the timeout are
  `unobserved` (`sibling_timeout`). The deadline is charged to the
  execution, its test **in its binary**, never to a name. On the isolated lane, binary A's `tests::foo` timing out leaves
  binary B's queued `tests::foo` `unobserved`, not `timed_out`.
- **Idle, no-completion or wall** with no defensible identity: a run-level
  timeout (`run_deadline`), and the affected executions stay unresolved. No
  timed-out test is ever invented from a suspect.
- **Fail-fast**: every later lane the test phase would have attempted is
  recorded as stopped by it, so its executions are `unobserved` for a stated
  reason. A lane the selection excluded (`-p`, dedup, not applicable) expects
  nothing and gets no record, so it's never named as the stop's scope. The
  parallel lane's sibling cancellation, and the engine lane's, are recorded as
  what they are, never inferred from a signal status.
- **A stream brokkr stopped reading** (the drain grace ran out with something
  still holding the pipe) is told apart from one its writer closed and one a
  read error ended. The first marks its unfinished executions
  `stream_truncated`. A truncated stream also makes the accounting
  `incomplete`, as does a missing end on a stream that owes one. Test
  activity and process exits establish that a stream owes an end. So does
  attribution to a binary harness or a doctest, except for a doctest
  decline. An unread tail could contain a duplicate, an unplanned test or
  the suite total.
- **Stderr capture loss** is recorded separately. The runner logs the pipe
  failure or cutoff and preserves the test verdict from stdout and the
  process status. The accounting record is incomplete because diagnostics
  could be missing.

### Anomalies

Within one stream, these transitions are **anomalies**. Each fails the green
invariant, and none is ever deduplicated away:

- a duplicate start
- a start after a terminal
- a repeated terminal, even two identical `ok`s
- a record for a test the plan doesn't expect from that binary
- a suite starting inside an open suite
- a stream its writer closed with the suite still open and nothing recorded
  to explain it
- malformed records and lifecycle events outside a suite
- suite totals that disagree with the announced count or individual results
- libtest's slow-test warning (past 60s, under a 20s cap)
- test records on a stream the plan can't attribute
- an attribution error from the shim

Across streams there's one more: an execution reported by a second stream
(`duplicate_execution`, see "Identities"). A newly rejected libtest result
has no execution outcome. An older journal can retain an outcome from a
terminal record that lacked a start. Replay retains that result and records
the anomaly.

A test's identity on a stream is its **slot and name**. The slot is the suite
it was reported in, opened only by a valid suite start, so an overlapping
start keeps the open suite's slot; or outside any suite. The transitions above
are judged within one slot. Cargo's own stdout (`StreamSource::Cargo`) has one
binary's suite after another's, and two binaries may each hold a test of the
same name, so there a name may recur in a later slot. On a stream that has one
binary (a directly executed harness, an isolated one, an engine binary), the
same recurrence is that harness running the test twice (`name_across_slots`),
live and on replay. A lookup by name answers only when exactly one slot holds
it, finished or not. Replay treats an unattributed stream as cargo's; any test
record on one is already an anomaly.

### Test record lines

A protocol issue, attribution refusal or engine failure can fail a verdict.
A signal fails it independently of any red test unless the runner recorded
a kill. A harness's red test can explain its nonzero exit code, and any red
test can explain cargo's exit code. The cargo, parallel and isolated lanes
print each remaining cause as a `test record:` line alongside any red tests.

An exit line names tests left unfinished. Cargo's nonzero exit code is
reported only when no harness stream explains the failure. A run with no
test activity has its own report. `brokkr test` uses the same record lines
and reports a signal or an unexplained nonzero exit in cargo's words when
it has the process status or cargo's exit diagnostic.

A serial sweep requires a typed `Pass` and a successful cargo exit. The
sweep checks validated suite summaries and terminal records for a zero-test
run. For a pass, a stream with test activity or a recorded process exit must reach EOF. A drain cancellation or
read error on any observation stream blocks a pass, even before the first
test record. A doctest decline opens no pipe and owes no EOF.

Serial success totals for passed and ignored tests come from terminal
observations. The filtered-out count comes from the validated JSON summary.

### The green invariant

**The green invariant** holds when all of these do:

- the accounting status is `complete` (see "Accounting status")
- every recorded lane verdict is `Pass`
- every expected execution `passed`
- no termination is on the record
- every planned doctest carrier completed (see "Doctest accounting")

`interrupted` fails it, and so does `ignored`, since an expected execution is
one the lane promised to run. A recorded termination fails it even when every
execution had already passed: a stopped run isn't a gate. A test phase that
went green but violates the invariant is a hard failure of the check, with
every execution that didn't pass listed.

A fired ceiling exits 124, an interrupt 130, and other failures exit
non-zero. The verdict samples the stop state before it writes the result.
A ceiling or interrupt after the audit can fail the run even when every
phase returned success.

### Accounting status

The accounting status is one of three values:

- **`complete`**: every expected execution has a resolved outcome and nothing
  anomalous was seen. The record is whole, which on a failed run is all it
  says.
- **`incomplete`**: anything is unresolved, the plan is incomplete, the
  journal was cut short, or a stream was truncated.
- **`violated`**: an anomaly makes the record untrustworthy.

The audit checks the journal's run ID against the plan. It rejects evidence
outside the run frame and checks lane lifetimes in current journals. Legacy
journals can lack lane start records. The audit streams both journal formats
in two passes so supersession applies even to observations recorded earlier.
Legacy replay accepts records that predate the current byte limits. A failed
lane finish vetoes certification even when its recorded tests pass.

A fired phase or whole-run ceiling starts a worker with that run's journal
handle. It claims the open `watchdog.stop` file and writes a one-byte marker.
Claim and write confirmation share a marker mutex held only for the state
changes. Opening accounting arms the marker before publishing the plan
and observation frame. If the worker arrives before the file is available,
the opener attempts the pending write as soon as it arms the marker.

The foreground mirrors a published deadline when finishing the observation
frame. A later deadline uses the same marker, which stays armed during
replay and post-test phases. Sealing a check verdict attempts the write
when the clock has expired. Replay uses a written marker to recover the
run-wide `phase_deadline` termination, including after the observation frame
is complete.

The writer retries on `EINTR` and reports a failed write on the forced error
channel. A blocked marker write can miss the backstop exit. If the worker
claims the marker but observation close cannot confirm the write, the audit
reports that uncertainty.

Every journal record ends with its newline. The reader reports a trailing
segment without a newline as a journal error and skips parsing it.

### Doctest accounting

**Doctests** have their own block. It records what the rustdoc streams said
(passed, failed, ignored) and, per planned doctest carrier, whether it
completed and how many rustdoc streams it presented. Doctests can't be
enumerated, so there's no inventory (`unavailable`) and no accounting
(`unknown`), never reported as zero.

A planned carrier selects doctests through `doc_only`, through a forwarded
`--doc` on a serial lane, or through Cargo's default selection. Outside a
complete claim, `[test] doctests = true` enables that default for serial
lanes. A Cargo target selector suppresses the default doctest pass. A
positional Cargo test name only filters it, so rustdoc still runs and the
lane stays a carrier. Preparation skips the binary prebuild for a
doctest-only invocation because Cargo rejects `--doc --no-run`.

On a strict session, only a carrier's rustdoc may connect. brokkr journals
each rustdoc stream with its Cargo resolution. For configured `doc_only`
and forwarded `--doc` invocations, every resolution in the attempt owes a
stream, even for a library with `doctest = false`. For a derived carrier or
an inline doctest pass, `DocFacts` requires a stream only if a selected
member's `doctestable_library` has `doctest` on. An example with crate type
`rlib` never counts. The plan records only the resolutions that owe a stream
in `doc_required`.

A carrier **completed** when all of these hold:

- its lane finished with nothing recorded stopping it
- every rustdoc stream it presented was closed by its writer, with its suite
  closed
- every resolution it owed presented at least one stream of its own

One package's stream never stands in for another's. That's the one floor that
tells "ran" from "never ran"; how many more streams there should have been
isn't knowable.

The obligation comes from `cargo metadata`, never from the harnesses the build
produced: a target with `doctest = true` of crate type `lib`, `rlib` or
`proc-macro`, over the members each resolution selects. `[lib] test` and
`doctest` are independent, so a library harness neither implies doctests nor
is implied by them.

A carrier that didn't complete fails certification, the green invariant,
though it moves no binary accounting count, which is scoped to enumerable
binary tests. A failing doctest fails the test verdict through its cargo
status. The block names, per carrier, the owed resolutions that presented
nothing (`missing`) and the libraries a derived carrier declined
(`declined`, see "Rustdoc handshake"). A decline is policy evidence, journaled
as its own record, never a stream the carrier must close, and never counted
toward what it owes.

### Inventory and certification

Inventory and certification are separate. Preparation produces two products,
kept apart in code (`LaneInputs::certifying` is a different switch from
preparing at all):

- **The execution inventory**: the selected executions, the binary each lives
  in, a content hash (xxh3) of every test executable, and the journal the
  lane's observations go to. brokkr prepares it for **every enumerable lane of
  every run** (serial, parallel, isolated, nextest) before its first test
  executes, and for `brokkr test` (see "brokkr test"). The whole invocation is
  prepared up front, so a timeout in one binary can name the tests of the
  binaries and lanes after it. Doctests aren't enumerable and stay outside
  it.
- **The policy universe**: every test of each required shape, exclusions and
  dead filters. It exists only under `certifies = "complete"`, whose claim it
  is.

A run that certifies nothing therefore keeps the execution modes a complete
claim refuses, and says what that costs. A serial lane under cargo-mediated
parallelism (`test_threads` other than 1), or with no harness shim, can't be
attributed to binaries. Its inventory is **unavailable**, with the reason, and
no execution is invented for it. The only test names it can offer are the
suspects its shared stream blamed at a stop, listed as such, with no binary.

A binary that answers no libtest `--list` is kept as **unenumerable**, with
the reason. Its lane's inventory is `partial`, and the tests in it are outside
the inventory the way doctests are. If an unlisted binary's shared stream
names a test at a stop, the report lists that name under the partial lane as a
suspect, with no binary, as for an unavailable lane.

### Which binaries are listed

Which binaries preparation executes with `--list` follows what listed them
before preparation existed. The parallel and isolated lanes, a
complete profile's serial lanes, and its policy universe list **every** binary
by executing it, a `harness = false` target included. A custom harness that
answers with a valid libtest listing (libtest-mimic and its kin) is enumerated,
and its tests run like any other. One that doesn't fails the lane or the
enumeration cleanly ("did not produce a complete libtest listing"), never
contributing an empty set.

Nextest lists binaries through its own terse protocol. It accepts zero rows
without a closing tally. A custom harness that exits successfully with no
output for both listings looks empty. On a partial run, if that's the only
binary and no filter excludes anything, the lane can pass without running
tests. Complete claims also check the policy universe with brokkr's decoder.

Outside nextest, check inventory and focused discovery share a UTF-8 listing decoder.
A JSON listing opens with `suite/discovery` and closes with
`suite/completed`. The decoder requires a unique name and boolean ignore
flag on each entry. It checks the final test, benchmark, total and ignored
counts against the decoded entries.

Check also understands text listings from custom harnesses. Each closing
test and benchmark tally must match the rows since the previous tally.
Check requests JSON first and retries with plain `--list` when the harness
explicitly rejects a JSON option before emitting stdout. Focused discovery
requires JSON. Both commands report a timeout ahead of incomplete pipe
capture, then check the exit status and decode the finished capture.

The one added exposure is a **serial lane under a partial profile**, which
runs its binaries only through cargo and still has an inventory. There, a
`harness = false` target is recognised from its package manifest, the same
classification `brokkr test` uses to leave such targets out of a focused run.
It is **never executed** to ask, since it's arbitrary code that may ignore
`--list` and run its real workload. It's kept as unenumerable with the reason,
and cargo runs it as usual. A manifest that can't be read leaves the same
unknown, and the binary is likewise not run.

### Preparation failures outside a complete claim

A lane that fails to prepare outside a complete claim is a lane with no
inventory rather than a refusal. Its failure is recorded, not retried: what
preparation printed is held back for the log. When the lane's turn comes, a
serial lane runs through cargo as usual, while a parallel, isolated or nextest
lane, which needs a selection to execute, reports the recorded failure instead
of preparing again. Preparing again would execute every binary's `--list` a
second time in one invocation.

The one re-preparation left is a lane whose inventory went stale because
another lane's build replaced an artifact after a *successful* preparation.
The shim stays permissive: the plan attributes the harness streams, it doesn't
fail closed.

### Preparation cost

On a partial check, preparing a serial lane costs, on top of the lane itself:

- the lane's `build_packages` support builds, twice: the warm-up, then the
  no-op authoritative build
- one `cargo metadata`
- two `cargo test --no-run` builds per cargo resolution, for the same reason
- two `--list` executions of every listable binary: the selection, then the
  ignored-only subset
- a content hash of every executable at the snapshot, just before the
  listings, and again after them

When the lane's turn comes and the harness shim is attached, the snapshot is
hashed again. The support builds rerun only when it no longer holds, and the
lane's own `cargo test` build is held to the plan from its stream, every
executable hashed once more. Without the shim, the lane takes the rebuild path
instead: the support builds and the same `--no-run` build run again, and every
executable is hashed again before the lane's own `cargo test`. That rerun is a
no-op build when nothing changed, and a support-bin re-uplift when another
lane's build replaced one. Every run writes a record.

### Ignored tests

Whether a lane runs `#[ignore]`d tests (`--include-ignored` or `--ignored`) is
resolved from the lane's **complete** launch argv: the sweep's own libtest
args and whatever was forwarded after `--`. `brokkr check -- -- --ignored`
lists ignored tests only, and they are expected to run. Resolving from the
sweep's args alone would read "exclude" and drop every one of them from the
inventory.

The ignored-only listing replaces the lane's ignore mode with `--ignored`. A
flag-shaped operand stays with its option, so `--skip --ignored` keeps
skipping the name `--ignored` rather than losing its operand.

When the test phase ends, brokkr closes each journal that opened
successfully. A journal without its closing record remains incomplete.

### Retention

The current run reads its own journal for reconciliation. Older records
stay available for inspection. Opening a new record reserves a slot for
it and enough bytes for its full write limits. Retention then fits older
runs into the remaining count and byte budget, newest first. Brokkr reports
inspection and removal failures.

A plan stores each lane's pairs grouped by binary to avoid repeating the
package ID for every test.

### brokkr test

`brokkr test NAME` prepares the same way. Every sweep is built and its
harnesses discovered before the first test runs. Then one lane per sweep and
`-N` iteration records the matched executions in its journal. A doc-only
sweep's lane expects nothing. A timeout, a watchdog kill or an interrupt
prints the same report as a `check` run.

A doc-only sweep over a package with no library rustdoc can test is excluded
in the run's selection, as a sweep whose test targets the package lacks is.
Deciding it there, from metadata, keeps the sweep's support builds from
running and lets `--timeout` stand, which only an attempted doc-only sweep
refuses. An operand that selects no member is left to cargo.

One Cargo stderr adapter classifies launch banners, build completion,
failure wrappers, process exits and backtrace hints. Its fixtures cover
coloured and plain banners, verbose rustdoc launches, and target paths
under both `deps` and build-script output directories. The stderr forwarder
ends compile filtering at a launch banner and keeps `Doc-tests` visible.
The build timer uses the same `Finished` classification.

To classify a doc-only failure, brokkr requests a JSON `build-finished`
record from cargo. It suppresses cargo's machine records on stdout through
that record and keeps rendered compiler diagnostics on stderr. If cargo exits unsuccessfully without a build status,
a launch banner or test activity, brokkr falls back to stderr error
diagnostics. Cargo can fail before it emits a build status. If the build
succeeded or the runner observed test activity, but no launch banner
arrived, brokkr recovers filtered diagnostic blocks from the capture. They
go to the run log and also print on failure. Cargo and rustdoc share stderr,
so the recovered blocks can include compiler diagnostics.

Preparing every sweep up front must not let one sweep's build stand in for
another's. Two feature sweeps sharing a `build_packages` executable would
otherwise run the first sweep's tests against the second sweep's CLI. So each
sweep is built **again** immediately before it runs: its support builds, then
its test build, a no-op that re-uplifts its support binaries. The rebuild is
held to the sweep's prepared record: build environment and arguments,
harness content, runtime index, support executables, and each matched
harness's reconstructed working directory and environment. Preparation
hashes the artifacts after the last build and before running listing code.
Both commands require valid support artifact records and a successful Cargo
build status before recording support executables. If the rebuild fails,
the journal records each planned iteration's build failure. Replay gives
the executions it blocked the `unobserved` outcome with `build_failed`
detail. A doc-only build failure gets the same lane record, with no
individual doctests to account for.

If it differs, the plan is superseded, as a partial `check` lane's is:

- the sweep is prepared anew and runs what is built now
- its lanes are journaled as superseded, so the report reads that inventory
  as unavailable, with the reason, instead of reading its observations against
  a selection it didn't run
- the log says so

The cost per sweep, on top of the sweep itself, is:

- one extra run of each of its support builds
- one extra `cargo test --no-run` build: a no-op rebuild when nothing changed,
  which re-reads the whole artifact stream
- a full content hash of **every test executable the build produced**, once
  when the sweep is prepared and once more at the recheck. That covers all of
  them, not only the harnesses holding a match, `harness = false` targets
  included
- for a focused direct launch, a fresh read of Cargo config, package
  metadata and loader paths to reconstruct the launch environment

On a package with large harnesses, the hashing is read time proportional to
their total size, paid twice per sweep.

Test processes use the original executable and support paths. Loader search
directories can reference shared libraries outside Cargo's artifact stream.
The recheck verifies the launch inputs brokkr can reconstruct at sweep entry.
Launches exec those paths, so a later rename can change what a subsequent
launch executes, including the first launch after a drifted sweep's
rediscovery and every `-N` repeat. The writer can be an outside process or a
child brokkr launched, including a test or listing run compiling under the
hold it inherits. Executing the descriptor that supplied the hash would pin
only that inode, not in-place writes, support binaries or shared libraries,
and would change `AT_EXECFN` and can change or break a script interpreter's
filename argument.

## Parallel allocator rationale

The parallel lane's allocator weighs serial cost and claims proportionally for
reasons measured on real trees. Keep these constraints when changing it.

**Serial cost, specifically not wall time.** Storing each binary's measured
wall time oscillates. Wall time is a function of the slots the allocator
granted: a binary given a generous share finishes fast, is weighted cheap, is
starved next run, and becomes the pole again. Measured at a fixed budget on a
warm machine, that was a clean two-cycle. The pole alternated between the same
two binaries, the sweep swung between 13.8s and 19.5s, and the claim spread
collapsed run over run (1-7, 1-6, 1-4, 1-3) rather than converging.

Left running, the loop reached `1-1`, every binary at the floor. It took 55.8s
against a baseline of about 50s for not fanning out at all, so its terminal
state lost to the thing the lane exists to beat, while still reporting
success. Serial cost has no direct dependence on the grant, though contention
under a wider grant can still move a test's own duration. Wall time conflates
what is measured with what was chosen. It's what you want to know, and for
exactly that reason not what you may feed back.

**Per test, not per binary.** A binary's cost depends on which of its tests a
run executes. One record per binary was overwritten by whichever selection
ran last. A plain check that left out a binary's `#[ignore]`d socket tests
recorded it as cheap, and the next gate starved its real pole, 1m05s against
33s. Summing per-name records over the executed names stops a selection from
overwriting the costs of tests it left out. Overlapping selections still
update shared names, under whatever contention their run had. Keep the merge
per name: a run must never write a name it didn't complete.

**No useful-slot cap.** The allocator once capped a claim at
`ceil(serial / slowest_test)`, read off `wall = max(serial / k, slowest)`.
That identity is a lower bound on a binary's wall time, not its value, so the
cap withheld slots that helped. Four tests of 10, 6, 6 and 6 seconds cap at
three slots, which take 12s, against 10s on four. An exact list-scheduling
simulation was weighed and declined. It's valid only when the dispatch order
is known for every grant and selection, and nothing establishes that: a
nightly `#![test_runner]` crate keeps the default manifest harness and can
dispatch in any order. Shuffle and fail-fast change the model too. The
simulation would also have cut a binary alone in its plan below slots nobody
else could use. The cap's original reason was the collapse under wall-time
feedback, which serial cost had already removed.

**What advisory means.** History never decides which tests are selected or
how a result is judged. But the allocation does reach the verdict through the
test phase's time ceiling: a stale estimate that under-grants a binary can
lengthen the phase into a timeout. Don't describe the store as unable to
cause a wrong result.

**Proportional claims, not test counts.** Taking as many slots as a binary has
tests, capped at the budget, silently defeats the lane on the workspaces that
need it most. Any binary holding at least `budget` tests claims the whole pool
and runs alone. A workspace whose binaries each hold more tests than the
budget then can't fan out at any sane setting. Overlapping two of them would
need a budget above their test counts, which is hundreds in flight: the
mistake the budget exists to make unspellable. It fails green too. On a
35-binary tree, eight fat binaries serialized at the full budget each and the
sweep reported success.

**The cache-domain default** is well defined on every vendor, but what it
*names* differs:

- **AMD Zen**: an L3 domain is a CCX, commonly a whole CCD of 6 or 8 cores,
  and a real boundary, since cross-CCD traffic leaves the die.
- **Intel**: there's no CCD, and L3 is shared across the ring or mesh, often
  across the socket.
- **Intel hybrid parts** (Alder Lake and later): P-cores and E-cores share
  the L3 and both are counted. That's honest for a cache-sharing question and
  slightly optimistic for a throughput one; sysfs exposes no portable
  core-class field, so the alternative would be guessing.

The count uses the CPUs in the selected L3 domain that the calling thread may
run on, so affinity can make it a subset on either vendor.
