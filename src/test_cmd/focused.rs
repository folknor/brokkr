//! Which of a sweep's prebuilt harnesses hold a test matching `<NAME>`.
//!
//! A focused run used to start one `cargo test --<harness>` per harness of the
//! package and let each report "0 tests" for the name it did not contain. On a
//! package with 85 harnesses that held the lock for 17 minutes around a test
//! that passed in 0.16s - the cost was cargo, once per harness, not the test.
//! Now each prebuilt binary lists itself, directly and one at a time, and only
//! the binaries holding a match are run.
//!
//! The listing is libtest's JSON discovery (`--list --format json`), not the
//! terse form. Terse has no start or end marker, so a binary that ignored
//! `--list` and exited 0, or a listing cut short after a few valid lines, reads
//! exactly like a real, smaller listing. JSON discovery opens with a
//! `discovery` record and closes with a `completed` record carrying counts, so
//! a listing either proves itself complete or is an error - never an empty
//! answer standing in for a failed one.
//!
//! Discovery matches the filter as a substring of a full name
//! (`library/test/src/lib.rs`, `filter_tests`). Under `--timeout` each match
//! then runs separately under its full name with `--exact`. Benchmarks are
//! matchable because under `cargo test` libtest runs them as tests.
//!
//! `harness = false` targets are excluded, identified from the owning package's
//! manifest - cargo's metadata and artifact records carry no harness flag. Such
//! a target's binary is arbitrary code with no libtest listing to read, and a
//! focused run selects libtest names. `harness = true` is not proof of libtest,
//! though: a `custom_test_frameworks` runner keeps it, so a target that is
//! merely *eligible* for discovery still has to produce a valid listing.

use crate::output::ConsoleSession;
use std::collections::HashMap;
use std::path::PathBuf;

use crate::check_cmd::{DirectRuntime, TestBinary};
use crate::error::DevError;
use crate::test_runner;
use crate::test_runner::ceilings::LISTING_WALL_TIMEOUT;

/// What one package manifest says about harness generation, per target.
#[derive(Debug, Default)]
struct ManifestHarness {
    /// `[lib] harness = false`.
    lib_disabled: bool,
    /// `(kind, name)` of every `[[bin]]`/`[[test]]`/`[[bench]]`/`[[example]]`
    /// declaring `harness = false`.
    disabled: Vec<(String, String)>,
}

impl ManifestHarness {
    fn parse(text: &str) -> Result<Self, String> {
        let doc: toml::Table = text.parse().map_err(|e| format!("{e}"))?;
        let off = |t: &toml::Value| t.get("harness").and_then(toml::Value::as_bool) == Some(false);
        let package_name = doc
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut out = Self {
            lib_disabled: doc.get("lib").is_some_and(off),
            disabled: Vec::new(),
        };
        for kind in ["bin", "test", "bench", "example"] {
            let Some(entries) = doc.get(kind).and_then(toml::Value::as_array) else {
                continue;
            };
            for entry in entries.iter().filter(|e| off(e)) {
                // A `[[bin]]` may omit its name; cargo then names it for the
                // package.
                let name = entry
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .map_or_else(|| package_name.clone(), str::to_owned);
                out.disabled.push((kind.to_owned(), name));
            }
        }
        Ok(out)
    }

    fn excludes(&self, binary: &TestBinary) -> bool {
        match binary.selector_kind() {
            "lib" => self.lib_disabled,
            kind => self
                .disabled
                .iter()
                .any(|(k, n)| k == kind && *n == binary.target),
        }
    }
}

/// The harnesses a focused run may discover, and the ones it excludes.
pub(crate) struct Eligibility<'a> {
    pub(crate) eligible: Vec<&'a TestBinary>,
    pub(crate) excluded: Vec<&'a TestBinary>,
}

/// Split `binaries` by the `harness` flag their owning manifests declare.
/// Also what `check`'s preparation asks before it would run a binary to list
/// it: an excluded one is never executed for that.
pub(crate) fn eligibility(binaries: &[TestBinary]) -> Result<Eligibility<'_>, DevError> {
    let mut manifests: HashMap<PathBuf, ManifestHarness> = HashMap::new();
    let mut out = Eligibility {
        eligible: Vec::new(),
        excluded: Vec::new(),
    };
    for b in binaries {
        let path = b.manifest_dir.join("Cargo.toml");
        if !manifests.contains_key(&path) {
            // Read by name like cargo itself reads it: cargo has already
            // loaded this manifest for the same run, so a FIFO or oversized
            // one never reaches here.
            let text = std::fs::read_to_string(&path).map_err(|e| {
                DevError::Config(format!(
                    "cannot read {} to tell whether `{}` is a libtest harness: {e}",
                    crate::output::path(&path),
                    b.label()
                ))
            })?;
            let parsed = ManifestHarness::parse(&text).map_err(|e| {
                DevError::Config(format!("cannot parse {}: {e}", crate::output::path(&path)))
            })?;
            manifests.insert(path.clone(), parsed);
        }
        if manifests.get(&path).is_some_and(|m| m.excludes(b)) {
            out.excluded.push(b);
        } else {
            out.eligible.push(b);
        }
    }
    Ok(out)
}

/// The names a prebuilt harness listed and the inputs used to launch it.
pub(super) struct Discovery {
    pub(super) names: Vec<String>,
    pub(super) cwd: PathBuf,
    pub(super) env: Vec<(String, std::ffi::OsString)>,
}

/// List one prebuilt harness through JSON discovery, under cargo's launch
/// envelope and the listing wall limit.
///
/// A failed process, timeout or incomplete capture or discovery sequence
/// reports the command and cause.
pub(super) fn discover(
    console: &ConsoleSession,
    binary: &TestBinary,
    runtime: &DirectRuntime,
    env: &[(&str, &str)],
) -> Result<Discovery, DevError> {
    let (cwd, envelope) = runtime.envelope(binary, env).map_err(|error| {
        DevError::Build(format!(
            "could not prepare discovery for {}: {error}",
            binary.label()
        ))
    })?;
    let env_pairs: Vec<_> = envelope
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_os_str()))
        .collect();
    let discovery_args = test_runner::LibtestArgs::listing_args(&[], true);
    let args: Vec<_> = discovery_args.iter().map(|arg| (*arg).to_owned()).collect();
    let command = crate::output::CommandLine {
        program: binary.executable.as_ref(),
        args: &args,
        cwd: &cwd,
    }
    .with_environment(env_pairs.iter().map(|&(key, _)| key), &[]);
    let run = test_runner::run_listing(
        console,
        &binary.executable,
        &discovery_args,
        &cwd,
        &env_pairs,
        LISTING_WALL_TIMEOUT,
        &test_runner::RunContext::process(console),
    )
    .map_err(|error| match error {
        DevError::Interrupted => DevError::Interrupted,
        other => DevError::Build(format!(
            "could not list the tests in {}: {other}\ncommand: {command}",
            binary.label()
        )),
    })?;
    let fail = |why: String| {
        let stderr = String::from_utf8_lossy(&run.stderr);
        DevError::Build(format!(
            "could not list the tests in {}: {why}\ncommand: {command}{}",
            binary.label(),
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!("\n{}", stderr.trim_end())
            }
        ))
    };
    let names = run
        .decode(test_runner::discovery::Format::Json)
        .map_err(fail)?
        .into_iter()
        .map(|listed| listed.name)
        .collect();
    Ok(Discovery {
        names,
        cwd,
        env: envelope,
    })
}

/// Match the invocation's substring against the discovered full name.
/// `--timeout` turns each match into an exact launch afterward.
pub(super) fn matches(name: &str, filter: &str) -> bool {
    name.contains(filter)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn matching_is_libtests_contains_or_equals() {
        assert!(matches("mod::emergency_reap", "reap"));
        assert!(!matches("mod::emergency_reap", "reaper"));
        assert!(matches("mod::emergency_reap", "mod::emergency_reap"));
    }

    fn binary(kind: &str, target: &str) -> TestBinary {
        crate::check_cmd::test_binary_for_tests("pkg", kind, target)
    }

    #[test]
    fn harness_false_targets_are_read_from_the_manifest() {
        let m = ManifestHarness::parse(
            r#"
[package]
name = "pkg"

[lib]
harness = false

[[test]]
name = "ui"
harness = false

[[test]]
name = "integration"

[[bin]]
harness = false
"#,
        )
        .unwrap();
        assert!(m.excludes(&binary("rlib", "pkg")), "[lib] harness = false");
        assert!(m.excludes(&binary("test", "ui")));
        assert!(
            !m.excludes(&binary("test", "integration")),
            "harness defaults to true"
        );
        assert!(
            m.excludes(&binary("bin", "pkg")),
            "an unnamed [[bin]] is named for the package"
        );
        // A same-named target of another kind is a different target.
        assert!(!m.excludes(&binary("example", "ui")));
    }
}
