# Stacks: one command for a project's development stack

Design for brokkr#257, agreed in a spar. Landed slices are noted in their
sections; the CLI is not yet implemented.

## Shape

A stack is an orchestration layer over ordinary serve generations. Each
daemon stays a plain serve with today's guarantees: its own supervisor,
grace, log, carrier cleanup and bench-lock. The stack owns the graph, the
running instance's membership and the lifecycle operations. The application
owns the meaning and reversibility of its setup steps.

Rejected shapes:

- A project-written seed script (status quo): no listing, stop or replace
  integration, reinvented per project.
- One supervisor for the whole graph: only pays off for continuous
  enforcement, which nothing asks for, and its single carrier token makes
  selective cleanup harder.
- Letting run programs register serves: still needs every piece of state
  below, with the graph kept in imperative scripts.
- Reconciling by launch fingerprint (restart only what changed): unsound.
  brokkr cannot know a member's inputs. natle's mail mock is `python3`
  running a script that execs another binary, and config edits never show
  in the executable, args or env.

Inspiration: systemd (ordering, restart edges, oneshot units), process-compose
and compose (readiness conditions, completed-successfully setup steps), Nix
store paths and image digests (immutable artifact handoff).

## Config

```toml
[stack.dev.layout]
program = "layout"
kind = "once"
args = ["dev"]

[stack.dev.mail-mock]
program = "mail-mock"
kind = "serve"
after = ["layout"]
ready = "saehrimnir: readiness sentinel written:"

[stack.dev.actionsd]
program = "actionsd"
kind = "serve"
restarts_with = ["mail-mock"]

[stack.dev.backfill]
program = "mailsource"
kind = "once"
args = ["once"]
after = ["actionsd"]
```

- Members reference `[program.NAME]` entries and never redefine them. Keys:
  `program`, `kind` (`serve` or `once`), `args`, `env`, `after`, `ready`,
  `ready_timeout`, `grace` (serve only), `restarts_with` (serve to serve
  only).
- `after` orders startup. The condition follows the predecessor's kind: a
  once member must have completed successfully, a serve member must be ready
  if it declares `ready`, otherwise started.
- `restarts_with` implies `after`, propagates transitively, and restarts each
  dependent at most once in a diamond. The combined graph must be acyclic,
  checked at load.
- The member name is the serve identity, flat in (state root, name). Several
  members may serve one program with different args.
- `{peer:TARGET}` in a member's `env` or `args` expands only to that member's
  own peer slot, as the peer's artifact snapshot path. No member can name
  another member's generation path, since that path dies with its
  generation. Templates live only in the member's own `args` and `env`
  values, never in `[program]` fixed args or a command argv. `command.SUB`
  is selected once, on the arguments as written before expansion.
- `[stack]` is a plain reserved section. No host bears the name, so it has
  no hostname fallback.

Landed (config slice): `src/config_parts/stacks.rs` validates at load,
`src/stack.rs` resolves the plan and digest on demand. Member and stack names
are serve names without a leading hyphen. Member `env` refuses every
`BROKKR_` key. Two stacks may declare the same serve identity; ownership
arbitrates it live, not the load.

Open for later slices:
- serve takes one `with` peer today; a member needs a slot per peer.
- a serve member's `{peer:TARGET}` must name its generation's own pinned
  peer, as a once step's names its instance pin.

## State

Per user, beside the serve registry, in `~/.brokkr/stacks/`. The stack owns
identities across generations and must survive losing the checkout. KEY is an
unambiguous encoding of serve's state-root identity plus the stack name. The
record stores the original root and name in native path bytes and is checked
against them when read.

- `KEY.lock`: the operation lock, a stable file never renamed or removed.
  A lock on an atomically replaced record splits into two locks on two
  inodes.
- `KEY.state`: atomically replaced. It holds:
  - the instance id
  - the resolved plan digest
  - the reserved member identities
  - planned and published tokens
  - `completed`
  - the current operation
  - the last failed replacement, kept apart from the last operation
- `KEY.cancel.OPID`: a cancel request addressed to one operation, so a late
  request for one operation never cancels the next.

Each member intent carries the stack key and instance id. A planned token is
written to the state before its intent is published, so a killed controller
never leaves a member the stack cannot find.

The plan digest covers the resolved declaration:
- program selection, after `command.SUB` resolution on fixed args plus member args
- fixed args, effective profile, peer selection
- member env declarations, readiness, grace, edges
- once declarations

It excludes executable bytes, the inherited environment and input files.

Executable links, launch files and logs stay in the project's serve
generation directories.

Landed (state slice): `src/stack/state.rs`, with the OFD byte lock shared
in `src/ofd_lock.rs`. Settled there:
- KEY is the stack name and an xxh3-128 of the root (re-collected from its
  components, matching serve's `Path` equality) and name; the record is
  verified against both.
- The lock is an OFD lock; running-ness is decided by the lock only, never
  by the recorded operation, which a killed holder leaves stale.
- A canceller addresses the stack slot, not an instance: it cancels each
  operation it sees holding the lock, never another down, until it
  acquires. The listing's selector is a stack selector.
- Every read syncs the directory after reading. A write whose directory
  sync failed poisons its guard.
- Serve tokens move only through plan, commit and forget; an instance with
  an outstanding token cannot be replaced or retired, and completing a
  startup requires one published generation per serve.

Landed (once slice): `src/stack/once.rs`. Settled there:
- A Cargo step is built and probed per recipe (target, profile) once per
  operation (`once::Builds`, for ops to reuse for serves), the probe
  refusing a configured runner, and its snapshot is executed directly. A
  command step is looked up on the `PATH` of its final environment from
  the project root.
- The plan keeps the program's fixed args apart from the member's: only
  the member's expand. The digest is `brokkr.stack-plan.v2`.
- Each peer slot is pinned per instance at
  `.brokkr/stack/<stack>/<instance>/<member>/peer-N/`, created exclusively
  and synced; `{peer:TARGET}` and `BROKKR_WITH_ARTIFACT` name the pin, the
  `BROKKR_WITH_EXE` launcher lives only for the step. Member env applies to
  the peer's launch too. Other instances' pins are swept when a step pins
  with every launch accounted for; retire should remove its own.
- Ownership under serve's carrier contract: every step process carries
  `BROKKR_STACK_OP=<operation id>`. No pid handle: the record's `launches`
  maps an operation id to the process scope it launched in, written durably
  before the spawn (refused where this process cannot census its own
  table). After every step, however it ended, its group and carriers are
  killed, and only a clean census retires the entry; otherwise the step
  fails. Every acquirer sweeps each entry from its scope (earlier boot:
  retired; here: Family-exempt sweep, retired only if Known and empty;
  elsewhere: kept). `begin_instance`, `retire_instance` and record removal
  refuse while any entry remains. The direct child also dies with its
  controller.
- Cancel is checked before spawn and on every supervisor tick; it sends
  one SIGTERM to the group, SIGKILL after the grace. A failed cancel read
  stops the step.
- `Store::refuse_descendant` refuses a lifecycle command carrying the
  slot's current or unaccounted operation id; ops call it before any
  acquisition or cancel write.

## Instances and completion

Every full startup gets a fresh instance id, including a full restart with an
unchanged plan. `completed` certifies that one startup:

- Preparation failing leaves the old instance authoritative.
- During shutdown the old membership and graph stay recorded until its
  generations are accounted for.
- The new instance is committed with `completed = false` before its first
  once step runs.
- `completed = true` is set only when the whole startup succeeds.

## Operations

- **up**: takes the global lock, then the stack lock.
  - No instance: full startup.
  - Matching digest and `completed`: heal. Start the missing members and
    their restart closure. Once steps are not replayed. A whole instance is
    a no-op that reports state. Heal leaves alone any serving member
    outside the restart closure.
  - `completed = false`: say so, stop every affiliated generation and run a
    fresh full startup with once steps replayed.
  - Digest mismatch: refuse and name restart.
- **restart**, global lock then stack lock.
  - Whole stack: stop everything, then a full startup.
  - One member: replace it and its restart closure. This refuses on:
    - a digest mismatch
    - an incomplete instance
    - a prerequisite outside the replacement set that is not ready under its
      recorded generation
  - Prerequisites are checked before anything stops and again at each launch.
- **down**, stack lock only, so a wedged once step or an unrelated check never
  blocks it.
  - If an operation holds the lock, write its cancel request and wait. The
    request reaches the tracked-child wait, so a running once step is
    stopped.
  - Until the holder has published its OPID, keep retrying the lock and the
    discovery of the current operation.
  - Then reconcile planned tokens with affiliated registry intents, stop in
    reverse order and retire the state.
  - down resolves from recorded state, not the current config, so a broken
    `brokkr.toml` or a deleted checkout cannot strand a stack. Listing shows
    a global stack selector for that path.
- **Member stop** propagates through the restart closure. `--stop id:TOKEN`
  keeps today's meaning as the escape hatch.
- **Replacement** runs in four steps:
  1. Compute the stop set before the first stop.
  2. Prepare every new generation.
  3. Stop the old generations in reverse order, along the old graph.
  4. Start the new ones forward, along the new graph.

  On failure, stop what this operation started. Promise preparation before
  disruption and bounded, observable partial failure, never rollback.
- **Ownership**: the instance reserves its member identities while a member
  is absent, until the instance retires.
  - A plain serve start of a reserved identity refuses in preflight.
  - So does a stack start of a plain serve's identity.
  - Every operation that acquires an identity holds the global lock, so no
    extra allocation lock is needed.
  - An instance with no outstanding generations imposes no bench-lock.
- A stack lifecycle command from a descendant of an operation on the same
  stack refuses. The descendant is recognized through the inherited hold and
  an operation env key.
- Once steps run under the hold by launching a verified snapshot directly,
  never through the `cargo run` path, which can rebuild at launch. A once
  step that needs a configured Cargo runner is refused in a stack. A once
  step can call unlocked brokkr commands; locked ones refuse under the
  inherited capability.
- Member `env` additions go through the reserved-key policy and cannot
  override:
  - `BROKKR_SERVE`
  - the operation key
  - the hold capability
  - the launch cohort
  - generated peer bindings
- Readiness is persisted durably, so an interrupted start is not taken as
  ready. Today the registry records only Supervising, Serving and Ended.
- Peers are deduplicated per build recipe, not per program name. Each
  consumer still gets its own peer slot and launcher, since the launch plan
  embeds the owning token and environment.

Landed (operations slice): `src/stack/ops.rs` (`up`, `restart`, `down`,
`stop_member`, not yet reachable from the CLI). Settled there:
- Serve start is two phases, `serve::prepare` (unpublished generation,
  dropped by removing its directory) and `Pending::launch`; plain serve
  composes them around its replacement stop. A stack prepares every member
  before it stops anything.
- A generation's peer slot N is `with/N/`. A serve member takes every peer
  (keys suffixed `_N` when several, as for run); plain serve still refuses
  more than one at its CLI. `{peer:TARGET}` names the generation's own slot.
  Member env reaches the server and each peer's own record. Serve args stay
  UTF-8, since the intent records them as strings.
- The intent carries `stack = {stack, instance}`; the member is its name.
- Tokens stay planned until the replacement commits: `Guard::commit`
  publishes them all and, for a startup, sets `completed` in one update.
  `promote` and `complete` are gone. A commit visible but not confirmed
  durable stops nothing: its generations were just found up, and a crash
  restores the planned record, which the next settle stops. Old
  generations stop with a cancel check before each. `begin_instance` takes an id minted
  before preparation, so prepared generations carry it.
- Settling, by every acquirer: a recorded token with no registry entry is
  forgotten only after the registry directory is synced (observe absent,
  sync, forget, also after every stop); a recorded token whose intent names
  another slot, instance or member refuses; tagged but unrecorded
  generations, then planned ones in reverse recorded order, are stopped.
  Published generations are stopped only with their replacement set.
- up on an incomplete instance starts afresh whatever the digest: the old
  startup certified nothing and teardown uses the recorded graph only. A
  whole restart killed before the old instance is retired leaves it for
  heal.
- Heal treats a serve member as up only if its generation is serving with a
  known server and, when it awaits ready text, its ready mark is verified
  present; one that cannot be inspected refuses the operation.
- Prerequisites are checked before disruption, after preparation and before
  every forward step, once steps included, against what this operation
  launched and finished.
- A once member cannot be restarted or stopped alone.
- A server of the stack (its `BROKKR_SERVE` generation tagged with the
  slot) is refused like a once step's descendant.

Landed (ownership slice): `src/stack/ownership.rs`, one admission rule
called decisively from `serve::prepare` under the hold with the final name,
and before any build from plain serve (when the name is known) and from a
stack replacement's step 2. Settled there:
- A start is admitted only if no other slot reserves the identity, every
  outstanding generation of it is the requester's own (plain for plain,
  the same slot, any instance, for a stack), and no outstanding registry
  entry has an unreadable intent: that one blocks every start, as it blocks
  every measurement, since a missing checkout means no other evidence can
  scope it.
- Stack records are read lock-free with `Store::claims_at`; the store is
  opened, never created. A record that cannot be trusted is scoped by its
  file key (stack prefix, recomputed digest for the asked root); a
  misplaced record implicates its key's root and its own.
- A plain start stops exactly the generations admission returned
  (`stop_replaced` is gone); a stack stops its recorded ones.

Open for the CLI slice:
- `brokkr serve --stop NAME` can still stop a stack member by name; the
  next settle forgets it and a heal restarts it.

## Accepted residuals

- Build and probe waits do not observe a cancel, so a down can wait for
  them.
- Prerequisite checks are point in time: `serve --stop id:TOKEN` can take a
  prerequisite down right after one passes.

- An `up` queued on the global lock can start a fresh instance after a
  `down` finishes.
- A once step that depends on a serve without ready text can hang.
- Once steps have no exactly-once guarantee.
- A once-step process that drops `BROKKR_STACK_OP`, becomes unreadable or
  leaves the PID namespace escapes the census, as under serve's contract.

## Out of scope

- File watching and automatic restart on crash.
- Continuous enforcement of dependency health.
- Rollback of application state.
- Merging an edited graph into a running instance.
- A general lock delegation mechanism for scripts.

## Consumer side (natle)

natle reads `[svg] renderer` only from TOML. It needs a development-layout
way to take the path from `BROKKR_WITH_ARTIFACT`, keeping the deployed `/usr`
restriction. With `[program.actionsd] with = ["natle-svg"]`, that alone
removes the hand-made link, even under plain `brokkr serve actionsd`.
