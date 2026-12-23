# The results server

This page covers how `brokkr-results-server` is built and why. How to run it
is `docs/results-server.md`; the wire it speaks is
`reference/bench-store.md`, On the wire. The code is
`src/bin/results_server/`. Shape and Owning the file cover the binary and
its database; The worker, Admission and bounds and HTTP cover serving;
Deploy covers the deploy subcommand.

## Shape

The server is a bin target of the root `brokkr` package, beside `brokkr`
and `brokkr-rustc-guard`, and like the guard it's self-contained. The store
is the `brokkr-bench-store` crate (`reference/bench-store.md`, The seam),
which the server depends on. It mounts no source file of brokkr's by path;
the brokkr code it shares comes from workspace crates: the store and what the store uses (`brokkr-policy`,
`brokkr-sqlite` and `brokkr-cargo-flags`); `brokkr-paths`, the path
renderer its diagnostics share with brokkr; `brokkr-build-stamp` (with
`brokkr-provenance`), the ELF stamp reader; `brokkr-fs-regular`, the
regular-file opens brokkr's `fs_probe` re-exports; and
`brokkr-server-policy`, the catalogues of the values it enforces, which
brokkr's policy index also renders. Deploy also uses
`brokkr-results-client`, the URL rules and identity GET construction it
shares with brokkr's client, built on the store's wire contract so the
store takes no HTTP client. Each shared crate is a small leaf rather than
one shared utility crate, because the rustc guard also takes
`brokkr-paths` and its dependency tree must stay small.

It isn't a brokkr subcommand. A server is a long-running process with its
own lifecycle, run by whoever hosts one, and brokkr's global lock, project
detection and run logs have nothing to say about it.

Nothing deployment-specific is compiled in. You always give `serve` the
database file (`--db`) and the listening address (`--listen`), and
`deploy` reads what a host declares. There's no application auth: who can
reach the address is the network's business, and the documented deployment
listens on loopback behind a TLS proxy.

The source files:

- **`main.rs`**: the two subcommands, `Limits`, startup and diagnostic output
- **`owner.rs`**: the file's ownership
- **`worker.rs`**: the single worker and the job state machine
- **`http.rs`**: the HTTP layer
- **`identity.rs`**: startup identity, the executable digest and probe handling
- **`deploy.rs`**: the deploy
- **`tests.rs`**: the server against its contract over real loopback HTTP
- **`deploy_tests.rs`**: deploy against such a server

The serve log hands messages to one stderr writer through a queue of 256
lines. Producers drop a message when the queue is full or the receiver is
gone. Pending lines can be lost on exit. Startup and terminal failures
write to stderr on the main thread. Deploy completion writes to stdout
through the same formatter. Stream write failures are best effort.

## Owning the file

The server binds the listener before touching the database directory, lock
or file. It starts accepting only after the store opens and the worker
starts. Before SQLite opens anything, the server resolves the file to one
canonical path. An existing file, including a symlink, resolves fully. A
missing file resolves by its canonical parent and name after the server
creates its directory. The server refuses a dangling symlink or a file
with more than one hard link, since another name would take its own lock.

It opens `FILE.lock` beside the store with `O_NONBLOCK`, so a FIFO without
a reader fails at open. It then takes an exclusive, non-blocking `flock`
with `std::fs::File::try_lock`. The server leaves the lock path in place,
so a second server on the same file fails at once.

The server then calls `Store::open`. Before requesting WAL, the store
checks the schema version and inspects an unstamped database's schema.
The server runs the frozen migration chain only at startup. See The
migration chain in `reference/bench-store.md`.

The store worker keeps the lock and closes SQLite before dropping it. The
flock protects the inode the server opened. Replacing or redirecting the
lock path can let another server lock a different inode. The server checks
the database path and opens SQLite by name, so its directory must keep
the database, lock and SQLite side-file names stable. Keep that directory
under operator control. Local brokkr readers and writers use SQLite's locks
without the side lock, and could migrate the live server's store if pointed
at it. WAL mode confirms that SQLite selected WAL. The deployment must
provide a local filesystem with working locks.

## The worker

One thread owns the `Store`, whose connection is opened
`SQLITE_OPEN_NO_MUTEX` and never shared. Each admitted store request,
including reads, becomes a job on one bounded queue (`Limits::queue`).
The worker decodes the body, runs it through `wire::serve` and encodes the
answer. Each connection thread passes the request bytes
to the worker and writes the reply. The worker runs every write serially
under `BEGIN IMMEDIATE`.

A job starts in the FIFO in `worker.rs`. The queue mutex serializes removal
by the handler with the worker's deadline check and claim. Both use the
system's monotonic clock. A drop guard withdraws the job when the handler
stops waiting, when a connection times out, or when it closes.

- Winning the withdrawal proves the job never ran: `wait_expired` with
  `applied: false`.
- Losing it to a claim leaves the outcome unknown: `wait_expired` without
  `applied`, and the job runs to its end.
- A worker that drops a running job unanswered is `internal`, uncertain.

A reply racing the timeout may be reported uncertain needlessly, which is
safe.

Each job runs under `catch_unwind`, and a contained panic answers
`internal`. After every job, before its answer is delivered, the worker
checks the connection is back in autocommit (`Store::in_transaction`). A
connection left inside a transaction would poison every later request, so
the worker stops instead, and the answer is never sent.

A guard aborts the listener after the worker drops its connection and lock.
The server waits up to five seconds for connection threads to exit.
Worker exit can follow a panic outside a job, the queue closing, or a
poisoned connection. The server then exits non-zero so its service manager
can restart it. A thread that can't be spawned fails startup before anything
is served.

## Admission and bounds

`Limits::DEFAULT` assembles the HTTP and admission defaults from
`brokkr-server-policy`'s limits catalogue and the shared store wire
declarations.
Startup validates the limits and prints their effective values. The server
has no tuning flags.

- **Connections** (256): one past the cap is closed unanswered.
- **The head** (10s, 64 KiB). The server takes one request per connection
  and closes it after the response.
- **Routing and checks from the head alone**: the path and method for all
  requests. For POST, the server also checks the protocol header,
  `Content-Length` (required even for a chunked body), and the request cap
  (256 MiB).
- **Admission before the body**: an in-flight slot (64) and a reservation
  of the declared length against a byte budget (1 GiB), both taken before
  the body is polled. A reservation rounds up to 1 KiB units with a minimum
  of one unit. An unadmitted request gets `busy`, and straumr sends no
  `100 Continue` for a body never polled.
- **The body** (120s), then the queue (`busy` when full).
- **The wait** (60s) for the worker's answer.
- **The connection** (300s, `wire::CONNECTION_DEADLINE`), head to last
  byte. A compile-time assertion and startup validation check the three
  phase budgets plus 110s for writing the response against the connection
  deadline at nanosecond precision. The connection deadline also bounds
  response writes. Clients use their own operation deadlines
  (`reference/bench-store.md`, On the wire).
- **Accept retry** (100 ms) for transient network errors and resource
  exhaustion. The server logs the first error in each retry sequence. Other
  accept errors stop the server.

The job takes ownership of its admission. A withdrawal frees the queue
slot, body, in-flight slot and byte reservation without waiting on the
worker. A claim frees the queue slot and keeps the rest through completion.

Some things aren't bounded, and this page states them rather than hiding
them:

- The byte budget bounds the request bytes admitted, not the memory
  decoding them allocates.
- Answers aren't paginated or capped: a `select` answers every uuid, and
  `compare_sides` needs every candidate before pairing. So a small `run`
  request can produce a large answer. The connection cap and deadline bound
  how many answers are in flight and for how long, not their size.
  This preserves complete evidence for successful reads, including runs
  readable locally that would exceed a fixed response cap. The client
  uses its HTTP transport's default body cap for error diagnostics. Keep
  the service on the private network described in [deployment](../docs/results-server.md).
- The wait bounds a caller's wait, not the work: a running job holds the
  worker until it finishes. `BUSY_TIMEOUT` (5s) bounds SQLite's lock
  waits, not an insert or a read.
- A document over the request cap is publishable to a local store and
  refused remotely as `too_large`.

## HTTP

The server uses `straumr-server`'s blocking driver behind a TLS proxy.
The proxy speaks HTTP/1.1 to the backend. The driver starts one thread
per accepted connection within the cap. It rejects duplicate lengths
and requests with both `Content-Length` and `Transfer-Encoding` before
routing.

After body collection, the handler checks for disconnects before submission
and while waiting for the worker. Closing the write half of a client socket
counts as a disconnect. Cancellation withdraws queued jobs. The worker
finishes any job it already claimed.

The bench client and the deploy probe use `brokkr-results-client` to build
ureq agents. The connector chain handles CONNECT proxies, TCP and
`straumr-tls` with its public client policy and bundled Mozilla roots.
Building an agent fails if TLS cannot be set up. Deploy disables proxies.

Every answer the service writes has the protocol header, a JSON body and,
for a failure, the envelope. Its status is advisory: `Kind` maps to 400,
408, 409, 413, 500, 503 or 504; an unknown route is 404, a method other
than GET and POST 405, and a missing length 411. straumr's refusals of
malformed HTTP have neither the header nor an envelope.

An early answer (a refusal from the head, `busy`) is delivered best
effort. The driver half-closes the socket and drains up to 1 MiB
for at most one second. A peer still sending its body may see a reset.
A client counts that as possibly sent and
retries, which is idempotent by the run uuid.

The HTTP handler answers `GET /bench` from the immutable startup identity
held in `http::Shared`. Each answer can echo its request's probe (Deploy,
below). Before binding, `identity::for_serve` reads `.brokkr.build_info`
once through the injected reader from `brokkr-build-stamp`. It reads
`/proc/self/exe` and sends the validated stamp line without its final
newline. The server omits `stamp` when the section is absent or unreadable.
Every answer has `Cache-Control: no-store`, since a replayed identity could
report a build no live process runs.

The server logs failed replies on stderr with the request ID, status and
kind. It also logs header and connection deadlines, store panics and store
replies whose handler has dropped. Busy replies carry their cumulative count.
A bounded channel delivers listener events to the logger. The logger
reports the connection cap at powers of two of its cumulative refusal
count. IDs are local to the server and stay out of the wire. There is no
access log. On SIGTERM the process ends without draining. SQLite rolls back
an interrupted transaction. If a committed publication loses its answer,
the next publication attempt is answered from the stored run.

## Deploy

Deploy has to establish one thing: after an install, the process serving
the declared endpoint runs the executable deploy itself was started as. A
hook that installs and then runs deploy makes that the one just installed;
an install racing the deploy can separate the two. If the process doesn't
run it, deploy fails, so the hook that ran it keeps it owed. The proof
comes from that process, not from a service manager.

At startup, before taking the file, the server streams an xxh3-128 digest
of its opened `/proc/self/exe`. That names the file object it runs, even if
the path is replaced or unlinked while it migrates. Deploy digests its own
executable the same way, and accepts only an answer that:

- echoes the fresh random probe it sent
- names the server and the same protocol in the JSON body
- reports the same 32-digit hexadecimal digest, with case ignored
- arrives before its deadline

The identity route exists only once the accept loop runs, after the bind,
ownership, migration and worker start. `worker::start` fails startup when
the thread can't spawn. A digest the server can't read is logged and
omitted, so the server still serves and deploy fails. xxh3 detects
accidental mismatches, not forgery, and the digest covers the executable's
bytes, not libraries or configuration.

There's no freshness check. A server already running this build has
nothing left to deploy, whatever the restart command did. A restart that
restarts nothing is caught at the next install that changes the
executable, when the old digest answers. Two freshness checks were
rejected on that ground:

- a baseline instance compared before and after: an unobtainable baseline
  proves nothing
- a start time on a shared clock: a time sampled by startup code isn't
  process birth, and time namespaces break the comparison

Other shapes were rejected too:

- **A hostname compiled in**: brokkr is public.
- **A gate on `systemctl is-enabled`**: its exit status counts static,
  alias, generated and transient units, and an unreachable manager looked
  like no server.
- **A unit deploy writes and converges**: drop-ins, unit lookup precedence
  and concurrent deploys stay independent inputs, and withdrawing loses the
  evidence that it was unfinished.
- **`sd_notify` readiness behind a fixed `TimeoutStartSec`**: a migration
  has no duration that separates slow from stuck, and the probe already
  gives readiness.
- **An `[[install]]` step**: it would restart services on every
  development install.
- **The server exiting when its binary is replaced**: a new build that
  fails to start would be invisible to the hook.

The declaration's path is fixed under `$HOME` without XDG lookup, because a
fleet hook's stripped environment and a login shell must find the same
file. An absent file is the one outcome that touches nothing. The restart
command is an argv you write, run without a shell from the home directory,
so whatever its launcher needs (`XDG_RUNTIME_DIR` for `systemctl --user`)
is written there rather than guessed here.

The deadline uses the monotonic clock and counts from deploy startup. Deploy
allows up to 5s to discover the declaration and its timeout. The loader
resolves it with `O_PATH` and checks the inode is a regular file before any
readable open, so a FIFO, device or socket at the path or behind a link is
refused without being opened for I/O; it then reopens an accepted regular
file through `thread-self/fd` under a `/proc` first checked to be a procfs
root, so reading one needs procfs and a `/proc` that is not one is refused
before any readable open. It limits the
declaration to 64 KiB and reads at most one extra byte to detect overflow.
If loading exhausts the configured deadline, deploy stops there. Once the
declaration is known, the remaining time covers the following operations.

- the self digest
- the command, which deploy starts only before the deadline. It tries to
  kill a command that outlasts the deadline and reaps it if the kill
  succeeds. Failures to kill and failures to reap have distinct diagnostics.
- every probe, each capped by what remains, with no proxy, no redirects, a
  bounded answer, and a probe drawn without blocking on the kernel's
  generator

During declaration loading, deploy validates the scheme, host and explicit
port (userinfo is accepted, unlike the client's base URL) through the same parser as the client. Its full endpoint
must have no query or fragment. Its path is not checked against the wire
route: a proxy can map any path there, and the probe answer is what
identifies the server. Validation happens before the restart. The shared GET
builder sends the protocol header with every probe. URL diagnostics name
the setting or the declared endpoint without printing the configured URL.

If the declaration fails to decode, deploy names the file and includes the
line number when the decoder supplies a location. It omits the decoder's
message and source excerpt, which can quote credentials. Deploy reports the
restart failure phase and outcome without printing any element of its argv.
The restart command and its descendants control what they write to the
inherited output streams.

The declaration load and the remaining deploy work each run on a watched
thread (`deploy::watched`). The second watchdog allows a second's grace
for the worker to report the outcome. A watchdog distinguishes a deadline
from a worker that exited without reporting. A blocked filesystem read,
spawn, reap or TLS handshake can outlive the watchdog.
Writing deploy's last line is outside the bound: a caller that never reads
a full pipe can still hold it.

Deploy remembers another build's answer and names it at the deadline,
rather than failing on sight, since an asynchronous restart may still
replace it. Deploy holds no lock and keeps no state: two overlapping
deploys each report what they observed, not which build serves at the end.

## Tests

`tests.rs` runs the server on a loopback port with a raw HTTP/1.1 client.
It covers:

- publication, replay and conflict, and every read
- the refusals made from the head: route, protocol, length, cap, and a
  malformed body
- the store's refusal, and `busy`
- ownership: a second server, a symlinked alias, a hard link, a dangling
  link, a relative path, and a lock FIFO with and without a reader
- startup refusal of a foreign database with its journal mode preserved
- the job races

The job tests claim jobs by hand and supply the wait outcome directly.
A zero wait tests expiry during the worker's claim. Loopback tests cover
`100 Continue`, early refusal and a stalled body. Run
`brokkr test results_client_publishes_at_the_request_limit` to send a
256 MiB publication padded with JSON whitespace.

- A handler dropped before the claim releases admission and frees the queue
  slot, so a new handler can submit while the worker remains idle.
- Expiry before the claim proves the job unapplied and releases admission.
- A wait expiring after the claim is uncertain, while the job still runs
  to completion and holds admission.

`deploy_tests.rs` covers deployment through a loopback server, scripted
HTTP responses, and an injected clock and launcher.

- this build confirmed
- another build and a transport failure under a clipped probe budget
- a failed status and an oversized answer over loopback
- failing and stalled restart commands and the possible termination outcomes
- the answers that don't count
- declaration bounds, symlinks, invalid fields and an unrepresentable deadline

The wire without HTTP is tested in the store crate
(`crates/bench-store/src/wire_tests.rs`).

The loopback and deploy tests take their directories from the workspace's
test scratch allocator (`crates/test-scratch`), as every member's tests do.
