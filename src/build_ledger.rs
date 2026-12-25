//! Content-verified reuse of a cargo-built executable.
//!
//! Cargo judges a unit fresh by comparing the modification times of the
//! inputs its dep-info lists with the time of the build that produced it. A
//! file whose bytes change while its mtime does not advance (a copy or sync
//! that preserves times, a restore, clock skew) leaves the old executable
//! fresh, and `cargo build` hands it back without compiling.
//!
//! The ledger keeps, per build root and cargo recipe, the dep-info input list
//! of the executable the recipe last compiled, bound to that executable's
//! digest. Each input is covered by a content digest or excluded with a
//! reason. An input is covered only when it was observed before cargo started
//! and observed the same after it finished, as a regular file or as absent,
//! so an edit during compilation cannot bless bytes the compiler never read.
//! A directory (a build script's `rerun-if-changed` on one), an unreadable
//! path, an input first listed by this compile, and one that changed during
//! it are excluded: exclusion loses coverage and never causes a refusal. A
//! fresh hit never writes the ledger.
//!
//! On a fresh hit the baseline applies only when the executable's digest and
//! the dep-info's current input list both match the record. Every covered
//! input is hashed again, and a difference refuses the build: cargo reused
//! output whose recorded inputs no longer hold those bytes.
//!
//! What it cannot see: excluded inputs, anything the dep-info does not list
//! (arbitrary reads by build scripts or proc macros, the environment, external
//! tools), what rustc read between the two observations, and recipes that
//! differ only in inherited environment. Without an applicable baseline a
//! reuse is reported as unverified, never refused.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::preflight::FileDigest;

/// The ledger's directory beside the executable snapshot store.
pub(crate) fn dir_beside(store: &Path) -> PathBuf {
    store.with_file_name(crate::clean::layout::BUILD_LEDGER_NAME)
}

/// The directory holding `path`: the state root of the ledger's directory,
/// or that directory of a record. A bare name has none to check or create.
fn parent(path: &Path) -> std::io::Result<&Path> {
    path.parent()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

fn read_record(dir: &Path, file: &Path) -> std::io::Result<Vec<u8>> {
    use crate::fs_probe::{LeafSymlinks, open_regular};

    let mut bytes = Vec::new();
    if crate::clean::layout::ProjectState::existing_store_dir_under(parent(dir)?, dir)?
        && let Some((mut input, _)) = open_regular(file, LeafSymlinks::Reject)?
    {
        input.read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

/// Whether `name` is a ledger write that never finished: the shared atomic
/// replacement's stage of a record, or the per-PID one written before it.
pub(crate) fn is_stage(name: &str) -> bool {
    let Some((key, suffix)) = name.strip_prefix('.').unwrap_or(name).split_once('.') else {
        return false;
    };
    if key.len() != 32
        || !key
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return false;
    }
    if name.starts_with('.') {
        return suffix
            .strip_prefix("json.tmp-")
            .is_some_and(crate::atomic_write::is_stage_counter);
    }
    suffix.strip_prefix("tmp-").is_some_and(|pid| {
        pid.parse::<u32>()
            .is_ok_and(|value| value != 0 && value.to_string() == pid)
    })
}

/// One input as observed at one moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Observed {
    File(FileDigest),
    Absent,
    /// A directory or special file: no file digest covers it.
    NotFile,
    /// Metadata or contents could not be read.
    Unreadable,
}

impl Observed {
    fn of(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::Absent,
            Err(_) => Self::Unreadable,
            Ok(meta) if meta.is_file() => {
                crate::preflight::compute_file_digest(path).map_or(Self::Unreadable, Self::File)
            }
            Ok(_) => Self::NotFile,
        }
    }
}

/// Why an input carries no digest in a baseline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Exclusion {
    /// Not listed by the dep-info observed before cargo ran.
    NotObservedBefore,
    NotFile,
    Unreadable,
    ChangedDuringCompile,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Coverage {
    Covered(Observed),
    Excluded(Exclusion),
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    executable: PathBuf,
    executable_digest: FileDigest,
    /// Which file cargo's output was when the baseline was recorded. Two
    /// compiles can produce identical bytes from different inputs (a
    /// comment edit built by plain cargo in between); the digest cannot tell
    /// them apart, the generation can. A changed generation leaves a reuse
    /// unverified, so it may cost coverage and never causes a refusal.
    generation: Generation,
    /// Every input the dep-info listed, in its order.
    inputs: Vec<(PathBuf, Coverage)>,
}

/// Device, inode and inode change time of the executable: a new compile
/// writes a new file, and relinking or rewriting one moves its change time.
/// Taken from the descriptor the snapshot copied from, before and after the
/// copy, so it describes the bytes the digest covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Generation {
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

impl Generation {
    pub(crate) fn of(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

/// A ledger opened before cargo runs, holding what it observed then.
#[derive(Debug)]
pub(crate) struct Ledger {
    file: PathBuf,
    prior: Option<Record>,
    before: HashMap<PathBuf, Observed>,
}

/// What a build's handoff established about the executable it hands out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verification {
    /// Cargo compiled the unit and the ledger recorded `covered` inputs by
    /// digest and `excluded` without one. `recorded` is false when the
    /// dep-info could not be read or the ledger not written.
    Compiled {
        recorded: bool,
        covered: usize,
        excluded: usize,
    },
    /// Cargo reused the unit and `matched` covered inputs hold their
    /// recorded bytes; `unchecked` dep-info inputs were excluded from the
    /// baseline or could not be read now.
    Reused { matched: usize, unchecked: usize },
    /// Cargo reused the unit and no baseline applies.
    ReusedUnverified(&'static str),
    /// Cargo's record carried no `fresh`: nothing is recorded or checked.
    Unknown,
}

impl Verification {
    /// The operator line for this outcome.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Compiled {
                recorded: false, ..
            } => "compiled; no reuse baseline recorded".to_owned(),
            Self::Compiled {
                covered, excluded, ..
            } => format!(
                "compiled; recorded {covered} inputs for reuse checks, {excluded} not checkable"
            ),
            Self::Reused { matched, unchecked } => format!(
                "cargo reused the unit; {matched} recorded inputs match, {unchecked} dep-info \
                 inputs not checked"
            ),
            Self::ReusedUnverified(why) => format!("cargo reused the unit; not verified: {why}"),
            Self::Unknown => {
                "cargo did not say whether it compiled the unit; not verified".to_owned()
            }
        }
    }
}

impl Ledger {
    /// Open the ledger for a build keyed by `root` and `key_parts`, and
    /// observe the inputs the current dep-info of the recorded executable
    /// lists.
    pub(crate) fn open(dir: &Path, root: &Path, key_parts: &[String]) -> Self {
        let mut key = root.as_os_str().as_encoded_bytes().to_vec();
        for part in key_parts {
            key.push(0);
            key.extend_from_slice(part.as_bytes());
        }
        let file = dir.join(format!("{}.json", crate::preflight::bytes_digest(&key)));
        let prior: Option<Record> = read_record(dir, &file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let before = prior
            .as_ref()
            .and_then(|record| depinfo_inputs(&record.executable).ok())
            .unwrap_or_default()
            .into_iter()
            .fold(HashMap::new(), |mut index, path| {
                let observed = Observed::of(&path);
                index.entry(path).or_insert(observed);
                index
            });
        Self {
            file,
            prior,
            before,
        }
    }

    /// Settle the handoff of `executable`, whose snapshot has `digest` and
    /// was copied from a file of `generation` (`None` when the file changed
    /// during the copy), after cargo reported the unit `fresh` (`Some(true)`)
    /// or compiled (`Some(false)`). Only an explicit compile records a
    /// baseline. Refuses a fresh unit whose covered inputs changed.
    pub(crate) fn settle(
        self,
        console: &ConsoleSession,
        executable: &Path,
        fresh: Option<bool>,
        digest: FileDigest,
        generation: Option<Generation>,
    ) -> Result<Verification, DevError> {
        match fresh {
            Some(true) => return self.check_reuse(executable, digest, generation),
            None => return Ok(Verification::Unknown),
            Some(false) => {}
        }
        let not_recorded = Verification::Compiled {
            recorded: false,
            covered: 0,
            excluded: 0,
        };
        let Ok(paths) = depinfo_inputs(executable) else {
            return Ok(not_recorded);
        };
        let Some(generation) = generation else {
            return Ok(not_recorded);
        };
        let record = self.baseline(executable, digest, generation, paths);
        let covered = record
            .inputs
            .iter()
            .filter(|(_, c)| matches!(c, Coverage::Covered(_)))
            .count();
        let excluded = record.inputs.len() - covered;
        Ok(Verification::Compiled {
            recorded: self.write(console, &record),
            covered,
            excluded,
        })
    }

    fn check_reuse(
        self,
        executable: &Path,
        digest: FileDigest,
        generation: Option<Generation>,
    ) -> Result<Verification, DevError> {
        let Some(prior) = self.prior else {
            return Ok(Verification::ReusedUnverified(
                "no baseline for this recipe",
            ));
        };
        if prior.executable != executable || prior.executable_digest != digest {
            return Ok(Verification::ReusedUnverified(
                "the executable is not the one the baseline was recorded for",
            ));
        }
        if generation != Some(prior.generation) {
            return Ok(Verification::ReusedUnverified(
                "the executable file is not the one the baseline was recorded for",
            ));
        }
        let Ok(current) = depinfo_inputs(executable) else {
            return Ok(Verification::ReusedUnverified(
                "its dep-info cannot be read",
            ));
        };
        if !current.iter().eq(prior.inputs.iter().map(|(path, _)| path)) {
            return Ok(Verification::ReusedUnverified(
                "its dep-info lists other inputs than the baseline",
            ));
        }
        let mut changed = Vec::new();
        let (mut matched, mut unchecked) = (0, 0);
        for (path, coverage) in &prior.inputs {
            let Coverage::Covered(recorded) = coverage else {
                unchecked += 1;
                continue;
            };
            match Observed::of(path) {
                Observed::Unreadable => unchecked += 1,
                now if now == *recorded => matched += 1,
                _ => changed.push(path),
            }
        }
        if !changed.is_empty() {
            return Err(DevError::Refused(format!(
                "cargo reused {} as fresh, but {} of the inputs recorded when it was compiled \
                 differ from what was recorded then: {}. Not handing it out; a change \
                 that left a file's modification time behind that build hides it from cargo, \
                 so make cargo see the change and build again",
                crate::output::path(executable),
                changed.len(),
                changed
                    .iter()
                    .map(|p| crate::output::path(p).to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        Ok(if matched == 0 {
            Verification::ReusedUnverified("the baseline covers no input")
        } else {
            Verification::Reused { matched, unchecked }
        })
    }

    /// The baseline for a compile whose new dep-info lists `paths`.
    fn baseline(
        &self,
        executable: &Path,
        digest: FileDigest,
        generation: Generation,
        paths: Vec<PathBuf>,
    ) -> Record {
        let inputs = paths
            .into_iter()
            .map(|path| {
                let before = self.before.get(&path);
                let coverage = match before {
                    None => Coverage::Excluded(Exclusion::NotObservedBefore),
                    Some(Observed::NotFile) => Coverage::Excluded(Exclusion::NotFile),
                    Some(Observed::Unreadable) => Coverage::Excluded(Exclusion::Unreadable),
                    Some(before) if Observed::of(&path) == *before => {
                        Coverage::Covered(before.clone())
                    }
                    Some(_) => Coverage::Excluded(Exclusion::ChangedDuringCompile),
                };
                (path, coverage)
            })
            .collect();
        Record {
            executable: executable.to_path_buf(),
            executable_digest: digest,
            generation,
            inputs,
        }
    }

    fn write(&self, console: &ConsoleSession, record: &Record) -> bool {
        let result = (|| -> std::io::Result<()> {
            let dir = parent(&self.file)?;
            crate::clean::layout::store_dir_under(parent(dir)?, dir)?;
            crate::atomic_write::replace_no_follow_logged(
                console,
                &self.file,
                &serde_json::to_vec(record)?,
            )
        })();
        match result {
            Ok(()) => true,
            Err(e) => {
                console.warn(&format!(
                    "could not record the build ledger {}: {e}",
                    crate::output::path(&self.file)
                ));
                false
            }
        }
    }
}

/// The inputs cargo's dep-info beside `executable` lists for it. The file is
/// `<executable>.d`, a make rule whose target must be the executable itself;
/// any other shape, or a relative path (`build.dep-info-basedir`), is an
/// error, which leaves the build unverified.
fn depinfo_inputs(executable: &Path) -> Result<Vec<PathBuf>, String> {
    let mut name = executable.as_os_str().to_owned();
    name.push(".d");
    let text = std::fs::read_to_string(&name).map_err(|e| e.to_string())?;
    parse_depinfo(&text, executable)
}

fn parse_depinfo(text: &str, executable: &Path) -> Result<Vec<PathBuf>, String> {
    // Make syntax as cargo writes it: one rule, backslash-newline
    // continuations, a space inside a path escaped as `\ `.
    let joined = text.replace("\\\n", " ");
    let rule = joined
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or("empty dep-info")?;
    let mut words = split_words(rule).into_iter();
    let target = words.next().ok_or("no rule target")?;
    let target = target
        .strip_suffix(':')
        .ok_or("the rule target has no colon")?;
    if Path::new(target) != executable {
        return Err(format!("the rule names {target}, not the executable"));
    }
    let inputs: Vec<PathBuf> = words.map(PathBuf::from).collect();
    if inputs.iter().any(|p| p.is_relative()) {
        return Err("relative dep-info paths".into());
    }
    Ok(inputs)
}

fn split_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(next) if next == ' ' || next == '\\' || next == '#' => current.push(next),
                Some(next) => {
                    current.push('\\');
                    current.push(next);
                }
                None => current.push('\\'),
            },
            ' ' | '\t' => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn depinfo_rule_must_name_the_executable() {
        let exe = Path::new("/w/target/debug/app");
        let text = "/w/target/debug/app: /w/src/main.rs /w/src/a\\ b.rs \\\n /w/build.rs\n";
        assert_eq!(
            parse_depinfo(text, exe).unwrap(),
            [
                PathBuf::from("/w/src/main.rs"),
                PathBuf::from("/w/src/a b.rs"),
                PathBuf::from("/w/build.rs"),
            ]
        );
        assert!(parse_depinfo("/w/target/debug/other: /w/src/main.rs\n", exe).is_err());
        assert!(parse_depinfo("/w/target/debug/app: src/main.rs\n", exe).is_err());
        assert!(parse_depinfo("", exe).is_err());
    }

    /// A workspace whose executable's dep-info lists a source file, a
    /// watched directory and a file the "compile" rewrites.
    struct Fixture {
        root: PathBuf,
        src: PathBuf,
        volatile: PathBuf,
        exe: PathBuf,
        dir: PathBuf,
    }

    #[test]
    fn linked_ledger_cannot_supply_or_receive_a_baseline() {
        let f = Fixture::new("linked");
        let state = crate::clean::layout::ProjectState::new(&f.root);
        state.store_dir(&state.artifacts_dir()).unwrap();
        f.compile();
        let outside = f.root.join("outside");
        std::fs::rename(&f.dir, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &f.dir).unwrap();
        let record = std::fs::read_dir(&outside)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let original = std::fs::read(&record).unwrap();
        assert!(matches!(
            f.reuse().unwrap(),
            Verification::ReusedUnverified(_)
        ));
        assert!(matches!(
            f.compile(),
            Verification::Compiled {
                recorded: false,
                ..
            }
        ));
        assert_eq!(std::fs::read(record).unwrap(), original);
        assert_eq!(std::fs::read_dir(outside).unwrap().count(), 1);
    }

    #[test]
    fn baseline_keeps_depinfo_order_and_duplicates() {
        let f = Fixture::new("ordered");
        f.compile();
        let ledger = Ledger::open(&f.dir, &f.root, &["build".into()]);
        let paths = vec![f.volatile.clone(), f.src.clone(), f.volatile.clone()];
        let record = ledger.baseline(
            &f.exe,
            crate::preflight::compute_file_digest(&f.exe).unwrap(),
            f.generation().unwrap(),
            paths.clone(),
        );
        assert!(record.inputs.iter().map(|(path, _)| path).eq(&paths));
        assert_eq!(record.inputs[0].1, record.inputs[2].1);
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = crate::test_scratch::SCRATCH.dir("build_ledger", name);
            let src = root.join("main.rs");
            let watched = root.join("watched");
            let volatile = root.join("index");
            let exe = root.join("app");
            std::fs::create_dir_all(&watched).unwrap();
            std::fs::write(&src, "fn main() {}").unwrap();
            std::fs::write(&volatile, "0").unwrap();
            std::fs::write(&exe, "binary").unwrap();
            let fixture = Self {
                dir: crate::clean::layout::ProjectState::new(&root).build_ledger_dir(),
                root,
                src,
                volatile,
                exe,
            };
            fixture.depinfo(&[&fixture.src, &watched, &fixture.volatile]);
            fixture
        }

        fn depinfo(&self, inputs: &[&Path]) {
            let list: Vec<String> = inputs.iter().map(|p| p.display().to_string()).collect();
            std::fs::write(
                self.root.join("app.d"),
                format!("{}: {}\n", self.exe.display(), list.join(" ")),
            )
            .unwrap();
        }

        /// A compile during which the volatile input is rewritten.
        fn compile(&self) -> Verification {
            let ledger = Ledger::open(&self.dir, &self.root, &["build".into()]);
            let next = std::fs::read_to_string(&self.volatile).unwrap() + "1";
            std::fs::write(&self.volatile, next).unwrap();
            let digest = crate::preflight::compute_file_digest(&self.exe).unwrap();
            ledger
                .settle(
                    &ConsoleSession::new(),
                    &self.exe,
                    Some(false),
                    digest,
                    self.generation(),
                )
                .unwrap()
        }

        fn reuse(&self) -> Result<Verification, DevError> {
            self.settle(Some(true), &["build".into()])
        }

        fn settle(&self, fresh: Option<bool>, key: &[String]) -> Result<Verification, DevError> {
            let ledger = Ledger::open(&self.dir, &self.root, key);
            let digest = crate::preflight::compute_file_digest(&self.exe)?;
            ledger.settle(
                &ConsoleSession::new(),
                &self.exe,
                fresh,
                digest,
                self.generation(),
            )
        }

        fn generation(&self) -> Option<Generation> {
            std::fs::metadata(&self.exe)
                .ok()
                .map(|m| Generation::of(&m))
        }
    }

    #[test]
    fn a_partial_baseline_covers_stable_files_and_reports_the_rest() {
        let f = Fixture::new("partial");
        // Nothing was observed before the first compile.
        assert_eq!(
            f.compile(),
            Verification::Compiled {
                recorded: true,
                covered: 0,
                excluded: 3
            }
        );
        assert_eq!(
            f.reuse().unwrap(),
            Verification::ReusedUnverified("the baseline covers no input")
        );
        // The second covers the source; the directory and the file rewritten
        // during the compile stay excluded.
        assert_eq!(
            f.compile(),
            Verification::Compiled {
                recorded: true,
                covered: 1,
                excluded: 2
            }
        );
        assert_eq!(
            f.reuse().unwrap(),
            Verification::Reused {
                matched: 1,
                unchecked: 2
            }
        );
        // Another recipe has a ledger of its own.
        assert_eq!(
            f.settle(Some(true), &["build".into(), "--release".into()])
                .unwrap(),
            Verification::ReusedUnverified("no baseline for this recipe")
        );
    }

    #[test]
    fn a_record_without_fresh_seeds_nothing() {
        let f = Fixture::new("unknown");
        f.compile();
        assert_eq!(
            f.settle(None, &["build".into()]).unwrap(),
            Verification::Unknown
        );
        // The earlier record stands: the next compile still covers the source.
        assert!(matches!(
            f.compile(),
            Verification::Compiled { covered: 1, .. }
        ));
    }

    #[test]
    fn identical_bytes_from_a_later_compile_are_unverified_not_refused() {
        let f = Fixture::new("generation");
        f.compile();
        f.compile();
        // A comment edit built by plain cargo: new output file, same bytes.
        std::fs::write(&f.src, "fn main() {} // comment").unwrap();
        std::fs::remove_file(&f.exe).unwrap();
        std::fs::write(&f.exe, "binary").unwrap();
        assert_eq!(
            f.reuse().unwrap(),
            Verification::ReusedUnverified(
                "the executable file is not the one the baseline was recorded for"
            )
        );
    }

    #[test]
    fn a_covered_input_with_other_bytes_refuses_and_a_revert_passes() {
        let f = Fixture::new("refuse");
        f.compile();
        f.compile();
        // An excluded input changing is no refusal.
        std::fs::write(&f.volatile, "changed").unwrap();
        assert!(f.reuse().is_ok());

        std::fs::write(&f.src, "fn main() { changed() }").unwrap();
        let err = f.reuse().unwrap_err().to_string();
        assert!(err.contains("main.rs"), "{err}");
        assert!(err.contains("Not handing it out"), "{err}");

        std::fs::write(&f.src, "fn main() {}").unwrap();
        assert!(matches!(f.reuse().unwrap(), Verification::Reused { .. }));

        // A covered file replaced by a directory is a mismatch.
        std::fs::remove_file(&f.src).unwrap();
        std::fs::create_dir(&f.src).unwrap();
        assert!(f.reuse().is_err());
    }

    #[test]
    fn a_baseline_applies_only_to_its_executable_and_input_list() {
        let f = Fixture::new("applies");
        f.compile();
        f.compile();
        std::fs::write(&f.src, "fn main() { changed() }").unwrap();
        // Another input list: the baseline does not apply.
        f.depinfo(&[&f.src]);
        assert_eq!(
            f.reuse().unwrap(),
            Verification::ReusedUnverified("its dep-info lists other inputs than the baseline")
        );
        // Another executable at the path: neither does it.
        f.depinfo(&[&f.src, &f.root.join("watched"), &f.volatile]);
        std::fs::write(&f.exe, "other binary").unwrap();
        assert_eq!(
            f.reuse().unwrap(),
            Verification::ReusedUnverified(
                "the executable is not the one the baseline was recorded for"
            )
        );
    }
}
