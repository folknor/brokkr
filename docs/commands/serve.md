# brokkr serve

`brokkr serve` runs a long-lived dev server in the background without holding
the global lock: a geocoder answering queries, a tile server, an API under
test. The client tools, checks and builds that talk to it or work beside it
can run meanwhile. It is available in any Rust project, with or without a
`brokkr.toml`. This page covers starting a serve, the bench-lock it imposes,
listing and stopping, what is guaranteed, its files and its exit statuses.

The command has three forms:

```text
brokkr serve                       # list the live serves, all projects
brokkr serve TARGET|PROGRAM [build flags] [--name NAME]
             [--ready TEXT [--ready-timeout SECS]]
             [--grace SECS] [--kill-mode group|mixed]
             [-- ARGS...]                   # start (or replace) one
brokkr serve --stop [WHICH]        # stop one
```

`brokkr run` holds the lock for its program's whole life. That is right for a
program that finishes and wrong for one that serves: every brokkr command in
every project would wait for the server to stop, including a client that is
itself a `brokkr run`. `serve` splits the build stage, which holds the lock,
from the serving stage, which doesn't.

## Starting a serve

`brokkr serve TARGET` takes the lock as `run` does and builds `TARGET` with
`run`'s build flags (a command program, below, builds nothing):

- `--debug`, `--release` and `--profile`
- `--features`, `--all-features` and `--no-default-features`
- `--commit REF`
- the `--with TARGET` family, which passes the peer launcher in
  `BROKKR_WITH_EXE`, its raw snapshot in `BROKKR_WITH_ARTIFACT` and how it
  was built in the other `BROKKR_WITH_` variables (see `brokkr man run with`)

`TARGET` can name a `[program.NAME]` table, which resolves as it does for
`run`: its bin, its `args` ahead of the ones after `--`, and the build
settings in `brokkr man run programs`. The same conflicts apply. A plain serve
takes at most one peer, so it refuses a program whose `with` list has more
than one target. A stack's serve member takes every peer its program
declares, with the `_N` keys `brokkr run` uses for several (see
`brokkr man stack`).

A command program (`command = [...]` in its table) has nothing to build.
brokkr resolves its executable as `run` does: a name with a slash from the
project root, a bare name on `PATH`. A missing executable is refused before
anything is published. The server runs that file in place, not a copy, with
the invoking environment, from the project root, with its `args` ahead of
the ones after `--`. The build flags are refused as they are for `run`;
`--name`, `--ready`, `--grace` and everything below apply unchanged. Since
nothing is linked into the generation, replacing or removing the installed
executable affects a running or restarted serve as it would any process.

For a Cargo target, brokkr snapshots the executables and probes their launch environments
before it starts the serve (see How a program is launched in
`brokkr man run`). With a peer, brokkr builds the peer first, then the
server, then probes each in the same order. The generation directory holds
the executable links, copies of libraries and the private launch files. A later
build, or a clean, leaves them usable.

Under `cargo run`, the library search path names cargo's build output
directories. A server may first load a library from there long after another
build has replaced it. So brokkr copies those directories into the generation, and
the saved search path names the copies in the same order:

- A directory where a build script puts its output is copied whole, so a library
  that finds others relative to itself still does.
- Of a profile's own directory, such as `target/debug`, brokkr copies the shared
  libraries at its top. The rest of it is every program and crate built there.
- A directory that is missing at the start stays empty for the server.

A path the program has built in isn't covered. With a peer or in a stack, brokkr
copies a program's libraries as soon as that program is built, before it builds
the next.

Under `--commit`, the generation records the worktree slots the
server and peer were built in, and while the generation is outstanding,
brokkr keeps each one: retention skips it, `brokkr clean --worktrees` keeps
it with a warning, and a stale replacement of that slot refuses. The refusal
names the serve and its `--stop id:` form. Only deletion is held off: a
rebuild in the same slot, or `cargo clean` reaching its target dir, still
changes the files. A plain serve started inside a worktree checkout records
nothing.

The detached supervisor starts the server directly with the saved
environment. The saved file follows the assignment rules in How a program
is launched in `brokkr man run`. A command program's saved
environment is the invoking one, put through the same removals. brokkr
removes hold, test-run, sidecar and
harness ownership keys from both the supervisor's environment and the
saved server and peer environments, including any a launch addition would
set. The supervisor's environment and the saved one also omit jobserver
variables (`MAKEFLAGS`, `MFLAGS` and `CARGO_MAKEFLAGS`), because the server
outlives the make job whose tokens they name.

The peer launcher's merge works against the saved environment (see `--with`
in `brokkr man run`). brokkr adds the generation's `BROKKR_SERVE` token to
the server and the peer. With `--with`, brokkr adds the peer paths to the
server's environment.
Everything after `--` goes to the server. It runs from the live build root,
or the project root for a command program, with stdin closed. The supervisor merges both output streams into the log
described under Files. brokkr prints the server's PID and the log path,
releases the lock and returns. The serve lives until it stops or exits.

A serve's identity is its project's state root plus its name. The state root
is where `brokkr.toml` lives, or the working directory without one. The name
is the program's name for a configured program and the target's executable
name otherwise, unless `--name NAME` gives another, so you can serve one
target twice, say two datasets on two ports. A `--name` is 1 to 64 ASCII
letters, digits, `-` or `_`, checked before anything is built.

Starting an identity that is already served replaces it. brokkr prepares the
new generation's executable links, launch files and `log.status` before
asking the live one to stop. After that stop succeeds, brokkr publishes and
launches the new generation. Its supervisor creates `log` before starting
the server and refuses anything already at that name, so a failure there
comes after the old serve has stopped. Serves of different identities run side by side. If
both want the same port, the second server reports the clash in its log.

A running stack (`[stack.NAME.MEMBER]` in `brokkr.toml`, started with
`brokkr stack up`, see `brokkr man stack`) reserves the identity of each of
its serve members until the stack is taken down, even while that member is
stopped. A plain start of a reserved identity refuses,
as does one that would replace a stack member's generation; a stack start
likewise refuses an identity a plain serve or another stack holds. A live
serve whose registry entry has an unreadable intent refuses every start,
since what it holds is unknown, until it is cleared. The check runs before
anything is built when the name is known, and again before anything stops.

Without `--ready`, the start returns once the supervisor reports the server
spawned. brokkr allows 15 seconds to publish the generation and receive that
report. `--ready TEXT` then waits under the lock for non-empty text in the
server's output, up to `--ready-timeout` seconds (default 60). Use
`--ready 'Listening on'`, for example, for a server that says so once its
socket is bound.

If the server exits first or the wait runs out, the start fails and stops
what it started. It prints the last 20 lines, using up to 64 KiB each of
server output and supervisor diagnostics. If cleanup fails, brokkr reports
the generation's full stop token. A server that buffers its output may
print its ready line late or never.

A stop while the start still holds the lock takes the starting server down.
That covers `brokkr kill` in the serve's project and Ctrl-C. `brokkr kill
--hard` takes it down too, since the supervisor is still a descendant of the
command.

A served program, one whose environment has `BROKKR_SERVE`, can't start
another serve: that serve's work would leave the serve that owns it.

## Bench-lock

A live serve holds no lock, so other commands run. The rule is the
bench-lock: every measurement refuses while any serve is outstanding, because
a serving process perturbs what is measured. A measurement is any of:

- `brokkr bench NAME` (not `--dry-run` or `--test`), refused before its
  preflight launches anything
- `brokkr crit TARGET` sampling into a baseline (`--compare` and
  `--baselines` sample nothing)

brokkr checks for serves where the measurement starts, under its hold. No
serve can start inside that hold, so the answer stays true for the whole
measurement. The refusal names the live serves and how to stop them.

Other commands that take the lock, such as `check`, warn once about
outstanding serves or a registry read failure and proceed.

An application's own exclusions are its own: a writer of the store a server
serves, such as an ingest into it, takes the application's lock, not
brokkr's.

## Listing and stopping

Bare `brokkr serve` lists every outstanding serve of this user, in every
project. It lists every stack first, each with its members grouped under it
as `brokkr stack` shows them, then the plain serves. Each serve shows:

- the project and name, and the stack it belongs to
- a short ID, or `id:TOKEN` for corrupt entries and ambiguous short IDs
- whether it is serving, and the server's PID. A serve started with
  `--ready` also shows `ready` or `not ready`, read from its generation's
  `ready` mark (see Files), so readiness stays known after the start that
  waited for it has returned or died
- the target, or a command program's executable, and its age when the
  wall-clock readings are available
- the state root and the log

`brokkr lock` names the live serves after the lock holder and the queue, and
`brokkr lock --full` prints the same liveness summary for each. They inspect the registry and carriers without taking the global
lock, signalling processes or retiring entries.

`brokkr serve --stop` stops the current project's one live serve. It refuses,
listing them, when the project has none or several. `--stop WHICH` stops the
serve named WHICH in the current project, or the one in any project whose
token starts with WHICH (four characters at least). A full token that
matches a live serve takes precedence over a name. Other ambiguous matches
list the full tokens. `--stop id:TOKEN` looks up that generation directly,
even when its token is also a serve name. An expired `id:TOKEN` reports no
match and skips the registry listing.

A stack member is stopped through its stack, which also stops the members
that restart with it. `--stop` refuses a stack member and names the `brokkr
stack stop` and `brokkr stack down` commands for it, unless you give its
exact `id:TOKEN`, which stops that generation alone. The stack's next `up`
starts it again.

A stop takes no lock. It resolves WHICH once, to one generation, and acts on
that generation only, so a stop racing a replacement never stops the
replacement.

A stop sends the supervisor SIGTERM through a verified pidfd. The supervisor
then does this:

1. Sends the server's process group SIGTERM, or under `--kill-mode mixed`
   at the start the server alone.
2. Waits up to the serve's grace for the server to exit (`--grace SECS` at
   the start, default 5). The grace must fit in an unsigned 64-bit
   millisecond count.
3. Attempts group SIGKILL, at once if the server exited sooner, and reaps
   the server. If waiting fails, group delivery requires a pidfd known to
   name the server and kernel support for signalling the group through it.
4. SIGKILLs any process still carrying the serve's token, and exits.

`--kill-mode mixed` is for a server that drains on SIGTERM: it stops taking
work, lets the work it has finish and exits, and some of that work runs in
child processes in its group, which a group SIGTERM would kill mid-way. Its
children then keep running until it exits or the grace ends, and step 3
SIGKILLs whatever of the group is left at that point, as it does by default.
The server's exit ends the wait, so a server that exits before its children
finish still has them killed. The default, `group`, is what every serve
started without the flag gets, and the mode is recorded with the
generation, so a stop or replacement applies the one it started with.

brokkr SIGKILLs a supervisor that still holds ownership after the grace
plus 10 seconds, which takes the server with it. The stop also allows up to
5 seconds for a starting supervisor to publish its identity, up to 3 seconds
to confirm release after SIGKILL, and time for carrier cleanup and
retirement. The waits share one budget of the grace plus 23 seconds.
Filesystem and process-table calls can take longer. A supervisor ignores a
repeated SIGTERM, so two stops never turn a graceful shutdown into a kill.
When the supervisor still holds ownership, stop reports any pidfd verification
or signal failure. When carriers remain, it reports a sample of their PIDs
and any delivery failures.

`brokkr kill` doesn't stop a serve. Once its start has returned, a serve
isn't the lock holder, and kill cancels commands. Kill lists its scope's live
serves as left running, each with the `brokkr serve --stop id:TOKEN` that stops
it (`brokkr man hygiene`).

## Guarantees

While a serve's supervisor runs, every measurement refuses, strictly. The
supervisor keeps the serve's ownership lock through three cleanup steps:

- attempts to reap the server
- attempts to SIGKILL the server's process group
- a sweep of the processes still carrying the serve's token (SIGKILL, then a
  rescan)

What that sweep couldn't see or finish is left to the cleanup below.

Once the supervisor is gone, because it exited or something SIGKILLed it,
the serve stays outstanding and measurements keep refusing until a scan finds
none of its processes left. A measurement's check and `brokkr clean` sweep
released generations. Stop and replacement sweep only the generations they
select. A sweep SIGKILLs surviving processes it finds and retires the
generation once none remain.

That cleanup is best effort. It rests on a contract the served program keeps:
every process of a served program keeps `BROKKR_SERVE` in its environment,
stays readable in `/proc` (not made undumpable) and stays in the PID
namespace the serve started in. A process that breaks the contract escapes
the cleanup. A scan that finds none is repeated once before the generation
retires, which narrows the window for a process forked in the instant a scan
passes its parent without closing it; a failure on the repeat keeps the serve
outstanding.

brokkr never judges some serves gone. A serve recorded in another PID
namespace than the reader's, or whose recorded scope this reader can't
compare with its own, blocks measurement until you stop it from where it
started.

When that is no longer possible, typically because the sandbox it started
in has exited, `brokkr serve --stop id:TOKEN --forget` retires it on your
word that its processes are gone. It takes only the full `id:TOKEN`, since
a name or prefix can come to select another serve than the one you looked
at, and it decides before signalling anything. It refuses:

- while the serve's supervisor still holds its ownership lock, since the
  supervisor then runs somewhere;
- unless the serve is established to come from another PID namespace of
  this boot: both boot ids read and match, this command's procfs is its
  own, and the recorded PID namespace differs. A scope this command can't
  read is not that evidence;
- when the command itself carries the serve's token, or a search from here
  finds a process that does. The search skips rows it can't read, and
  finding none is not proof: you assert that none survive outside this
  command's view.

Retiring releases the serve's worktree pins and removes its generation files
where this command can reach them. If the entry is removed but the removal
can't be made durable, it says so. A plain stop that fails on such a serve
names the `--forget` form.

A start refuses where its own boot id or namespaces can't be read,
since such a serve could never be judged. Cleanup can retire a released
generation from an earlier boot without inspecting processes. brokkr treats
the registry as local to one host.

A committed intent that can't be decoded or read appears as corrupt and
blocks measurements. A corrupt intent can also block worktree removal
because brokkr can't determine which worktrees it pins. An unreadable or
malformed supervisor snapshot blocks signalling while ownership persists.
Once the owner releases, brokkr checks scope and carriers.

## Files

A serve keeps its state in two places:

- `~/.brokkr/serves/`: the registry, one generation per token.
  brokkr atomically renames the complete `TOKEN.pending` intent to
  `TOKEN.lock` with ownership already acquired. The supervisor inherits the
  open file description that owns that lock. Readers query ownership
  without acquiring it. `TOKEN.state` is the supervisor's latest atomic
  snapshot. A retirement holds only its own token's claim. Measurement
  and clean discard intent stages left by interrupted starts.
- `.brokkr/serve/NAME.TOKEN/` under the state root: the generation
  directory, holding the served executables' links (`program/`, `with/`;
  a command program has none), their libraries (`lib/`), private launch files, server logs and supervisor diagnostics. brokkr
  derives this directory from the recorded root, name and token, and opens
  the directory chain without following links below the root. Retirement
  removes the links, libraries and launch files. The next successful start of the same
  name removes its ended generations. `brokkr clean` removes ended
  generations under the project's state root.

Server output starts in `log`. At 8 MiB, brokkr saves that first segment as
`log.startup` when it rolls over. Further rollovers keep the most recent
completed segment as `log.previous` and write new output to `log`. Read
the files in that order for the retained output, up to 24 MiB per
generation. Use `tail -F` on `log` to follow it across rollovers. The
supervisor creates each segment new and never writes through a link or
other entry that replaced one. While a serve is starting, its listed `log`
may not exist yet. A failure report reads these files only when they are
regular files, following a symlink, and never opens a FIFO, device or
socket at those names.

When the ready text matches, the supervisor creates `ready` in the
generation directory and syncs it before the waiting start hears of the
match. If it can't, the start fails instead of reporting a readiness no
later reader could confirm.

The supervisor writes startup errors and an ending summary to `log.status`.
It also writes `exit.json` when it records the server's ending. When brokkr
retires the generation, it tries to remove temporary files left by
interrupted writes to `TOKEN.state` and `exit.json`.

## Exit statuses

A start, a list and a stop exit 0 on success and 1 on failure. A start
interrupted by a stop request attempts the same cleanup and exits 130.
The served program's ending appears in `log.status` and `exit.json`.
