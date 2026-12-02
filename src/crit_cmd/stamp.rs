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

use crate::output::ConsoleSession;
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
    /// Read the environment of the `cargo bench` about to launch.
    ///
    /// Called under the global lock, after tree policy and before the run,
    /// with `env` the frozen environment that launch spawns with, so the
    /// `-vV`, the flag variables and the config record all describe the
    /// invocation that builds the measured code. Refuses a value a stamp line
    /// cannot carry exactly, and a Cargo config that forces `CRITERION_HOME`
    /// away from the home brokkr checked.
    pub fn capture(
        console: &ConsoleSession,
        build_root: &Path,
        env: EffectiveEnv<'_>,
    ) -> Result<Self, DevError> {
        let mut fields = BTreeMap::new();

        // The compiler identity is the `-vV` of the chain Cargo runs: the
        // compiler `RUSTC` or `build.rustc` selects, behind both wrappers,
        // with Cargo `[env]`. It is recorded under the `chain_` keys because
        // stamps written before recorded the directory-selected `rustc` as
        // `rustc`, `host` and `rustc_commit`: a field one side lacks is no
        // difference, so an old stamp and a new one leave compiler identity
        // unjudged rather than comparing two different observations.
        //
        // One observation of the config locations feeds both the probe and
        // the config records below, so the stamp never pairs a compiler with
        // a config digest it was not probed under.
        let observed = rustflags::ConfigObservation::read(build_root, env);
        let files = observed.files();
        if let Ok(files) = &files {
            refuse_forced_criterion_home(files)?;
        }
        let info = files.and_then(|files| {
            let config_env = rustflags::merged_config_env(&files)?;
            crate::target_platform::CargoProbe::new(console, build_root, env, &files, &config_env)?
                .version(console)
        });
        match info {
            Ok(info) => {
                fields.insert("chain_rustc".into(), info.release.clone());
                fields.insert("chain_host".into(), info.host.clone());
                if let Some(commit_hash) = &info.commit_hash {
                    fields.insert("chain_rustc_commit".into(), commit_hash.clone());
                }
            }
            Err(error) => console.warn(&format!(
                "crit: could not record compiler identity from the rustc probe: {error}"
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
            let val = match env.get_os(var) {
                None => UNSET.to_owned(),
                Some(v) => recordable(var, v)?,
            };
            fields.insert(var.to_lowercase(), val);
        }
        record_cargo_configs(console, &mut fields, &observed);

        Ok(Self { fields })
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

    /// Parse a stamp file back, strictly. `render` never writes an empty
    /// stamp, a line without `=`, an empty key or a repeated key, so any of
    /// them means the file is not a stamp brokkr wrote, and a stamp that
    /// compares on nothing would pass every comparison. Values are taken as
    /// written, untrimmed, so what was captured is what compares. No schema
    /// version is recorded: absence is an explicit value, and a stamp
    /// written before a key existed simply lacks it and stays comparable.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut fields = BTreeMap::new();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!("line {line:?} is not key=value"));
            };
            if k.is_empty() {
                return Err(format!("line {line:?} has an empty key"));
            }
            if fields.insert(k.to_owned(), v.to_owned()).is_some() {
                return Err(format!("key {k:?} appears twice"));
            }
        }
        if fields.is_empty() {
            return Err("the stamp records nothing".into());
        }
        Ok(Self { fields })
    }

    /// The fields of `self` that `other` does not record with the same value:
    /// `(key, mine, theirs)`, `theirs` `None` when `other` lacks the key.
    /// Empty exactly when every reading of `self` also holds for `other`,
    /// which is what lets measurements under `other` join a label `self`
    /// describes without making it claim anything false.
    /// The lockfile reading is not judged here: a run reads it only after
    /// cargo returns, and [`Self::lockfile_unmet_by`] judges it then.
    pub fn unmet_by(&self, other: &Self) -> Vec<(String, String, Option<String>)> {
        self.fields
            .iter()
            .filter(|(k, _)| k.as_str() != CARGO_LOCK)
            .filter(|(k, mine)| other.fields.get(*k) != Some(*mine))
            .map(|(k, mine)| (k.clone(), mine.clone(), other.fields.get(k).cloned()))
            .collect()
    }

    /// Record the post-run lockfile reading; `None` is no reading.
    pub fn record_lockfile(&mut self, digest: Option<String>) {
        if let Some(digest) = digest {
            self.fields.insert(CARGO_LOCK.into(), digest);
        }
    }

    /// `(recorded, now)` when this stamp recorded a lockfile digest and the
    /// run's post-run reading is missing or differs. A stamp without one
    /// leaves the lockfile unjudged.
    pub fn lockfile_unmet_by<'a>(
        &'a self,
        now: Option<&'a str>,
    ) -> Option<(&'a str, Option<&'a str>)> {
        let recorded = self.fields.get(CARGO_LOCK)?;
        (now != Some(recorded.as_str())).then_some((recorded.as_str(), now))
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

/// The stamp key of the Cargo workspace root's `Cargo.lock` digest, read
/// after `cargo bench` returns: a post-run observation of the file's bytes,
/// not of the resolution the build used: something that rewrites the file
/// during the run decides what it reads. A resolver.lockfile-path override
/// is outside the reading.
pub const CARGO_LOCK: &str = "cargo_lock";

/// The value of an environment variable that was not set.
const UNSET: &str = "(unset)";

/// The value of a config file that does not exist.
const ABSENT: &str = "(absent)";

/// The variable that points criterion at its baseline store.
pub const CRITERION_HOME: &str = "CRITERION_HOME";

/// Refuse a Cargo config whose `[env]` forces `CRITERION_HOME`: criterion
/// would then write and read baselines outside the home whose stamps brokkr
/// checked. A plain entry only fills a hole, and brokkr always sets the
/// variable. A config that cannot be read decides nothing here; Cargo
/// reports it.
pub fn check_criterion_home(build_root: &Path, env: EffectiveEnv<'_>) -> Result<(), DevError> {
    match crate::rustflags::read_config_files_under(build_root, env) {
        Ok(files) => refuse_forced_criterion_home(&files),
        Err(_) => Ok(()),
    }
}

fn refuse_forced_criterion_home(files: &[(PathBuf, toml::Table)]) -> Result<(), DevError> {
    let Ok(config_env) = rustflags::merged_config_env(files) else {
        return Ok(());
    };
    if config_env
        .iter()
        .any(|entry| entry.key == CRITERION_HOME && entry.force)
    {
        return Err(DevError::Refused(format!(
            "a cargo config [env] forces {CRITERION_HOME}; criterion would write and read \
             baselines outside the store brokkr checks. Remove the entry"
        )));
    }
    Ok(())
}

/// An environment value as a stamp line records it, or a refusal when the
/// line could not carry it exactly: not UTF-8 (a lossy form would let two
/// different values compare equal), a line break (it would split the line),
/// or the spelling of a recorded absence.
fn recordable(var: &str, value: std::ffi::OsString) -> Result<String, DevError> {
    let refuse = |why: &str| {
        Err(DevError::Refused(format!(
            "{var} {why}, which a baseline stamp cannot record exactly; unset or fix it"
        )))
    };
    let Ok(value) = value.into_string() else {
        return refuse("is not UTF-8");
    };
    if value.contains(['\n', '\r']) {
        return refuse("contains a line break");
    }
    if value == UNSET || value == ABSENT {
        return refuse(&format!("is literally {value}"));
    }
    Ok(value)
}

/// Record the config locations for cargo's working directory and env.
fn record_cargo_configs(
    console: &ConsoleSession,
    fields: &mut BTreeMap<String, String>,
    observed: &rustflags::ConfigObservation,
) {
    let Some(cwd) = observed.cwd() else {
        return;
    };
    // The home is recorded even when it is one of the ancestors, from that
    // ancestor's one reading.
    if let Some(home) = observed.home() {
        if no_config_candidate(home.dir()) {
            fields.insert("cargo_config".into(), ABSENT.into());
        } else {
            record_config(console, fields, home, "cargo_config");
        }
    }
    // Depth pairs corresponding locations across baselines even when one
    // side has fewer configs. Only the build root has a comparable absence:
    // a `--commit` worktree's parent directories are not the live tree's,
    // so an ancestor's absence is no reading, and pairing by path instead
    // would compare nothing across the two.
    for (depth, location) in observed.ancestors().iter().enumerate() {
        record_config(
            console,
            fields,
            location,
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
fn record_config(
    console: &ConsoleSession,
    fields: &mut BTreeMap<String, String>,
    location: &rustflags::ConfigLocation,
    key: &str,
) {
    let Some(path) = location.file() else {
        return;
    };
    // The root digest and the include tree come from one read of each file,
    // the one the compiler probe's chain was built from, so an edit between
    // them cannot pair an old root with a new tree. When the tree cannot be
    // read, the root is still digested on its own; that fallback reopens the
    // root, the one reading not shared, since a tree that failed holds no
    // bytes of it.
    match location.texts() {
        Ok(files) => {
            if let Some((_, root)) = files.first() {
                fields.insert(
                    key.to_owned(),
                    preflight::bytes_digest(root.as_bytes()).to_string(),
                );
            }
            let digest = config_tree_digest(&files, location.dir());
            fields.insert(format!("{key}_include_tree"), format!("{digest:032x}"));
        }
        Err(error) => {
            if let Ok(digest) = preflight::compute_file_digest(path) {
                fields.insert(key.to_owned(), digest.to_string());
            }
            console.warn(&format!(
                "crit: could not record the include tree for {}: {error}",
                crate::output::path(path)
            ));
        }
    }
}

fn config_tree_digest(files: &[(&Path, &str)], dir: &Path) -> u128 {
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

/// The longest baseline name a new recording takes, in bytes. A name is a
/// directory under the label store and, in the older layout, the stem of a
/// stamp staged as `.NAME.txt.tmp-PID-N`; refusing here, before criterion
/// runs, keeps every name a recording makes representable in both. Only
/// new recordings are capped, so a longer existing baseline still compares.
const RECORD_LABEL_LIMIT: usize = 200;

/// Names criterion itself writes beside a saved baseline (`new` is the
/// scratch every run rewrites, `change` and `report` its comparison and
/// report output), so a baseline of that name would be overwritten by runs
/// saving other names, or mistaken for one.
const CRITERION_DIRS: [&str; 3] = ["new", "change", "report"];

/// Refuse a name a new recording cannot take: too long (see
/// [`RECORD_LABEL_LIMIT`]), one of criterion's own directory names, or, as an
/// operator `--name`, a full-length Git object id, which only an automatic
/// recording of that commit may claim. `automatic` is true for the name
/// brokkr derived from a commit.
pub fn validate_record_label(label: &str, automatic: bool) -> Result<(), DevError> {
    if label.len() > RECORD_LABEL_LIMIT {
        return Err(DevError::Refused(format!(
            "baseline name is {} bytes; a new baseline takes at most {RECORD_LABEL_LIMIT}",
            label.len()
        )));
    }
    if CRITERION_DIRS.contains(&label) {
        return Err(DevError::Refused(format!(
            "baseline name '{label}' is a directory criterion writes itself; pick another"
        )));
    }
    let object_id = matches!(label.len(), 40 | 64) && label.bytes().all(|b| b.is_ascii_hexdigit());
    if object_id && !automatic {
        return Err(DevError::Refused(format!(
            "'{label}' is spelled as a full commit id, which names the automatic baseline of \
             that commit; pick a label of your own"
        )));
    }
    Ok(())
}

/// Write a stamp file atomically. The caller has made its directory real
/// from the state root down.
pub fn write_file(console: &ConsoleSession, path: &Path, stamp: &Stamp) -> Result<(), DevError> {
    let text = stamp.render();
    // Never write a stamp the next `read` would refuse for its size.
    if text.len() as u64 > STAMP_LIMIT {
        return Err(DevError::Config(format!(
            "baseline stamp would exceed {STAMP_LIMIT} bytes; not writing {}",
            crate::output::path(path)
        )));
    }
    // Atomic, so a kill never leaves a torn stamp `read` would parse, and
    // without following a final symlink: the stamp store is brokkr's own, so
    // a link a checked-out tree put there is replaced, its target untouched.
    crate::atomic_write::replace_no_follow_logged(console, path, text.as_bytes())?;
    Ok(())
}

/// The largest stamp `read` accepts and `write` produces.
const STAMP_LIMIT: u64 = 1024 * 1024;

/// Read a stamp file. `Ok(None)` when none was recorded; any other failure to
/// read or parse it is an error, so a caller gating on the stamp cannot
/// mistake "could not read" for "nothing to compare".
pub fn read_file(path: &Path) -> Result<Option<Stamp>, DevError> {
    // Stamps sit under the checkout's `.brokkr`, which a checked-out tree can
    // supply, so the read is type-checked and bounded.
    let read =
        crate::fs_probe::read_regular(path, crate::fs_probe::LeafSymlinks::Follow, STAMP_LIMIT)
            .and_then(|bytes| {
                let bytes = bytes.ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "not a regular file")
                })?;
                let text = String::from_utf8(bytes)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                Stamp::parse(&text)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            });
    match read {
        Ok(stamp) => Ok(Some(stamp)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(DevError::io_at("cannot read baseline stamp", path, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::{EffectiveEnv, Stamp, record_cargo_configs};

    fn parse(text: &str) -> Stamp {
        Stamp::parse(text).expect("a valid stamp")
    }

    fn empty() -> Stamp {
        Stamp {
            fields: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn roundtrips_through_render_and_parse() {
        let text = "cpu=Ryzen\nhost=x86_64\nrustc=1.90.0\nrustflags= -g \n";
        let stamp = parse(text);
        assert_eq!(stamp.render(), text);
    }

    /// Every reading of the label's stamp must hold for the run: a value
    /// that moved or a field the run could not read is unmet; a field only
    /// the run has is not.
    #[test]
    fn a_label_stamp_is_met_only_by_every_recorded_reading() {
        let old = parse("cpu=Ryzen\nrustc=1\n");
        assert!(
            old.unmet_by(&parse("cpu=Ryzen\nrustc=1\nextra=x\n"))
                .is_empty()
        );
        let moved = old.unmet_by(&parse("cpu=Ryzen\nrustc=2\n"));
        assert_eq!(moved, [("rustc".into(), "1".into(), Some("2".into()))]);
        let lost = old.unmet_by(&parse("cpu=Ryzen\n"));
        assert_eq!(lost, [("rustc".into(), "1".into(), None)]);
    }

    /// The lockfile reading is judged after the run, not with the other
    /// fields: a missing or moved post-run digest is unmet, a stamp that
    /// recorded none leaves it unjudged.
    #[test]
    fn the_lockfile_reading_is_judged_on_its_own() {
        let old = parse("cpu=Ryzen\ncargo_lock=aa\n");
        assert!(old.unmet_by(&parse("cpu=Ryzen\n")).is_empty());
        assert_eq!(old.lockfile_unmet_by(Some("aa")), None);
        assert_eq!(old.lockfile_unmet_by(Some("bb")), Some(("aa", Some("bb"))));
        assert_eq!(old.lockfile_unmet_by(None), Some(("aa", None)));
        assert_eq!(parse("cpu=Ryzen\n").lockfile_unmet_by(None), None);
        let mut fresh = parse("cpu=Ryzen\n");
        fresh.record_lockfile(None);
        assert_eq!(fresh.render(), "cpu=Ryzen\n");
        fresh.record_lockfile(Some("cc".into()));
        assert_eq!(fresh.render(), "cargo_lock=cc\ncpu=Ryzen\n");
    }

    /// A value a stamp line cannot carry exactly refuses the capture.
    #[test]
    fn unrecordable_values_refuse() {
        use std::os::unix::ffi::OsStringExt as _;
        for bad in [
            std::ffi::OsString::from("-g\n-O"),
            std::ffi::OsString::from("(unset)"),
            std::ffi::OsString::from_vec(vec![0xff]),
        ] {
            assert!(super::recordable("RUSTFLAGS", bad).is_err());
        }
        assert_eq!(
            super::recordable("RUSTFLAGS", " -g ".into()).expect("ok"),
            " -g "
        );
    }

    /// The flag variables come from the launch environment, not brokkr's.
    #[test]
    fn a_capture_reads_the_launch_environment() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("crit_stamp", "launch_env");
        let stamp = Stamp::capture(
            console,
            &root,
            EffectiveEnv::new(&[("RUSTFLAGS", "-Cfrom-launch")]),
        )
        .expect("capture");
        assert_eq!(stamp.fields["rustflags"], "-Cfrom-launch");
    }

    /// A Cargo config that forces criterion's home refuses.
    #[test]
    fn a_forced_criterion_home_refuses() -> std::io::Result<()> {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("crit_stamp", "forced_home");
        std::fs::create_dir_all(root.join(".cargo"))?;
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[env]\nCRITERION_HOME = { value = 'elsewhere', force = true }\n",
        )?;
        let env = EffectiveEnv::new(&[]);
        assert!(super::check_criterion_home(&root, env).is_err());
        assert!(Stamp::capture(console, &root, env).is_err());
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[env]\nCRITERION_HOME = 'fills-a-hole'\n",
        )?;
        assert!(super::check_criterion_home(&root, env).is_ok());
        Ok(())
    }

    #[test]
    fn differing_shared_fields_are_reported() {
        let a = parse("rustc=1.90.0\ncpu=Ryzen\n");
        let b = parse("rustc=1.91.0\ncpu=Ryzen\n");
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
        let old = parse("rustc=1.90.0\n");
        let new = parse("rustc=1.90.0\ncargo_config=abc123\n");
        assert!(old.differences(&new).is_empty());
        assert!(new.differences(&old).is_empty());
    }

    /// Unset is a value, not a missing field: RUSTFLAGS going from unset to
    /// set, or a repo config appearing, refuses. The old one-sided rule let
    /// both through.
    #[test]
    fn unset_against_set_is_a_difference() {
        let unset = parse("rustflags=(unset)\nrepo_cargo_config_d0=(absent)\n");
        let set = parse("rustflags=-Ctarget-cpu=native\nrepo_cargo_config_d0=abc\n");
        let keys: Vec<String> = unset.differences(&set).into_iter().map(|d| d.0).collect();
        assert_eq!(keys, ["repo_cargo_config_d0", "rustflags"]);
    }

    /// A capture taken now records every unset flag variable and an absent
    /// build-root config explicitly, so two new stamps always share them.
    #[test]
    fn a_capture_records_absence_explicitly() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("crit_stamp", "absence");
        let stamp = Stamp::capture(
            console,
            &root,
            EffectiveEnv::unsetting(&[], &["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"]),
        )
        .expect("capture");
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
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("crit_stamp", "physical_config_cwd");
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

        let mut stamp = empty();
        let env = EffectiveEnv::new(&[("CARGO_HOME", ""), ("HOME", "user")]);
        let observed = crate::rustflags::ConfigObservation::read(&build_root, env);
        record_cargo_configs(console, &mut stamp.fields, &observed);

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
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("crit_stamp", "include_tree");
        let dir = root.join(".cargo");
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared)?;
        std::fs::write(dir.join("config"), "include = ['shared/flags.toml']")?;
        std::fs::write(
            shared.join("flags.toml"),
            "include = [{ path = 'local.toml', optional = true }]\n[build]\nrustflags = []",
        )?;

        let capture = || {
            let mut stamp = empty();
            let location = crate::rustflags::ConfigLocation::read(dir.clone());
            super::record_config(
                console,
                &mut stamp.fields,
                &location,
                "repo_cargo_config_d0",
            );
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
            "/absolute/label",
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

    #[test]
    fn a_written_stamp_reads_back() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("crit_stamp", "round_trip");
        let path = dir.join("stamp.txt");
        let stamp = parse("cpu=Ryzen\nrustc=1.90.0\n");
        super::write_file(console, &path, &stamp).expect("write");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            stamp.render()
        );
        let back = super::read_file(&path).expect("read").expect("present");
        assert_eq!(back.render(), stamp.render());
    }

    #[test]
    fn a_link_at_the_stamp_path_is_replaced_and_its_target_kept() {
        let console = &crate::output::ConsoleSession::new();
        let state = crate::test_scratch::SCRATCH.dir("crit_stamp", "leaf_link");
        let target = state.join("target.txt");
        std::fs::write(&target, "outside\n").expect("target");
        let path = state.join("abc.txt");
        std::os::unix::fs::symlink(&target, &path).expect("link");

        let stamp = parse("rustc=1.90.0\n");
        super::write_file(console, &path, &stamp).expect("write");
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

    #[test]
    fn a_stamp_at_the_size_limit_round_trips_and_one_byte_over_refuses() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("crit_stamp", "size_limit");
        let path = dir.join("edge.txt");
        let limit = usize::try_from(super::STAMP_LIMIT).expect("limit");
        // `k=` plus the value plus a newline renders to exactly the limit.
        let at_limit = parse(&format!("k={}\n", "x".repeat(limit - 3)));
        assert_eq!(at_limit.render().len(), limit);
        super::write_file(console, &path, &at_limit).expect("write at limit");
        assert_eq!(
            super::read_file(&path)
                .expect("read")
                .expect("present")
                .render(),
            at_limit.render()
        );

        let over = parse(&format!("k={}\n", "x".repeat(limit - 2)));
        assert!(matches!(
            super::write_file(console, &path, &over),
            Err(crate::error::DevError::Config(_))
        ));
        let kept = std::fs::read_to_string(&path).expect("kept");
        assert_eq!(kept, at_limit.render());

        std::fs::write(&path, over.render()).expect("seed over");
        assert!(super::read_file(&path).is_err());
    }

    #[test]
    fn a_missing_stamp_is_none_and_an_unreadable_one_is_an_error() {
        let stamps = crate::test_scratch::SCRATCH.dir("crit_stamp", "read_cases");
        assert!(
            super::read_file(&stamps.join("absent.txt"))
                .expect("missing")
                .is_none()
        );
        std::os::unix::fs::symlink(stamps.join("gone.txt"), stamps.join("dangling.txt"))
            .expect("link");
        assert!(
            super::read_file(&stamps.join("dangling.txt"))
                .expect("dangling")
                .is_none()
        );

        std::fs::create_dir(stamps.join("dir.txt")).expect("dir");
        std::fs::write(stamps.join("bytes.txt"), [0xff, 0xfe, b'\n']).expect("bytes");
        std::fs::write(stamps.join("garbage.txt"), "no equals\n").expect("garbage");
        for name in ["dir", "bytes", "garbage"] {
            assert!(
                matches!(
                    super::read_file(&stamps.join(format!("{name}.txt"))),
                    Err(crate::error::DevError::IoContext { source, .. })
                        if source.kind() == std::io::ErrorKind::InvalidData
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
        assert!(super::validate_record_label(&at_limit, false).is_ok());
        assert!(matches!(
            super::validate_record_label(&format!("{at_limit}a"), false),
            Err(crate::error::DevError::Refused(_))
        ));
    }

    /// What `render` never writes is not a stamp: an empty file, a line
    /// without `=`, an empty key, a repeated key.
    #[test]
    fn a_malformed_stamp_does_not_parse() {
        for bad in [
            "",
            "rustc=1.90.0\ngarbage line\n",
            "rustc=1\n\ncpu=x\n",
            "=x\n",
            "k=1\nk=2\n",
        ] {
            assert!(Stamp::parse(bad).is_err(), "{bad:?}");
        }
    }
}
