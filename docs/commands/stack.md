# brokkr stack

`brokkr stack` brings a project's development stack up and down with one
command: its setup steps, its servers in order, and the restarts that go
together. A stack is declared in `brokkr.toml` (`brokkr man config stack`),
and each of its servers is an ordinary `brokkr serve` generation with the
same supervisor, log, stop and bench-lock (`brokkr man serve`). This page
covers the commands, what each operation does, optional members, the
listing, the guarantees, the files and the refusals.

The command has seven forms:

```text
brokkr stack                        # list every stack, all projects
brokkr stack up NAME                # start, heal or restart afresh
brokkr stack restart NAME [MEMBER]  # the whole stack, or one member
brokkr stack start NAME MEMBER      # turn an optional member on
brokkr stack down STACK             # stop everything, release the names
brokkr stack stop STACK MEMBER      # stop one member and its dependents
brokkr stack forget STACK OPID      # account for a sandbox's once steps
```

`up`, `restart` and `start` take the global lock and need the project's
config, like `brokkr serve TARGET`. The listing, `down`, `stop` and `forget` take no global lock and
need no config: they work from what the stack recorded when it started, and
proceed when `brokkr.toml` fails to load. A broken `brokkr.toml` or a
deleted checkout therefore can't strand a running stack.

## Selecting a stack

`up`, `restart` and `start` take a stack name from this project's
`brokkr.toml`.
`down`, `stop` and `forget` take a STACK selector, one of:

- **`NAME`**: the stack of that name at this project's state root, the
  directory holding `brokkr.toml`. When the config doesn't load, brokkr
  looks for `brokkr.toml` the same way and uses its directory.
- **`key:KEY`**: the stack the listing shows with `[key:KEY]`, from any
  directory. A key is the stack name and a digest of its state root.

A selector naming a stack nothing knows of reports it not up and changes
nothing.

## Bringing a stack up

`brokkr stack up NAME` builds what the stack needs and starts it. What it
does depends on the stack's recorded state:

- **Not up**: a full startup. Every once step runs and every serve that
  isn't optional starts, each after the members it starts after.
- **Up, with the declaration unchanged**: a heal. brokkr starts every
  default serve member that isn't serving, or isn't ready when it declares
  `ready`, and every member that restarts with one of those. Once steps
  don't run again, and a member already serving outside that set is left
  alone. An optional member is never healed, even after a crash. With
  nothing to heal, `up` reports every default member up.
- **Up, with a changed declaration**: refused. Restart the whole stack to
  apply the new one.
- **A startup that never completed**: brokkr says so, stops everything the
  stack started and runs a fresh full startup, once steps included, whatever
  the declaration.

The declaration a running stack is compared with covers each member's
program selection, profile, features, rustflags, peers, args, env,
private variables, readiness, grace, kill mode, edges and whether it is
optional, as they resolve. It excludes executable bytes, the environment
you run brokkr in and the files a member reads. Restart the member to pick
up a rebuilt binary or an edited input file.

Each launch is built by the command that makes it, from that command's
environment as `brokkr man run` describes, so members started by different
commands can see different values. A variable a member claims in
`env_private` is filtered out of every other member's launch and their
peers' (`brokkr man config stack`).

A full startup runs in this order:

1. Check that every serve name of the stack, optional ones included, is the
   stack's to reserve. Build and probe every Cargo program and peer the
   startup launches, once per combination of target, profile, features
   and rustflags.
2. Prepare every serve generation, unpublished.
3. Stop the old instance's serves, in reverse startup order.
4. Record the new instance, then go forward in startup order: run each once
   step to completion, or publish and start each serve and wait for it to
   report spawned, or ready when it declares `ready`.
5. Check every server it started is still up, then record the startup as
   complete.

Before step 1, every operation stops what an interrupted one left: serves
it started but never recorded as committed. After that, a build or prepare
failure stops nothing, and the serves that were up stay up. A failure from
step 3 on stops what this operation started and records the failure, which
the listing shows. Nothing is rolled back, and the next `up` heals or
starts afresh. When brokkr can't confirm the final record reached the disk,
it reports the error and leaves the new serves running: they were just
found up, and the next operation settles them.

## Restarting

`brokkr stack restart NAME` stops everything and runs a full startup, once
steps included, even when the declaration is unchanged. Optional members it
stopped stay off.

`brokkr stack restart NAME MEMBER` replaces serve `MEMBER` and every member
that restarts with it, transitively. Every replacement is prepared before any
of them stops. It refuses on any of these:

- the declaration changed since the stack started
- the last startup never completed
- `MEMBER` is a once step, which only a whole restart runs again
- `MEMBER` is optional and isn't serving, ready when it declares `ready`:
  only `start` turns one on
- a member the set starts after, outside the set, isn't up

The last check runs before anything stops and again before each start.
Whether an optional member is serving is checked once, before anything
stops, so one that exits after the check is still replaced.

## Optional members

A serve member declared `optional = true` stays off until you start it. A
startup reserves its name, so no plain serve or other stack can take it,
but doesn't build or launch it. Nothing may start after or restart with an
optional member, and it has no `restarts_with` of its own, so what starting,
stopping or restarting it replaces or stops is that member alone, and no
other member's restart reaches it. Like every operation, each of those
first stops what an interrupted operation left, which may be other members.

`brokkr stack start NAME MEMBER` turns optional member `MEMBER` on. It
needs a stack whose startup completed with the declaration `brokkr.toml`
holds now. What it finds decides what it does:

- **Serving**: nothing; it reports the member up. Its prerequisites aren't
  checked, since nothing launches.
- **Off, or its server has exited**: every member `MEMBER` starts after must
  be up. It builds `MEMBER`, launches it and waits for it as a member
  restart does, and runs no once step.
- **Serving but its ready mark is gone**, or a generation it can't judge:
  refused, since it may be a live server. Inspect it and stop it with
  `brokkr stack stop`.

A started optional member stays up through a heal and a restart of another
member, even of one it starts after. `brokkr stack stop NAME MEMBER` turns
it off again and keeps its name reserved. A whole restart and `down` stop it
with the rest, and a whole restart leaves it off. A start that fails, or that
Ctrl-C interrupts before it records the member started, stops the member, as
for any member. One killed outright leaves a generation the next operation
stops. The member may have run, and done work, before that. One interrupted
after that record leaves the member up.

## Stopping

`brokkr stack down STACK` stops every member in reverse startup order and
releases the stack's serve names. If another operation on the stack is
running, `down` asks it to stop and waits: a running once step is stopped,
SIGTERM to its process group and SIGKILL 5 seconds later. A build or probe
in progress isn't interrupted, so `down` can wait for one to finish.

`brokkr stack stop STACK MEMBER` stops serve `MEMBER` and every member that
restarts with it, in reverse startup order. The stack keeps their names
reserved, and the next `up` heals them, except an optional member, which
stays off until `start`. Unlike `down`, it waits for an
operation in progress instead of cancelling it, even a once step that never
exits; use `down` then.

`brokkr serve --stop` refuses a stack member unless you name its exact
generation as `id:TOKEN`. The refusal gives the `stack stop` and `stack down`
commands for its stack. `id:TOKEN` stops that one generation and nothing
that restarts with it; the next `up` starts it again, or for an optional
member, the next `start`.

## Forgetting once steps

A once step launched in another PID namespace, typically from a sandbox
that has since exited, can be swept only by an operation run where it
started, or cleared after a reboot. While it stays recorded no new instance
starts and `down` can't finish. The listing and those refusals say, per
operation, what resolves it: the next operation's sweep, an operation run
where it started, or, for an established foreign namespace, `brokkr stack
forget key:KEY OPID`. That accounts for every once step of operation `OPID`
on your word that their processes are gone. It refuses:

- while an operation holds the stack; it never waits and cancels nothing
- unless the record is established to come from another PID namespace of
  this boot, as for `brokkr serve --stop id:TOKEN --forget` (`brokkr man
  serve`). The next operation sweeps one from this namespace itself
- when the command itself carries `BROKKR_STACK_OP` of that operation, or a
  search from here finds a process that does
- with a stack name, when the record found under its key names another
  root or stack

Unlike the other lifecycle commands, it isn't refused just for running
under another operation of the same stack: it never waits for or cancels
one, and only that exact operation id vetoes it.

It changes only that entry. It doesn't start an operation, sweep, settle
or clear the interrupted operation's record, so a refusal changes nothing.
If the entry is written but the write can't be confirmed durable, it
reports that error with the change already made.
The instance, its tokens and any failed replacement stay for the next
`up`, `restart` or `down` to reconcile, which may then reclaim the
instance's pinned peer files and run once steps again.

## Listing stacks

Bare `brokkr stack` lists every stack of this user, in every project. Bare
`brokkr serve` lists the same stacks, then the plain serves. Each stack
shows:

- its project and name, its `[key:KEY]` selector, and whether its startup
  completed (`started`, though members may be stopped since), never
  completed, or it has no instance
- whether an operation holds the stack, with the last operation recorded,
  which may be the one before the holder
- its state root
- the last failed replacement and its error, until a later replacement
  succeeds
- once steps whose processes are not yet accounted for, by operation id,
  with the `stack forget` command for one from another PID namespace
- each member in startup order: a serve's generation line as `brokkr serve`
  prints it, or `down`; an optional serve with no generation as `off`, with
  the `stack start` command once the startup completed, run from the stack's
  root; a once step as
  `done`, or `startup incomplete` when the startup that ran it never
  completed

A stack member's generation is listed by its full `id:TOKEN`, the only
selector `brokkr serve --stop` accepts for it. A generation a stack
recorded but never committed shows as `uncommitted`.
A generation tagged with the stack that no record names shows as
`unaccounted`, under its stack. The next operation on the stack stops both.
One the record names under another instance or member shows as
`conflicting`: the next operation refuses until you stop it with `brokkr
serve --stop id:TOKEN`.
Listing reads only: it takes no lock, signals nothing and retires nothing.

## Guarantees

A stack orchestrates serves; each server keeps every guarantee of `brokkr
man serve`. On top of that:

- While a stack is up it reserves its serve members' names, even while a
  member is stopped or an optional one is off, until `down`. A plain `brokkr serve` of a reserved name
  refuses, and so does a stack start of a name a plain serve or another
  stack holds.
- Measurements refuse while any member's generation is outstanding, as for
  any serve. A stack with every member stopped blocks nothing.
- `up`, `restart`, `start`, `down` or `stop` run by one of the stack's own
  once steps or servers refuses: `down` from inside a step would wait on itself.
  Listing is allowed.
- A killed `up` or `restart` leaves a record the next operation settles: it
  stops generations that were started but never committed, and kills any
  once step process still marked with the killed operation. An operation
  from an earlier boot is cleared. One launched in another PID namespace,
  or whose processes can't be read, stays recorded, and while any does, no
  new instance starts and `down` can't finish. `brokkr stack forget`
  resolves one from another PID namespace (Forgetting once steps).

Some things are not guaranteed:

- Once steps run at least once per startup, not exactly once: an
  interrupted startup runs them again.
- A member's prerequisites are checked when it starts. Stopping one with
  `brokkr serve --stop id:TOKEN` afterwards isn't noticed.
- An `up` waiting for the global lock can start the stack again right after
  a `down` finishes.
- A once step that starts after a serve without `ready` can run before the
  server is listening.
- A once step's process that drops `BROKKR_STACK_OP` from its environment,
  becomes unreadable in `/proc` or leaves the PID namespace escapes cleanup,
  as for a serve's `BROKKR_SERVE`.

## Once steps

A once step runs under the stack operation's hold, from the stack's own
snapshot of a Cargo program, never through `cargo run`, so nothing rebuilds
it as it starts. A Cargo program that needs a configured runner is refused
in a stack. A command program is looked up on the `PATH` of its final
environment, from the project root.

Each peer a once step takes gets a stable copy for the stack instance's life,
under `.brokkr/stack/STACK/INSTANCE/MEMBER/peer-N/` in the state root.
`{peer:TARGET}` and `BROKKR_WITH_ARTIFACT` name that copy, so a config the
step writes can keep naming it. `BROKKR_WITH_EXE` is a launcher that lives
only while the step runs. The step also gets the variables that say how each
peer was built (`brokkr man run with`). Members that share a build get the
same facts. With several peers the keys get a `_N` suffix, as for `brokkr run`.

Every process of a once step has `BROKKR_STACK_OP` set to the operation's
ID. A step that exits 0 still fails if any process carrying it survives
the cleanup after the step. A once step can call brokkr commands that take
no lock; one that takes the lock refuses, since the step runs under the
stack's hold.

## Files

A stack keeps its state in two places:

- `~/.brokkr/stacks/`: per stack, `KEY.lock`, the operation lock, never
  removed; `KEY.state`, the record of the instance, its members, their
  generations and the last failure, replaced atomically; and
  `KEY.cancel.OPID`, a request to cancel one operation. The record keeps
  its own copy of the stack's members and edges, which is why `down` and
  `stop` need no config.
- `.brokkr/stack/STACK/INSTANCE/` under the state root: the once steps'
  peer copies, removed when the instance is taken down or replaced.

A serve member's generation directory, log and peer copies are its serve's,
under `.brokkr/serve/` (`brokkr man serve`).

## Refusals

These are the refusals you are most likely to meet:

| Refusal | Cause | Fix |
|---|---|---|
| `stack NAME is running a different declaration than brokkr.toml now holds` | The stack's config changed since it started | Run `brokkr stack restart NAME` |
| `stack NAME never completed its startup` | A member restart on a failed startup | Run `brokkr stack up NAME` |
| `member MEMBER of stack NAME is a once step` | Restarting or stopping a once step alone | Restart the whole stack |
| `optional member MEMBER of stack NAME is off` | `restart` named an optional member that isn't serving | Run `brokkr stack start NAME MEMBER` |
| `member MEMBER of stack NAME is not optional` | `start` named a default member | Run `brokkr stack up NAME` |
| `member MEMBER starts after OTHER, which is not up` | A prerequisite outside the replacement is down | Bring it up first, or run `brokkr stack up NAME` |
| `... is a member of stack NAME` | `brokkr serve --stop` named a stack member | Use the `brokkr stack` command the refusal gives |
| `no stack has key KEY` | No record or serve names that key | Copy the key from `brokkr stack` |
| `this process runs under an operation on stack NAME` | A once step ran a stack command on its own stack | Don't change a stack from inside it |

## Exit statuses

Every form exits 0 on success and 1 on failure. An operation interrupted by
`down` or Ctrl-C exits 130.
