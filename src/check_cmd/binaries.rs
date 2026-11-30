// Per-binary test attribution: which package owns each test.
//
// Package-qualified skips and package-qualified coverage pairs need to
// know which package owns each test. Cargo-mediated listing cannot
// provide that: cargo prints per-binary attribution on stderr while the
// listing arrives on stdout - separately captured streams with no
// reliable correlation. Instead, `cargo test --no-run
// --message-format=json` yields every test executable with its owning
// package, and each binary then runs `--list` *directly* (from the
// owning package's root, since a custom harness can observe cwd while
// listing). The parallel lane's *execution* is direct too, under the
// full cargo launch envelope - see direct_runtime.rs - and so is the
// process-isolated lane's; the sequential lane still executes through cargo.

pub(crate) use crate::cargo_json::CargoRecord;
use crate::executable_artifact::package_name_from_id;
use crate::test_runner::ceilings::LISTING_WALL_TIMEOUT;

/// One test executable and its owning package, from the build's artifact
/// stream.
#[derive(Debug, Clone)]
pub(crate) struct TestBinary {
    pub(crate) package: String,
    /// The full cargo package id - the key the runtime index is filed under,
    /// because package *names* are ambiguous across sources and versions.
    package_id: String,
    /// Target name (`--test <target>` filterable for integration tests).
    pub(crate) target: String,
    /// `"test"` for integration targets, `"lib"`/`"bin"` for unit-test
    /// harnesses.
    kind: String,
    pub(crate) executable: String,
    /// The owning package's root (its `Cargo.toml`'s directory). Cargo runs
    /// test binaries with this as cwd, so direct execution and listing must
    /// too - a fixture test doing `Path::new("tests/fixtures/x")` passes
    /// under cargo and fails from the workspace root.
    pub(crate) manifest_dir: PathBuf,
}

/// A `TestBinary` for other modules' unit tests, which cannot name the
/// private fields.
#[cfg(test)]
pub(crate) fn test_binary_for_tests(package: &str, kind: &str, target: &str) -> TestBinary {
    TestBinary {
        package: package.into(),
        package_id: format!("path+file:///x/{package}#{package}@0.1.0"),
        target: target.into(),
        kind: kind.into(),
        executable: format!("/t/debug/deps/{target}-1"),
        manifest_dir: PathBuf::from(format!("/x/{package}")),
    }
}

impl TestBinary {
    /// The target kind cargo's selectors answer to: `lib` for every library
    /// flavour (`rlib`, `proc-macro`, ...), else the kind itself.
    pub(crate) fn selector_kind(&self) -> &str {
        selector_kind_of(&self.kind)
    }

    /// `kind:target`, how a failure names the harness it came from.
    pub(crate) fn label(&self) -> String {
        format!("{}:{}", self.selector_kind(), self.target)
    }
}

/// What one package's build script contributed, from the prebuild's
/// `build-script-executed` messages. Cargo supplies all three to the test
/// processes it launches; direct execution reconstructs them from here.
///
/// `out_dir` is kept for identity only - it is what tells two runs of one
/// package's build script apart - and is never exported: cargo sets `OUT_DIR`
/// for build scripts and rustdoc, not for the test processes it launches.
#[derive(Clone, Default, PartialEq, Eq)]
struct BuildScriptOut {
    out_dir: Option<String>,
    /// `cargo::rustc-env=K=V` pairs, exported to the test process.
    env: Vec<(String, String)>,
    /// `cargo::rustc-link-search` directories, folded into the loader path.
    linked_paths: Vec<String>,
}

impl std::fmt::Debug for BuildScriptOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildScriptOut")
            .field("out_dir", &self.out_dir)
            .field("linked_paths", &self.linked_paths)
            .finish_non_exhaustive()
    }
}

/// Everything the artifact stream carries beyond the test binaries
/// themselves, keyed by full package id: build-script output and the
/// non-test bin executables that back runtime `CARGO_BIN_EXE_<name>` reads.
#[derive(Debug, Clone, Default)]
pub(crate) struct BuildRuntimeIndex {
    /// Every distinct run of each package's build script. Usually one; a
    /// package built twice in one stream (for the host and for the target, or
    /// under two feature sets) has one per build, and the stream does not say
    /// which one a test executable linked against - so the envelope uses them
    /// only where they agree, rather than letting the last one silently win.
    build_scripts: std::collections::HashMap<String, Vec<BuildScriptOut>>,
    /// package id -> (bin target name, executable path). Cargo 1.94+ exposes
    /// `CARGO_BIN_EXE_<name>` to test processes at *runtime*, not only via
    /// `env!`, so the fan-out must be able to reproduce it.
    bin_exes: std::collections::HashMap<String, Vec<(String, String)>>,
}

impl BuildRuntimeIndex {
    /// Fold another prebuild's stream in (package mode runs one prebuild per
    /// package; their indexes union and identical facts are deduplicated).
    fn merge(&mut self, other: BuildRuntimeIndex) {
        for (k, runs) in other.build_scripts {
            let slot = self.build_scripts.entry(k).or_default();
            for run in runs {
                if !slot.contains(&run) {
                    slot.push(run);
                }
            }
        }
        for (k, v) in other.bin_exes {
            let slot = self.bin_exes.entry(k).or_default();
            for pair in v {
                if !slot.contains(&pair) {
                    slot.push(pair);
                }
            }
        }
    }

    /// What the launch envelope is built from, as sorted lines a plan can
    /// hold and compare: every build script run's `out_dir`, a process-keyed
    /// hash of its `rustc-env` pairs and its link-search dirs, and every
    /// support bin behind runtime `CARGO_BIN_EXE_<name>` with the xxh3 of its
    /// content. The launch envelope also depends on Cargo config, package
    /// metadata and loader paths. Cargo names link-search directories, and
    /// hashing their contents would include unrelated files and miss
    /// libraries resolved through the inherited loader path.
    pub(crate) fn fingerprint(&self) -> Result<Vec<String>, DevError> {
        self.fingerprint_with(&mut |exe| {
            crate::test_runner::hash_file_at(crate::test_runner::HashSite::RuntimeIndex, Path::new(exe))
                .map_err(|e| DevError::io_at("cannot hash a support executable", Path::new(exe), e))
        })
    }

    /// [`Self::fingerprint`], each support bin's digest taken from `digest`:
    /// a caller that already observed the bins' content in the same
    /// observation (a snapshot the same check covers) hands that in.
    pub(crate) fn fingerprint_with(
        &self,
        digest: &mut dyn FnMut(&str) -> Result<String, DevError>,
    ) -> Result<Vec<String>, DevError> {
        use std::hash::BuildHasher as _;

        // Compared within one process. Keying the hash keeps a fingerprint
        // from serving as a lookup for guesses at low-entropy env values.
        static ENV_HASHER: std::sync::LazyLock<std::hash::RandomState> =
            std::sync::LazyLock::new(std::hash::RandomState::new);

        let mut out = Vec::new();
        for (pkg, runs) in &self.build_scripts {
            for run in runs {
                let env_hash = ENV_HASHER.hash_one(&run.env);
                out.push(format!(
                    "build-script {pkg} out_dir={:?} linked={:?} env={env_hash:016x}",
                    run.out_dir, run.linked_paths
                ));
            }
        }
        for (pkg, bins) in &self.bin_exes {
            for (name, exe) in bins {
                let hash = digest(exe)?;
                out.push(format!("bin {pkg} {name} {exe} {hash}"));
            }
        }
        out.sort();
        Ok(out)
    }

    /// Human-readable details of a fingerprint line. The final field of a
    /// build-script line is its private env hash, used only for comparison.
    fn fingerprint_label(line: &str) -> &str {
        if line.starts_with("build-script ")
            && let Some((label, _)) = line.rsplit_once(" env=")
        {
            return label;
        }
        line
    }

    /// The executables behind runtime `CARGO_BIN_EXE_<name>`, by path.
    pub(crate) fn bin_exe_paths(&self) -> Vec<String> {
        self.bin_exes.values().flatten().map(|(_, exe)| exe.clone()).collect()
    }

    /// Every `rustc-link-search` directory any build script emitted, sorted
    /// and deduplicated - cargo keeps these in a `BTreeSet`, so its loader
    /// path is ordered by path, not by which build script ran first.
    fn all_linked_paths(&self) -> Vec<String> {
        let set: std::collections::BTreeSet<&String> = self
            .build_scripts
            .values()
            .flatten()
            .flat_map(|bs| bs.linked_paths.iter())
            .collect();
        set.into_iter().cloned().collect()
    }
}

/// Build the selection's test binaries with package attribution and the
/// [`BuildRuntimeIndex`] used to launch them. The caller supplies the complete
/// target selection because appending `--tests` here could broaden it.
pub(crate) fn test_binaries_as_selected(
    console: &ConsoleSession,
    project_root: &Path,
    selection: &[String],
    env_refs: &[(&str, &str)],
    commands: bool,
) -> Result<(Vec<TestBinary>, BuildRuntimeIndex), DevError> {
    let mut args: Vec<String> = vec![
        "test".into(),
        "--no-run".into(),
        "--message-format=json".into(),
    ];
    args.extend(selection.iter().cloned());

    let command = output::CommandLine::cargo(project_root, &args)
        .with_environment(env_refs.iter().map(|&(key, _)| key), &[]);
    cargo_line(console, commands, &command);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let captured = run_check_cargo(console, &arg_refs, project_root, env_refs)?;

    if !captured.success() {
        // JSON mode puts the compiler's errors on stdout. Keep them with
        // the failing command and Cargo's own stderr.
        let stderr = String::from_utf8_lossy(&captured.stderr);
        let mut report = vec![format!("failing command: {command}")];
        report.extend(crate::build::compiler_errors(console, &captured.stdout));
        report.push(stderr.to_string());
        // A deliberate hard stop, not a fallback: running the fan-out
        // without the unification pin recreates the mismatched-graph run it
        // exists to prevent (see parallel.rs's module header). Scoped to
        // rejections that name the flag so an ordinary compile error is not
        // decorated with an irrelevant remedy.
        if selection.iter().any(|a| a == "-Zfeature-unification")
            && is_feature_unification_refusal(
                &stderr,
                cargo_json::parse_cargo_diagnostics(
                    console,
                    &String::from_utf8_lossy(&captured.stdout),
                )
                .iter()
                .any(crate::diagnostic::Diagnostic::is_error),
            )
        {
            report.push(
                "this cargo does not support -Zfeature-unification, which the \
                 selected build shape requires to keep execution on the \
                 prebuild's feature graph. Update the nightly toolchain to one \
                 supporting the selected feature-unification mode.".into(),
            );
        }
        return Err(DevError::ReportedDiagnostic(console.report_errors(report)));
    }
    let (binaries, index, recognised) =
        parse_test_binaries(&String::from_utf8_lossy(&captured.stdout));
    // Cargo exited 0 but said nothing this parser recognised. Handing back an
    // empty set would make "no artifact facts were parsed" indistinguishable
    // from "this selection has no test binaries", and the coverage audit
    // certifies over that set - so an unparsed stream became an empty universe
    // and a green audit attesting to nothing.
    if !recognised {
        return Err(DevError::ContractViolation(format!(
            "cargo exited successfully but produced no recognisable artifact stream \
             (expected valid artifacts and a successful build-finished record) for: {command}. brokkr cannot tell an empty \
             selection from an unparsed one, and the coverage audit certifies over \
             this set, so this is a hard stop rather than an empty universe."
        )));
    }
    Ok((binaries, index))
}

/// Parse the artifact stream: test-profile executables become
/// [`TestBinary`]s, while `build-script-executed` messages and non-test bin
/// executables land in the [`BuildRuntimeIndex`] the direct-execution lane
/// reconstructs cargo's runtime env from.
/// The final flag requires a successful terminal record and valid artifact facts.
fn parse_test_binaries(stdout: &str) -> (Vec<TestBinary>, BuildRuntimeIndex, bool) {
    let Ok((stream, finished)) =
        ArtifactStream::completed(stdout, |_| Ok::<(), std::convert::Infallible>(()));
    let complete = finished == Some(Ok(true)) && !stream.malformed;
    (stream.binaries, stream.index, complete)
}

/// Incremental cargo artifact decoder. Keep only facts used by the inventory
/// and launch envelope. [`ArtifactStream::line`] reports every terminal
/// record; the caller decides which one is cargo's. The inventory
/// validates its own required fields before it can certify a build.
#[derive(Default)]
struct ArtifactStream {
    binaries: Vec<TestBinary>,
    index: BuildRuntimeIndex,
    malformed: bool,
}

impl ArtifactStream {
    /// Decode the captured stdout of one finished, successful cargo build
    /// (`cargo build` or `cargo test --no-run`), handing every line to
    /// `on_line` as well, and return the decoded facts with the status of the
    /// last terminator. Cargo writes `build-finished` once, after its job
    /// queue drains, and nothing writes to the capture after it, so the last
    /// terminator is cargo's own. The first is not: rustc's stdout (a proc
    /// macro, a wrapper) is forwarded verbatim on the same stream, and the
    /// record carries no field that tells cargo's from a copy, so an early
    /// lookalike would otherwise truncate the inventory. Artifact records are
    /// decoded on every line for the same reason; a forged artifact record
    /// from rustc's stdout is still taken at its word. Streams that test
    /// binaries share after the build need a different boundary.
    pub(crate) fn completed<E>(
        stdout: &str,
        mut on_line: impl FnMut(&str) -> Result<(), E>,
    ) -> Result<(Self, Option<Result<bool, ()>>), E> {
        let mut stream = Self::default();
        let mut finished = None;
        for line in stdout.lines() {
            on_line(line)?;
            if let Some(status) = stream.line(line) {
                finished = Some(status);
            }
        }
        Ok((stream, finished))
    }

    /// Return the build status, or a malformed-record error, at the terminator.
    fn line(&mut self, line: &str) -> Option<Result<bool, ()>> {
        // Only apply inventory rules after decoding a reason. Guessing from
        // a broken line could reject a build over unrelated stdout.
        match CargoRecord::parse(line)? {
            CargoRecord::BuildFinished(status) => Some(status),
            CargoRecord::Other(reason) => {
                if matches!(reason.as_str(), "compiler-artifact" | "build-script-executed")
                    && self.artifact(&reason, line).is_none()
                {
                    self.malformed = true;
                }
                None
            }
        }
    }

    fn artifact(&mut self, reason: &str, line: &str) -> Option<()> {
        // Cargo reports these paths as JSON strings. This projection can
        // preserve the reported spelling, including literal replacement
        // characters. Native paths need a lossless encoding from Cargo.
        #[derive(serde::Deserialize)]
        struct Artifact {
            package_id: String,
            #[serde(default)]
            manifest_path: Option<String>,
            #[serde(default)]
            target: Option<cargo_json::ArtifactTarget>,
            #[serde(default)]
            profile: Option<ArtifactProfile>,
            #[serde(default)]
            executable: Executable,
            // build-script-executed fields.
            #[serde(default)]
            out_dir: Option<String>,
            #[serde(default)]
            env: Vec<(String, String)>,
            #[serde(default)]
            linked_paths: Vec<String>,
        }
        // The compiler-artifact field is required and may be null.
        #[derive(Default)]
        struct Executable(Option<Option<String>>);

        impl<'de> serde::Deserialize<'de> for Executable {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                <Option<String> as serde::Deserialize>::deserialize(deserializer)
                    .map(|value| Self(Some(value)))
            }
        }

        #[derive(serde::Deserialize)]
        struct ArtifactProfile {
            test: bool,
        }

        let a = serde_json::from_str::<Artifact>(line).ok()?;
        if reason == "build-script-executed" {
            let run = BuildScriptOut {
                out_dir: a.out_dir,
                env: a.env,
                // `linked_paths` entries may carry a `KIND=` prefix
                // (`native=/path`); the loader path wants the bare directory.
                linked_paths: a
                    .linked_paths
                    .iter()
                    .map(|p| p.split_once('=').map_or(p.as_str(), |(_, path)| path).to_owned())
                    .collect(),
            };
            let slot = self.index.build_scripts.entry(a.package_id).or_default();
            if !slot.contains(&run) {
                slot.push(run);
            }
            return Some(());
        }

        let (target, profile) = (a.target?, a.profile?);
        let kind = target.kind.first()?.clone();
        let Some(exe) = a.executable.0? else { return Some(()) };
        if !profile.test {
            if kind == "bin" {
                let bins = self.index.bin_exes.entry(a.package_id).or_default();
                let pair = (target.name, exe);
                if !bins.contains(&pair) {
                    bins.push(pair);
                }
            }
            return Some(());
        }
        self.binaries.push(TestBinary {
            package: package_name_from_id(&a.package_id),
            package_id: a.package_id,
            target: target.name,
            kind,
            executable: exe,
            manifest_dir: a
                .manifest_path
                .as_deref()
                .map(Path::new)
                .and_then(Path::parent)
                .map_or_else(PathBuf::new, Path::to_path_buf),
        });
        Some(())
    }
}

/// The unit kind a harness answers to under cargo's selectors: its own kind for
/// the four named kinds, and `lib` for everything else (`rlib`, `proc-macro`,
/// `cdylib`, ... are all the library harness).
fn selector_kind_of(kind: &str) -> &str {
    match kind {
        k @ ("test" | "bin" | "example" | "bench") => k,
        _ => "lib",
    }
}

/// The test harnesses in a `cargo test --no-run --message-format=json`
/// artifact stream, in the order cargo runs them (by target kind - lib, bin,
/// test, example, bench - then by name), plus the runtime index the same
/// stream carries for executing them directly. For a one-package selection
/// these are all that package's - dependencies never reach the stream as
/// test-profile executables. `None` when the stream was not recognisably
/// cargo's - see [`parse_test_binaries`] for why that is not the same answer
/// as "no harnesses".
pub(crate) fn prebuilt_harnesses(stdout: &str) -> Option<(Vec<TestBinary>, BuildRuntimeIndex)> {
    let (mut binaries, index, recognised) = parse_test_binaries(stdout);
    if !recognised {
        return None;
    }
    let rank = |b: &TestBinary| match b.selector_kind() {
        "lib" => 0,
        "bin" => 1,
        "test" => 2,
        "example" => 3,
        _ => 4,
    };
    binaries.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.target.cmp(&b.target)));
    binaries.dedup_by(|a, b| a.executable == b.executable);
    Some((binaries, index))
}

/// The toolchain's target-libdir, for the dynamic-loader path when
/// running test binaries directly: proc-macro test binaries link libstd
/// dynamically (rustc dlopens proc-macro crates; they have no choice),
/// and cargo supplies this path itself when it runs test binaries. Found
/// the hard way on nautilus's only `proc-macro = true` crate. Asked of the
/// compiler cargo itself runs (`RUSTC`, `CARGO_BUILD_RUSTC`, `build.rustc`,
/// then `rustc` under rustup in the project root), under the lane's env and
/// the config read the lane's launch config came from.
fn toolchain_libdir(
    console: &ConsoleSession,
    project_root: &Path,
    env_refs: &[(&str, &str)],
    files: &[(PathBuf, toml::Table)],
) -> Result<PathBuf, DevError> {
    crate::target_platform::host_libdir_for(
        console,
        project_root,
        crate::rustflags::EffectiveEnv::new(env_refs),
        files,
    )
}

/// Did cargo reject the unification flags themselves, rather than fail to
/// compile something? Shared by binary enumeration and the member-check
/// phase, where it aborts the whole phase.
///
/// It has to be a POSITIVE identification of cargo's own option rejection.
/// Testing `stderr.contains("nightly")` matches any rustc diagnostic about an
/// unstable API, and `error: failed to select a version for \`nightly-helper\``.
/// Absence of rustc diagnostics is necessary (a real compile failure always
/// has them) and nowhere near sufficient: cargo fails before rustc for
/// manifest, resolution and config reasons unrelated to these flags.
///
/// Cargo writes option rejections to stderr before there is a structured
/// build result. Keep the known spellings until Cargo exposes a stable code
/// for the feature-unification rejection.
///
/// Wrong in the safe direction by construction: an unrecognised rejection
/// reads as an ordinary build failure.
pub(crate) fn is_feature_unification_refusal(stderr: &str, has_rustc_errors: bool) -> bool {
    if has_rustc_errors { return false; }
    const REJECTIONS: [&str; 6] = [
        "flag is only accepted on the nightly channel",
        "unknown `-Z` flag",
        "unexpected argument '-Zfeature-unification'",
        "unexpected argument `-Zfeature-unification`",
        "feature-unification is unstable",
        "`feature-unification` is unstable",
    ];
    REJECTIONS.iter().any(|rejection| stderr.contains(rejection))
        || (stderr.contains("feature-unification") && stderr.contains("requires -Z"))
}

/// Run one built test binary with `--list` plus the given libtest args.
///
/// Listed under the SAME launch envelope its execution gets
/// ([`DirectRuntime::envelope`]: cwd, loader path, `[env]`, `CARGO_PKG_*`,
/// build-script env), not a smaller listing-only one. The listing is the
/// binary's own code - static constructors run before `main`, and a custom
/// harness may compute its test set from the environment - so a list taken
/// under a different env is a list of a different run. The envelope also
/// carries the loader path a `proc-macro = true` crate's test binary needs
/// (it links libstd dynamically, and `--list` dies on a missing `libstd-*.so`
/// without it).
///
/// The listing gets its own wall limit, [`LISTING_WALL_TIMEOUT`], measured
/// from process launch. Failed listings return a report with that command
/// and the evidence available from the run.
fn binary_list(
    console: &ConsoleSession,
    binary: &TestBinary,
    libtest_args: &[&str],
    env_refs: &[(&str, &str)],
    runtime: &DirectRuntime,
) -> Result<Listing, DevError> {
    let args = test_runner::LibtestArgs::listing_args(libtest_args);
    let (cwd, env_owned) = runtime.envelope(binary, env_refs)?;
    let env: Vec<_> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_os_str()))
        .collect();
    let command = || {
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        output::CommandLine {
            program: binary.executable.as_ref(),
            args: &args,
            cwd: &cwd,
        }
        .with_environment(env.iter().map(|&(key, _)| key), &[])
    };
    // Launched as a test run is (own process group, run token, hold
    // capability), with its output bounded after exit: see `run_listing`.
    let run = crate::test_runner::run_listing(
        console,
        &binary.executable,
        &args,
        &cwd,
        &env,
        LISTING_WALL_TIMEOUT,
        &crate::test_runner::RunContext::process(console),
    )
    .inspect_err(|error| {
        if !matches!(error, DevError::Interrupted) {
            console.error(&format!("failing command: {}", command()));
        }
    })?;
    let failed = |reason: String, stderr: &str| {
        DevError::ReportedDiagnostic(console.report_errors([
            format!("failing command: {}", command()),
            reason,
            stderr.to_owned(),
        ]))
    };
    if run.unsettled {
        return Err(failed(
            "the listing's output did not close after it exited - something it started still \
             holds the pipe - so the listing may be truncated and is not used".into(),
            "",
        ));
    }
    let captured = run;
    if captured.timed_out {
        return Err(failed(
            format!(
                "the listing ran past {}s and was killed - a libtest `--list` answers at once, so a \
                 static constructor or a custom harness is doing work (or hanging) before it lists",
                LISTING_WALL_TIMEOUT.as_secs()
            ),
            "",
        ));
    }

    if !captured.success() {
        return Err(failed(
            format!("the listing exited unsuccessfully ({})", captured.status),
            &String::from_utf8_lossy(&captured.stderr),
        ));
    }
    // A listing that is not a libtest listing must fail enumeration rather than
    // contribute an empty set. Silently treating "this binary does not speak
    // --list" as "this binary has no tests" is how a coverage audit certifies a
    // universe it never saw - and a green audit is taken as evidence.
    let stdout = String::from_utf8_lossy(&captured.stdout);
    let Some(listing) = Listing::parse(&stdout) else {
        return Err(failed(format!(
            "{} did not produce a complete libtest listing (no `N tests, M benchmarks` tally, or \
             one that disagrees with the entries listed above it). A target \
             built with `harness = false`, or any custom harness that ignores `--list`, cannot be \
             enumerated - so it cannot be audited or run through the isolated lane. Exclude the \
             target from this sweep, or give it a libtest harness.",
            output::path(Path::new(&binary.executable))
        ), ""));
    };
    Ok(listing)
}

/// One binary's `--list` answer: its tests, and its `#[bench]` functions -
/// not tests, but executed once in test mode by a `cargo test` run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Listing {
    pub(crate) tests: Vec<String>,
    pub(crate) benchmarks: Vec<String>,
}

impl Listing {
    /// Read the names and verify the text tally from the same listing.
    /// Require a tally even for an empty listing so a custom harness that
    /// ignores `--list` cannot silently shrink a coverage universe. Keep
    /// checking raw row counts before sorting and deduplicating the names.
    /// Focused discovery has a separate, framed libtest JSON protocol.
    fn parse(stdout: &str) -> Option<Self> {
        let mut tallied = None::<(u64, u64)>;
        let mut listed = (0_u64, 0_u64);
        let mut listing = Self::default();
        for line in stdout.lines().map(str::trim) {
            if let Some((tests, benchmarks)) = list_tally(line) {
                let (total_tests, total_benchmarks) = tallied.unwrap_or_default();
                tallied = Some((
                    total_tests.checked_add(tests)?,
                    total_benchmarks.checked_add(benchmarks)?,
                ));
            } else if let Some(name) = line.strip_suffix(": test") {
                listed.0 = listed.0.checked_add(1)?;
                if !name.is_empty() {
                    listing.tests.push(name.to_owned());
                }
            } else if let Some(name) = line.strip_suffix(": benchmark") {
                listed.1 = listed.1.checked_add(1)?;
                if !name.is_empty() {
                    listing.benchmarks.push(name.to_owned());
                }
            }
        }
        if tallied != Some(listed) {
            return None;
        }
        for names in [&mut listing.tests, &mut listing.benchmarks] {
            names.sort();
            names.dedup();
        }
        Some(listing)
    }
}

/// The closing `N tests, M benchmarks` tally, with either noun inflection.
fn list_tally(line: &str) -> Option<(u64, u64)> {
    let (tests, benches) = line.split_once(", ")?;
    let counted = |part: &str, noun: &str, plural: &str| {
        let (n, word) = part.split_once(' ')?;
        let n = n.parse::<u64>().ok()?;
        (word == noun || word == plural).then_some(n)
    };
    Some((counted(tests, "test", "tests")?, counted(benches, "benchmark", "benchmarks")?))
}

/// One classified Cargo target selector, as [`filter_binaries`] evaluates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CargoTargetSelector {
    /// `--test NAME` / `--bin NAME` / `--example NAME` / `--bench NAME`, or
    /// the `=`-attached spelling: the named targets of that kind. `NAME` may
    /// be a glob, as cargo allows.
    Named { kind: &'static str, name: String },
    /// `--lib` / `--bins` / `--examples` / `--benches`.
    Kind(&'static str),
    /// `--tests` / `--all-targets`: everything the enumeration built. `--tests`
    /// depends on per-target `test = true` manifest flags this struct does not
    /// carry, so it is read as "whatever cargo built", which is exact whenever
    /// the enumeration saw the flag.
    Everything,
    /// `--doc` (and the `--doctests` spelling): the doctest pseudo-target,
    /// which has no binary to select.
    Nothing,
}

impl From<&crate::profile::TargetSelector> for CargoTargetSelector {
    fn from(selector: &crate::profile::TargetSelector) -> Self {
        match selector {
            crate::profile::TargetSelector::Lib => Self::Kind("lib"),
            crate::profile::TargetSelector::Test(name) => Self::Named {
                kind: "test",
                name: name.as_str().to_owned(),
            },
        }
    }
}

/// [`selector_kind_of`] for an enumerated binary.
fn selector_kind(binary: &TestBinary) -> &str {
    selector_kind_of(&binary.kind)
}

/// Whether `target` matches a selector's `name`, with cargo's glob support.
/// A name that is not a valid glob is compared literally.
fn target_name_matches(name: &str, target: &str) -> bool {
    crate::profile::target_glob_matches(name, target)
}

/// Restrict the binary set to a lane's target selectors, with cargo's
/// semantics: selectors UNION (`--lib --test cli` is the lib harness plus
/// `cli`), and any selector at all drops the targets none of them name. An
/// empty list keeps everything.
///
/// Every selector kind is honoured, not only `--test NAME`. The parallel lane
/// feeds the forwarded selectors (`-- --lib`, `-- --test=cli`, `-- --bins`)
/// through here alongside the sweep's own `--test` filters; reading every
/// token after a bare `--test` as a target name made each of those match no
/// binary, and the lane refused as "matched no test binaries".
///
/// Where the enumeration already carried the same selectors, this filter is
/// idempotent. Under package mode each per-package enumeration carries only
/// the selectors its package has (cargo refuses a target a package lacks),
/// and a package with none builds its default set, so this is where they
/// narrow.
fn filter_binaries<'a>(
    binaries: &'a [TestBinary],
    selectors: &[CargoTargetSelector],
) -> Vec<&'a TestBinary> {
    if selectors.is_empty() {
        return binaries.iter().collect();
    }
    binaries
        .iter()
        .filter(|b| {
            selectors.iter().any(|s| match s {
                CargoTargetSelector::Named { kind, name } => {
                    selector_kind(b) == *kind && target_name_matches(name, &b.target)
                }
                CargoTargetSelector::Kind(kind) => selector_kind(b) == *kind,
                CargoTargetSelector::Everything => true,
                CargoTargetSelector::Nothing => false,
            })
        })
        .collect()
}

/// Drop the binaries a lane's `exclude_tests` removes. Applied after
/// [`filter_binaries`], by the lanes that execute their binaries themselves.
pub(crate) fn drop_excluded<'a>(
    binaries: Vec<&'a TestBinary>,
    filters: &crate::profile::LaneFilters,
) -> Vec<&'a TestBinary> {
    if filters.exclude.is_empty() {
        return binaries;
    }
    binaries
        .into_iter()
        .filter(|b| !filters.excludes(selector_kind(b), &b.target))
        .collect()
}

/// Refuse an `exclude_tests` entry that matched no integration-test target the
/// lane built - the stale-name failure cargo gives a `tests` entry. Without it
/// a renamed target would silently start running again, under the same
/// config that says it does not.
pub(crate) fn refuse_stale_exclusions<'a>(
    label: &str,
    filters: &crate::profile::LaneFilters,
    built: impl IntoIterator<Item = &'a TestBinary>,
) -> Result<(), DevError> {
    if filters.exclude.is_empty() {
        return Ok(());
    }
    let tests: Vec<&TestBinary> = built
        .into_iter()
        .filter(|b| selector_kind(b) == "test")
        .collect();
    let stale: Vec<&str> = filters
        .exclude
        .iter()
        .map(crate::profile::TargetName::as_str)
        .filter(|pattern| !tests.iter().any(|b| target_name_matches(pattern, &b.target)))
        .collect();
    if stale.is_empty() {
        return Ok(());
    }
    Err(DevError::Config(format!(
        "sweep '{label}': `exclude_tests` entry {} matches no integration-test target this \
         lane built. Fix the name, or drop the entry.",
        stale.join(", ")
    )))
}

#[cfg(test)]
mod binaries_tests {
    #![allow(clippy::unwrap_used)]

    use super::{ForwardedArgs, TestBinary, filter_binaries, package_name_from_id, parse_test_binaries};

    #[test]
    fn only_cargo_option_rejections_identify_unsupported_unification() {
        assert!(super::is_feature_unification_refusal("error: unknown `-Z` flag", false));
        assert!(!super::is_feature_unification_refusal("failed to compile nightly-helper", false));
        assert!(!super::is_feature_unification_refusal("feature-unification is unstable", true));
    }

    #[test]
    fn package_id_formats_all_parse() {
        assert_eq!(
            package_name_from_id(
                "path+file:///home/x/nt/crates/infrastructure#nautilus-infrastructure@0.1.0"
            ),
            "nautilus-infrastructure"
        );
        assert_eq!(
            package_name_from_id("path+file:///home/x/nautilus-cli#0.1.0"),
            "nautilus-cli"
        );
        assert_eq!(
            package_name_from_id("nautilus-common 0.1.0 (path+file:///home/x/nt)"),
            "nautilus-common"
        );
        assert_eq!(
            package_name_from_id(
                "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0"
            ),
            "serde"
        );
    }

    #[test]
    fn artifact_stream_keeps_test_profile_executables() {
        let stdout = concat!(
            r#"{"reason":"compiler-artifact","package_id":"path+file:///x/a#pkg-a@0.1.0","manifest_path":"/x/a/Cargo.toml","target":{"name":"pkg-a","kind":["lib"]},"profile":{"test":true},"executable":"/t/deps/pkg_a-1"}"#,
            "\n",
            // Non-test profile (the normal lib build): dropped.
            r#"{"reason":"compiler-artifact","package_id":"path+file:///x/a#pkg-a@0.1.0","manifest_path":"/x/a/Cargo.toml","target":{"name":"pkg-a","kind":["lib"]},"profile":{"test":false},"executable":null}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"path+file:///x/b#pkg-b@0.1.0","manifest_path":"/x/b/Cargo.toml","target":{"name":"serial_tests","kind":["test"]},"profile":{"test":true},"executable":"/t/deps/serial_tests-2"}"#,
            "\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
        );
        let (bins, _, recognised) = parse_test_binaries(stdout);
        assert!(recognised, "the build-finished record makes this cargo's stream");
        assert_eq!(bins.len(), 2);
        assert_eq!(bins[0].package, "pkg-a");
        assert_eq!(bins[0].kind, "lib");
        assert_eq!(bins[0].manifest_dir, std::path::Path::new("/x/a"));
        assert_eq!(bins[1].package, "pkg-b");
        assert_eq!(bins[1].target, "serial_tests");
    }

    /// An unrecognised stream must be distinguishable from a selection with no
    /// test binaries. Cargo closes a `--message-format=json` run with a
    /// `build-finished` record; without one, an empty result means "nothing was
    /// parsed", and the coverage audit certifies over that set - so an unparsed
    /// stream used to yield an empty universe and a green audit.
    #[test]
    fn a_stream_without_build_finished_is_not_recognised() {
        let (bins, _, recognised) = parse_test_binaries("");
        assert!(bins.is_empty());
        assert!(!recognised, "silence is not cargo's artifact stream");

        let (_, _, recognised) = parse_test_binaries("some other tool's output\n");
        assert!(!recognised);

        // Artifacts but no terminator: a truncated stream, not a complete one.
        let truncated = concat!(
            r#"{"reason":"compiler-artifact","package_id":"path+file:///x/a#pkg-a@0.1.0","manifest_path":"/x/a/Cargo.toml","target":{"name":"pkg-a","kind":["lib"]},"profile":{"test":true},"executable":"/t/deps/pkg_a-1"}"#,
            "\n",
        );
        let (bins, _, recognised) = parse_test_binaries(truncated);
        assert_eq!(bins.len(), 1, "the artifact is still parsed");
        assert!(!recognised, "but the stream never said it finished");

        // A lookalike terminator ahead of cargo's neither truncates the
        // inventory nor overrides cargo's final one.
        let success = r#"{"reason":"build-finished","success":true}"#;
        let failure = r#"{"reason":"build-finished","success":false}"#;
        let (bins, _, recognised) = parse_test_binaries(&format!("{success}\n{truncated}{success}\n"));
        assert_eq!(bins.len(), 1, "artifacts past the lookalike are kept");
        assert!(recognised);
        let (_, _, recognised) = parse_test_binaries(&format!("{success}\n{truncated}{failure}\n"));
        assert!(!recognised);
    }

    #[test]
    fn invalid_artifacts_cannot_certify_an_empty_inventory() {
        for artifact in [
            r#"{"reason":"compiler-artifact","package_id":"pkg","target":{"name":"suite","kind":["test"]},"profile":{"test":true}}"#,
            r#"{"reason":"compiler-artifact","package_id":"pkg","target":{"name":"suite","kind":["test"]},"profile":{"test":"true"},"executable":"/t/suite"}"#,
        ] {
            let stdout = format!("{artifact}\n{{\"reason\":\"build-finished\",\"success\":true}}");
            assert!(super::prebuilt_harnesses(&stdout).is_none(), "{stdout}");
        }
    }

    // The runtime index is what direct execution reconstructs cargo's env
    // from: build-script out_dir/rustc-env/link-search per package id, and
    // the non-test bin executables behind runtime CARGO_BIN_EXE reads.
    #[test]
    fn artifact_stream_fills_the_runtime_index() {
        let stdout = concat!(
            r#"{"reason":"build-script-executed","package_id":"path+file:///x/a#pkg-a@0.1.0","out_dir":"/t/build/pkg-a/out","env":[["GENERATED_ENDPOINT","svc"]],"linked_paths":["native=/t/build/pkg-a/out","/plain"]}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"path+file:///x/a#pkg-a@0.1.0","manifest_path":"/x/a/Cargo.toml","target":{"name":"servebin","kind":["bin"]},"profile":{"test":false},"executable":"/t/debug/servebin"}"#,
            "\n",
        );
        let (bins, index, _) = parse_test_binaries(stdout);
        assert!(bins.is_empty());
        let runs = index.build_scripts.get("path+file:///x/a#pkg-a@0.1.0").unwrap();
        assert_eq!(runs.len(), 1);
        let bs = &runs[0];
        assert_eq!(bs.out_dir.as_deref(), Some("/t/build/pkg-a/out"));
        assert_eq!(bs.env, vec![("GENERATED_ENDPOINT".to_owned(), "svc".to_owned())]);
        // The `native=` prefix is stripped; a bare path passes through.
        assert_eq!(bs.linked_paths, vec!["/t/build/pkg-a/out", "/plain"]);
        assert_eq!(
            index.bin_exes.get("path+file:///x/a#pkg-a@0.1.0").unwrap(),
            &vec![("servebin".to_owned(), "/t/debug/servebin".to_owned())]
        );
    }

    fn bin(package: &str, target: &str, kind: &str, exe: &str) -> TestBinary {
        TestBinary {
            package: package.into(),
            package_id: format!("path+file:///x/{package}#{package}@0.1.0"),
            target: target.into(),
            kind: kind.into(),
            executable: exe.into(),
            manifest_dir: std::path::PathBuf::from(format!("/x/{package}")),
        }
    }

    // `brokkr test` runs the harnesses of its package in cargo's own order -
    // including examples and benches with `test = true`, which a lib-only view
    // would silently miss.
    #[test]
    fn package_harnesses_come_back_in_cargo_order() {
        let art = |pkg: &str, name: &str, kind: &str| {
            format!(
                r#"{{"reason":"compiler-artifact","package_id":"path+file:///x/{pkg}#{pkg}@0.1.0","manifest_path":"/x/{pkg}/Cargo.toml","target":{{"name":"{name}","kind":["{kind}"]}},"profile":{{"test":true}},"executable":"/t/deps/{name}-1"}}"#
            )
        };
        let stdout = [
            art("a", "zeta", "test"),
            art("a", "demo", "example"),
            art("a", "a", "rlib"),
            art("a", "alpha", "test"),
            art("a", "tool", "bin"),
            r#"{"reason":"build-finished","success":true}"#.to_owned(),
        ]
        .join("\n");
        let (harnesses, _) = super::prebuilt_harnesses(&stdout).unwrap();
        let labels: Vec<String> = harnesses.iter().map(TestBinary::label).collect();
        assert_eq!(labels, vec!["lib:a", "bin:tool", "test:alpha", "test:zeta", "example:demo"]);

        assert!(super::prebuilt_harnesses("").is_none(), "silence is not a stream");
    }

    #[test]
    fn target_filters_follow_cargo_semantics() {
        let bins = vec![bin("a", "a", "lib", "/1"), bin("a", "cli_sort", "test", "/2")];
        // No filter: everything.
        assert_eq!(filter_binaries(&bins, &[]).len(), 2);
        // `--test cli_sort`: only the named integration target; the lib
        // unit tests are dropped, mirroring cargo.
        let forwarded = ForwardedArgs::parse(&["--test".into(), "cli_sort".into()]);
        let selectors: Vec<_> = forwarded.target_selectors().cloned().collect();
        let filtered = filter_binaries(&bins, &selectors);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].target, "cli_sort");
    }

    #[test]
    fn exclusions_drop_test_targets_and_a_stale_one_is_refused() {
        let bins = [
            bin("a", "a", "lib", "/1"),
            bin("a", "slow_parse", "test", "/2"),
            bin("a", "fast", "test", "/3"),
        ];
        let filters = crate::profile::LaneFilters {
            exclude: vec![crate::profile::TargetName::new("slow_*")],
            ..Default::default()
        };
        let kept: Vec<&str> = super::drop_excluded(bins.iter().collect(), &filters)
            .iter()
            .map(|b| b.target.as_str())
            .collect();
        assert_eq!(kept, ["a", "fast"]);
        assert!(super::refuse_stale_exclusions("s", &filters, bins.iter()).is_ok());

        // A name no test target carries - a lib's name included - is stale.
        let stale = crate::profile::LaneFilters {
            exclude: vec![crate::profile::TargetName::new("a")],
            ..Default::default()
        };
        let err = super::refuse_stale_exclusions("s", &stale, bins.iter()).unwrap_err();
        assert!(err.to_string().contains("matches no integration-test target"), "{err}");
    }

    /// A package-mode prebuild carries the selectors its package has - a
    /// `test = false` library is built only when `--lib` names it - and none
    /// it lacks, which cargo would refuse.
    #[test]
    fn a_package_prebuild_carries_the_selectors_its_package_has() {
        let json = r#"{
            "packages": [
                {"name": "a", "id": "path+file:///w/a#0.1.0", "targets": [
                    {"name": "a", "kind": ["lib"], "src_path": "/w/a/src/lib.rs"},
                    {"name": "stack", "kind": ["test"], "src_path": "/w/a/tests/stack.rs"}]},
                {"name": "b", "id": "path+file:///w/b#0.1.0", "targets": [
                    {"name": "cli", "kind": ["test"], "src_path": "/w/b/tests/cli.rs"}]}
            ],
            "workspace_members": ["path+file:///w/a#0.1.0", "path+file:///w/b#0.1.0"],
            "resolve": null
        }"#;
        let meta: crate::cargo::metadata::CargoMetadata = serde_json::from_str(json).unwrap();
        let test = |n: &str| crate::profile::TargetSelector::Test(crate::profile::TargetName::new(n));
        let sweep = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            filters: crate::profile::LaneFilters {
                targets: vec![crate::profile::TargetSelector::Lib, test("st*"), test("cli")],
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            super::package_selectors(&sweep, &meta.packages[0]),
            ["--lib", "--test", "st*"]
        );
        assert_eq!(super::package_selectors(&sweep, &meta.packages[1]), ["--test", "cli"]);
    }

    /// The re-verification holds out exactly the binaries the prepared lane
    /// left out; otherwise a rebuild reads an excluded target as drift.
    #[test]
    fn re_verification_holds_out_excluded_binaries() {
        let root = crate::test_scratch::scratch("binaries", "drift_exclusion");
        let kept_exe = root.join("kept");
        let slow_exe = root.join("slow_parse");
        std::fs::write(&kept_exe, b"kept").unwrap();
        std::fs::write(&slow_exe, b"slow").unwrap();
        let kept = bin("a", "kept", "test", &kept_exe.display().to_string());
        let slow = bin("a", "slow_parse", "test", &slow_exe.display().to_string());
        let planned = vec![super::PlannedArtifact::new(
            None,
            super::BinaryUnit::of(&kept),
            kept.executable.clone(),
            super::hash_file(&kept_exe).unwrap(),
        )];
        let excluded = [crate::profile::TargetName::new("slow_*")];
        let check = |exclusions: &[crate::profile::TargetName]| {
            super::DriftCheck {
                artifacts: planned.clone(),
                target_filters: &[],
                target_exclusions: exclusions,
                runtime_fingerprint: None,
                support_fingerprint: &[],
            }
            .run(
                &[None],
                |_| Ok((vec![kept.clone(), slow.clone()], super::BuildRuntimeIndex::default())),
                &[],
            )
            .unwrap()
        };
        assert!(check(&excluded).is_empty(), "the excluded binary is not drift");
        assert!(!check(&[]).is_empty(), "without the exclusion it would be");
    }

    // Forwarded selectors other than `--test NAME` used to be read as
    // target names and matched nothing. Every selector kind now selects what
    // cargo would, and selectors union.
    #[test]
    fn every_selector_kind_selects_what_cargo_would() {
        let bins = vec![
            bin("a", "a", "lib", "/1"),
            bin("a", "cli", "test", "/2"),
            bin("a", "tool", "bin", "/3"),
            bin("m", "m", "proc-macro", "/4"),
        ];
        let names = |sel: &[&str]| -> Vec<String> {
            let sel: Vec<String> = sel.iter().map(|s| (*s).to_owned()).collect();
            let forwarded = ForwardedArgs::parse(&sel);
            let selectors: Vec<_> = forwarded.target_selectors().cloned().collect();
            filter_binaries(&bins, &selectors).iter().map(|b| b.target.clone()).collect()
        };
        assert_eq!(names(&["--lib"]), vec!["a", "m"]);
        assert_eq!(names(&["--test=cli"]), vec!["cli"]);
        assert_eq!(names(&["--bin", "tool"]), vec!["tool"]);
        assert_eq!(names(&["--bins"]), vec!["tool"]);
        assert_eq!(names(&["--tests"]).len(), 4);
        assert_eq!(names(&["--test", "cli", "--lib"]), vec!["a", "cli", "m"]);
        assert_eq!(names(&["--test", "c*"]), vec!["cli"]);
        assert!(names(&["--doc"]).is_empty());
    }
}
