//! The build environment a baseline was measured under, and the rule that two
//! baselines may only be compared when theirs agree.
//!
//! A criterion baseline is a set of timings with no record of how the code that
//! produced them was built. Compare one measured under `-Ctarget-cpu=native` on
//! a nightly from March against one from a different toolchain or a different
//! machine and criterion will report a confident percentage that means nothing:
//! it has no way to know the two aren't comparable, so it doesn't say. At the
//! effect sizes this command exists to resolve - a percent or two, near
//! criterion's own noise threshold - a toolchain bump is larger than the signal,
//! and nothing about the output would look wrong.
//!
//! So each saved baseline gets a stamp file recording what it was built with,
//! and `--compare` refuses on a mismatch. `--lenient` downgrades the refusal to
//! a warning, because "these differ and I know why" is a legitimate position;
//! what isn't legitimate is not being told.
//!
//! ## What a stamp can and cannot see
//!
//! rustc's version and host triple, and the CPU model, are read directly.
//! Flags are harder: `RUSTFLAGS` in the environment is visible, but flags set in
//! `~/.cargo/config.toml` - which is where a standing `-Ctarget-cpu=native`
//! usually lives - are not exposed by any stable cargo interface. Rather than
//! report a flag set we know to be incomplete, the stamp records a digest of
//! that file. It cannot say *which* flag changed, only that the file did, which
//! is enough to refuse the comparison.
//!
//! "Not there" and "could not read" are kept apart. An unset `RUSTFLAGS`, a
//! missing user cargo config or a build root with no `.cargo` config is a
//! reading, recorded as `(unset)` or `(absent)` and compared like any value,
//! so unset against set refuses. A digest that can't be computed is no
//! reading: the field is left out, and a field one side lacks never refuses on
//! its own - a missing reading is not evidence of a difference, and a stamp
//! written before a field existed must stay comparable.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::preflight;
use crate::rustflags::{self, EffectiveEnv};

/// `key=value` lines describing one baseline's build environment.
///
/// Ordered so the file is stable across writes, which keeps a stamp diffable
/// when someone wants to see what actually moved.
pub struct Stamp {
    fields: BTreeMap<String, String>,
}

impl Stamp {
    /// Read the current environment.
    ///
    /// Called under the global lock, after tree policy, so the `-vV` comes
    /// from the toolchain the bench's cargo selects.
    pub fn capture(build_root: &Path) -> Self {
        let mut fields = BTreeMap::new();

        // The compiler identity is the `-vV` of the chain Cargo runs: the
        // compiler `RUSTC` or `build.rustc` selects, behind both wrappers,
        // with Cargo `[env]`. It is recorded under the `chain_` keys because
        // stamps written before recorded the directory-selected `rustc` as
        // `rustc`, `host` and `rustc_commit`: a field one side lacks is no
        // difference, so an old stamp and a new one leave compiler identity
        // unjudged rather than comparing two different observations. The
        // probe sees no bench invocation environment (`CRITERION_HOME`,
        // worktree overrides), as the config record below does not.
        let env = EffectiveEnv::new(&[]);
        let info = crate::rustflags::read_config_files_under(build_root, env).and_then(|files| {
            let config_env = rustflags::merged_config_env(&files)?;
            crate::target_platform::CargoProbe::new(build_root, env, &files, &config_env)?.version()
        });
        match info {
            Ok(info) => {
                fields.insert("chain_rustc".into(), info.release.clone());
                fields.insert("chain_host".into(), info.host.clone());
                if let Some(commit_hash) = &info.commit_hash {
                    fields.insert("chain_rustc_commit".into(), commit_hash.clone());
                }
            }
            Err(error) => crate::output::warn(&format!(
                "crit: could not record compiler identity from the rustc probe:{error}"
            )),
        }
        if let Some(cpu) = crate::host::cpu::collect().model {
            fields.insert("cpu".into(), cpu);
        }
        // Both spellings matter: cargo re-exports the encoded form to build
        // scripts, and a caller may have set either. Unset is recorded as
        // such, so unset against set is a difference rather than a field one
        // side lacks.
        for var in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
            let val = std::env::var_os(var)
                .map_or_else(|| UNSET.to_owned(), |v| v.to_string_lossy().into_owned());
            fields.insert(var.to_lowercase(), val);
        }
        record_cargo_configs(&mut fields, build_root, EffectiveEnv::new(&[]));

        Self { fields }
    }

    /// Serialise to the `key=value` form brokkr uses elsewhere for machine
    /// -readable side channels.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (k, v) in &self.fields {
            out.push_str(&format!("{k}={v}\n"));
        }
        out
    }

    /// Parse a stamp file back. Unparseable lines are skipped rather than
    /// fatal: a stamp is advisory metadata, and a corrupt one should not make
    /// an otherwise-usable baseline unreadable.
    pub fn parse(text: &str) -> Self {
        let mut fields = BTreeMap::new();
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                fields.insert(k.trim().to_owned(), v.trim().to_owned());
            }
        }
        Self { fields }
    }

    /// Fields present in both stamps whose values disagree.
    ///
    /// A field missing from either side is not a difference. We only ever
    /// compared what both sides recorded, so a stamp written before a field
    /// existed doesn't retroactively invalidate every comparison against it.
    pub fn differences(&self, other: &Self) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        for (k, mine) in &self.fields {
            if let Some(theirs) = other.fields.get(k)
                && mine != theirs
            {
                out.push((k.clone(), mine.clone(), theirs.clone()));
            }
        }
        out
    }
}

/// The value of an environment variable that was not set.
const UNSET: &str = "(unset)";

/// The value of a config file that does not exist.
const ABSENT: &str = "(absent)";

/// Record the config locations for cargo's working directory and env.
fn record_cargo_configs(
    fields: &mut BTreeMap<String, String>,
    build_root: &Path,
    env: EffectiveEnv<'_>,
) {
    let Ok(cwd) = rustflags::physical_cwd(build_root) else {
        return;
    };
    if let Ok(home) = rustflags::cargo_home(&cwd, env) {
        if no_config_candidate(&home) {
            fields.insert("cargo_config".into(), ABSENT.into());
        } else {
            record_config(fields, &home, "cargo_config");
        }
    }
    // Depth pairs corresponding locations across baselines even when one
    // side has fewer configs. Only the build root has a comparable absence.
    for (depth, dir) in cwd.ancestors().enumerate() {
        record_config(
            fields,
            &dir.join(".cargo"),
            &format!("repo_cargo_config_d{depth}"),
        );
    }
    if !fields.contains_key("repo_cargo_config_d0") && no_config_candidate(&cwd.join(".cargo")) {
        fields.insert("repo_cargo_config_d0".into(), ABSENT.into());
    }
}

/// Whether `dir` holds nothing at either cargo config spelling, not even a
/// dangling symlink: only then is the config absent. Something there that
/// cargo's probe passes over is a file whose contents are unknown, not an
/// absence.
fn no_config_candidate(dir: &Path) -> bool {
    crate::cargo_config_strip::transaction::BASES
        .iter()
        .all(|name| {
            matches!(
                std::fs::symlink_metadata(dir.join(name)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            )
        })
}

/// Keep the root digest in its historical format. Record the include tree
/// separately so older stamps still compare on the root config they recorded.
fn record_config(fields: &mut BTreeMap<String, String>, dir: &Path, key: &str) {
    let Some(path) = crate::rustflags::selected_config_file(dir) else {
        return;
    };
    // The root digest and the include tree come from one read of each file,
    // so an edit between them cannot pair an old root with a new tree. When
    // the tree cannot be read, the root is still digested on its own.
    match crate::rustflags::read_config_tree_texts(&path) {
        Ok(files) => {
            if let Some((_, root)) = files.first() {
                fields.insert(
                    key.to_owned(),
                    preflight::bytes_digest(root.as_bytes()).to_string(),
                );
            }
            let digest = config_tree_digest(&files, dir);
            fields.insert(format!("{key}_include_tree"), format!("{digest:032x}"));
        }
        Err(error) => {
            if let Ok(digest) = preflight::compute_file_digest(&path) {
                fields.insert(key.to_owned(), digest.to_string());
            }
            crate::output::warn(&format!(
                "crit: could not record the include tree for {}: {error}",
                crate::output::path(&path)
            ));
        }
    }
}

fn config_tree_digest(files: &[(PathBuf, String)], dir: &Path) -> u128 {
    let mut hash = xxhash_rust::xxh3::Xxh3::new();

    // The reader returns the root first. Its bytes are stamped separately.
    // Include paths distinguish optional files with identical contents.
    // Use relative paths so moving a checkout preserves the digest.
    for (included, text) in files.iter().skip(1) {
        let relative = relative_include_path(dir, included);
        let name = relative.as_os_str().as_encoded_bytes();
        hash.update(&(name.len() as u64).to_be_bytes());
        hash.update(name);
        let digest = preflight::bytes_digest(text.as_bytes());
        hash.update(digest.to_string().as_bytes());
    }
    hash.digest128()
}

fn relative_include_path(dir: &Path, included: &Path) -> PathBuf {
    let common = dir
        .components()
        .zip(included.components())
        .take_while(|(a, b)| a == b)
        .count();
    let mut relative = PathBuf::new();
    for _ in dir.components().skip(common) {
        relative.push("..");
    }
    relative.extend(
        included
            .components()
            .skip(common)
            .map(std::path::Component::as_os_str),
    );
    relative
}

/// Reject a baseline label that isn't a single path component.
///
/// The label reaches two joins: this module's stamp path, and criterion's own
/// output paths, which brokkr hands it verbatim. `Path::join` with an absolute
/// argument *replaces* the base rather than extending it, so `--name /tmp/x`
/// writes `/tmp/x.txt` and puts criterion's data somewhere else entirely, while
/// `../` walks out of `.brokkr/`. Neither is a privilege boundary - it is the
/// user's own shell either way - but both quietly relocate a store the rest of
/// the command assumes it owns, and `--baselines` would then list a baseline
/// whose data is not where it says.
///
/// Same rule and same reasoning as `artefacts::validate_test_id`.
pub fn validate_label(label: &str) -> Result<(), DevError> {
    if label.is_empty() {
        return Err(DevError::Refused("baseline name is empty".into()));
    }
    if label == "." || label == ".." {
        return Err(DevError::Refused(format!(
            "baseline name must not be '.' or '..' (got {label:?})"
        )));
    }
    if label.starts_with('.') {
        return Err(DevError::Refused(format!(
            "baseline name must not start with '.' (got {label:?})"
        )));
    }
    if label.contains('/') || label.contains('\\') || label.contains('\0') {
        return Err(DevError::Refused(format!(
            "baseline name must be a single path component, no separators (got {label:?})"
        )));
    }
    Ok(())
}

/// The longest baseline name a new recording takes, in bytes. The stamp is
/// staged as `.NAME.txt.tmp-PID-N` beside its final name, at most 41 bytes
/// over the name, and refusing here, before criterion runs, never leaves
/// fresh measurements beside a stamp that could not be staged. Only new
/// recordings are capped, so a longer existing baseline still compares.
const RECORD_LABEL_LIMIT: usize = 200;

/// Refuse a name too long to stage its stamp under; see [`RECORD_LABEL_LIMIT`].
pub fn validate_record_label(label: &str) -> Result<(), DevError> {
    if label.len() > RECORD_LABEL_LIMIT {
        return Err(DevError::Refused(format!(
            "baseline name is {} bytes; a new baseline takes at most {RECORD_LABEL_LIMIT}",
            label.len()
        )));
    }
    Ok(())
}

/// Where a baseline's stamp lives. Keyed by baseline name alone, matching
/// criterion's own scoping: a baseline name spans every bench in a run.
pub fn stamp_path(crit_home: &Path, baseline: &str) -> PathBuf {
    crit_home.join("stamps").join(format!("{baseline}.txt"))
}

/// Write a stamp, creating the directory.
pub fn write(crit_home: &Path, baseline: &str, stamp: &Stamp) -> Result<(), DevError> {
    let path = stamp_path(crit_home, baseline);
    // Real directories from the state root down: a linked `stamps` or `bench`
    // would send the stamp outside the checkout.
    crate::clean::layout::store_dir_under(
        crit_home.parent().unwrap_or(crit_home),
        &crit_home.join("stamps"),
    )?;
    let text = stamp.render();
    // Never write a stamp the next `read` would refuse for its size.
    if text.len() as u64 > STAMP_LIMIT {
        return Err(DevError::Config(format!(
            "baseline stamp would exceed {STAMP_LIMIT} bytes; not writing {}",
            crate::output::path(&path)
        )));
    }
    // Atomic, so a kill never leaves a torn stamp `read` would parse, and
    // without following a final symlink: the stamp store is brokkr's own, so
    // a link a checked-out tree put there is replaced, its target untouched.
    crate::atomic_write::replace_no_follow_logged(&path, text.as_bytes())?;
    Ok(())
}

/// The largest stamp `read` accepts and `write` produces.
const STAMP_LIMIT: u64 = 1024 * 1024;

/// Read a stamp. `Ok(None)` when none was recorded; any other failure to read
/// it is an error, so a caller gating on the stamp cannot mistake "could not
/// read" for "nothing to compare".
pub fn read(crit_home: &Path, baseline: &str) -> Result<Option<Stamp>, DevError> {
    let path = stamp_path(crit_home, baseline);
    // Stamps sit under the checkout's `.brokkr`, which a checked-out tree can
    // supply, so the read is type-checked and bounded.
    let read =
        crate::fs_probe::read_regular(&path, crate::fs_probe::LeafSymlinks::Follow, STAMP_LIMIT)
            .and_then(|bytes| {
                let bytes = bytes.ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "not a regular file")
                })?;
                String::from_utf8(bytes)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            });
    match read {
        Ok(t) => Ok(Some(Stamp::parse(&t))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(DevError::Io(std::io::Error::new(
            e.kind(),
            format!(
                "cannot read baseline stamp {}: {e}",
                crate::output::path(&path)
            ),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{EffectiveEnv, Stamp, record_cargo_configs};

    #[test]
    fn roundtrips_through_render_and_parse() {
        let text = "cpu=Ryzen\nhost=x86_64\nrustc=1.90.0\n";
        let stamp = Stamp::parse(text);
        assert_eq!(stamp.render(), text);
    }

    #[test]
    fn differing_shared_fields_are_reported() {
        let a = Stamp::parse("rustc=1.90.0\ncpu=Ryzen\n");
        let b = Stamp::parse("rustc=1.91.0\ncpu=Ryzen\n");
        let diff = a.differences(&b);
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].0, "rustc");
        assert_eq!(diff[0].1, "1.90.0");
        assert_eq!(diff[0].2, "1.91.0");
    }

    #[test]
    fn a_field_only_one_side_recorded_is_not_a_difference() {
        // The older stamp predates the field. Refusing on that would make every
        // comparison against a pre-existing baseline fail for no real reason.
        let old = Stamp::parse("rustc=1.90.0\n");
        let new = Stamp::parse("rustc=1.90.0\ncargo_config=abc123\n");
        assert!(old.differences(&new).is_empty());
        assert!(new.differences(&old).is_empty());
    }

    /// Unset is a value, not a missing field: RUSTFLAGS going from unset to
    /// set, or a repo config appearing, refuses. The old one-sided rule let
    /// both through.
    #[test]
    fn unset_against_set_is_a_difference() {
        let unset = Stamp::parse("rustflags=(unset)\nrepo_cargo_config_d0=(absent)\n");
        let set = Stamp::parse("rustflags=-Ctarget-cpu=native\nrepo_cargo_config_d0=abc\n");
        let keys: Vec<String> = unset.differences(&set).into_iter().map(|d| d.0).collect();
        assert_eq!(keys, ["repo_cargo_config_d0", "rustflags"]);
    }

    /// A capture taken now records every unset flag variable and an absent
    /// build-root config explicitly, so two new stamps always share them.
    #[test]
    fn a_capture_records_absence_explicitly() {
        let root = crate::test_scratch::scratch("crit_stamp", "absence");
        let stamp = Stamp::capture(&root);
        for key in [
            "rustflags",
            "cargo_encoded_rustflags",
            "repo_cargo_config_d0",
        ] {
            assert!(
                stamp.fields.contains_key(key),
                "{key} missing: {}",
                stamp.render()
            );
        }
        assert_eq!(stamp.fields["repo_cargo_config_d0"], super::ABSENT);
    }

    #[test]
    fn cargo_config_stamp_uses_the_childs_physical_cwd() -> Result<(), crate::error::DevError> {
        let root = crate::test_scratch::scratch("crit_stamp", "physical_config_cwd");
        let cwd = root.join("physical/build");
        let spelled = root.join("spelled");
        let user_config = cwd.join("user/.cargo");
        let ancestor_config = root.join("physical/.cargo");
        for (dir, flag) in [
            (&user_config, "user"),
            (&ancestor_config, "ancestor"),
            (&spelled.join(".cargo"), "unrelated"),
        ] {
            std::fs::create_dir_all(dir)?;
            std::fs::write(
                dir.join("config.toml"),
                format!("[build]\nrustflags = ['--cfg={flag}']\n"),
            )?;
        }
        let build_root = spelled.join("build");
        std::os::unix::fs::symlink("../physical/build", &build_root)?;

        let mut stamp = Stamp::parse("");
        let env = EffectiveEnv::new(&[("CARGO_HOME", ""), ("HOME", "user")]);
        record_cargo_configs(&mut stamp.fields, &build_root, env);

        for (key, dir) in [
            ("cargo_config", user_config),
            ("repo_cargo_config_d1", ancestor_config),
        ] {
            let digest = super::preflight::compute_file_digest(&dir.join("config.toml"))?;
            assert_eq!(stamp.fields[key], digest.to_string(), "{key}");
        }
        assert_eq!(stamp.fields["repo_cargo_config_d0"], super::ABSENT);
        Ok(())
    }

    #[test]
    fn included_edits_and_optional_appearance_change_the_stamp() -> std::io::Result<()> {
        let root = crate::test_scratch::scratch("crit_stamp", "include_tree");
        let dir = root.join(".cargo");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared)?;
        std::fs::write(dir.join("config"), "include = ['shared/flags.toml']")?;
        std::fs::write(
            shared.join("flags.toml"),
            "include = [{ path = 'local.toml', optional = true }]\n[build]\nrustflags = []",
        )?;

        let capture = || {
            let mut stamp = Stamp::parse("");
            super::record_config(&mut stamp.fields, &dir, "repo_cargo_config_d0");
            stamp
        };
        let before = capture();
        std::fs::write(
            shared.join("flags.toml"),
            "include = [{ path = 'local.toml', optional = true }]\n[build]\nrustflags = ['-g']",
        )?;
        let edited = capture();
        std::fs::write(shared.join("local.toml"), "")?;
        let added = capture();

        for (a, b) in [(&before, &edited), (&edited, &added)] {
            let keys: Vec<_> = a.differences(b).into_iter().map(|diff| diff.0).collect();
            assert_eq!(keys, ["repo_cargo_config_d0_include_tree"]);
        }
        Ok(())
    }

    #[test]
    fn label_rejects_separators_and_traversal() {
        // An absolute label is the sharp case: `Path::join` replaces the base
        // rather than extending it, so this would write outside `.brokkr`
        // entirely rather than producing a mangled name inside it.
        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "/tmp/absolute",
            "a/b",
            "a\\b",
            ".hidden",
        ] {
            assert!(
                super::validate_label(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn label_accepts_ordinary_names() {
        for good in ["03062cce", "pre-4709", "my_baseline", "v1.2.3"] {
            assert!(
                super::validate_label(good).is_ok(),
                "expected {good:?} to be accepted"
            );
        }
    }

    /// A state root with a `bench` home under it, the shape `measure` uses:
    /// `write` vets the chain from the home's parent down.
    fn crit_home(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let state = crate::test_scratch::scratch("crit_stamp", name);
        let home = state.join("bench");
        (state, home)
    }

    fn is_invalid_input(result: Result<(), crate::error::DevError>) -> bool {
        matches!(result, Err(crate::error::DevError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput)
    }

    #[test]
    fn a_written_stamp_reads_back_from_its_fixed_location() {
        let (_state, home) = crit_home("round_trip");
        let stamp = Stamp::parse("cpu=Ryzen\nrustc=1.90.0\n");
        super::write(&home, "pre-4709", &stamp).expect("write");
        let on_disk =
            std::fs::read_to_string(home.join("stamps/pre-4709.txt")).expect("literal path");
        assert_eq!(on_disk, stamp.render());
        let back = super::read(&home, "pre-4709")
            .expect("read")
            .expect("present");
        assert_eq!(back.render(), stamp.render());
    }

    #[test]
    fn a_link_at_the_stamp_path_is_replaced_and_its_target_kept() {
        let (state, home) = crit_home("leaf_link");
        let stamps = home.join("stamps");
        std::fs::create_dir_all(&stamps).expect("stamps");
        let target = state.join("target.txt");
        std::fs::write(&target, "outside\n").expect("target");
        let path = stamps.join("abc.txt");
        std::os::unix::fs::symlink(&target, &path).expect("link");

        let stamp = Stamp::parse("rustc=1.90.0\n");
        super::write(&home, "abc", &stamp).expect("write");
        assert!(path.symlink_metadata().expect("stat").is_file());
        assert_eq!(
            std::fs::read_to_string(&path).expect("stamp"),
            stamp.render()
        );
        assert_eq!(
            std::fs::read_to_string(&target).expect("target"),
            "outside\n"
        );
    }

    /// A linked state root, `bench` or `stamps` refuses the write, and nothing
    /// lands in the link's target.
    #[test]
    fn a_linked_directory_on_the_chain_refuses_the_write() {
        for (case, linked) in [("root", ""), ("bench", "bench"), ("stamps", "bench/stamps")] {
            let base = crate::test_scratch::scratch("crit_stamp", &format!("linked_{case}"));
            let state = base.join("state");
            std::fs::create_dir_all(&state).expect("state");
            let elsewhere = base.join("elsewhere");
            std::fs::create_dir(&elsewhere).expect("elsewhere");
            let link = if linked.is_empty() {
                std::fs::remove_dir(&state).expect("clear root");
                state.clone()
            } else {
                let link = state.join(linked);
                std::fs::create_dir_all(link.parent().expect("parent")).expect("parents");
                link
            };
            std::os::unix::fs::symlink(&elsewhere, &link).expect("link");
            let result = super::write(&state.join("bench"), "abc", &Stamp::parse("rustc=1\n"));
            assert!(is_invalid_input(result), "{case}");
            assert_eq!(
                std::fs::read_dir(&elsewhere).expect("list").count(),
                0,
                "{case}"
            );
        }
    }

    #[test]
    fn a_stamp_at_the_size_limit_round_trips_and_one_byte_over_refuses() {
        let (_state, home) = crit_home("size_limit");
        let limit = usize::try_from(super::STAMP_LIMIT).expect("limit");
        // `k=` plus the value plus a newline renders to exactly the limit.
        let at_limit = Stamp::parse(&format!("k={}\n", "x".repeat(limit - 3)));
        assert_eq!(at_limit.render().len(), limit);
        super::write(&home, "edge", &at_limit).expect("write at limit");
        assert_eq!(
            super::read(&home, "edge")
                .expect("read")
                .expect("present")
                .render(),
            at_limit.render()
        );

        let over = Stamp::parse(&format!("k={}\n", "x".repeat(limit - 2)));
        assert!(matches!(
            super::write(&home, "edge", &over),
            Err(crate::error::DevError::Config(_))
        ));
        let kept = std::fs::read_to_string(super::stamp_path(&home, "edge")).expect("kept");
        assert_eq!(kept, at_limit.render());

        std::fs::write(super::stamp_path(&home, "edge"), over.render()).expect("seed over");
        assert!(super::read(&home, "edge").is_err());
    }

    #[test]
    fn a_missing_stamp_is_none_and_an_unreadable_one_is_an_error() {
        let (state, home) = crit_home("read_cases");
        let stamps = home.join("stamps");
        std::fs::create_dir_all(&stamps).expect("stamps");
        assert!(super::read(&home, "absent").expect("missing").is_none());
        std::os::unix::fs::symlink(state.join("gone.txt"), stamps.join("dangling.txt"))
            .expect("link");
        assert!(super::read(&home, "dangling").expect("dangling").is_none());

        std::fs::create_dir(stamps.join("dir.txt")).expect("dir");
        std::fs::write(stamps.join("bytes.txt"), [0xff, 0xfe, b'\n']).expect("bytes");
        for name in ["dir", "bytes"] {
            assert!(
                matches!(
                    super::read(&home, name),
                    Err(crate::error::DevError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData
                ),
                "{name}"
            );
        }
    }

    /// The cap counts bytes, not characters: 100 two-byte characters is the
    /// limit, and one ASCII byte more refuses.
    #[test]
    fn a_new_recording_label_is_capped_at_200_bytes() {
        let at_limit = "\u{e9}".repeat(100);
        assert_eq!(at_limit.len(), 200);
        assert!(super::validate_record_label(&at_limit).is_ok());
        assert!(matches!(
            super::validate_record_label(&format!("{at_limit}a")),
            Err(crate::error::DevError::Refused(_))
        ));
    }

    #[test]
    fn unparseable_lines_are_skipped_not_fatal() {
        let stamp = Stamp::parse("rustc=1.90.0\ngarbage line\n\ncpu=Ryzen\n");
        assert_eq!(stamp.render(), "cpu=Ryzen\nrustc=1.90.0\n");
    }
}
