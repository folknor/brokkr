# The results server

`brokkr-results-server` serves the bench store over HTTP, so runs from
several machines can live in one database on one host. The bench store is
the per-user store of script-bench runs (`brokkr man results store`).
This page covers how brokkr uses a server, running it,
access, a deployment example, upgrades, deploying after an install, and
backups.

The server is a binary of its own, not a brokkr subcommand. `brokkr install`
installs it beside `brokkr`, and it is unused until you start it.

## Using a server

brokkr uses a server when your user-wide config names it (`brokkr man
config`, The user-wide brokkr.toml):

```toml
# ~/.config/brokkr/brokkr.toml
results_server = "https://bench.example.ts.net:8443"
```

Every `brokkr bench` on that machine then publishes its runs there, and
`brokkr results` reads script-bench runs from there, in every project.
brokkr no longer reads or writes the local `bench.db`; runs already in it
stay there. Without the key, nothing changes: brokkr keeps its own local
store.

Bench publication, history reads and `brokkr --version` use the process's
proxy environment. brokkr uses the first proxy value it can parse from
`ALL_PROXY`, `all_proxy`, `HTTPS_PROXY`, `https_proxy`, `HTTP_PROXY` and
`http_proxy`, in that order. `NO_PROXY` takes precedence over `no_proxy`,
even when empty.
These bypass rules match against the server's host. When brokkr uses an
HTTP or HTTPS proxy, it forwards plain HTTP requests through the proxy
and uses a CONNECT tunnel for HTTPS destinations. The bench run log
records the selected route, including when a bypass rule matches or the
selected proxy protocol is unavailable in this build.

A configured server that can't be reached fails the command after retrying
for a bounded time. Before building anything,
`brokkr bench` checks that the endpoint identifies itself as a
`brokkr-results-server` speaking this brokkr's protocol. A server lost during
the run can leave a failed or uncertain publication in the local outbox.
Use `brokkr bench --replay UUID` to resend it. See Destination in
`brokkr man bench`. The error says whether the server may have stored the run.
From the same project, `brokkr results UUID` finds
the run if a document under its uuid has committed; finding none settles
nothing, since an uncertain attempt may still commit.

An HTTP 4xx without a server error envelope leaves a write's outcome
unknown. If the status is 408 or 429, brokkr can retry within its ordinary
retry budget.

## Running

Start the server with a database path and a listen address:

```sh
brokkr-results-server serve --db /srv/brokkr/bench.db --listen 127.0.0.1:8650
```

It takes two flags:

- **`--db PATH`**: the SQLite file the server owns, an absolute path,
  created with its directory if missing. It must be on a local filesystem:
  SQLite in WAL mode doesn't work over a network mount, and the server
  refuses a file where WAL doesn't take. Give it a file of its own, not the
  local store of a brokkr on the same machine
  (`$XDG_DATA_HOME/brokkr/bench.db`), which a newer brokkr would migrate
  under the running server.
- **`--listen ADDR`**: the address and port to serve on. Nothing is
  compiled in: there is no default path, host or port.

Keep the database and its adjacent `.lock` file in a directory you control.
Leave both paths in place while the service runs. Another process can bypass
the server's lock by replacing the lock file or opening the database directly.
If the lock path points to a named pipe with no reader, startup fails at
the lock open.

The server binds its listen address before it creates the database directory
or opens the store. It takes the file lock and migrates before answering
requests. It checks the schema before requesting WAL mode. A second server
on the same file exits at once naming the lock. On startup stderr shows
the bound address, protocol, effective limits and byte reservation permits.
Failure logs carry a server-local request ID where a connection was accepted.
Busy replies and connection-cap refusals have separate cumulative counts.
The server can drop log messages if stderr stalls and the queue fills.
There is no access log.

The server exits `1` when it can't start (an unusable path, a held lock, a
newer or foreign database, an address it can't bind) or when its database
worker stops or the listener fails permanently, so a service manager can
restart it. It exits `2` for a usage error.

## Access

The server has no authentication. Anyone who can reach its address can read
and add runs, so listen on loopback and put access control in front of it: a
TLS proxy reachable only from your own network or tailnet. The server speaks
plain HTTP/1.1.

`GET /bench` answers the server's identity, for a health check:

```text
$ curl -s http://127.0.0.1:8650/bench
{"build":"5f0c...","protocol":...,"server":"brokkr-results-server",
 "stamp":"sha 1f0c... clean y","version":"0.1.0"}
```

The example wraps the answer for width; the server sends one line. The
fields are these:

- **`build`**: a digest of the executable the process runs, read when it
  started; absent if the server couldn't read its own executable.
- **`stamp`**: the build stamp `brokkr install` wrote into that executable
  (`brokkr man run`, Build stamp). The server reads it at startup and omits
  the field when the stamp is missing or unreadable.

`brokkr --version` asks this route and prints the server's stamp and
protocol under its own. `GET /bench?probe=HEX` also echoes the probe, 1 to
64 lowercase hex characters, so a caller knows the answer was made for its
request. Every answer the server composes says `Cache-Control: no-store`;
the HTTP library's own refusals of malformed HTTP don't.

The protocol is versioned, and a client and server of different protocols
refuse each other: upgrade them together.

## Deployment example

One way to run the server is a systemd user service on a host that stays
up, published to a tailnet with Tailscale Serve. Match the unit's
`--listen` address to the proxy upstream and the deploy URL. Match the
client URL's port to the proxy's HTTPS listener. Adapt the addresses and
paths to your setup.

This unit runs the server:

```ini
# ~/.config/systemd/user/brokkr-results-server.service
[Unit]
Description=brokkr results server

[Service]
Type=exec
ExecStart=%h/.cargo/bin/brokkr-results-server serve --db %h/.local/share/brokkr-server/bench.db --listen 127.0.0.1:8650
Restart=on-failure

[Install]
WantedBy=default.target
```

These commands enable it, keep it running after logout, and show its log:

```sh
systemctl --user daemon-reload
systemctl --user enable --now brokkr-results-server.service
sudo loginctl enable-linger "$(id -un)"
journalctl --user -u brokkr-results-server.service
```

Linger keeps your user's service manager, and so the server, running after
logout and across reboots. Then publish the loopback port to the tailnet
with HTTPS:

```sh
sudo tailscale serve --bg --https=8443 http://127.0.0.1:8650
```

Serve terminates TLS and forwards to the loopback port, exposing the server
within the tailnet only. Don't use Funnel, which would put an
unauthenticated server on the internet.

`Type=exec` makes a missing or unrunnable binary fail the start. The server
doesn't notify systemd of readiness, so systemd counts it started before it
has migrated its database and bound its port. A unit ordered after it may
start early, and `TimeoutStartSec` doesn't bound that startup.
`brokkr-results-server deploy` (see Deploying after an install) learns
readiness from the server itself instead.

## Upgrades

Install the new binary (`brokkr install` in a brokkr checkout) and restart
the service, by hand or with `brokkr-results-server deploy`. The server
migrates a new schema at startup. An older server can't open a database a
newer one migrated, so downgrading needs a backup taken before the upgrade.

## Deploying after an install

`brokkr-results-server deploy` restarts this host's server, if the host has
one, and confirms it now runs the binary deploy itself was started as. Run
it after every install on every machine, from a hook that installs brokkr
across several hosts. The host decides by its own state, and nothing names a
host, a port or a service manager.

A host serves when it has `~/.config/brokkr-results-server/deploy.toml`. The
path is fixed under the home directory, without `XDG_CONFIG_HOME`, so a hook
running with a stripped environment reads the same file a login shell does:

```toml
# ~/.config/brokkr-results-server/deploy.toml
url = "http://127.0.0.1:8650/bench"
restart = ["env", "XDG_RUNTIME_DIR=/run/user/1000", "systemctl", "--user",
           "restart", "brokkr-results-server.service"]
timeout_secs = 300
```

The declaration has three keys:

- **`url`**: the full HTTP or HTTPS identity URL, normally the loopback
  listen address followed by `/bench`. Another path works when a proxy
  routes it to `/bench`, since deploy checks the answer, not the path.
  Give a host and a numeric port if you specify one. Omit the
  query and fragment. Deploy validates the URL before running the restart.
- **`restart`**: the command that restarts the server, run directly (no
  shell) from the home directory with deploy's own environment. A hook that
  strips `XDG_RUNTIME_DIR`, which `systemctl --user` needs, gets it back
  here, as above, with your uid. Deploy reports restart failures without
  displaying the command or its arguments.
- **`timeout_secs`** (default 300): counts from deploy startup and covers
  the declaration, executable digest, restart command and probes. It uses
  the monotonic clock, so time asleep doesn't count. Once the declaration is
  known, deploy stops waiting for its work within a second of the deadline.
  It starts no restart after the deadline. The success line includes the
  resolved deadline and can wait on a caller that doesn't read its output.

Deploy reads at most 64 KiB of declaration text and accepts regular files,
including links to them. It allows up to 5s to load the declaration before
its configured deadline is known. If loading uses up that deadline, deploy
fails before restarting the service.

The restart command's output is deploy's own. A command that leaves a
process behind holding it, one that daemonizes without closing its output,
keeps the caller's pipe open after deploy exits; `systemctl` doesn't.

Deploy reads the digest of its own executable and runs `restart`. It
probes `url` with a fresh random value each time until the reply echoes
that value and reports the same build. Deploy bypasses the process's proxy
settings and disables redirects. On a host without the file, it prints
that there is nothing to deploy and exits 0, touching nothing.

Exit status `0` means the restart command succeeded and, within the
deadline, the endpoint answered a fresh probe with this executable's digest.
It doesn't mean the store answers bench requests or that the server stays
up. After two deploys of different builds overlap, it doesn't say which one
is serving at the end.

Exit status `1` is everything else, with the reason:

- an unreadable or invalid declaration
- a restart command that fails or outlasts the deadline. Deploy reports
  the outcome of trying to kill and reap a command it stops waiting for.
  The command or what it started may still complete
- a deadline passed, with the last thing the endpoint said, such as another
  build's digest

A hook that retries failures retries the deploy.

A server already running this build counts as deployed, whatever the restart
command did. A restart command that restarts nothing is found out at the
next install that changes the executable, when the old build answers.

Removing the declaration withdraws nothing: deploy then leaves the host's
server as it is. To take a host out, stop and disable its unit and remove
the declaration.

## Backups

Take a consistent copy of the live database with SQLite's backup, never by
copying the file, whose WAL may hold committed runs:

```sh
sqlite3 ~/.local/share/brokkr-server/bench.db ".backup '/backups/bench.db'"
```

To restore, stop the service, put the backup at the configured path with no
`-wal` or `-shm` files beside it, and start the service again.
