# brokkr lock run

`brokkr lock run` runs any command under the global brokkr lock. Other brokkr
commands wait only when they need the lock. You can still run `brokkr lock`
to see who holds it. It doesn't run cargo. This page covers how the command
runs, what to use for cargo, exit statuses, stopping it, what the lock doesn't
cover, and the refusals.

This example runs a script once it has the lock:

```sh
brokkr lock run -- ./swap-toolchain.sh nightly
```

The `--` is required. Everything after it is the command and its arguments,
passed on unchanged. They have to be valid UTF-8.

## How the command runs

brokkr waits in the lock queue, starts your command once it has the lock, and
releases the lock when your command exits. No brokkr option limits the wait.
`brokkr kill` cancels a waiting command, which then never starts.

- **Streams**: the command has brokkr's own stdin, stdout and stderr.
  Everything brokkr prints goes to stderr.
- **Directory**: the command runs in your working directory, or in `DIR`
  with `brokkr -C DIR lock run`. You need no project and no terminal. brokkr
  reads no build or tree settings from a `brokkr.toml`, and one that doesn't
  load isn't an error.
- **Lookup**: a name without a slash is searched on `PATH` when the lock is
  won. brokkr runs the file itself, so a script needs a `#!` line. Use
  `sh -c` for shell syntax.
- **brokkr inside it**: a brokkr command that takes the lock refuses at once
  when your command starts it, instead of waiting for its own parent.

`brokkr lock` shows the whole invocation as the holder, and `brokkr history`
records it.

The command runs in its own process group. When it exits, brokkr sends
SIGKILL to whatever is left in that group, then releases the lock. If the
host doesn't let brokkr send that signal, brokkr warns that processes may
still be running and returns your command's status as usual. Make a
script wait for its background jobs, including one that is still writing
output. A command that reads from a terminal stops, so give it input from a
pipe or a file.

## Cargo

`brokkr lock run` refuses cargo. Use the command that runs it for you:

| Instead of | Run |
|---|---|
| `cargo test -p PKG` | `brokkr test -p PKG`, or `brokkr test -p PKG NAME` for one test |
| `cargo clippy`, `cargo check` | `brokkr check -p PKG`, or `brokkr clippy` |
| `cargo build`, `cargo run` | `brokkr build`, `brokkr run` |
| `cargo tree`, `cargo metadata` | `brokkr deps` |

If none of these can do what you need, don't run cargo another way. If you are
an agent, stop and tell the user what you could not run.

The refusal has two parts:

- **The command line**: brokkr refuses before it queues if the command is
  cargo, whatever the subcommand. It also finds cargo behind `env`, `timeout`
  and similar commands, and in the text of a `sh -c`. It goes by the words, so
  a cargo the shell would never reach counts too.
- **Scripts**: the rustc guard refuses each compile started beneath the
  command, `BROKKR_CARGO` or not. A script can still ask `cargo metadata`.

Two cases pass unseen: a host where the guard isn't installed (`brokkr man
hygiene guard`), and a script that runs a cargo with nothing left to compile.

## Exit statuses

`brokkr lock run` exits with your command's status. These statuses can also
come from brokkr:

| Code | Meaning |
|---|---|
| `2` | brokkr couldn't parse its own arguments. |
| `125` | brokkr failed, or was stopped, before the command started. Also when brokkr lost track of a command it had started. |
| `126` | The command was found, but couldn't be executed. |
| `127` | The command wasn't found. |
| `128+N` | Signal `N` killed the command. |

When the command didn't start, brokkr prints `lock run: the command did not
start:` and the reason on stderr. A second Ctrl-C while brokkr waits ends it
at once, without that line.

A command can return any of these codes itself. To be certain from a script,
over ssh for example, have your own command print a marker first. If you see
the marker, it started. If the connection drops before the marker arrives,
you can't tell.

## Stopping the command

While brokkr waits for the lock, Ctrl-C, `brokkr kill`, SIGTERM and a
terminal hangup all end the wait, and the command never starts.

Once the command runs, Ctrl-C, Ctrl-\\, SIGTERM and `brokkr kill` send its
process group one SIGTERM. brokkr then waits for the command to exit, with
no time limit, and returns the status it exits with. A terminal hangup, such
as a dropped `ssh -t`, isn't passed on, and the command keeps running under
the lock.

The SIGTERM reaches every process in the group. A script that traps it still
loses a child that doesn't, so start a step that must finish with SIGTERM
ignored:

```sh
(trap '' TERM; exec rustup toolchain install nightly)
```

`brokkr kill --hard` kills the command and brokkr immediately. Outside a
project, a bare `brokkr kill` reaches only commands started from the same
directory. Use `brokkr kill --all` from anywhere else.

## What the lock doesn't cover

The lock covers your command, not everything it might leave behind:

- **A process that leaves the group**, through `setsid` or a shell with job
  control, can outlive the command and the lock.
- **A brokkr killed alone by SIGKILL** releases the lock. Your command is
  killed with it, but processes your command started can keep running.
- **A compile the guard doesn't see** can still run. See `brokkr man hygiene
  guard` for when that happens.

## Refusals

These lines follow `lock run: the command did not start:`. A lock refusal
from `brokkr man hygiene refusals` can also appear there:

| Message | Cause | Fix |
|---|---|---|
| `brokkr was stopped first` | A signal or `brokkr kill` ended the wait. | Rerun the command. |
| `it runs cargo, which brokkr lock run doesn't do` | The command line names cargo (see "Cargo"). | Use the brokkr command for it, or tell the user. |
| `NAME is not on PATH` | No executable file has that name. | Check the name, or give a path. |
| `cannot execute PATH: REASON` | The file is missing, isn't executable, or has no usable `#!` line. | Fix the file, or run it through `sh`. |
