# brokkr bench

`brokkr bench NAME` runs a script bench, a `[bench.NAME]` table in
brokkr.toml (`brokkr man bench-config`), and stores the run in your per-user
bench store. `brokkr results` reads that store (`brokkr man results`,
Store): the local file, or the results server your user-wide config names
(`results_server`, `brokkr man config`). pbfhogg's benchmarks use this
command; its answer checking runs through its own `pbfhogg-verify` binary
(`brokkr man run`).

To check a script without running it, its syntax and that every global it
reads is defined, run `brokkr check` (`brokkr man bench-config
validating-a-script`).

This page covers the options and refusals, the script's hooks (Validate,
Trimming scratch, Preflight, Validate built), Modules, Dry run and Contract
tests, then how a run proceeds (Arms, Rounds, Build, Iteration), the
reference for the script's builtins (Builtins, binary, binary_with, Hotpath
capture, Files, Page cache, JSON), and what a run leaves behind (Interrupts,
Iteration directory, Stored runs).

These are the forms the command takes:

```sh
brokkr bench                         # the benches this project declares
brokkr bench NAME                    # run one, default iteration count
brokkr bench --iterations 10 NAME
brokkr bench --commit v0.5.0 NAME    # build and run that commit
brokkr bench --hotpath NAME          # profile: marked calls' reports
brokkr bench --alloc NAME            # profile allocations the same way
brokkr bench NAME --help             # annotations, build settings, params
brokkr bench NAME --dataset denmark  # bind a param
brokkr bench NAME --osc 4705..4710   # a collection: one run over all six
brokkr bench NAME --dataset all      # fan out: one run per dataset
brokkr bench --rounds 6 --versus tool NAME --tool a,b  # A/B, interleaved
brokkr bench --rounds 6 --commit main --commit HEAD NAME  # two builds
brokkr bench --rounds 6 cat-a,cat-b --dataset denmark  # two benches
brokkr bench --dry-run NAME --row x  # check the invocation, build nothing
brokkr bench --test                  # run the contract tests
brokkr bench --replay UUID          # resend a saved remote run
```

## Options

brokkr's own options go before NAME and the bench's params after it. brokkr
reads nothing after NAME, `--help` included, so no option brokkr gains can
collide with a param. brokkr's options are:

- **`--commit REF`**: build REF in a persistent worktree, as `brokkr build
  --commit` does, and run it. The benches are always the working tree's:
  HEAD's scripts serve every commit, and branch on `since()` (see
  Builtins). A bench's `before` entries pick the target and features an
  older commit builds (`brokkr man bench-config before`). The run's `build.lfs_pointers` records the path and object ID
  of each Git LFS pointer brokkr finds in the checkout. The path is text,
  each invalid UTF-8 sequence replaced, so it labels the file rather than
  naming it exactly. brokkr seeds an
  untracked root `Cargo.lock` from the live tree's. See `brokkr man run commit`
  for the worktree warning and lockfile rules. Given more than once, only
  with `--rounds`, the commits are the competitors (see Rounds).
- **`--iterations N`**: how many iterations, overriding the bench table's
  `iterations` setting (default 3 when absent). Any positive u32 count is
  accepted, including one larger than the bench default. The result is the
  fastest. Under `--rounds` it counts per cell, default 1.
- **`--deadline SECONDS`**: each iteration's deadline, overriding the bench
  table's `deadline` setting (see Iteration deadline). Under `--rounds` it
  applies to every bench.
- **`--rounds N`**: an A/B: run the competitors N times as interleaved
  rounds, each cell its own run (see Rounds). At most 10000.
- **`--versus PARAM`**: with `--rounds`, the param whose values are the
  competitors.
- **`--hotpath`**: profile. brokkr builds with the bench's
  `hotpath_features` (`brokkr man bench-config`) added, and requires every
  call marked `hotpath` (see binary_with) to capture its report. brokkr
  refuses it, before anything runs, for a bench that sets no
  `hotpath_features`. A profiled run pairs only with profiled runs (see
  Stored runs).
- **`--alloc`**: profile allocations: `--hotpath` with the bench's
  `alloc_features` added in place of its `hotpath_features`, the calls
  marked and captured the same way. brokkr refuses it for a bench that sets
  no `alloc_features`, and beside `--hotpath`. An alloc run pairs only with
  alloc runs.
- **`--dry-run`**: check the invocation and stop before anything is built
  (see Dry run).
- **`--test`**: run the project's contract tests (see Contract tests)
  instead of a bench. It takes no NAME, params or other option, and no
  lock.
- **`--replay UUID`** resends one saved remote run (see Destination).

Every run that reaches its build, `--commit` or not, stores where its lock
came from in `build.lockfile`, with its digest after the build for a regular
lockfile in a managed layout.

After NAME come the bench's params, `--NAME VALUE` or `--NAME=VALUE`, and
`--help` or `-h` where a param's name could stand. How they bind against
the resolved config, including lists, ranges and `all`, and what is refused,
is in `brokkr man bench-config` (Binding params).

Bare `brokkr bench` lists each bench with its version and the first
non-blank line of its description, when it has them (`brokkr man
bench-config`, Annotations). Give NAME with the options above except
`--test` and `--replay`. The listing, `NAME --help`, and errors detectable
from the options, bench names and param syntax take no lock or run log.
A real run takes the lock before binding param values and checking the
resulting schedule.

`NAME --help` shows the bench's annotations under its name, with multi-line
text indented under its field, then its build settings and each `before`
entry's, under the boundary that picks it. It then lists each
param with its `from` path and its default or `(required)`. For a `from`
param it also lists the keys the param takes on this host, in key order.
The parents it depends on are the values chosen on the same command line,
else their defaults; a parent given several values lists the keys under each
path they lead to. A path with no keys names the host only when it lies
under `datasets` or `host`, the tables that differ by host (`brokkr man
bench-config`, Binding params).

brokkr refuses the invocation and stores nothing for any of these reasons.

- a param refusal in any arm, such as a missing `required` param or a value
  outside its `choices`
- a `script_file` that names a directory or a script brokkr can't load
- a bench whose `validated` params have no `validate()` to check them
- a `validate()` that refuses any arm (see Validate), or an `fstrim()` that
  refuses or answers wrongly in any arm (see Trimming scratch)
- an arm whose `fstrim()` answers true on a host whose `brokkr-fstrim`
  helper can't trim, or a `--rounds` workload whose competitors disagree
- a refused scratch placement (see Iteration directory)
- a local store that can't open or a results server that fails its identity
  check (see Destination)
- a bound input brokkr can't open, another reservation writes, or whose
  digest doesn't match its configured pin
- a live `brokkr serve` server, since a serving process perturbs the
  measurement (`brokkr man serve`)
- a `--commit` that names no commit
- `before` entries brokkr can't order, or a picked recipe that names no
  features for `--hotpath` or `--alloc` (`brokkr man bench-config before`)
- a preflight that refuses any arm (see Preflight)
- a `validate_built()` that refuses any arm, or whose children changed a
  bound input (see Validate built)

All but the last come before anything is built. From there on brokkr stores
every attempt, a worktree that couldn't be set up included.

A `script_file` is not refused for leading through a symlink or for naming a
stream, such as a FIFO, that supplies the Lua.

## Validate

A script that assigns the global `validate` anywhere (`function
validate(params, keys) ... end`) declares a validate: the script's own
judgement of whether these params are ones the bench can run. A param
declared `validated = true` (`brokkr man bench-config`, Params) is checked
there, and a rule between params belongs there, such as `--osc` only for
one row.

It also holds a project's own rule on the keys a `from` param selects.
`keys.NAME` is the selected key, or the list of them for a `many` param,
however it was chosen: given, defaulted, a sole entry, `all` or a range.
So a project whose tools require canonical sequence keys can refuse
`--osc 011` there, before the bench runs on an entry its tools would
refuse. Such a rule judges what the invocation selected, not the whole
registry; a key no invocation selects stays the registry owner's to check.

brokkr runs it for every arm as soon as the params bind, on every run and
under `--dry-run`, after reading and compiling the script but before
anything else. It runs in a fresh Lua state: the chunk's top level, then
`validate(params, keys)`. Returning nothing passes. `fail(reason)` refuses
the invocation whole, naming every refusing arm, before any bound input is
opened or reserved, and before anything is preflighted, built or stored. A
typo in a queued invocation is then refused at once, not hours later as a
failed run:

```lua
local ROWS = { inspect = true, sort = true }
function validate(params)
    if not ROWS[params.row] then fail("unknown --row " .. params.row) end
end
```

A rule the bench's own program enforces doesn't need a second copy here:
`validate_built()` asks the program itself, once it's built (see Validate
built). A dry run builds nothing, so only what `validate()` holds is checked
there.

These rules apply:

- It is pure: it may not launch a child, make a handle, read a file or call
  `since()`. `config()`, `json`, `fail()`, `require` and `print` work.
  `params` and `keys` are as `preflight()` gets them, every file entry's
  field its path string.
- Its declaration, return and refusal rules are preflight's (see
  Preflight), each refusal worded `validate refused` or `validate script
  error`.
- A module it asks `require` for is stored with the run, as a preflight's
  is.

## Trimming scratch

A script that assigns the global `fstrim` (`function fstrim(params, keys)
... end`) asks for each iteration of an arm to start on a freshly trimmed
scratch filesystem. A bench that writes and deletes hundreds of GB needs
this, since an SSD's state after that much churn moves the next
iteration's wall. brokkr asks it once per arm, and the answer holds for
every iteration of that arm:

```lua
function fstrim(params)
    return params.row == "altw-external"
end
```

These rules apply to the hook:

- It's pure as `validate()` is, and runs beside it, under `--dry-run`
  too. It returns exactly one boolean; anything else is an `fstrim script
  error` that refuses the invocation, and `fail(reason)` refuses it as
  `fstrim refused`.
- `--dry-run` names each arm that trims and skips the trim helper check.
- A run with any arm that trims needs the `brokkr-fstrim` helper (`brokkr
  man fstrim`). brokkr checks it before anything is built, and refuses
  the invocation when it can't trim.
- Under `--rounds`, every competitor of one workload must answer alike,
  since cells compared against each other must all trim or none.

Each iteration of a trimming arm runs this sequence:

1. brokkr makes the iteration directory and writes the cell cursor (see
   Host state), so a trim that is killed is still named. A cursor that
   can't be written fails the iteration instead.
2. It refuses when another iteration's directory is still in the
   container, since blocks a kept directory holds aren't free to trim,
   and when the iteration directory was replaced since it was made.
3. It syncs and trims the filesystem holding the iteration directory, as
   `brokkr fstrim` does, under the lock the run holds.
4. It takes the host trace's start reading, then runs the chunk and
   `bench()`.

The trim is outside the wall and outside the host trace. A trim that
fails or is stopped ends the iteration before `bench()` runs, failed or
interrupted, and a trimmed iteration whose directory isn't released fails
too, so the next trim would free its blocks. The iteration stores what
the trim did: each stage, the length `FITRIM` returned, and how long it
took. A run whose iterations trimmed pairs only with runs that trimmed
the same way (see Stored runs). When brokkr can't confirm the helper
exited, it publishes that run and runs no further arm or cell.

What a trim establishes is what `brokkr man fstrim` says: the calls
succeeded and what `FITRIM` reported. It doesn't establish that every
block the previous iteration freed was eligible, or that the device has
settled.

## Preflight

A script that assigns the global `preflight` anywhere (`function
preflight(params, keys) ... end`, the way it assigns `bench`) declares a
preflight: the script's own check of what the host must provide before the
bench can run. Whether the params make sense is `validate()`'s job (see
Validate).

A preflight is a check, not a preparation. Whatever a measured child needs
of the page cache, a file or the host's state is set up inside `bench()`,
just before that child (a call's `cold` and `warm`, see Page cache). A
preflight runs before the build and before every other arm, so nothing it
leaves is still true when the child starts. What a preflight checks of the
page cache is `page_cache(path, mode)`'s.

brokkr runs it for every arm, before anything is built, after the inputs
are reserved and the commit resolved, and before the inputs are hashed. It
runs in a fresh Lua state: the chunk's top level, then `preflight(params,
keys)`. Returning nothing passes. Anything else refuses the invocation
whole: brokkr builds no arm, stores nothing, and names every refusing arm
with its reason. A stop during a preflight stops its child, and the
invocation ends as an interrupt. `--dry-run` doesn't run it.

A bench that needs io_uring says so in Lua, with its own fix-it text:

```lua
function preflight(params)
    if params.io ~= "uring" then return end
    local r = binary_with({program = "sh"}, "-c", "ulimit -l"):ok()
    local kb = r.stdout:match("%S+") or "unknown"
    local have = tonumber(kb)
    if kb ~= "unlimited" and (have == nil or have < 16384) then
        fail("io_uring needs RLIMIT_MEMLOCK of 16 MB or more, have "
            .. kb .. " KB\n"
            .. "Fix: sudo prlimit --pid=$$ --memlock=unlimited:unlimited")
    end
end
```

These rules apply to its children:

- Its children are external programs only, `binary_with({program = ...})`
  (see binary_with), since the build doesn't exist yet. They run from the
  live project root. brokkr refuses `binary()`, a call without `program`,
  `hotpath`, `stop_at`, `measured = true`, a non-empty `cold` or `warm`, and
  every handle. `measured = false` and an empty list ask for nothing, so a
  helper shared with `bench()` can pass them.
- `deadline` bounds a probe as it bounds a bench's child. A probe that
  outlives it refuses the invocation naming it, as a failed `r:ok()` does.
- A program that can't be found or executed is a result, not a failure.
  `r.start_error` says why, with no `exit`, `signal` or output, and
  `r:ok()` fails naming it.
- Each child runs on a launch lease of its own that reserves nothing and is
  inherited by the child. The call finishes only once nothing it started
  still holds the lease, so a child that leaves a descendant running fails
  the preflight once the lease's release window after its exit passes.
- Its output is piped rather than spooled. The result has the first MiB of
  stdout and stderr and no `stderr_tail`, `stdout_file` or `stderr_file`,
  so `r:ok()` quotes the last non-empty stderr line of that first MiB. If
  brokkr cannot finish draining one of the child's streams, that stream's
  truncation flag is true because its preview may be incomplete.
- brokkr stores nothing a preflight launches.

These rules apply to its arguments and builtins:

- `params` is the bound structure `bench()` gets, every file entry's field
  the absolute path string, not a handle, so nothing a preflight does with
  it is declared. `keys` is the same.
- `since()`, `config()`, `json`, `fail()` and `print` work as in `bench()`.
  `output()`, `scratch()`, `read()`, `write()` and `filesize()` don't, and
  `page_cache()` works here alone (see Page cache).

These rules apply to its declaration:

- The declaration is the source, not the run. A `local function preflight`,
  or one made only through `_G`, declares nothing. brokkr refuses a script
  that assigns `preflight` but whose top level leaves no function there,
  inside an `if` for example. Define it unconditionally and branch inside
  it. Returning a value is refused too.
- Passing means every arm passed before the build began, not that what it
  checked still holds when the arm runs. Without `--commit`, brokkr reads
  HEAD again once every preflight has run and the inputs are hashed, before
  the first arm, as before each later one (see Arms).

A refusal says which kind it is:

- **`preflight refused`**: `fail()`, or a failed `r:ok()`.
- **`preflight script error`**: a Lua error; a builtin the script may not
  call or called wrongly; a preflight that is no function or returned a
  value, `return nil` included; or a NUL byte in an argument.
- **`preflight could not run`**: brokkr's own machinery failed, including a
  lease it couldn't release because a child left a descendant holding it.
  This ends the preflights at the arm it happened in, since every later arm
  would meet the same machinery.

brokkr runs an external program by calling `execve` itself, in `bench()`
too, never through libc's `/bin/sh` fallback for a file in no executable
format. It tells the exec's own refusal from a failure of its own setup
before it, and only the first is a `start_error`. The exec's own refusals
are no such file, no permission, no format the kernel runs, and a missing
`#!` interpreter. An exec that fails for want of resources (memory,
argument space, descriptors) is brokkr's failure too. `r.start_error` is the
message, `r.start_operation` is `resolve` or `execute`, and `r.start_errno`
is the OS error number when there was one.

## Validate built

A script that assigns the global `validate_built` anywhere (`function
validate_built(params, keys) ... end`) asks the program it measures whether
it takes these params. The program's own checks then decide, with no copy of
them in Lua:

```lua
local function flags(params)
    return { engine = params.engine, prompt = params.prompt }
end

function validate_built(params)
    binary("transcribe", "--check", flags(params)):ok()
end

function bench(params)
    binary_with({ measured = true }, "transcribe", flags(params)):ok()
end
```

The program must have such a check, one that judges its arguments and exits
without doing the work. An exit code refuses nothing by itself, so call
`r:ok()`, or read the result and `fail(reason)`. A commit whose program
predates the check needs a branch on `since()`.

brokkr runs it once every build is made, before it measures or stores
anything: for every arm, and under `--rounds` once for each bench, commit
and arm its cells run. It runs in a fresh Lua state: the chunk's top level,
then `validate_built(params, keys)`. Returning nothing passes. Anything else
refuses the invocation whole, naming every refusing arm. An arm whose build
failed isn't asked. That build's failure is stored only once every other arm
has passed, so a refused invocation leaves nothing in the store, and brokkr
prints the failure instead. A stop during it ends the invocation as an
interrupt, with nothing stored. `--dry-run` builds nothing, so it doesn't
run it.

These rules apply:

- Its children are the arm's own build only: `binary()`, and
  `binary_with()` with `env` and `deadline`. They run the snapshot and the
  launch environment the arm's iterations run (see Build). A call with
  `program` is refused; an external program belongs in `preflight()`.
- brokkr adds `HOTPATH_METRICS_SERVER_OFF=true` and
  `HOTPATH_OUTPUT_FORMAT=none` to every call, whatever the run measures, so
  a build instrumented for `--hotpath` or `--alloc` prints no report into
  the output the script reads. A script's own `env` wins over both.
- Everything else about its children, arguments, builtins and declaration is
  a preflight's (see Preflight): the live project root as working directory,
  a launch lease, piped output, nothing stored, `params` with path strings,
  no handle, `hotpath`, `stop_at`, `measured`, `cold` or `warm`.
  `page_cache()` doesn't work here.
- A build that can't start is `validate_built could not run`, never a
  `start_error`. A refusal is otherwise worded `validate_built refused` or
  `validate_built script error`.
- It's a check, not a preparation, as a preflight is. It isn't timed, but
  what its children read can stay in the page cache. A bench that needs a
  cache state asks for it (see Page cache).
- The inputs were hashed before the builds. If it ran any child, brokkr
  checks every bound input again and refuses the invocation when one
  changed, since its runs would record a digest of other bytes.
- It isn't told whether the run is `--hotpath` or `--alloc`, as no script
  is.
- A `validated = true` param still needs `validate()`. Declare one only the
  program judges `free = true`.

## Modules

Code that many benches share lives once, in the project's `bench_lib`
directory (`brokkr man bench-config`, `bench_lib`), and a script loads it
with `require`. This module exports a check:

```lua
-- bench/lib/preflight.lua
local M = {}
function M.io_uring(params)
    if params.io ~= "uring" then return end
    local r = binary_with({program = "sh"}, "-c", "ulimit -l"):ok()
    -- ... fail() with the fix-it text
end
return M
```

A bench then calls it from its own preflight:

```lua
-- any bench
local checks = require("preflight")
function preflight(params) checks.io_uring(params) end
function bench(params) ... end
```

Name the local something other than `preflight` or `bench`. With a local of
that name in scope, `function preflight` assigns the local, so the script
declares no preflight.

These rules apply to modules:

- `require(name)` takes the module's path under `bench_lib` without `.lua`,
  its directories joined by dots, every segment letters, digits and `_`, so
  `io/uring.lua` is `io.uring`. A file whose path makes no such name, and a
  symbolic link, isn't a module.
- When preparing a bench run or dry run, brokkr reads the whole library and
  compiles its modules.
  Later edits leave the run's scripts and modules as loaded. A module that
  doesn't compile or exceeds dellingr's source-size limit fails only the
  `require` that names it.
- A module runs on its first `require` in a Lua state, the state the script
  runs in. Its chunk runs at top level whatever phase asked for it, so
  loading it launches nothing and makes no handle even inside `bench()`
  (see Builtins). A function it exports runs in the phase that calls it.
  Its export is cached for every later `require` in that state. Each
  validate, preflight, built validation and iteration is a fresh state, so
  each loads its modules afresh.
- A module returns exactly one non-nil value, its export; anything else is
  refused. brokkr refuses a module requiring itself, directly or through
  others, naming the chain. A module's own error comes back as it is, at
  the module's own file and line.
- A module defines no global, which `brokkr check` enforces (`brokkr man
  bench-config`, Validating a script). What it shares is what it returns.
  Mutating a shared table (`record`, `string`) is still possible, and is
  the module's own business.
- For each module a run's hooks or iterations ask for, brokkr stores the file
  and exact source when it read the complete source within dellingr's limit
  (see Stored runs). `brokkr results --compare` then names a changed helper
  as `modules.NAME.source`.

## Dry run

`brokkr bench --dry-run NAME PARAMS` checks the planned invocation and
prints what it would do. brokkr makes these checks before printing the plan.

- Binds every arm (`brokkr man bench-config`, Binding params) and validates
  it (see Validate).
- Resolves the commit.
- Checks every bound input's shape and hashes every pinned one against its
  pin.
- Checks where brokkr would put the iteration directory (see Iteration
  directory).

brokkr prints what each arm would build, with the `before` entry that chose
the recipe if one did, each arm's params and any resolved `rustflags`
tokens, then prints `ok`. Picking the recipe reads git, so a dry run refuses
what the run would (`brokkr man bench-config before`).

It opens no results store, reserves no input, builds and stores nothing, and
takes no lock, so you can check a queue while a bench runs. It can use
existing hash cache entries and leaves the cache untouched. An input can
change while the dry run checks it. Without `--rounds`, `preflight not run`
marks a declared preflight that the dry run skips, and `validate_built not
run` a declared `validate_built()`. The real run checks the destination, runs
preflight, builds, runs `validate_built()` and checks lease admission. A dry
run's `ok` covers the checks above.

## Contract tests

A contract test runs a bench's real script against scripted fixtures and
asserts what it did: the argv it built, which config key it read, that it
honours a stop marker, what record and verdict it leaves, why it fails.
There is no build, no data, no child process and no store. The test files
are Lua. brokkr discovers regular `.lua` files under the directory
`bench_tests` names and skips overlaps as described in `brokkr man
bench-config bench_tests`.
The `bench` phase of `brokkr check` and `brokkr bench --test` both run them.
The latter takes no lock. A suite loads each bench script and the library
on first use. Later calls, across test files too, reuse the compiled sources
or the same load failure. Each hook and sample still runs in a fresh Lua
state.

This test runs one arm and asserts its outcome, reason and argv:

```lua
test("a relations run reads the relations declaration", function()
  local r = run {
    bench = "check-refs",
    params = {"--dataset", "denmark", "--check-relations", "yes"},
    host = { datasets = { denmark = { pbf = { indexed = {
      file = "denmark.pbf",
      expect = { ["check-refs"] = "violations",
                 ["check-refs-relations"] = "clean" },
    } } } } },
    calls = { { exit = 0, stdout = "violations: 3\n" } },
    files = { [project_root .. "/data/denmark.pbf"] = "" },
  }
  assert(r.outcome == "failed", r.outcome)
  assert(string.find(r.reason, "declares clean"), r.reason)
  assert(r.calls[1].argv[2] == "--check-relations")
end)
```

A test file runs top to bottom in a Lua state of its own. The state holds
dellingr's library, `json`, `print` and `project_root`: the project root's
path, which a dataset's `path` and a `[data]` file resolve against, and
the default host data directory below it. It also holds three functions:

- **`test(name, fn)`**: one case. `fn` runs at once, and a failure inside it
  is that case's; the file goes on to the next. A file that declares no
  case, or fails outside one, is a failure itself, and a case inside a case
  is refused. Every case shares the file's state, so what one changes in a
  shared table stays changed. A stop (Ctrl-C, `brokkr kill`) ends the
  file.
- **`assert(v [, message])`**: returns `v`, or the case fails with
  `message`. dellingr has no `assert` of its own, nor `pcall`.
- **`run(spec)`**: one arm of a bench, through the lifecycle a run takes
  without its build, and its result as a table.

None of a bench script's own builtins (`binary`, `output`, `config`,
`fail`, `record`, ...) is in a test file's state: a test reaches them only
through `run`.

`run` takes a table of fixtures, every key known and every value its shape,
so a misspelt one fails the case rather than test less:

- **`bench`**: the `[bench.NAME]` to run. Required.
- **`params`**: the words after NAME on a command line (`{"--dataset",
  "denmark"}`). They bind with the real binder against the real resolved
  view (`brokkr man bench-config`, The resolved view) of this project's
  config, every host section replaced by `host`, so the defaults, `from`
  paths and refusals are a run's. They must bind to one arm, since a test
  runs one, and a fan-out fails the case.
- **`program`**: the build's file name, as a `binary()` result names it.
  Needed only for a bench without a `target` whose script calls the build,
  since a test runs no cargo to find it. Beside a `target` it must equal it
  or a `before` entry's `target`.
- **`host`**: the selected host's section, a table as the TOML would hold it
  (`datasets`, `data`, ...), held to the schema a config load holds a host
  section to. A number with an integral value within 2^53 is a TOML
  integer, any other a float. Absent, the host has no section. Its name in
  the view is `contract-test`.
- **`calls`**: one response per call `bench()` makes, in order. Give at most
  one of `exit`, `signal`, `stopped_at`, `deadline_expired = true` and
  `wait_error = "REASON"`. The default is `exit = 0`. A deadline expiry
  requires a deadline on the call. `release_error = "REASON"` simulates a
  failed borrow release after the child ends.
- **Call output**: a response can give `stdout` and `stderr`. A `calls`
  response can also give `outputs`, with contents by the name the script
  gave `output()`.
- **Report fixtures**: for a marked call, give `hotpath` for a report
  table, `hotpath_json` for raw report text, or
  `hotpath_over_budget = true` to simulate an oversized file. A marked
  call without a report fixture has an empty report file.
- **`preflight_calls`**: one response per call `preflight()` makes. It
  accepts `exit`, `signal`, `deadline_expired`, `wait_error`,
  `release_error`, `stdout` and `stderr` as above. To simulate a program
  that never started, give `start_error = {operation = "resolve" |
  "execute", message = ...}` on its own.
- **`validate_built_calls`**: one response per call `validate_built()`
  makes, as for `preflight_calls` but with no `start_error`.
- **`since`**: `since(sha)`'s answer for each sha, `true` or `false`.
- **`files`**: each input's contents, by its path as the script sees it.
  Only a bound input may be given; outputs, scratch and spools start empty,
  made by the iteration.
- **`page_cache`**: `page_cache(path, mode)`'s reason for each input that
  can't be prepared; an input absent from it can be. Arms can share one
  table (see below).

Every string a fixture holds is UTF-8, as a Lua string handed to brokkr
always is.

The result has these fields:

- **`stage`**: how far it got: `bind`, `validate`, `fstrim`, `preflight`,
  `validate_built` or `bench`. A contract test asks `fstrim()` as a run does
  but never trims.
- **`outcome`**: at `bench`, `completed` or `failed`; at any earlier stage,
  `refused` or `broken`. `refused` is a param or default the binder refuses,
  a `validated` param with no `validate()`, a `fail()` or a failed `r:ok()`.
  `broken` is a script error in a hook.
- **`reason`**: why, when it didn't complete.
- **`verdict`**: what `bench()` returned, when it completed and returned
  one.
- **`record`**: `record` as a run would store it, when it completed.
- **`calls`**: every call `bench()` made, each with `argv` (the words, a
  handle as its path), `origins` (per word: `text`, `input`, `output`,
  `scratch` or `spool`), `env`, `reads`, `writes`, `cold`, `warm` (paths),
  `measured`, and `stdin`, `stop_at`, `hotpath`, `program` and `deadline`
  (seconds) when it gave them.
- **`preflight_calls`**: every call `preflight()` made: `program`, `argv`,
  `env`, and `deadline` (seconds) when it gave one.
- **`validate_built_calls`**: every call `validate_built()` made: the same,
  with no `program`.
- **`modules`**: every `bench_lib` module the run asked `require` for.
- **`printed`**: every `print` the script made in its hooks and `bench()`,
  one string per call, in order. A run's prints go here and never reach the
  check output; the test file's own prints still do.

A refusal or a failure is the script's, and is a result the test asserts. A
fixture that the script's behaviour contradicts is the test's fault, and
fails the case at its `run`:

- a call with no response left
- a declared response no call asked for, since the script skipped what its
  test meant to exercise
- a `stopped_at` the call didn't name as its `stop_at`
- a `deadline_expired` for a call that gives no deadline
- an `outputs` name that is no `output()` name, or that the call doesn't
  declare written
- a report fixture for a call without a `hotpath` stage
- a `since()` with no answer
- an input read, sized or given as stdin without contents in `files`
- a `files` path that is no bound input
- an input under `/brokkr-contract/iteration`
- a bench or host the config wouldn't have
- a build call with no `program` to name it by

Arms can share one `page_cache` table, so an arm may be given a path it
doesn't bind. A path that no `run` in the test file binds is misspelt or
stale. brokkr reports it against the file once every case has run, whether
or not a script queried it. A `run` refused at `bind` binds nothing, and its
`page_cache` isn't checked.

The virtual hosts decide what a run's hosts decide, the same way. They apply
the same call rules: a second `measured` call, a `cold` or `warm` input the
call doesn't pass, an input in `writes`, a handle never given out, an
argument holding a NUL, a refused preflight option. They apply the same
output and scratch name rules, a `write()` only to an output, and an output
never written doesn't exist, not even as a call's stdin.

A call's result is shaped as a run's. `stdout` and `stderr` are cut at
their first MiB with `stdout_truncated` and `stderr_truncated`,
`stderr_tail` is their last, and `stdout_file` and `stderr_file` are
readable handles. Its `program` is the external program's file name, or the
build's: the bench's `target`, or the spec's `program` for a bench without
one, whose build a run finds by cargo's runnable discovery. Outputs, scratch
and spools live under `/brokkr-contract/iteration`.

A test proves the script's behaviour given what the fixtures say the world
did. A run, and brokkr's own tests against real children, cover what it
doesn't prove:

- that a program exists or starts
- that an input is a file brokkr may read
- that a call would be admitted beside other reservations
- that page-cache preparation would succeed; two paths that are one file
  are caught only by a run
- anything about a real child's markers and timing

## Arms

A param that isn't a collection, given several values, fans out. Each value,
and each combination of several fanned params, is an arm, run as a run of
its own, one after another in the order Binding params gives. Each arm has
its own uuid and iterations, and is stored on its own. All arms share the
script read once, the store opened once, the inputs reserved and hashed
before the builds, and the commit resolved once.

brokkr makes every distinct build once, before the first arm is measured.
Arms asking cargo the same share a build; only a param spliced into
`rustflags` gives arms builds of their own. With more than one, each starts
with a `build I/N` line. Then `validate_built()` runs for every arm (see
Validate built), then the arms are measured.

With several arms, each starts with an `arm I/N` line naming the params that
vary, and its result and failure lines name them (`bench cat
(dataset=denmark)`).

An arm that fails, at its worktree, its build, the check after its build (see
Build) or an iteration, doesn't stop the rest. A build that fails fails every
arm it serves, and brokkr stores each of those runs before it measures the
others. They carry the build's own start time and conditions. brokkr prints
an arm's cause when it stores it. After a run with several arms, brokkr lists
the ones that failed and exits 1. With one arm, its failure report supplies
the cause and the command exits 1.

These end the invocation after the arm in flight is stored, the arms after
it named but not run and not stored:

- a stop, Ctrl-C or `brokkr kill`
- a run that can't be stored
- without `--commit`, the checkout's HEAD being off the commit resolved for
  the invocation when a build is due, since brokkr would build the live tree
  under a sha it no longer is

The arm in flight can be a build. A stop during one stores one interrupted
run, for the first arm that build serves. When a stop or a moved HEAD ends
the builds, brokkr stores the ones that had already failed and measures
nothing. HEAD moving during a build fails the arms that build serves (see
Build). HEAD moving once the builds are made ends nothing, since each arm
runs the snapshot already built. A stop that arrives while the last arm is
being stored ends nothing: every arm ran and was stored.

## Rounds

`--rounds N` runs an A/B: competitors that differ on exactly one axis,
interleaved. Each cell, a competitor in a workload in a round, is a run of
its own. The axis is one of:

- **A param**: `--versus PARAM`, with PARAM given on the command line with
  two or more values (`--tool pbfhogg,osmium`), each a competitor. PARAM
  must be a scalar, not a collection.
- **Builds**: `--commit` given two or more times, each commit a competitor,
  each built in its worktree. Two refs that resolve to one commit are
  refused. The live tree is never a competitor here: the matched A/B of two
  builds has `--commit` on both arms (`brokkr man measure`), so commit a
  variant worth comparing locally.
- **Benches**: NAME as a comma list (`cat-a,cat-b`). Every bench in the list
  binds the params after it, so a param one bench doesn't take, or a
  `required` one it lacks, refuses the invocation: this form can't give a
  param to some benches only.

brokkr refuses giving none of them or more than one, a bench list, a
repeated `--commit` or `--versus` without `--rounds`, and any of them
without NAME.

Whatever else fans out is the workload. brokkr matches each workload's
competitors by the keys their params bound:

- Under `--versus`, every param but PARAM. A param that depends on PARAM and
  binds different keys under each competitor leaves a competitor without a
  cell in some workload, which is refused.
- Under several `--commit`, every param.
- For a bench list, the params the command line gave, every other bound
  param left to each bench. A bench whose own param fans out under one
  workload is refused, since neither arm is then the match.

Every competitor must have exactly one cell in every workload, else brokkr
refuses the invocation. Matched by key isn't matched by content: two benches
may resolve one key to different files, which the summary names (`brokkr
man results`, Invocation).

Workloads run one after another. Within one, rounds run one after another,
each round running every competitor once back to back: in competitor order
in the first round, reversed in the next, and so on. Over two rounds each
competitor takes the same mean position and each pair of competitors runs
once in each order; with two competitors that is ABBA. Nothing balances the
cell before a round's first or after its last. A cell runs `--iterations`
iterations, default 1, since the round is the repetition. With
`binary_with()`'s `cold` or `warm` on the measured call (see Page cache),
each cell starts from the cache state it asks for.

Before anything is built, brokkr prepares everything once, as for arms:

- every bench's params bound and `validate()` run
- the inputs of every arm reserved and hashed
- the preflight run for each bench and each commit its cells build, with
  `since()` answering for that commit, and its answers kept for the
  commit's cells

Each hook runs for every bench and commit before its refusals end the
invocation. With several commits, a refusal of `preflight()` or
`validate_built()` names its commit.

Then brokkr makes each distinct build once, in the order the cells first
need them, workload by workload and competitors in order. A build is
distinct by commit, target, profile, features, default features, the
recipe's barred profiling features and its resolved `rustflags`. Which
`before` entry picked the recipe isn't part of it, so benches asking cargo
the same at one commit share a build. Competitors that differ only in a
param share one build, and a workload param spliced into `rustflags` gives
each workload its own builds: `--commit A --commit B --layout all` makes
two builds per layout.

Without `--commit`, brokkr reads the live HEAD before each build, and it
must still be the commit resolved for the invocation, else brokkr refuses
the rest, not run and not stored. The check after the build (see Build)
applies too. Once every build is made, `validate_built()` runs for each
bench, commit and arm the cells run, whatever the number of rounds (see
Validate built). Every cell of a build runs its snapshot, so no cell follows
a build, and HEAD moving once the builds are made ends nothing.

A build that fails is stored once, after `validate_built()` has passed for
the others, as a run of its own whose schedule marks it a build (see Stored
runs), attributed to the first cell it serves in that order. Its cells are
blocked, never run and never stored, and the rest still run. A failed cell
doesn't stop the rest either. The command fails once everything ran, naming
the failed builds and cells. A stop, or a run that can't be stored, ends the
invocation after the run in flight is stored, naming how many cells were
left. The last line gives the invocation's ID for `brokkr results
--invocation ID`, shortened as run IDs are (`brokkr man results run-ids`).

`--dry-run` prints the plan and stops as for arms (see Dry run). The plan
shows each competitor, each workload, with its builds when they differ by
workload, each build with its `rustflags` tokens, and each bench and commit
whose recipe a `before` entry picked.

## Build

brokkr builds the recipe the commit picks: the bench table's build keys, or
a `before` entry's for a commit older than its boundary (`brokkr man
bench-config before`). The `target`, `profile`, `features`,
`default_features`, `hotpath_features` and `alloc_features` below are the
picked recipe's; `rustflags` is always the table's.

brokkr resolves the recipe's `target` (else `[bin] default`, else the
workspace's only runnable) by cargo metadata in the tree being built, the
worktree under `--commit`. A target that moved between crates is found by
name on both sides. Each distinct build resolves afresh, so a failed
resolution fails only the arms that build serves.

The profile is the recipe's `profile`, else `[bin] profile` or `[bin]
debug`, else release. The features are the host section's `features`
(`brokkr man config`) followed by the recipe's, plus its `hotpath_features`
under `--hotpath` or its `alloc_features` under `--alloc`. `default_features
= false` drops the package's defaults.

A timing run, with no `--hotpath` or `--alloc`, fails its arm when cargo
resolved any of the bench's `hotpath_features` or `alloc_features`, as a
default or through another feature, since that build is instrumented. A
`--hotpath` run fails the same way on an `alloc_features` entry its
`hotpath_features` doesn't share.

These checks compare whole entries, including in older `before` recipes.
Cargo splits `"trace,metrics"` into two features. Neither resolved name
matches that entry, so an instrumented timing run can pass. Even `"trace,"`
misses `trace`. brokkr also compares whole entries when deciding which
features the two lists share. Use one name per string in both lists.

brokkr adds a bench's `rustflags` (`brokkr man bench-config`), resolved
under the arm, at the rustflags layer cargo will read for the build root, so
the project's own flags stay. It appends them to a set `RUSTFLAGS` or
`CARGO_ENCODED_RUSTFLAGS`, else adds a `--config` entry at the live target
or build table. When the config chain holds a target table brokkr can't
judge, the build fails rather than risk flags that never reach rustc.

A bench that sets `rustflags` builds with `CARGO_TARGET_DIR` at
`BASE/.brokkr-targets/.rustflags-v1-bench-HASH-OWNER`, and
`CARGO_BUILD_BUILD_DIR` at the same path
when Cargo can represent it (see `brokkr man config worktree_keep` for the
path limits). `BASE` is the worktree's target dir under `--commit` and
cargo's target dir otherwise. `HASH` identifies the resolved tokens and
`OWNER` hashes the canonical build root.
Each recipe, the empty one too, keeps its own cache. `--hotpath` and
`--alloc` builds take the same recipe.

brokkr snapshots the built executable into `.brokkr/artifacts/XXH128/NAME`
as `brokkr build` does. Once per build, it probes the result with `cargo run`
to record the launch environment (see How a program is launched in
`brokkr man run`). A rebuild during the probe, an executable mismatch or a configured
runner fails the arms it serves before any iteration.
The run records:

- what was asked for
- the bin and the features cargo resolved for it
- the snapshot's digest
- for a bench with `rustflags`, the resolved tokens and how they were
  injected

Calls run the snapshot directly with the build's recorded environment and
the additions for that call. A `program` call runs another executable
with the inherited environment and the call's additions (see binary_with).

Once the build, snapshot and probe have succeeded, brokkr checks the tree
built again, the worktree under `--commit`. A pending stop interrupts the
build before any iteration. If the tree's HEAD is no longer
the commit resolved for the invocation, the build may have read either
tree, so its arms fail there, stored with what it built and no iteration.
Otherwise, without `--commit`, brokkr reads the live tree's state again,
and the run is dirty if the tree was dirty before the build or is now (see
Stored runs). Each live dirt reading, the first just before the build and
this one, sits between two HEAD reads and is recorded only if both are
still the commit; a move fails the arms the same way, since the reading
could belong to another commit, the first before anything builds.

A build whose compile, snapshot or probe fails gets neither second reading.
The check compares two observations, so it doesn't see a change present at neither,
such as a checkout moved and moved back, or an edit undone before the
check.

## Iteration

Each iteration is a fresh Lua state, so no global survives from one to the
next. It runs the one copy of the script read when the run began, so an
edit during a run changes nothing. The chunk's top level runs first,
untimed. Then brokkr calls `bench(params, keys)`, and the iteration's wall
runs from that call to its return.

`params.NAME` is each bound param's entry:

- for a `from` param, the value at its chosen key in the resolved config, a
  table, string or number, a fresh copy each iteration, with a bound file
  entry's `file`, or a plain dataset's `path`, replaced by an input handle
- for a plain param, its string; an `integer`, `number` or `bbox` param's
  too, as given, once binding has checked it
- for a `many` param, its list of entries, in bound order

`keys.NAME` is the chosen key, a list for a `many` param, since an entry has
no room for its own. A fanned param holds the arm's one value. An unbound
param is nil in both, and a `required` one never is. TOML integers beyond
2^53 arrive as their decimal text, and datetimes as their TOML text.

The whole block is measured. brokkr's own work for each `binary()` call,
admitting it, preparing its spool and marker FIFO, and releasing it, is
inside the wall, and brokkr records each child's own wall and start offset
beside it. The console labels the iteration's elapsed time `bench block`.

An iteration is ranked on that block wall unless one of its calls is marked
`measured = true` (see binary_with). Its result is then that child's wall,
from launch to reap, so setup children, cache preparation and Lua
bookkeeping fall outside it. Process startup is still inside: a workload
that must leave it out reports its own figure in `record`, which is shown,
never ranked on. At most one call per iteration may be marked.

`bench()` returning nothing completes the iteration with a nil verdict; a
string completes it with that verdict; anything else fails it. Then brokkr
reads `record`, which must be a table with string keys holding, below it,
tables (string keys, or a list 1..n), strings, finite numbers, booleans and
`json.null`, nested at most 64 deep. Anything else, a handle included,
fails the iteration (see JSON). `record` starts empty every iteration.

The run stops at the first iteration that doesn't complete. When all
complete with one verdict, the run completed, and its result is the first
fastest iteration. Iterations that disagree on the verdict fail the run, and
so do iterations of which some marked a `measured` call and others didn't.
A run ranked on a measured call pairs only with runs ranked the same way, so
`brokkr results --compare` never sets a child's wall against a block's.

## Builtins

Scripts are dellingr Lua (`brokkr man bench-config`), with no `io`, `os` or
`load`, so every child goes through brokkr. dellingr's own `require` is
absent too; brokkr's loads `bench_lib` modules alone (see Modules).

A chunk's top level, the script's and every module's, is declarations and
computation. No builtin there launches a child, makes or reads a handle, or
asks git (`since()`). It may call `require`, `config()`, `json`, `fail()` and
`print`, the same in every phase, so loading a script or a module does the
same thing whichever phase it is loaded for.

The builtins are:

- **`require(name)`**: the export of the `bench_lib` module `name` (see
  Modules). Allowed at top level too, and anywhere after it.
- **`binary(...)`**: run the built executable once and wait for it. Only
  inside `bench()` and `validate_built()`. `binary_with`'s `program` runs
  another executable instead.
- **`binary_with(options, ...)`**: `binary()` with call options (see
  binary_with). Only inside `bench()`, inside `preflight()` with `program`
  (see Preflight), and inside `validate_built()` without it (see Validate
  built).
- **`output(name)`**: a handle on a fresh path under the iteration's `out/`,
  not created. Only inside `bench()`.
- **`scratch(name)`**: a handle on a fresh empty directory under the
  iteration's `scratch/`. Only inside `bench()`.
- **`read(h)`, `write(h, data)`, `filesize(h)`**: brokkr's own file access
  through a handle (see Files). Only inside `bench()`.
- **`page_cache(path, mode)`**: whether a bound input can be prepared
  `"cold"` or `"warm"` (see Page cache). Only inside `preflight()`.
- **`json.encode(v)`, `json.decode(s)`, `json.null`**: JSON (see JSON).
  Allowed at top level too.
- **`since(sha)`**: whether the commit under test, the `--commit` one else
  the checkout's HEAD, is `sha` or descends from it. A sha git can't resolve
  fails the iteration. Only inside `bench()`, `preflight()` and
  `validate_built()`, never at top level or in `validate()`. brokkr uses the
  revision identities it resolved to plan the invocation. Other spellings
  resolve on first use and keep that identity through preflight and
  measurement. Each commit under test checks ancestry once per resolved
  commit.
- **`config()`**: a fresh copy of the resolved config (`brokkr man
  bench-config`, The resolved view): this host's datasets, `data`, `host`
  and every other table as composed, file paths absolute. Allowed at top
  level too. Its file entries hold plain path strings, not handles. A file a
  script picks from it is undeclared and unpinned, so bind it with a param
  to have it reserved, digested and paired.
- **`fail(reason)`**: fail the iteration with `reason`.
- **`record`**: the table stored with the iteration (see Iteration).
- **`print(...)`**: a `[bench]` message on brokkr's console with the
  source and line when known. An inline script uses its config file's line
  numbers when brokkr can map them.

A handle is a table whose `path` field is the path as a string. Passing the
handle itself to `binary()` reserves what it names for that call; passing
the string doesn't. brokkr reserves an input handle, a bound file, for
reading by the call, an output or scratch handle for writing, and a
result's `stdout_file` or `stderr_file` for reading. A table is a handle
because of a metatable brokkr made and protected (`getmetatable` answers
`false`, `setmetatable` refuses), never because of a key, so no table of
config data or decoded JSON is taken for one. `record` and `json.encode`
refuse a handle: store `h.path`.

brokkr pins each input before preflight and hashes and reads that same
object. An iteration or declared call refuses an input path that now
names a different object. A child receiving a path in its arguments opens
the file itself.

Every builtin but `print` checks for a pending stop before it looks at its
arguments (see Interrupts). A builtin's failure ends the iteration with its
reason after the script line that called it (`brokkr.toml:14: binary(): the
call was refused: ...`), `fail(reason)` and `r:ok()` included. A Lua error
keeps dellingr's message and traceback. An inline script's lines are its
config file's (`brokkr man bench-config`, Inline line numbers).

## binary

`binary(...)` runs the built executable once. Its arguments become the
child's argv in call order:

- A string or number is one argument, and a handle its path.
- A table of flags is emitted at its place, sorted by key: a one-character
  key as `-k`, a longer one as `--key`. `true` is a bare flag and `false` is
  dropped. A string, number or handle is a separate following argument
  (`--jobs 4`, never `--jobs=4`), and a list repeats the flag once per
  element.

An integral finite number within +/-2^53 is written as exact decimal text,
zero as `0`. Other numbers keep Lua's `%.14g` spelling. The same applies to
numeric environment values. Script-side `tostring` and concatenation keep
Lua's formatting.

```lua
local r = binary("cat", input, { jobs = 4, output = output("out.pbf") })
```

Each child runs in its own working directory under the iteration's `work/`,
including with `--commit`. Use a handle or an absolute path for a file
outside that directory. brokkr sets `BROKKR_MARKER_FIFO` to a fresh FIFO
in the working directory and passes the orphan marker when registered.
Stdin is empty unless `binary_with` gives one.
Stdout and stderr are each written in full to a spool in the iteration
directory. The result is a table:

- **`exit`**: the exit code, or nil when a signal ended it.
- **`signal`**: that signal.
- **`stdout`, `stderr`**: the first MiB of each, exact bytes.
- **`stdout_truncated`, `stderr_truncated`**: whether there was more. A
  truncated preview fails nothing: the cap is by design. An incomplete read
  of the observed range fails the call.
- **`stderr_tail`**: the last MiB of stderr, exact bytes, or the whole of
  it, as `stderr` is, when there was no more. `stderr` and `stderr_tail`
  read against one observed size.
- **`program`**: the executable's file name.
- **`stdout_file`, `stderr_file`**: handles on the spools holding the
  child's whole stdout and stderr. Pass one to another call (read), as its
  `stdin`, or to `read()` and `filesize()`. Pipelines run eagerly: one
  call's output reaches the next through this file, never a pipe between
  two running children.
- **`r:ok()`**: returns `r` when the child exited 0 or was stopped at its
  `stop_at` marker (see binary_with). Otherwise it fails the iteration,
  naming how the child ended and its last non-empty stderr line within
  `stderr_tail`, or within `stderr` for a hook's result (see Preflight).
  brokkr escapes control characters and shows at most 2000 characters,
  including escapes and `...` when it cuts the line. Cleanup after an error
  can write the line brokkr quotes.

The spools go with the iteration. The store keeps a child's stderr size and
its last 64 KiB (see Stored runs).

An exit code is the script's to judge, so a nonzero exit fails nothing by
itself. These end the iteration before the script sees a result:

- Ctrl-C or `brokkr kill`: brokkr stops the child's process group and the
  iteration is interrupted
- a child that couldn't start or be waited for
- a child that outlived its call's `deadline` (see binary_with) or the
  iteration's (see Iteration deadline)
- a child whose descendants still hold its reservation once the release
  window after its exit has passed

## binary_with

`binary_with(options, ...)` is `binary(...)` with a table of options first.
The arguments after it follow `binary()`'s rules exactly, so a child's own
`--env` flag is still `{env = ...}` among them:

```lua
local cfg = output("cfg.json")
write(cfg, json.encode({ input = params.input.file.path }))
local r = binary_with({
    env = { RUST_LOG = "info" },
    reads = { params.input.file },
    stdin = earlier.stdout_file,
}, "run", "--config=" .. cfg.path)
```

The options are below. Any other key is refused, so a misspelt `writes`
never runs a call with less declared than meant.

**`env`** adds variables to the child's environment, `NAME = value`. Names
match `[A-Za-z_][A-Za-z0-9_]*`, and `BROKKR_*` is refused, since it is
brokkr's own channel to a child, the marker FIFO among it. Values are
strings or finite numbers, written as an argv number is, with no NUL.
Call entries override the base environment (see Build). For an external
program, the launch policy sets `CARGO_CACHE_RUSTC_INFO=0` after applying
entries from the call. For an iteration child, brokkr stores the call's
entries, its marker FIFO and any generated hotpath settings, with
credentials redacted.

**`reads`, `writes`** are lists of handles the call reads or writes. They
override what passing a handle gives it, and declare a handle the argv
doesn't show, such as a path inside a file the script wrote or a
`--output=PATH` spelling. They take handles only, since a path string
declares nothing. A handle in both is refused, and so is an input, a
`stdout_file` or a `stderr_file` in `writes`: all are read-only for the run.

**`stdin`** is a file handle, an input, an output, a `stdout_file` or a
`stderr_file`, that the child reads as its stdin from its start. brokkr
opens it as `read()` opens a file and declares it read for the call, over an
output's default write. In `writes` too, it is refused.

**`hotpath`** is a stage name, in a param name's grammar: lowercase, a
letter first, then letters, digits, `_` or `-`. It marks the call as an
instrumented stage whose hotpath report brokkr captures (see Hotpath
capture). brokkr refuses any `HOTPATH_*` in `env` beside it.

**`stop_at`** is a marker name of letters, digits and `_`, so never the
FIFO's `@` counter or `%` call-tag form. It may be a span end such as
`PASS1_END` or a point marker such as `LOADED`, matched exactly. brokkr ends
the child, its whole process group, once it sees the first marker of that
name on the child's own marker stream; a call-tagged marker never stops it.
A bare `FOO` never falls back to `FOO_END`, so a name matches one marker,
and a `-FOO` shorthand is refused.

The result then has `stopped_at`, that name, and no `exit` or `signal`. The
marker wins over whatever the child did after it, a nonzero exit included,
since the phase it ends was complete. `r:ok()` passes it, and brokkr stores
the child with that marker as its ending. The marker is a required boundary:
a child that ends any other way, an exit 0 included, fails the iteration
naming the marker and how the child ended, so a renamed marker never turns a
phase run into a full one. brokkr stores that child as it came.

What counts is that the stop fired, not that the marker text appears in the
evidence. Once the child has exited, brokkr takes one last look at the FIFO,
and a marker a descendant writes after that look stops nothing. One written
between the exit and that look still does, since brokkr can't tell it from the
child's own (`brokkr man measure run-lifecycle-stop-markers`). A child whose
failure must never be read as a stop has to end its descendants before it
exits.

A script that wants no stop passes no `stop_at`. Runs pair on params, never
call options, so a stopped run and a full one are different arms only when
the stop is a bound param. The one exception is how a stop was timed: a run
whose result holds a stopped call never pairs with one an older brokkr
stopped (`brokkr man results compare`).

Writing the marker wakes brokkr, which stops the child once it recognizes the
marker, with no bound on how long after. The child's wall to the marker ends
at that recognition, or at its exit if brokkr observed that first
(`brokkr man measure run-lifecycle-stop-markers`). The block's wall also
includes ending the child, up to the grace below. A retained marker's stamp gives the phase end in `brokkr sidecar`.
The stop can still fire once the run's retention budget is spent
(`brokkr man measure capture-limits`). Beside `hotpath`, brokkr sends the
process group of a child still running one SIGTERM and waits up to 30
seconds, never past the call's `deadline`, for it to exit before the SIGKILL.
A build that
cancels on SIGTERM can then unwind and write its report (see Hotpath
capture). brokkr SIGKILLs the group once the child
exits too, so the report is the child's to write before it exits, and a
helper of its still running is ended.

**`program`** is an external program to run in place of the built
executable, everything else about the call unchanged: its borrow, spool,
marker FIFO, sidecar and options. brokkr looks a name without `/` up on the
child's `PATH`. The call's `env` overrides the inherited value. An unset
or non-UTF-8 `PATH` leaves no search directories. Relative entries use the
project root and an empty entry means that root. A name with `/` is a path
relative to the project root if it isn't absolute. The first regular file
this user may execute wins. Its absolute path must be UTF-8. brokkr
executes that path without a second `PATH` lookup or shell fallback.

Before the child clock starts, brokkr reads the file and records its digest
or why it couldn't be read. `brokkr results --compare` uses this observation
to name a `lua5.4` that changed between runs. The file at the path can
change between that read and exec. For a script, the digest covers the script
file alone. A program that can't be found or started fails the iteration
naming it. A preflight checks presence beforehand (see Preflight).
Comparing against a reference implementation is the use case:
`binary_with({program = "lua5.4"}, script)` beside `binary(script)`.

**`measured`** is a boolean; `true` makes this child's wall the iteration's
result (see Iteration). For a call stopped at its `stop_at` marker, that is
the wall to the marker, not the child's lifetime. A second marked call in one
iteration fails it before launching, and brokkr stores the child with the mark.

**`cold`, `warm`** are lists of input handles that brokkr advises out of the
page cache, or reads through into it, after admitting the call and before
launching it, then checks and stores (see Page cache).

**`deadline`** gives the child an optional wall deadline in positive
seconds, fractions allowed. Each call counts from its own launch.
Executable resolution, digesting for an external bench child, admission,
and any `cold` or `warm` preparation come first. brokkr kills the process
group of a child still running once the deadline passes. The iteration
fails naming the call and the bound. brokkr stores the child's deadline
ending and keeps a hotpath report the child wrote before the kill.

After the child, brokkr waits for the call's reservation to be released
(see binary). Lua runs until it returns, fails or you stop it (see
Interrupts). Publication follows the retry policy in Destination.

The deadline also ends a stop marker's SIGTERM grace. A leader still
running at the deadline yields a deadline failure. A leader already
exited when brokkr checks can keep its own ending. After SIGKILL, brokkr
waits up to 2s to reap the leader and reports if the kernel still hasn't
returned its exit. A descendant outside the group can survive. A
descendant still holding the borrow can fail the call (see binary).

## Hotpath capture

A call marked `hotpath = STAGE` gets three variables, in every run,
`--hotpath` or not:

- `HOTPATH_METRICS_SERVER_OFF=true`
- `HOTPATH_OUTPUT_FORMAT=json`
- `HOTPATH_OUTPUT_PATH`, a report file brokkr makes empty under the
  iteration's private `profile/` area and declares written by the call

An instrumented build then never starts hotpath's metrics server or prints
its table. The script never holds the report's path as a handle.
An unmarked call of `bench()` uses the `HOTPATH_*` values from its base
environment or its `env` option.

Once the call has finished, its child reaped and nothing it started still
holding its reservation, brokkr judges the report whatever the exit, and
stores what it found on the child:

- **`captured`**: with the report.
- **`missing`**: still empty, since nothing wrote one, as an
  uninstrumented build doesn't.
- **`invalid`**: not a JSON object, or not one `json.decode` takes.
- **`unreadable`**: it couldn't be read, or something the child started
  still held the call.
- **`over_budget`**: past 16 MiB on disk or as the store serializes it, or
  past what is left of the run's 128 MiB of reports. brokkr charges the
  serialized size for reports it keeps.

The budget bounds the reports alone. Records, evidence and a report a script
copies into `record` count separately. See Destination for the remote
request limit and which iterations brokkr keeps when a run exceeds it.

The result has `hotpath_status`, the report as Lua values in `hotpath` when
captured, and `hotpath_error` for invalid and unreadable. A returned result includes
the child's exit and output even when the report is missing, invalid,
unreadable or over budget. A deadline or failed borrow release can end the
call before it returns a result. The stored child still has its capture.

Each capture is identified by its stage and its occurrence: the stage's
marked calls so far in the iteration, counted from 1 whatever became of
them. `brokkr results` shows and compares captures by both, so a call one
side makes only conditionally shifts the later occurrences of its stage.

When its marker arrives while it runs, a marked call with `stop_at` is stopped
by one SIGTERM, then SIGKILLed if it hasn't exited within 30 seconds or by its
call's `deadline`, whichever comes first. A program that treats SIGTERM as
cancellation and drops its hotpath guard on the way out, as pbfhogg's CLI
does, writes a report covering its run up to the marker plus the
unwinding. One killed by the SIGTERM, or still running at the SIGKILL,
writes none, and its capture is `missing`.

Under `--hotpath` or `--alloc`, an iteration that completed fails if any
marked call didn't capture, naming each, or if no call was marked. brokkr
stores its children, captures and record as they came. Without either flag
nothing is required: a capture is evidence only, and a run that captured
anything pairs as incidental, never with clean timing runs (see Stored
runs).

The whole process tree a marked call launches has one report producer. An
instrumented program that runs another instrumented program hands it the
same `HOTPATH_OUTPUT_PATH`, and the file holds whichever wrote last; brokkr
can't tell which process wrote it. Marking is per call, so a pipeline marks
only its instrumented stage.

`record.hotpath` is the script's own, and brokkr never fills it. A script
can set it to `r.hotpath` to render the report beside the record. See
`brokkr man results hotpath-reports` for how brokkr shows
an unreadable report.

## Files

`read(h)` returns the whole file a handle names, `filesize(h)` its size in
bytes, and `write(h, data)` replaces an output's file with the string
`data`. brokkr admits each as it would admit a call reading or writing the
handle. It
refuses a file a child turned into a link out of what the iteration holds,
or onto an input for `write`, and opens the file without following a link.

- `read` and `filesize` take an input, an output, a `stdout_file` or a
  `stderr_file`. A spool's handle reads as the bytes its call wrote, and one
  a later child replaced is refused. `read` refuses a file past 16 MiB, the
  most a script's string holds, and `filesize` a size past 2^53.
- `write` takes an output only, since an input and a spool's handle are
  read-only for the run. It fills a fresh file and atomically renames it
  over the output, refusing a directory. A file a child hard-linked to the
  output keeps its contents, since `write` never writes through the old
  name.
- A scratch handle names a directory, which none of them takes.

## Page cache

A call prepares its inputs' page-cache state itself, with no `dd` or
`fincore` from the child's `PATH`:

```lua
binary_with({ cold = { params.input.file }, measured = true },
    "cat", params.input.file)
```

These rules apply to `cold` and `warm`:

- Each takes a list of input handles, bound file params, each one the call
  passes in its argv, `reads` or `stdin`. An output, a spool, or an input
  the call doesn't pass is refused, so what brokkr prepares is always a file
  the child is given.
- After admitting the call, brokkr opens each file as `read()` opens it, and
  everything after acts on that descriptor. Two listings of one file, one
  inode, in one mode are one account naming both paths; in both modes the
  call is refused. So is a call whose declared writes, by their own path,
  already name a prepared file when brokkr looks. brokkr doesn't search a
  directory the call writes, and a link a child makes later is the child's
  own. When a prepared input is the call's `stdin`, the file opened as its
  stdin must be the one prepared.
- brokkr prepares every file before it scans any, so preparing one never
  silently undoes another's observation. `cold` writes back what is dirty,
  then advises the whole file out (`posix_fadvise` `DONTNEED`). `warm` reads
  it through in bounded positional reads, refusing a file that ends early.
- brokkr then scans each file with `mincore` in bounded windows, counting
  its resident bytes up to its end, and checks its size and observability
  again. `cold` must find none resident and `warm` every byte. Anything
  else fails the iteration before the child launches, naming what was seen
  and what can cause it. A sparse file or a memory limit gets no allowance.
  brokkr checks for a stop between windows and again before the launch.
- The kernel discloses a file's residency only to a process that owns the
  file, is capable over it, or may write it. To anyone else it reports every
  page resident. brokkr doesn't work out which of these holds. It maps a page
  of the same open file far beyond ordinary inputs, never touches it, and
  asks `mincore` about it. "Not resident" is an answer the kernel gives only
  when it discloses residency, so brokkr accepts that answer alone. A
  read-only mount or a read-only mode doesn't by itself stop brokkr from
  observing an input you own. An input whose residency is withheld is
  refused, also in a user namespace where its owner merely compares equal to
  brokkr's user.
- brokkr asks before the preparation and after the scan. It assumes that the
  kernel's decision, and the file the descriptor maps on a stacked
  filesystem, stay the same in between. A scan can't show a decision that
  failed for a moment, since the kernel hides that error as it hides a
  refusal.
- An empty file has no residency to disclose, so brokkr accepts it without
  asking. A nonempty file directly on hugetlbfs is refused, since `mincore`
  answers there from the mapping's huge pages, not from what the file holds.
- The preparation runs after the call's admission and before its launch, so
  it is inside the block's wall and outside the child's: with `measured =
  true` it is outside the result.
- The child stores its account (see Stored runs): the procedure, the scan
  interval from the block's start, and per file its paths, mode, size and
  resident bytes. A failed preparation stores no child. The iteration's
  reason accounts for every file: scanned with its count, prepared and not
  scanned, failed with why, or not attempted.

What this establishes is narrow:

- The counts are what brokkr accumulated while it queried every page during
  the scan interval, not one snapshot of every file at once.
- The kernel reports a page under read as not resident.
- Nothing keeps the cache as it was found once the child runs, including a
  page another reader or memory pressure moves.
- The state of device, controller and metadata caches is neither reset nor
  established, though the write-back and reads may change it.

`page_cache(path, mode)`, inside `preflight()` alone, checks what brokkr can
detect beforehand of a bound input. `path` is the string `params` gives; any
other path is a script error. It opens the file as an iteration would, and
when the file has data, checks observability and maps and queries its first
page. Preparation checks the requested state at call time. It returns nil
when the conditions hold and the reason otherwise, for the script to
`fail()` with. It prepares and reads nothing, and passing it isn't support:
the call establishes and checks everything again.

```lua
function preflight(params)
    local why = page_cache(params.input.file, "cold")
    if why then fail(why) end
end
```

## JSON

`json.encode(v)` returns compact JSON text, object keys sorted, and
`json.decode(s)` returns one JSON document as Lua values. The shape is
`record`'s: string keys an object, a list 1..n an array, nothing nested
deeper than 64, finite numbers, UTF-8 strings, and no handle or function.

- An array `json.decode` makes, and every list brokkr hands a script
  (`params`, `keys`, `config()`), has brokkr's array metatable, so an empty
  one encodes, and records, as `[]`. A plain empty table is `{}`.
- `json.null` stands for null inside a table, so `[1,null,3]` decodes to
  three elements, and `v == json.null` tests for it. Decoding always uses
  brokkr's own null, whatever the script assigns to `json.null`, and
  brokkr refuses a `json.null` with keys set in it.
- `json.decode` refuses a key given twice in one object. An integer within
  2^53 is a number, and one beyond it, up to 64 bits, is its decimal text,
  as the resolved view hands TOML integers. A number with a fraction or an
  exponent, or an integer past 64 bits, is a double. Whole numbers within
  2^53 encode as integers.
- `json.encode` refuses output past 16 MiB. Each reference to a shared
  table counts separately, as it does in a remote publication. For a
  contract test, keep each expanded `run(spec)` within 256 MiB. brokkr
  counts at least one byte per value, two per table, the UTF-8 bytes of
  strings and keys, quotes and the colon after each key.

## Interrupts

What Ctrl-C does depends on where it arrives:

- **During a preflight**: it stops the preflight's child and ends the
  invocation as an interrupt, with nothing stored, since no arm was
  attempted.
- **During `validate_built()`**: the same, a failed build's run included.
- **During an iteration's child**: it stops the child and ends the iteration
  interrupted. brokkr stores the run as interrupted, and the command exits
  as an interrupt.
- **During Lua**: brokkr polls for a stop at 10 ms intervals. The VM sees it
  at its next safepoint, such as a loop's backward jump or a function call.
  A loop that calls no builtin stops too. A blocked host call can delay the
  stop until it returns.

brokkr stores an iteration a stop reached as interrupted, whatever it would
otherwise have been. A second Ctrl-C while the first is pending takes the
default action and kills brokkr at once. That run isn't stored, and a later
`brokkr clean` or lease scan reclaims its iteration directory.

## Iteration deadline

A bench's `deadline`, or `--deadline`, bounds each iteration. The clock
starts after the iteration's trim, if any, and covers the Lua state's
setup, the script's top level and `bench()`. When it expires, brokkr
interrupts the script as a stop would, at its next safepoint, and stores
the iteration as failed: the iteration passed its deadline. A child
running then is killed with its process group: each child lives no longer
than the iteration has left, or its call's own `deadline` when that is
shorter. A builtin called after the expiry fails at once. A stop that
arrives first still ends the iteration interrupted.

## Iteration directory

Each iteration owns one directory,
`bench-iterations/.brokkr-iteration-TOKEN`, under the host's resolved
`scratch`, by default `data/scratch` under the project root. It holds:

- `out/`
- `scratch/`
- `work/` with each child's working directory and marker FIFO
- the children's stdout and stderr spools
- the marked calls' hotpath reports

brokkr removes it when the iteration ends,
and removes one a crash left behind once nothing that inherited its
reservation is still running. Its outputs and scratch go to that configured
drive.

Brokkr checks where the iteration container resolves, following existing
symlinks before processing `..`. Inside the project's `.brokkr/`, brokkr
allows only the state root's own `bench-iterations/`. Use
`scratch = ".brokkr"` to select that directory. `brokkr clean` checks its
removal candidates against active reservations, including candidates under
Cargo's output directories.

Before the build, and during `--dry-run`, brokkr warns about filesystem
obstacles at the iteration container path, including a dangling symlink at
the container or one of its ancestors.
A symlink to a directory can serve as the container. A preflight or build
can prepare scratch, and lease conflicts can change before an iteration
starts. At the start of each iteration, brokkr checks capacity, creates the
container and checks lease admission. If any of these steps fails, brokkr
records a failed iteration before running `bench()`. See `brokkr man clean`
for the disk gate. The scratch filesystem must support a no-clobber
directory rename, as ext4, XFS, Btrfs and tmpfs do. A crash during allocation
can leave an empty `.brokkr-private-ID` staging directory.
Private cleanup uses Linux `openat2` to stay on the iteration's mount. If
it encounters a nested mount, brokkr keeps the lease and can finish cleanup
after you unmount it.

## Stored runs

brokkr stores every attempted run, a failed build or an interrupted iteration
included, unless `validate_built()` ends the invocation (see Validate built):
one per arm, or under `--rounds` one per cell and per failed build. A run
stores:

- its bound params: each key, its `from` path and a file's digest
- what it measured: timing, `--hotpath` or `--alloc`
- every child's argv, ending, `/proc` samples, marker FIFO records and
  capture losses
- a marked child's hotpath capture
- a `program` child's executable path and digest
- each child's stderr size and last 64 KiB as text, each byte that isn't
  UTF-8 replaced, marked when earlier bytes were dropped, and noted when
  the call was still held as it was read
- for a call that prepared inputs `cold` or `warm`, its page-cache account
  (see Page cache)

`brokkr sidecar UUID` reads one child's evidence through the sidecar views
(`brokkr man measure`, Script-bench children). Stderr tails share a run
budget of 16 MiB of raw bytes, and past it a child keeps its size and no
tail. brokkr never stores the whole stderr; a script that needs more reads
`stderr_file` while its iteration lives.

Runs pair in classes that never pair with each other: timing, `--hotpath`,
`--alloc`, and incidental. An incidental run is a timing run any of whose
children captured a report, since its build was instrumented by other
means. A run whose iterations trimmed (see Trimming scratch) pairs only
with runs trimmed the same way. A run whose result holds a stopped call also
has how the stop was timed in its key.

A run of a dirty tree, dirty just before its build or after it (see
Build), is stored and marked dirty. `brokkr results` lists it with `-dirty`
and never compares it. Dirty follows the measurement policy, so these don't
make a tree dirty:

- a change to the root `brokkr.toml`
- a change to a config file it includes, one that isn't `Cargo.lock` or a
  toolchain file
- a change to a `.md` or `.markdown` file, matched case-insensitively
- untracked files under `.brokkr`

A change to a tracked file under `.brokkr` counts unless it is an included
config file. Submodule changes count even when Git is configured to hide
them.

A `--commit` worktree counts as clean.

brokkr prints the run's uuid whatever `--verbose` says, since it is the one
handle `brokkr results UUID` finds the run by, with where the run went. A
stored run's uuid is shortened (`brokkr man results run-ids`), among the
project's runs as they were before the first build and those this command
stored. A run that can't be stored fails the command naming its uuid whole.
One whose storing may or may not have succeeded says so, naming the latest
attempt whose outcome is unknown, the final failure when a later attempt made it,
and why the retries ended. It points at `brokkr results UUID` with the full
uuid, run from the same project while the same store is configured. A hit
means the store holds a committed run under that uuid; a miss settles
nothing, since an uncertain attempt may still commit.

### Schedule

A `--rounds` run (see Rounds) also stores its schedule:

- the invocation's id
- the whole plan: the axis, every competitor's and workload's label, the
  rounds, and which build each competitor runs in each workload
- its own slot: workload, competitor, round and position in the round
- whether it records a cell, or a build that failed or was interrupted

Every run of an invocation has the same plan, so any one names every slot
planned. A cell records the build it ran as its build made it, once, before
the cells, including whether the live tree was dirty then; its conditions
are its own. The pairing key doesn't include the schedule.

### Destination

brokkr opens the store before anything is built: the local `bench.db`, or
with `results_server` set, it checks that the server answers with this
brokkr's protocol. A server that can't be reached fails the command before
any measurement. The server decides whether it can accept and store a run
when brokkr publishes it. `--dry-run` skips opening the database and
contacting the server.

brokkr retries a local publication a few times at once. Remote
publication can take up to eight attempts within two minutes, including
the exchanges and pauses. A remote write is confirmed when the server
acknowledges that run's UUID under the current protocol.

Before sending a remote run, brokkr saves it as a private file in the
per-user `bench-outbox` directory beside `bench.db`. A failed or uncertain
publication leaves its `UUID.pending` entry there. Run
`brokkr bench --replay UUID` from the same project with the original
results server configured.
Replay sends the saved run with its original UUID and removes it after
the server confirms it. If a replay fails, the run's outcome stays unknown
even when the server refused every attempt, since the first send may have
stored it. Replay takes the brokkr lock.

The complete remote request can be up to 256 MiB. brokkr checks the
fixed evidence before measuring and charges iterations and newly requested
module sources as it collects them. If the next iteration would exceed
the limit, brokkr records a failed run with the iterations already
admitted and stops the invocation.

A Ctrl-C that stopped the run still leaves it one publication attempt.
A Ctrl-C during retries ends them once the attempt in flight returns.
The whole invocation holds the brokkr lock, including every arm's or
cell's publication.

### Host state

Each admitted iteration also stores what the host's writeback and its
scratch drive were doing. brokkr reads these before `bench()`, every 100 ms
through it, after it, and once more after the iteration directory is
released:

- the block device holding the iteration directory, a partition's whole
  disk
- `/proc/meminfo` `Dirty` and `Writeback`
- that device's cumulative write, write-wait, in-flight and discard
  counters

It also stores the cell before it on this host. Every iteration records
itself in a per-user cursor beside the brokkr lock as it starts, and again
once released. The next one, in any project, arm or invocation, then names
its predecessor whether or not that run was ever published, or says the
predecessor never recorded an end. A same-boot predecessor's ending counts
only when both iterations saw the same boot-clock offsets, so a time
namespace can't fake a gap. The run also records the latest eligible
completion from a command-history snapshot taken before the run starts, and
when `fstrim.timer` last fired, read from the system timer's persistent
stamp.

`brokkr results UUID` shows for each iteration:

- its trim, when its arm trims (see Trimming scratch)
- its device
- the gap from its predecessor: elapsed, and what the device wrote and
  discarded in it, when both name one device instance
- its starting `Dirty` and `Writeback` and their peaks
- the device's writes and mean write wait through it

`brokkr results --compare` names where the result iterations' start state
or gap differ, and `brokkr sidecar` gives each phase of a child its host
window. A trim `fstrim()` asked for is stored by name with the iteration
(see Trimming scratch). Any other trim, `brokkr fstrim` between two runs
or a manual one, shows only as discards in the gap. A rest between cells is a `binary_with({program = "sleep"}, "60")` call, which
its iteration then records, or a bench of its own that the next cell names
as its predecessor.

### Stored config

The stored config is one versioned TOML document with these tables:

- **`[run]`**: the live project root and build root, under `--commit` too.
- **`[script]`**: the bench, the file its script came from, and the exact
  source as `source`, or `source_hex` when it isn't UTF-8.
- **`[modules.NAME]`**: each module the run asked for whose source brokkr
  read in full. It has the module's file as `origin` and its exact source
  in the same format as the script.
- **`[config]`**: brokkr.toml as composed, includes folded and the
  user-wide layer beneath, every table's keys sorted.

`brokkr results --compare` names what moved in it between two paired runs.
brokkr doesn't store the resolved view a script saw, since it derives from
this document and the run's hostname.
