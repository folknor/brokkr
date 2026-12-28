//! An iteration against real children spawned through the choke point: the
//! borrow, the spool preview, stderr, and a descendant's late markers.

#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;
use crate::output::ConsoleSession;

static PROGRAM: std::sync::LazyLock<Program> = std::sync::LazyLock::new(|| Program {
    path: "/bin/sh".into(),
    env: crate::launch::probed::test_env(),
});

static NO_ARGS: std::sync::LazyLock<lua::Args> = std::sync::LazyLock::new(lua::Args::default);

fn setup<'a>(script: &'a lua::Script, root: &'a Path, container: &'a Path) -> IterationSetup<'a> {
    IterationSetup {
        script,
        args: &NO_ARGS,
        inputs: &[],
        inputs_held: None,
        config: Arc::new(lua::Value::Table(Vec::new())),
        program: &PROGRAM,
        project_root: root,
        container,
        index: 0,
        since: Since::new(root, "0".repeat(40).parse().unwrap()),
        measurement: store::Measurement::Timing,
        budget: super::Budget::RUN,
        run: &RUN,
        fstrim: None,
        deadline: None,
    }
}

/// The run an iteration belongs to, as far as the cell cursor reads it.
static RUN: std::sync::LazyLock<store::RunDocument> =
    std::sync::LazyLock::new(|| store::RunDocument {
        format: store::DOCUMENT_FORMAT,
        uuid: "0".repeat(32),
        project: "brokkr".to_owned(),
        bench: "test".to_owned(),
        checkout: "/".to_owned(),
        hostname: "host".to_owned(),
        commit: "0".repeat(40),
        dirty: false,
        subject: None,
        started_unix_ms: 0,
        brokkr_version: "0".to_owned(),
        argv: Vec::new(),
        conditions: store::Conditions {
            kernel: None,
            cpu_governor: None,
            avail_memory_mb: None,
            captured_env: BTreeMap::new(),
            previous_command: None,
            fstrim_timer_unix_ms: None,
        },
        build: store::Build {
            target: None,
            profile: "release".to_owned(),
            features: Vec::new(),
            default_features: true,
            resolved: None,
            artifact: None,
            lfs_pointers: None,
            lockfile: None,
            rustflags: None,
        },
        measurement: store::Measurement::Timing,
        params: BTreeMap::new(),
        config: String::new(),
        iterations_requested: 1,
        outcome: store::RunOutcome::Interrupted,
        iterations: Vec::new(),
        schedule: None,
    });

fn script(source: &str) -> lua::Script {
    lua::load_script(source.as_bytes(), Some("test"), None).unwrap()
}

/// `bench(params)` holding `params.input.file`, an input handle on `path`.
fn input_args(path: &Path) -> lua::Args {
    lua::Args {
        params: vec![(
            "input".into(),
            lua::Value::Table(vec![(
                "file".into(),
                lua::Value::Handle(lua::HandleRef {
                    index: 0,
                    path: path.display().to_string(),
                }),
            )]),
        )],
        keys: vec![("input".into(), lua::Value::Text("in".into()))],
    }
}

fn failure(iteration: &store::Iteration) -> &str {
    match &iteration.outcome {
        store::IterationOutcome::Failed { reason } => reason,
        other => panic!("expected a failure, got {other:?}"),
    }
}

fn record(iteration: &store::Iteration) -> serde_json::Map<String, serde_json::Value> {
    assert!(
        matches!(iteration.outcome, store::IterationOutcome::Completed { .. }),
        "{iteration:?}"
    );
    iteration.record.clone().unwrap()
}

#[test]
fn children_write_relative_files_beside_their_leased_marker_fifo() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "child-work");
    let container = root.join("iterations");
    let scratch = root.join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let physical_container = scratch.canonicalize().unwrap();
    std::os::unix::fs::symlink(&physical_container, &container).unwrap();
    std::os::unix::fs::symlink("/bin/sh", root.join("probe")).unwrap();
    let script = script(
        r#"
      function bench()
        local command = 'fifo_dir="${BROKKR_MARKER_FIFO%/*}"; '
          .. 'test ! -e relative-file && test -p "$BROKKR_MARKER_FIFO" && '
          .. 'test "$fifo_dir" -ef . && touch relative-file && '
          .. 'test -f "$fifo_dir/relative-file" && pwd -P'
        record.first = binary('-c', command):ok().stdout
        record.second = binary_with({program = './probe'}, '-c', command):ok().stdout
      end
    "#,
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&script, &root, &container));
    let record = record(&iteration);
    for (key, name) in [("first", "0"), ("second", "1")] {
        let work = Path::new(record[key].as_str().unwrap().trim_end());
        assert!(work.starts_with(&physical_container), "{}", work.display());
        assert!(work.ends_with(Path::new("work").join(name)));
        assert!(
            !work.exists(),
            "the iteration reclaimed the child work directory"
        );
    }
    assert!(!root.join("relative-file").exists());
}

/// An input declared written is refused at the call, through the runner:
/// inputs are read-only for the run.
#[test]
fn an_input_in_writes_is_refused_at_the_call() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "input-writes");
    let container = root.join("iterations");
    let input = root.join("in.txt");
    std::fs::write(&input, b"payload").unwrap();
    let args = input_args(&input);
    let script = script(
        "function bench(params)\n\
           binary_with({writes = {params.input.file}}, '-c', 'true')\n\
         end",
    );
    let inputs = [input.clone()];
    let mut with_input = setup(&script, &root, &container);
    with_input.args = &args;
    with_input.inputs = &inputs;
    let (iteration, _, _, _) = run_iteration(console, with_input);
    let reason = failure(&iteration);
    assert!(reason.contains("read-only for the run"), "{reason}");
    assert!(reason.starts_with("test:2: "), "{reason}");
    assert!(iteration.children.is_empty(), "refused before any spawn");
}

/// A child that turns its output into a link to the input, or a hard link
/// to it, cannot get brokkr to write the input: the link is refused, the
/// hard link cut.
#[test]
fn a_substituted_output_never_lets_write_reach_an_input() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "substituted");
    let container = root.join("iterations");
    let input = root.join("in.txt");
    std::fs::write(&input, b"payload").unwrap();
    let args = input_args(&input);
    let inputs = [input.clone()];
    for (link, expect_refusal) in [("ln -s", true), ("ln", false)] {
        let linking = script(&format!(
            "function bench(params)\n\
               local out = output('o')\n\
               binary('-c', '{link} \"$1\" \"$2\"', 'sh', params.input.file, out):ok()\n\
               write(out, 'clobbered')\n\
               record.back = read(out)\n\
             end"
        ));
        let mut with_input = setup(&linking, &root, &container);
        with_input.args = &args;
        with_input.inputs = &inputs;
        let (iteration, _, _, _) = run_iteration(console, with_input);
        if expect_refusal {
            let reason = failure(&iteration);
            assert!(reason.contains("read-only for the run"), "{reason}");
        } else {
            assert_eq!(record(&iteration)["back"], "clobbered");
        }
        assert_eq!(std::fs::read(&input).unwrap(), b"payload", "{link}");
    }
}

/// read() of an output a child made a link refuses, as does a spool
/// replaced after its call; stdin from a spool is the captured bytes, from
/// the start each time.
#[test]
fn spools_feed_onward_and_a_replaced_one_is_refused() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "spools");
    let container = root.join("iterations");
    let feeding = script(
        "function bench()\n\
           local r = binary('-c', 'printf hello'):ok()\n\
           record.size = filesize(r.stdout_file)\n\
           record.read = read(r.stdout_file)\n\
           local a = binary_with({stdin = r.stdout_file}, '-c', 'cat'):ok()\n\
           local b = binary_with({stdin = r.stdout_file}, '-c', 'cat'):ok()\n\
           record.fed = a.stdout .. b.stdout\n\
           local c = binary('-c', 'cat \"$1\"', 'sh', r.stdout_file):ok()\n\
           record.path = c.stdout\n\
           local e = binary_with({env = {GREETING = 'hi'}}, '-c', 'printf \"$GREETING\"'):ok()\n\
           record.env = e.stdout\n\
           return 'ok'\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&feeding, &root, &container));
    let found = record(&iteration);
    assert_eq!(found["size"], 5);
    assert_eq!(found["read"], "hello");
    assert_eq!(found["fed"], "hellohello");
    assert_eq!(found["path"], "hello");
    assert_eq!(found["env"], "hi");
    let env = &iteration.children[4].env;
    assert_eq!(env.get("GREETING").map(String::as_str), Some("hi"));
    assert!(env.contains_key(brokkr_child_env::MARKER_FIFO_ENV));

    let replacing = script(
        "function bench()\n\
           local r = binary('-c', 'printf hello'):ok()\n\
           binary('-c', 'rm \"$1\"; printf other > \"$1\"', 'sh', r.stdout_file):ok()\n\
           read(r.stdout_file)\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&replacing, &root, &container));
    let reason = failure(&iteration);
    assert!(reason.contains("no longer the spool"), "{reason}");

    // A link onto the input passes authority (the input is read), so it is
    // the open, following no link, that refuses it.
    let input = root.join("in.txt");
    std::fs::write(&input, b"payload").unwrap();
    let args = input_args(&input);
    let inputs = [input.clone()];
    let linking = script(
        "function bench(params)\n\
           local out = output('o')\n\
           binary('-c', 'ln -s \"$1\" \"$2\"', 'sh', params.input.file, out):ok()\n\
           read(out)\n\
         end",
    );
    let mut with_input = setup(&linking, &root, &container);
    with_input.args = &args;
    with_input.inputs = &inputs;
    let (iteration, _, _, _) = run_iteration(console, with_input);
    let reason = failure(&iteration);
    assert!(
        reason.contains("is a link, which brokkr does not follow"),
        "{reason}"
    );
}

#[test]
fn a_child_runs_on_its_borrow_and_reaches_the_script() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "child");
    let container = root.join("iterations");
    let script = script(
        "function bench()\n\
           local r = binary('-c', 'printf out; echo err >&2; exit 3')\n\
           record.stdout = r.stdout\n\
           record.stderr = r.stderr\n\
           record.exit = r.exit\n\
           local out = output('o')\n\
           binary('-c', 'echo written > \"$1\"', 'sh', out):ok()\n\
           return 'done'\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&script, &root, &container));
    assert_eq!(
        iteration.outcome,
        store::IterationOutcome::Completed {
            verdict: Some("done".into())
        },
        "{iteration:?}"
    );
    let record = iteration.record.unwrap();
    assert_eq!(record["stdout"], "out");
    assert_eq!(record["stderr"], "err\n");
    assert_eq!(record["exit"], 3);
    assert_eq!(iteration.children.len(), 2);
    let child = &iteration.children[0];
    assert_eq!(child.ending, store::ChildEnding::Exited { code: 3 });
    assert_eq!(child.program, "/bin/sh");
    assert!(child.origin_offset_us >= 0 && iteration.wall_us.is_some());
    // The owner's release took the iteration directory with it.
    assert_eq!(std::fs::read_dir(&container).unwrap().count(), 0);
}

/// A stderr past a MiB is spooled whole: the script sees its first and last
/// MiB and its file, `r:ok()` names its real last line, and the store keeps
/// its size and a tail.
#[test]
fn a_long_stderr_is_spooled_and_its_end_kept() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "long-stderr");
    let container = root.join("iterations");
    // 1.5 MiB of filler lines, then the failing line.
    let child = "binary('-c', 'head -c 1572864 /dev/zero | tr \"\\\\0\" x | fold -w 63 >&2; \
                 echo >&2; echo \"error: the real cause\" >&2; exit 1')";
    let failing = script(&format!("function bench()\n {child}:ok()\n end"));
    let (failed, _, _, _) = run_iteration(console, setup(&failing, &root, &container));
    let reason = failure(&failed);
    assert!(
        reason.contains("exited 1: error: the real cause"),
        "{reason}"
    );
    let script = script(&format!(
        "function bench()\n\
           local r = {child}\n\
           record.truncated = r.stderr_truncated\n\
           record.head = #r.stderr\n\
           record.tail = #r.stderr_tail\n\
           record.size = filesize(r.stderr_file)\n\
         end"
    ));
    let (iteration, _, left, _) = run_iteration(console, setup(&script, &root, &container));
    let record = record(&iteration);
    assert_eq!(record["truncated"], true);
    assert_eq!(record["head"], PREVIEW_BYTES);
    assert_eq!(record["tail"], PREVIEW_BYTES);
    let size = record["size"].as_u64().unwrap();
    assert!(size > 1_572_864, "{size}");
    let stderr = iteration.children[0].stderr.clone().unwrap();
    assert!(stderr.released);
    assert_eq!(stderr.bytes, Some(size));
    match stderr.tail {
        store::StderrTail::Kept { text, raw, cut } => {
            assert!(cut);
            assert_eq!(raw, store::STDERR_TAIL_BYTES as u64);
            assert_eq!(text.len(), store::STDERR_TAIL_BYTES);
            assert!(text.ends_with("error: the real cause\n"), "{text:?}");
        }
        other => panic!("expected a kept tail, got {other:?}"),
    }
    assert_eq!(
        left.stderr,
        store::STDERR_RUN_BYTES - store::STDERR_TAIL_BYTES
    );
}

/// Past the run's stderr budget a child's tail is not kept, its size still
/// is, and an empty stderr is kept whatever is left.
#[test]
fn a_stderr_tail_past_the_runs_budget_is_not_kept() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "stderr-budget");
    let container = root.join("iterations");
    let script = script(
        "function bench()\n\
           binary('-c', 'echo too long >&2')\n\
           binary('-c', 'true')\n\
         end",
    );
    let mut tight = setup(&script, &root, &container);
    tight.budget.stderr = 4;
    let (iteration, _, left, _) = run_iteration(console, tight);
    let first = iteration.children[0].stderr.clone().unwrap();
    assert_eq!(first.bytes, Some(9));
    assert_eq!(first.tail, store::StderrTail::OverBudget);
    let second = iteration.children[1].stderr.clone().unwrap();
    assert_eq!(
        second.tail,
        store::StderrTail::Kept {
            text: String::new(),
            raw: 0,
            cut: false
        }
    );
    assert_eq!(left.stderr, 4);
}

/// A `program` call runs the external program, found on the child's own
/// PATH, by the absolute path it resolved to, on its own borrow, and the
/// child stores that path and the file's digest; a program that is not there
/// fails the iteration, naming it, with nothing launched for it.
#[test]
fn a_program_call_runs_the_external_program_and_stores_its_identity() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "program");
    let container = root.join("iterations");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("tool");
    std::fs::write(&tool, b"#!/bin/sh\nprintf 'tool %s' \"$1\"\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let source = format!(
        "function bench()\n\
           local r = binary_with({{program = 'tool', env = {{PATH = '{}'}}}}, 'x'):ok()\n\
           record.out = r.stdout\n\
           record.program = r.program\n\
           binary('-c', 'true'):ok()\n\
         end",
        bin.display()
    );
    let running = script(&source);
    let (iteration, _, _, _) = run_iteration(console, setup(&running, &root, &container));
    let found = record(&iteration);
    assert_eq!(found["out"], "tool x");
    assert_eq!(found["program"], "tool");
    let child = &iteration.children[0];
    assert_eq!(child.program, tool.display().to_string());
    let executable = child.executable.as_ref().unwrap();
    assert_eq!(executable.path, tool.display().to_string());
    assert_eq!(
        executable.identity,
        crate::bench::external::observe(&tool),
        "the digest of the file as it stands"
    );
    assert!(
        iteration.children[1].executable.is_none(),
        "the snapshot child makes no separate observation"
    );

    let missing = script(
        "function bench()\n\
           binary_with({program = 'brokkr-no-such-program'}, 'x')\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&missing, &root, &container));
    let reason = failure(&iteration);
    assert!(
        reason.contains("cannot start brokkr-no-such-program") && reason.contains("not on PATH"),
        "{reason}"
    );
    assert!(iteration.children.is_empty());
}

/// A hotpath report as the crate writes one, as a shell `printf` argument.
const REPORT: &str = r#"{"functions_timing":{"data":[{"name":"decode","calls":12,"avg":"2 ms","total":"24 ms","percent_total":"40%","p50":"1.8 ms","p95":"3.0 ms","p99":"3.8 ms"}]}}"#;

/// `stop_at` ends a child once its marker arrives: the result says where,
/// with no exit, and the stored ending is that marker.
#[test]
fn a_stop_marker_ends_the_child_and_is_its_ending() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "stop-at");
    let container = root.join("iterations");
    let script = script(
        "function bench()\n\
           local r = binary_with({stop_at = 'SETUP_END'}, '-c',\n\
             'echo \"1 SETUP_START\" > \"$BROKKR_MARKER_FIFO\"; \
              echo \"2 SETUP_END\" > \"$BROKKR_MARKER_FIFO\"; exec sleep 30'):ok()\n\
           record.at = r.stopped_at\n\
           record.exited = r.exit ~= nil\n\
           local p = binary_with({stop_at = 'LOADED'}, '-c',\n\
             'echo \"1 LOADED_END\" > \"$BROKKR_MARKER_FIFO\"; \
              echo \"2 LOADED\" > \"$BROKKR_MARKER_FIFO\"; exec sleep 30'):ok()\n\
           record.point = p.stopped_at\n\
         end",
    );
    let started = std::time::Instant::now();
    let (iteration, _, _, _) = run_iteration(console, setup(&script, &root, &container));
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let shown = record(&iteration);
    assert_eq!(shown["at"], "SETUP_END");
    assert_eq!(shown["exited"], false);
    assert_eq!(shown["point"], "LOADED", "a point marker, matched verbatim");
    let child = &iteration.children[0];
    let store::ChildEnding::StopMarker {
        marker,
        stop: Some(stop),
    } = &child.ending
    else {
        panic!("expected a timed stop, got {:?}", child.ending);
    };
    assert_eq!(marker, "SETUP_END");
    assert_eq!(stop.procedure, store::STOP_MARKER_V1);
    assert!(stop.wall_us <= child.wall_us, "{stop:?}");
    assert_eq!(child.result_wall_us(), stop.wall_us);
}

/// A `stop_at` call whose child ends before the stop fires fails the
/// iteration, an exit 0 included, naming the marker and how it ended; the
/// child is still stored as it came.
#[test]
fn a_stop_that_never_fires_fails_the_iteration() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "stop-unreached");
    let container = root.join("iterations");
    let script = script(
        "function bench()\n\
           binary_with({stop_at = 'SETUP_END'}, '-c',\n\
             'echo \"1 SETUP\" > \"$BROKKR_MARKER_FIFO\"; exit 0')\n\
           record.after = true\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&script, &root, &container));
    let reason = failure(&iteration);
    assert!(reason.contains("exited 0"), "{reason}");
    assert!(reason.contains("stop_at marker SETUP_END"), "{reason}");
    assert_eq!(iteration.children.len(), 1);
    assert_eq!(
        iteration.children[0].ending,
        store::ChildEnding::Exited { code: 0 }
    );
}

/// A descendant's marker after the leader's exit stops nothing: the call
/// fails with the leader's own ending, and the marker is still evidence. The
/// descendant writes once the leader is reaped. Where the host has a pidfd or
/// an exit-only wait, that is after brokkr's last look for a marker.
#[test]
fn a_descendants_late_stop_marker_does_not_pass_a_failed_child() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "stop-late");
    let container = root.join("iterations");
    let script = script(
        "function bench()\n\
           binary_with({stop_at = 'LOADED'}, '-c',\n\
             '(while kill -0 $$ 2>/dev/null; do sleep 0.01; done; echo \"1 LOADED\" > \"$BROKKR_MARKER_FIFO\") >/dev/null 2>&1 & \
              exit 3')\n\
           record.after = true\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&script, &root, &container));
    let reason = failure(&iteration);
    assert!(reason.contains("exited 3"), "{reason}");
    assert!(reason.contains("stop_at marker LOADED"), "{reason}");
    let child = &iteration.children[0];
    assert_eq!(child.ending, store::ChildEnding::Exited { code: 3 });
    assert!(
        matches!(
            child.evidence.records.as_slice(),
            [store::Record::Marker { name, .. }] if name == "LOADED"
        ),
        "{:?}",
        child.evidence.records
    );
}

/// A call's `deadline` kills a child that outlives it, its group with it,
/// and fails the iteration naming the bound; the child is stored with its
/// deadline ending, and a child inside its bound runs as any other.
#[test]
fn a_child_past_its_deadline_fails_the_iteration() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "deadline");
    let container = root.join("iterations");
    let script = script(
        "function bench()\n\
           binary_with({deadline = 30}, '-c', 'true'):ok()\n\
           binary_with({deadline = 0.3}, '-c', 'sleep 30 & wait')\n\
           record.after = true\n\
         end",
    );
    let started = std::time::Instant::now();
    let (iteration, _, _, _) = run_iteration(console, setup(&script, &root, &container));
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let reason = failure(&iteration);
    assert!(reason.contains("passed its deadline of 300ms"), "{reason}");
    assert_eq!(iteration.children.len(), 2);
    assert_eq!(
        iteration.children[0].ending,
        store::ChildEnding::Exited { code: 0 }
    );
    assert_eq!(
        iteration.children[1].ending,
        store::ChildEnding::Deadline {
            secs: 0,
            nanos: 300_000_000
        }
    );
}

/// The iteration's deadline interrupts a script spinning in pure Lua, in
/// `bench()` or at its top level, and fails the iteration naming the bound.
#[test]
fn an_iteration_deadline_stops_a_spinning_script() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    for (name, source) in [
        ("deadline-bench", "function bench() while true do end end"),
        (
            "deadline-top",
            "while true do end\nfunction bench() record.after = true end",
        ),
    ] {
        let root = crate::test_scratch::SCRATCH.dir("bench_runner", name);
        let container = root.join("iterations");
        let script = script(source);
        let mut with = setup(&script, &root, &container);
        with.deadline = Some(std::time::Duration::from_millis(300));
        let started = std::time::Instant::now();
        let (iteration, _, _, _) = run_iteration(console, with);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{name}"
        );
        let reason = failure(&iteration);
        assert!(
            reason.contains("iteration passed its deadline of 300ms"),
            "{name}: {reason}"
        );
        assert!(iteration.record.is_none(), "{name}");
    }
}

/// A child outliving the iteration's deadline is killed at it, though its
/// own deadline is longer, and the iteration fails naming the iteration's.
#[test]
fn an_iteration_deadline_bounds_its_children() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "deadline-child");
    let container = root.join("iterations");
    let script = script(
        "function bench()\n\
           binary_with({deadline = 30}, '-c', 'sleep 30 & wait')\n\
           record.after = true\n\
         end",
    );
    let mut with = setup(&script, &root, &container);
    with.deadline = Some(std::time::Duration::from_millis(500));
    let started = std::time::Instant::now();
    let (iteration, _, _, _) = run_iteration(console, with);
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let reason = failure(&iteration);
    assert!(
        reason.contains("iteration passed its deadline of 500ms"),
        "{reason}"
    );
    assert_eq!(iteration.children.len(), 1);
    match iteration.children[0].ending {
        store::ChildEnding::Deadline { secs: 0, nanos } => assert!(nanos <= 500_000_000),
        ref other => panic!("expected a deadline ending, got {other:?}"),
    }
}

/// A stop's SIGTERM grace ends at the call's deadline: a marked child that
/// reaches its marker but ignores the SIGTERM is killed at the bound and
/// ends as overdue, not at the marker.
#[test]
fn a_deadline_cuts_a_stops_grace_short() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "deadline-grace");
    let container = root.join("iterations");
    let script = script(
        "function bench()\n\
           binary_with({hotpath = 'decode', stop_at = 'SETUP_END', deadline = 1}, '-c',\n\
             'trap \"echo GOT_TERM >&2\" TERM; echo \"1 SETUP_END\" > \"$BROKKR_MARKER_FIFO\"; \
              while :; do sleep 30 & wait; done')\n\
           record.after = true\n\
         end",
    );
    let mut with = setup(&script, &root, &container);
    with.measurement = store::Measurement::Hotpath;
    let started = std::time::Instant::now();
    let (iteration, _, _, _) = run_iteration(console, with);
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let reason = failure(&iteration);
    assert!(reason.contains("passed its deadline"), "{reason}");
    assert_eq!(
        iteration.children[0].ending,
        store::ChildEnding::Deadline { secs: 1, nanos: 0 }
    );
    // The marker fired the stop: the SIGTERM came before the deadline's kill.
    let stderr = format!("{:?}", iteration.children[0].stderr);
    assert!(stderr.contains("GOT_TERM"), "{stderr}");
}

/// `measured = true` marks the one child whose wall is the iteration's
/// result; an unmarked call stays unmarked, and a second marked call fails
/// the iteration before it launches.
#[test]
fn a_measured_call_marks_its_child_and_a_second_fails() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "measured");
    let container = root.join("iterations");
    let once = script(
        "function bench()\n\
           binary('-c', 'true')\n\
           binary_with({measured = true}, '-c', 'true'):ok()\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&once, &root, &container));
    let marks: Vec<bool> = iteration.children.iter().map(|c| c.measured).collect();
    assert_eq!(marks, [false, true]);
    assert_eq!(
        iteration.result_wall_us(),
        Some(iteration.children[1].wall_us)
    );

    let twice = script(
        "function bench()\n\
           binary_with({measured = true}, '-c', 'true')\n\
           binary_with({measured = true}, '-c', 'true')\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&twice, &root, &container));
    let reason = failure(&iteration);
    assert!(reason.contains("a second call marked measured"), "{reason}");
    assert_eq!(iteration.children.len(), 1, "the second never launched");

    let typo = script(
        "function bench()\n\
           binary_with({measured = 'yes'}, '-c', 'true')\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&typo, &root, &container));
    assert!(
        failure(&iteration).contains("measured is a string: expected a boolean"),
        "{}",
        failure(&iteration)
    );
}

fn capture(child: &store::Child) -> &store::HotpathCapture {
    child.hotpath.as_ref().unwrap()
}

/// A marked call gets the three variables and a report under `profile/`;
/// the report is stored on the child, the script sees it as `r.hotpath`,
/// and nothing fills `record.hotpath`. An unmarked call has no capture.
#[test]
fn a_marked_call_stores_its_report_on_the_child() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "hotpath");
    let container = root.join("iterations");
    let script = script(&format!(
        "function bench()\n\
           local r = binary_with({{hotpath = 'decode', env = {{R = '{REPORT}'}}}}, '-c',\n\
             'test \"$HOTPATH_METRICS_SERVER_OFF\" = true && test \"$HOTPATH_OUTPUT_FORMAT\" = json \
              && printf %s \"$R\" > \"$HOTPATH_OUTPUT_PATH\"'):ok()\n\
           record.calls = r.hotpath.functions_timing.data[1].calls\n\
           record.status = r.hotpath_status\n\
           binary('-c', 'true')\n\
         end"
    ));
    let mut with = setup(&script, &root, &container);
    with.measurement = store::Measurement::Hotpath;
    let (iteration, _, left, _) = run_iteration(console, with);
    let shown = record(&iteration);
    assert_eq!(shown["calls"], 12);
    assert_eq!(shown["status"], "captured");
    assert!(!shown.contains_key("hotpath"), "no auto-fill");
    let marked = capture(&iteration.children[0]);
    assert_eq!((marked.stage.as_str(), marked.occurrence), ("decode", 1));
    assert_eq!(
        marked.outcome,
        store::CaptureOutcome::Captured {
            report: serde_json::from_str(REPORT).unwrap()
        }
    );
    assert!(iteration.children[0].env["HOTPATH_OUTPUT_PATH"].contains("/profile/"));
    assert!(iteration.children[1].hotpath.is_none());
    assert_eq!(left.reports, store::RUN_REPORT_BYTES - REPORT.len());
}

/// A marked call stopped at its marker gets one SIGTERM before any SIGKILL,
/// so a child that writes its report on the way out is captured, and the
/// marker stays its ending.
#[test]
fn a_marked_call_stopped_at_a_marker_writes_its_report() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "hotpath-stop-at");
    let container = root.join("iterations");
    let script = script(&format!(
        "function bench()\n\
           local r = binary_with({{hotpath = 'decode', stop_at = 'SETUP_END', \
             env = {{R = '{REPORT}'}}}}, '-c',\n\
             'w() {{ printf %s \"$R\" > \"$HOTPATH_OUTPUT_PATH\"; exit 143; }}; trap w TERM; \
              echo \"1 SETUP_END\" > \"$BROKKR_MARKER_FIFO\"; sleep 30 & wait'):ok()\n\
           record.at = r.stopped_at\n\
           record.status = r.hotpath_status\n\
         end"
    ));
    let mut with = setup(&script, &root, &container);
    with.measurement = store::Measurement::Hotpath;
    let started = std::time::Instant::now();
    let (iteration, _, _, _) = run_iteration(console, with);
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let shown = record(&iteration);
    assert_eq!(shown["at"], "SETUP_END");
    assert_eq!(shown["status"], "captured");
    let ending = &iteration.children[0].ending;
    assert!(
        matches!(ending, store::ChildEnding::StopMarker { marker, stop: Some(_) } if marker == "SETUP_END"),
        "{ending:?}"
    );
}

/// Whatever the exit, the capture is judged and stored and the script sees
/// its status; under timing nothing fails, under --hotpath an iteration
/// with a capture that failed, or with no marked call, does. Occurrences
/// count every marked call of a stage.
#[test]
fn capture_failures_are_latched_for_hotpath_and_evidence_for_timing() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "hotpath-latched");
    let container = root.join("iterations");
    let source = format!(
        "function bench()\n\
           local o = {{hotpath = 'stage', env = {{R = '{REPORT}'}}}}\n\
           local bare = binary_with({{hotpath = 'stage'}}, '-c', 'exit 4')\n\
           local bad = binary_with({{hotpath = 'stage'}}, '-c', 'echo nope > \"$HOTPATH_OUTPUT_PATH\"')\n\
           local late = binary_with(o, '-c', 'printf %s \"$R\" > \"$HOTPATH_OUTPUT_PATH\"; exit 2')\n\
           record.bare = bare.hotpath_status .. ' ' .. bare.exit\n\
           record.bad = bad.hotpath_status\n\
           record.bad_error = bad.hotpath_error ~= nil\n\
           record.late = late.hotpath_status\n\
         end"
    );
    let script = script(&source);
    let (timing, _, _, _) = run_iteration(console, setup(&script, &root, &container));
    let shown = record(&timing);
    assert_eq!(shown["bare"], "missing 4");
    assert_eq!(shown["bad"], "invalid");
    assert_eq!(shown["bad_error"], true);
    assert_eq!(shown["late"], "captured", "a nonzero exit keeps its report");
    let occurrences: Vec<u32> = timing
        .children
        .iter()
        .map(|c| capture(c).occurrence)
        .collect();
    assert_eq!(occurrences, [1, 2, 3]);

    let mut profiled = setup(&script, &root, &container);
    profiled.measurement = store::Measurement::Hotpath;
    let (iteration, _, _, _) = run_iteration(console, profiled);
    let why = failure(&iteration);
    assert!(
        why.contains("stage stage occurrence 1: no report was written")
            && why.contains("occurrence 2: invalid report"),
        "{why}"
    );
    assert_eq!(
        iteration.record.as_ref().unwrap()["bare"],
        "missing 4",
        "the script's record is kept"
    );
    assert_eq!(iteration.children.len(), 3, "the evidence is kept");

    let unmarked = self::script("function bench() binary('-c', 'true') end");
    let mut profiled = setup(&unmarked, &root, &container);
    profiled.measurement = store::Measurement::Hotpath;
    let (iteration, _, _, _) = run_iteration(console, profiled);
    assert!(failure(&iteration).contains("no call of the iteration was marked"));
}

/// A report past the run's remaining budget is over budget, not read, and
/// spends nothing.
#[test]
fn a_report_past_the_budget_is_over_budget() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "hotpath-budget");
    let container = root.join("iterations");
    let script = script(&format!(
        "function bench()\n\
           record.status = binary_with({{hotpath = 's', env = {{R = '{REPORT}'}}}}, '-c',\n\
             'printf %s \"$R\" > \"$HOTPATH_OUTPUT_PATH\"').hotpath_status\n\
         end"
    ));
    let mut tight = setup(&script, &root, &container);
    tight.budget.reports = 8;
    let (iteration, _, left, _) = run_iteration(console, tight);
    let left = left.reports;
    assert_eq!(record(&iteration)["status"], "over_budget");
    assert_eq!(
        capture(&iteration.children[0]).outcome,
        store::CaptureOutcome::OverBudget
    );
    assert_eq!(left, 8);
}

#[test]
fn a_descendants_late_markers_land_in_its_childs_evidence() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "late-marker");
    let container = root.join("iterations");
    let script = script(
        "function bench()\n\
           binary('-c', 'echo \"1 EARLY\" > \"$BROKKR_MARKER_FIFO\"; \
             (sleep 0.3; echo \"2 LATE\" > \"$BROKKR_MARKER_FIFO\") >/dev/null 2>&1 &'):ok()\n\
           binary('-c', 'true'):ok()\n\
         end",
    );
    let (iteration, _, _, _) = run_iteration(console, setup(&script, &root, &container));
    assert!(
        matches!(iteration.outcome, store::IterationOutcome::Completed { .. }),
        "{iteration:?}"
    );
    let names = |child: &store::Child| -> Vec<String> {
        child
            .evidence
            .records
            .iter()
            .filter_map(|r| match r {
                store::Record::Marker { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(names(&iteration.children[0]), ["EARLY", "LATE"]);
    assert!(!iteration.children[0].evidence.loss.fifo_unread);
    assert!(
        names(&iteration.children[1]).is_empty(),
        "a fresh FIFO per child"
    );
}

/// A bound file reaches the child through its input handle, the first
/// handle the iteration holds.
#[test]
fn an_input_handle_reaches_the_child() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "input");
    let container = root.join("iterations");
    let input = root.join("in.txt");
    std::fs::write(&input, b"payload").unwrap();
    let args = lua::Args {
        params: vec![(
            "input".into(),
            lua::Value::Table(vec![(
                "file".into(),
                lua::Value::Handle(lua::HandleRef {
                    index: 0,
                    path: input.display().to_string(),
                }),
            )]),
        )],
        keys: vec![("input".into(), lua::Value::Text("in".into()))],
    };
    let script = script(
        "function bench(params, keys)\n\
           local r = binary('-c', 'cat \"$1\"', 'sh', params.input.file):ok()\n\
           record.read = r.stdout\n\
           record.key = keys.input\n\
         end",
    );
    let inputs = [input.clone()];
    let mut with_input = setup(&script, &root, &container);
    with_input.args = &args;
    with_input.inputs = &inputs;
    let (iteration, _, _, _) = run_iteration(console, with_input);
    assert!(
        matches!(iteration.outcome, store::IterationOutcome::Completed { .. }),
        "{iteration:?}"
    );
    let record = iteration.record.unwrap();
    assert_eq!(record["read"], "payload");
    assert_eq!(record["key"], "in");
    assert_eq!(iteration.children[0].argv[3], input.display().to_string());
}

/// A call's warm and cold inputs are prepared before its launch and the
/// account stored on its child; an input the call does not pass, or one
/// inode in both modes, fails the iteration before anything launches.
#[test]
fn a_call_prepares_its_inputs_and_stores_the_account() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "cache");
    let container = root.join("iterations");
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));
    std::fs::write(&a, vec![3u8; 9000]).unwrap();
    std::fs::write(&b, b"bee").unwrap();
    let handle = |index, path: &std::path::Path| {
        lua::Value::Table(vec![(
            "file".into(),
            lua::Value::Handle(lua::HandleRef {
                index,
                path: path.display().to_string(),
            }),
        )])
    };
    let args = lua::Args {
        params: vec![("a".into(), handle(0, &a)), ("b".into(), handle(1, &b))],
        keys: vec![
            ("a".into(), lua::Value::Text("a".into())),
            ("b".into(), lua::Value::Text("b".into())),
        ],
    };
    let inputs = [a.clone(), b.clone()];
    let run = |source: &str| {
        let script = script(source);
        let mut with = setup(&script, &root, &container);
        with.args = &args;
        with.inputs = &inputs;
        run_iteration(console, with).0
    };
    let iteration = run("function bench(params)\n\
           binary_with({warm = {params.a.file, params.a.file}}, '-c', 'true', 'sh', params.a.file):ok()\n\
         end");
    assert!(
        matches!(iteration.outcome, store::IterationOutcome::Completed { .. }),
        "{iteration:?}"
    );
    let cache = iteration.children[0].cache.as_ref().unwrap();
    assert_eq!(cache.procedure, store::CACHE_PROCEDURE);
    assert!(cache.scan_to_us <= iteration.children[0].origin_offset_us);
    assert_eq!(cache.files.len(), 1);
    assert_eq!(cache.files[0].paths, [a.display().to_string()]);
    assert_eq!(
        (cache.files[0].bytes, cache.files[0].resident),
        (9000, 9000)
    );

    let failed = |source: &str, needle: &str| {
        let iteration = run(source);
        match &iteration.outcome {
            store::IterationOutcome::Failed { reason } => {
                assert!(reason.contains(needle), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        assert!(iteration.children.is_empty(), "{iteration:?}");
    };
    failed(
        "function bench(params) binary_with({cold = {params.b.file}}, '-c', 'true', 'sh', params.a.file) end",
        "does not pass it",
    );
    failed(
        "function bench(params)\n\
           binary_with({reads = {params.b.file}, cold = {params.a.file}, warm = {params.a.file}}, \
             '-c', 'true', 'sh', params.a.file)\n\
         end",
        "also listed cold",
    );
    failed(
        "function bench(params)\n\
           local o = output('o')\n\
           binary_with({warm = {o}}, '-c', 'true', 'sh', o)\n\
         end",
        "only an input is prepared",
    );
}

#[test]
fn a_failed_iteration_keeps_its_children_and_never_extracts_record() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("bench_runner", "failed");
    let container = root.join("iterations");
    let script = script("function bench() record.x = 1; binary('-c', 'exit 1'):ok() end");
    let (iteration, _, _, _) = run_iteration(console, setup(&script, &root, &container));
    let store::IterationOutcome::Failed { reason } = &iteration.outcome else {
        panic!("{iteration:?}");
    };
    assert!(reason.contains("sh exited 1"), "{reason}");
    assert!(iteration.record.is_none() && iteration.wall_us.is_some());
    assert_eq!(iteration.children.len(), 1);
}
