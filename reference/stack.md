# How stacks are built

This page records how development stacks are built and the decisions that
constrain changes to them: the shape, the state, the operations, ownership
and the CLI. Using them is in `docs/commands/stack.md` and the `stack`
section of `docs/brokkr.toml.md`. Read this before changing `src/stack.rs`,
`src/stack/` or the stack parts of `src/serve.rs`.

## Shape

A stack is an orchestration layer over ordinary serve generations. Each
server stays a plain serve with its own supervisor, grace, log, carrier
cleanup and bench-lock. The stack owns the graph, the running instance's
membership and the lifecycle operations. The application owns the meaning
and reversibility of its setup steps.

These shapes were weighed and passed over:

- **A project-written seed script**: no listing, stop or replace
  integration, and every project reinvents it.
- **One supervisor for the whole graph**: it pays off only for continuous
  enforcement, which nothing asks for, and its single carrier token makes
  selective cleanup harder.
- **Run programs registering serves**: still needs all the state below,
  with the graph kept in imperative scripts.
- **Reconciling by launch fingerprint**, restarting only what changed:
  unsound, since brokkr can't know a member's inputs. A mock that is
  `python3` running a script that execs another binary, or an edited config
  file, never shows in the executable, args or env.

Out of scope: file watching and restart on crash, continuous enforcement of
dependency health, rollback of application state, merging an edited graph
into a running instance, and general lock delegation for scripts.

## Plan and digest

`config::stacks` validates `[stack]` at load; `stack::resolve` resolves one
stack into a `Plan` on demand, without a console. Per member the plan has
the program selection after `command.SUB` on the fixed args plus the
member's, the effective profile, features and rustflags, and the peers in
slot order. The plan separates fixed args from the member's args because
only the latter expand `{peer:TARGET}`. It also records the env
unexpanded, its `env_private` claims and the variables every other member
claims (`env_excluded`), and the kind with defaults applied.

The `PlanDigest` is a versioned, length-prefixed xxh3-128 over exactly that
resolved declaration, prerequisites taken as `after` together with
`restarts_with`, so a redundant `after` doesn't move it. An optional serve
is its own kind tag rather than a new field, so a declaration without one
keeps the digest it had before optional members existed. A plan that claims
no private variable and sets no `kill_mode = "mixed"` is encoded as v2,
byte for byte what it was before either existed; one that does is v3, which
adds each member's claims and each serve's kill mode. A Cargo launch with
features or rustflags has a distinct tag and encodes both lists in order.
The exclusions follow from the claims, so the digest omits them. It also
omits startup order, executable bytes, the inherited environment and input
files. The record stores the digest and its own projection of the plan.

Settled at load: member `env` refuses every `BROKKR_` key; `{peer:TARGET}`
names a with target of the member's own selection, chosen on the args as
written; two stacks may declare the same serve identity, which ownership
arbitrates live; a private variable has one owner in its stack, no other
member's `env` assigns it, and it is neither a `BROKKR_` nor a jobserver
name, since a once step gets those back after filtering.

Exclusion applies per launch, to copies: the server or step's base and each
peer's own record are filtered before the member's env is added, and a
command member's before its executable is looked up on the final `PATH`.
The probe cache `Builds` shares between members is never filtered, so the
result does not depend on launch order. Every stack serve's supervisor is
spawned without any of the stack's claimed names, the owner's included,
since the supervisor starts its server from the saved environment.

## State

The per-user store is `~/.brokkr/stacks/` (`stack::state`). A slot is a
state root plus a stack name. Its file key is the stack name and an xxh3-128
of the root as its components spell it (serve's `Path` equality) and the
name; the record stores both and is refused as a collision when they don't
derive its key.

- `KEY.lock` is an OFD lock on a stable file, never renamed or removed: a
  lock on an atomically replaced file splits into two locks on two inodes.
  Whether an operation runs is decided by the lock alone, never by the
  recorded operation a killed holder leaves stale. A reader probes it with
  `F_OFD_GETLK` and never creates it (`Store::probe_existing`).
- `KEY.state` is replaced durably, only by the lock holder. It has the
  instance (id, digest, `completed`, members with kind, edges, the optional
  flag, omitted when false, and planned and published tokens), the current operation, the last failed
  replacement, and `launches`, operation id to process scope, for once
  steps not yet accounted for.
- `KEY.cancel.OPID` addresses one operation, so a late request never
  cancels the next.

Acquisition reads the record, inherits a stale operation as interrupted,
sweeps cancel requests and stale write stages, durably publishes a fresh
operation id, then recovers `launches`. Every read syncs the directory
after reading; a write whose directory sync failed poisons the guard.
Tokens move only through `plan`, `commit` and `forget`; an instance with an
outstanding token or launch can't be replaced or retired. A corrupt record
is an error, never absent, since absence would release reservations.
An acquirer that knows no project keeps the stored project label.

## Operations

`stack::ops` holds `up`, `restart`, `start`, `down` and `stop_member`.
`up`, `restart` and `start` hold the global lock, then the stack lock. `down` and member stop
take the stack lock only, so a wedged once step or an unrelated check never
blocks them; `down` cancels each operation it sees holding the slot, never
another down. Every operation first refuses a caller under the same stack:
a once step (it carries `BROKKR_STACK_OP`) or one of the stack's servers
(its `BROKKR_SERVE` generation is tagged with the slot).

Settling runs first in every acquirer, after member validation: a recorded
token no registry entry names is forgotten once that absence is durable; a
token whose intent names another slot, instance or member refuses; tagged
generations no record names, then planned ones in reverse order, are
stopped. Published generations are stopped only with their replacement set.

Replacement is one shape for a startup, heal, member restart, member start
and whole restart:

1. Refuse while once steps are unaccounted for, if a new instance starts.
2. Check prerequisites outside the set, and ownership of every identity it
   claims: the set's, or for a new instance every serve in the plan, since
   an optional one is reserved without a prepare that would check it.
3. Build and probe each combination of target, profile, features and
   rustflags once (`once::Builds`). Prepare every serve generation
   unpublished, tagged with the instance id. For a new instance, mint
   that id here.
4. Check for a cancel and recheck prerequisites.
5. Stop the old generations in reverse recorded order, forgetting each.
6. For a new instance, retire the old one with its pins and begin it.
7. Forward in plan order, each step after a cancel check and a
   prerequisite check: run a once step, or plan, publish and await a serve.
8. Recheck every launched generation and check for cancellation again.
   In one update, `Guard::commit` publishes every planned token and clears
   the last failed replacement. For startup the same update sets `completed`
   and requires one published generation per default serve and none for an
   optional one.

The controller keeps a signal guard from before step 5 through failure
cleanup. Detached supervisors survive Ctrl-C, so the controller checks for
shutdown alongside the operation's cancel request and stops its launches
on interruption.

A failure after step 5 stops what the operation launched, forgets what it
could account for and records the failed replacement: bounded, observable
partial failure, never rollback. A commit visible but not confirmed durable
stops nothing, since every launched generation was just found up.

`up` on an incomplete instance starts afresh whatever the digest: that
startup certified nothing, and teardown uses the recorded graph only. Heal
treats a serve as up only if it is serving with a known server and, when it
awaits ready text, its ready mark is present; one that can't be inspected
refuses. A member restart or stop names a serve; a once step is replayed
only by a whole restart.

An optional serve is a leaf the startup set leaves out: no edge names it
and it has no restart edges, so the startup set stays closed under
prerequisites and no restart closure crosses it. A heal skips it in any
state, so a crashed watcher isn't relaunched behind the operator's back.
`start` replaces it as a member set of one, only on a completed instance of
the current digest. Its decision rests on `serve::observe`: a committed
generation passed its ready wait and a supervisor never returns to
starting, so after commit `Unhealthy` means its server is gone or exiting,
which the stop path accounts for. `Unready`, serving with the ready mark
missing, is a live server whose evidence was lost, and refuses rather than
being stopped. A member restart of one requires `Healthy`, judged once
before disruption, so it never turns one on that it found off.

Accepted residuals: a member stop waits behind any holder, a wedged once
step included, since only down cancels; build and probe waits don't observe
a cancel;
prerequisite checks hold only when they run; an `up` queued on the global
lock can start after a `down`; a once step after a serve without ready text
can race it; once steps have no exactly-once guarantee.

## Once steps

`stack::once` launches a once step under the hold from a verified snapshot,
never through `cargo run`, which can rebuild at launch; a configured Cargo
runner is refused. A command step is looked up on the `PATH` of its final
environment from the project root. Each peer slot is pinned per instance at
`.brokkr/stack/STACK/INSTANCE/MEMBER/peer-N/`, created exclusively and
synced, and removed when the instance retires; launchers live for the step.

Every step process carries `BROKKR_STACK_OP` under serve's carrier
contract. No pid handle is recorded: `launches` is written durably before
the spawn (refused where this process can't census its own table), and only
a clean census in its scope retires an entry. Every acquirer sweeps each
entry from its scope: an earlier boot retires it, the same boot and
namespace sweeps its carriers (this process's family exempt) and retires it
only on a Known, empty census, and any other scope keeps it.
`begin_instance`, `retire_instance` and record removal refuse while any
entry remains. After every step its group and
carriers are killed; anything unaccounted fails the step. Cancel is checked
before the spawn and on every supervisor tick.

## Ownership

`stack::ownership::admit` is the one admission rule for every serve start,
called decisively from `serve::prepare` under the hold with the final name,
and earlier only to refuse before building. A start is admitted only if no
other slot reserves the identity, every outstanding generation of it is the
requester's own (plain for plain, the same slot of any instance for a
stack), and no outstanding registry entry has an unreadable intent.
Records are read lock-free with `Store::claims_at`: safe because every
claim-adding start holds the global lock and down, member stop and settle
only release. An untrusted record is scoped by its file key.

## CLI

`stack::cli` wires the operations. `up`, `restart` and `start` run under the
dispatch hold. `StackCmd::reads_no_config` names every mode explicitly, so
a new one has to choose. The listing, `down`, `stop` and `forget` are
dispatched before any state root,
project state, lock or log, and bootstrap ignores a config load error for
exactly those modes, so a deleted checkout or a broken config can't strand
a stack. Their selector is a name at the state root (detection's, or the
rediscovered `brokkr.toml` directory when the config doesn't load) or
`key:KEY`, resolved against validated records and then against keys derived
from tagged registry intents, so a slot whose record is gone stays
reachable; a key whose lock is held with no record yet waits for the
holder to publish. A name with no lock file, no record and no tagged
intent is reported not up without acquiring, since lock files are never
removed. Bootstrap still attempts to load the config; those modes only
tolerate its failure.

`serve --stop` never hands a selector to the stack: the stack would resolve
the member again under its lock and could stop a replacement the stop never
selected. It refuses a stack member unless given the exact `id:TOKEN`.

The listing reads the records before the registry, joins recorded tokens to
registry entries by token, and counts a generation as a member's only when
its intent names the same root, stack, instance and member, as settling
judges it; an entry that fails that check is grouped where its own intent
places it. The lock probe says an operation holds a slot, not which, so the
recorded operation is shown as the last recorded. A stack member's
generation is listed by its full token, the only `serve --stop` selector
accepted for it. Once steps show done only for a
completed instance: the record has no per-step evidence.
