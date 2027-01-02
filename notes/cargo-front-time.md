# Warm cargo front ends on bygg

Measured 2027-01-02 for brokkr issue 338. The checks used private clones
of straumr d19e31b5, bifrost eb43b88c and protohoggr 806cb58. Each clone kept
its own target across runs. The control was the installed e6b4eec9a.
The trials used private release builds of both binaries from that revision.

## What a call costs

Sum the durations of the `planning` and `cargo` spans in
`brokkr profiling show ID --json`. Both include child startup and
collection. Only the first counts requests that stop at the plan.
Neither measures time to construct the graph alone.

A separate warm straumr check with timestamps in `cargo-front/src/build.rs`
spent 15.285 s across 225 calls. Each timestamp followed the preceding
work, with one write per request after writing the outcome.

| Work in seconds | 69 plan only | 156 build |
|---|---:|---:|
| Remove old replies and prepare environment | 0.488 | 1.115 |
| Initialize git and configure Cargo, take doc lock if needed | 0.238 | 0.519 |
| Load workspace | 0.307 | 0.685 |
| Options and manifest diagnostics | 0.013 | 0.027 |
| Create build context including compiler probes | 2.244 | 4.820 |
| Select, plan and write plan | 0.130 | 0.254 |
| Restore docs and check inputs | | 0.300 |
| Compile pass including Cargo freshness and launch data | | 2.445 |
| Finish inputs and save docs | | 0.005 |
| Drop build state | 0.129 | 0.215 |
| Write outcome | 0.055 | 0.184 |

About 1.11 s falls outside these intervals, including parent overhead,
process startup, reading the request, instrumentation and final teardown.

A separate `perf record -e cpu-clock:u -F 499` run measured 15.924 s
in the spans and 15.430 s from fork to exit of the front ends. Of that,
225 sysroot probes took 1.490 s. Three more probes per request through
the guard took 2.746 s together. The first cost overlaps environment
setup above and the second overlaps graph construction. The 675 guarded
probes include 129 through clippy-driver. No units rebuilt.

Of 3,314 user CPU samples attributed to the front end's main thread
name, 69 were in the dynamic loader and 671 in symbols matching
`malloc|free|unlink_chunk|tcache`. These proportions exclude time in
the kernel and children. They motivated trying another allocator.

Bifrost spent 11.327 s in 146 calls in its instrumented run. Its 42
plan-only and 104 build requests spent 6.340 s creating the build context,
0.307 s loading the workspace and 1.735 s in the compile pass.

## What reuse would have to prove

Straumr made 69 dependency plans, 43 Clippy calls, 43 rustdoc calls,
35 member checks, 34 preparation calls and one doctest build. The
two preparation passes straddle the join of background scripts.
The second pass can see changes to a source file, generated input or
a built executable. Matching request arguments don't establish freshness.

Reusing a Cargo context would also reuse observations of config,
environment, sources and toolchains. The front end sets process variables
before starting threads. A loop around the current entry point loses
that guarantee. Cargo's compiler info cache misses inherited environment
changes and brokkr disables it. Parallel resolution can update Cargo.lock
or start a wrapper before an earlier request fails. A lock on the target
doesn't serialize those effects across targets.

In the control run that captured plans, removing only the plan and
outcome paths left 62 distinct plan-only requests and 128 distinct build
requests in straumr. The seven later plan matches took 0.412 s and
the 28 later build matches took 2.077 s. This comparison ignores the
child environment, including differences between CPU lanes. It gives
an upper bound for skipping repeats of the same request document.

## Allocator trials

The first trial selected snmalloc in the Rust binary that links Cargo.
The `build_cc` feature uses the existing cc crate. The host needs a
C++20 compiler and the resulting binary here links libstdc++.
The build-plan compatibility ID changes automatically. The request,
plan and outcome still use format 6. The store, obligations and launch
protocols are unchanged. Neither compatibility generation needs to move.

Two other candidates had side effects. With mimalloc 0.1.52,
`MIMALLOC_SHOW_STATS=1` added statistics to the front end's stderr.
The rpmalloc 0.2.2 binary exported its own `pthread_create` and relied
on dynamic symbol lookup to start threads. The first trial excluded both.

## Warm comparisons

Each row gives the sum of the front-end calls in seconds, then the
median of the whole command's `work_us` in seconds. Work includes
preflight and excludes lock wait. The five controls include three
initial runs and two returns to the installed binary. The three trials
use the final build with `build_cc`. One run per binary also copied
request and plan files on rename with inotify. The CPU sampling and
stage timing runs above are separate. Other work on the host can
affect these times.

| Checkout | Binary | Front-end sums | Median sum | Median work |
|---|---|---|---:|---:|
| straumr | installed | 15.342, 15.128, 15.758, 15.485, 15.407 | 15.407 | 59.522 |
| straumr | trial | 15.264, 13.864, 13.969 | 13.969 | 58.169 |
| bifrost | installed | 11.479, 11.285, 11.168, 11.215, 11.217 | 11.217 | 28.391 |
| bifrost | trial | 9.893, 9.789, 9.778 | 9.789 | 27.001 |
| protohoggr | installed | 0.959, 0.879, 0.890, 0.903, 0.912 | 0.903 | 2.477 |
| protohoggr | trial | 0.877, 0.883, 0.877 | 0.877 | 2.461 |

All ran the default check with zero units rebuilt. The small project's
work times overlap. One straumr trial also took longer overall than any
control. Expect variation around the median saving.

Pairing requests by their contents except the two reply paths, in order
within each set of matches, gave byte-identical plans for all 225, 146
and 24 calls respectively. Bifrost and protohoggr repeated no plan-only
requests. The upgrade test counted zero compiler calls for check, clippy,
test and run on the first switch and on repeat.

Adding a comment to protohoggr's library rebuilt 26 units with either
binary. Restoring the file also rebuilt 26 with either binary. After
each of those four checks the other binary found zero units to rebuild.

## Replacing snmalloc

A second series on bygg used fresh private clones at the same revisions,
the installed system allocator control and private release builds with
mimalloc 0.1.52. The first straumr control also sampled process arguments
and took 17.119s in the front end. Its plans count below, its time does
not. The other controls include returns to the installed binary. The
front-end sums and median work times use the same definitions as above.

| Checkout | Allocator | Front-end sums | Median sum | Median work |
|---|---|---|---:|---:|
| straumr | system | 15.485, 15.538, 15.507 | 15.507 | 59.725 |
| straumr | mimalloc | 13.975, 13.963, 14.031 | 13.975 | 58.037 |
| bifrost | system | 11.592, 11.226, 11.309 | 11.309 | 28.722 |
| bifrost | mimalloc | 9.910, 9.928, 9.975 | 9.928 | 27.413 |

Mimalloc saved 1.532s and 1.381s, close to the earlier savings with
snmalloc. The build of libmimalloc-sys 0.1.49 uses the existing C
compiler on Linux. The front end here has no dependency on libstdc++.
The optional statistics on standard error are acceptable.

The first pair of warm runs in each clone produced byte-identical plans
for all 225 and 146 requests, paired as above. No warm check rebuilt a
unit, including the switches in both directions.

## Compiler answers within one check

The guard sees a different `BROKKR_EXEC` for every front end. This is
the observation label, independent of the lane. The key ignores only
that label. It includes the hold nonce, all lane variables and the
compiler arguments. The guard still classifies every invocation and
runs every nested wrapper, including clippy-driver. The sysroot client
asks rustup to select the compiler every time. Cargo's persistent cache
stays off.

A private prototype counted hits in the holder. In straumr it reused
500 guarded answers and 202 sysroots. The other 129 guarded probes ran
through Clippy and 69 queries needed a first answer. Bifrost reused
343 guarded answers and 144 sysroots. The counts came from a separate
trial before switching from streams to authenticated datagrams.

| Checkout | Guard only | Guard and sysroot |
|---|---:|---:|
| straumr | 12.042 | 11.273 |
| bifrost | 8.620 | 7.952 |

These are single front-end sums in seconds. Reusing the sysroot was
worth keeping even with the cost of running `rustup which rustc`.

The repeated release runs below used the same two targets as the
allocator comparison. The control adds one return to mimalloc alone.
The trials selected the private guard with `RUSTC_WRAPPER`, so brokkr
marked the build as a one-off and kept the configured builds. The last
trial used a fresh release build after tightening file checks.

| Checkout | Reuse | Front-end sums | Median sum | Median work |
|---|---|---|---:|---:|
| straumr | off | 13.975, 13.963, 14.031, 14.037 | 14.003 | 58.265 |
| straumr | on | 12.955, 11.406, 11.341, 11.470 | 11.438 | 56.437 |
| bifrost | off | 9.910, 9.928, 9.975, 9.926 | 9.927 | 27.271 |
| bifrost | on | 7.961, 8.001, 8.208, 7.906 | 7.981 | 25.410 |

I used the front-end sum for the 2s decision. Reuse saved 2.565s
in straumr and 1.946s in bifrost. Median work fell by 1.827s and
1.861s respectively, computed before rounding. The slowest straumr
trial took longer overall than any of the four controls.

Both the first and last release trials matched the installed binary's
plans byte for byte for all 371 calls. All four trials and the returns
to mimalloc alone rebuilt zero units. The plan comparison removed the
two reply paths from each request and compared the multiset of request
and raw plan digest pairs, preserving duplicate counts.
