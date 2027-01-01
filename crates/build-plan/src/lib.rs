//! The files brokkr and `brokkr-cargo`, its cargo front end, exchange for one
//! build.
//!
//! brokkr writes a [`Request`] and starts `brokkr-cargo REQUEST`. The front end
//! resolves the request's [`Domain`], picks the roots to compile, and writes a
//! [`Plan`]: every unit it may touch and the directory each one uses. Only then
//! does the first compiler start. When the build ends, whether it passed or
//! not, the front end writes an [`Outcome`]. A killed build leaves the plan and
//! no outcome. A request that can't be resolved leaves an outcome and no plan.
//!
//! The build's other inputs are the front end's working directory, where cargo
//! config is looked up from, and its environment, as for cargo itself. Cargo's
//! own messages go to stdout and stderr unchanged.
//!
//! Each file carries [`FORMAT`]. The two programs are installed separately, so
//! a reader refuses any other number instead of guessing. Paths and
//! environment values are UTF-8, as in cargo's own JSON, and writing anything
//! else fails.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

pub mod timing;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The version of every file here. Raise it with any change to their shape or
/// meaning.
pub const FORMAT: u32 = 6;

/// The front end's executable name.
pub const FRONT_END: &str = "brokkr-cargo";

/// The matching planner, including the Cargo revision and release channel.
pub const COMPATIBLE: &str = concat!("brokkr-cargo-", env!("CARGO_FRONT_COMPATIBILITY_ID"));

/// Accept only names we publish, including previous installations.
pub fn compatibility_name(name: &str) -> bool {
    name.strip_prefix("brokkr-cargo-").is_some_and(|id| {
        id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

/// One build, as brokkr asks for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub manifest_path: PathBuf,
    /// Everything the build writes goes below this directory, intermediate
    /// files too: a `build.build-dir` in cargo config is ignored. Braces in
    /// the path are ordinary characters.
    pub target_dir: PathBuf,
    pub domain: Domain,
    pub operation: Operation,
    /// Which cargo targets of the domain's packages are its roots.
    pub targets: Targets,
    /// The roots to compile, out of the domain's. Empty means all of them.
    /// This never changes what a unit is, only which ones are built.
    pub select: Vec<Select>,
    pub action: Action,
    pub messages: Messages,
    /// Cargo's `--jobs`. `None` leaves it to cargo config.
    pub jobs: Option<i32>,
    pub keep_going: bool,
    pub locked: bool,
    pub offline: bool,
    /// Cargo's `--config` values.
    pub config: Vec<String>,
    /// Cargo's `-Z` values.
    pub unstable: Vec<String>,
    /// Where the front end writes the [`Plan`].
    pub plan: PathBuf,
    /// Where the front end writes the [`Outcome`].
    pub outcome: PathBuf,
}

/// Cargo requires both settings, on the front end and any follow-up
/// invocation of the toolchain's cargo.
pub const CHECKSUM_FRESHNESS: &str = "checksum-freshness";
pub const CONTENT_FINGERPRINT: &str = r#"build.fingerprint="content""#;

impl Request {
    pub fn use_checksums(&mut self) {
        self.unstable.push(CHECKSUM_FRESHNESS.into());
        if self.operation.is_doc_check() {
            self.unstable.push("rustdoc-depinfo".into());
        }
        self.config.push(CONTENT_FINGERPRINT.into());
    }
}

/// What cargo resolves. Two requests with the same domain, operation, targets
/// and environment have the same units, whatever they select.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Domain {
    pub members: Members,
    /// The requested features, in cargo's own spelling (`feat`, `pkg/feat`).
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    /// Cargo's `--target` values. Empty means the host.
    pub platforms: Vec<String>,
    /// `None` is the profile cargo gives the operation by default.
    pub profile: Option<String>,
}

/// The packages whose features are resolved together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Members {
    /// Every workspace member.
    Workspace,
    /// Exactly these, with help from no other member. One name resolves that
    /// package alone.
    Only(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Operation {
    Build,
    /// Builds test programs. The front end doesn't run them. With the default
    /// targets, as in `cargo test`, each library's doctests are roots too.
    Test,
    Check,
    Clippy {
        /// What follows `--` in `cargo clippy --`.
        args: Vec<String>,
    },
    /// Documents the domain's packages, without their dependencies.
    Doc {
        private_items: bool,
        /// Keep lint-only diagnostics per variant. The caller does not consume a site.
        diagnostics: bool,
    },
    /// Builds what the doctests need. The front end doesn't run them.
    Doctest,
}

impl Operation {
    pub fn is_doc_check(&self) -> bool {
        matches!(
            self,
            Self::Doc {
                diagnostics: true,
                ..
            }
        )
    }
}

/// Cargo's target selection flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Targets {
    /// What the operation takes without a flag.
    Default,
    /// `--all-targets`.
    All,
    Only {
        lib: bool,
        bins: Names,
        examples: Names,
        tests: Names,
        benches: Names,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Names {
    All,
    /// Only these. An empty list takes none.
    Only(Vec<String>),
}

/// Some of a domain's roots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Select {
    pub package: String,
    /// `None` takes every root of the package.
    pub target: Option<SelectTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectTarget {
    pub kind: TargetKind,
    /// `None` takes every root of that kind.
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    /// Write the plan and stop. No compiler runs, though cargo may create the
    /// target directory and its lock files.
    Plan,
    Compile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Messages {
    Human,
    /// Cargo's `--message-format=json`, on stdout. Doctest commands in the
    /// outcome then report compile errors as JSON too.
    Json,
}

/// Every unit a build may touch, written before its first compiler starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// The cargo the front end links.
    pub cargo: String,
    /// `rustc -vV` of the compiler it uses.
    pub rustc: String,
    /// How many roots and units the whole domain has.
    pub domain_roots: usize,
    pub domain_units: usize,
    /// The domain's profile uses link-time optimization, so all of it is built
    /// whatever was selected. What cargo asks of a dependency then depends on
    /// the roots, and a selection would build other variants.
    pub widened: bool,
    /// Entries of [`Request::select`] that name a package of the domain but
    /// match no root, such as doctests of a package without a library.
    pub unmatched: Vec<Select>,
    /// The selected roots, by [`Unit::index`].
    pub roots: Vec<u64>,
    /// The roots and all they depend on, by rising index.
    pub units: Vec<Unit>,
}

/// One cargo unit: a compiler call, a build script run or a doctest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    /// The unit's number in its domain. A selection doesn't change it.
    pub index: u64,
    /// The package's ID as `cargo metadata` spells it.
    pub package_id: String,
    pub package: String,
    pub target: String,
    pub kind: TargetKind,
    pub mode: Mode,
    /// The target triple, also when it's the host's.
    pub platform: String,
    /// A crate of the standard library, under `-Zbuild-std`.
    pub std: bool,
    pub profile: String,
    pub features: Vec<String>,
    /// Cargo's hash, the last component of `dir`.
    pub hash: String,
    /// The directory that holds the unit's files and its fingerprint.
    pub dir: PathBuf,
    /// Cargo named `dir` by package only, so other variants of the package may
    /// use it too.
    pub shared_dir: bool,
    /// Private sibling of Cargo's shared directory for a lint-only check.
    pub doc_variant: Option<PathBuf>,
    /// Where rustc keeps the unit's incremental state, below `dir`.
    pub incremental: Option<PathBuf>,
    pub outputs: Vec<Output>,
    pub deps: Vec<Dep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    /// Below the unit's `dir`, except for documentation.
    pub path: PathBuf,
    /// Where cargo also puts it, under a name without a hash.
    pub uplifted: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dep {
    pub unit: u64,
    /// The crate name the dependent uses.
    pub name: String,
    /// The manifest tables of the dependent that declare it. One edge can
    /// have several: a test uses normal and dev-dependencies alike. Empty for
    /// an edge cargo makes itself, such as from a program to its package's
    /// library or from a crate to its build script's run.
    pub kinds: Vec<DepKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DepKind {
    Normal,
    Dev,
    Build,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKind {
    Lib,
    Bin,
    Example,
    Test,
    Bench,
    BuildScript,
}

/// What is done with a unit's target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Build,
    /// Built with the test harness.
    Test,
    Check,
    /// Checked with the test harness.
    CheckTest,
    Doc,
    Doctest,
    /// Read for examples to show in documentation.
    DocScrape,
    RunBuildScript,
}

/// How a build ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    /// Optional observations for callers requesting [`timing::OUTCOME`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timings: Option<timing::Timings>,
    /// `None` when everything asked for was done.
    pub error: Option<String>,
    /// The units rustc or clippy ran for, in the order they ended. The plan's
    /// other units were fresh, were never reached, or are something else, such
    /// as a build script's run or a rustdoc call.
    pub compiled: Vec<Compiled>,
    /// How to start each selected root that is a program, tests included, with
    /// the runner and environment cargo would give it. Cargo's unit mode says
    /// which ones are tests.
    pub programs: Vec<Launch>,
    /// How to run each selected library's doctests. Arguments for the tests
    /// follow as `--test-args ARG` pairs.
    pub doctests: Vec<Launch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compiled {
    pub unit: u64,
    pub succeeded: bool,
}

/// One process to start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub unit: u64,
    /// The program built, or the crate root whose doctests run. Not always
    /// what `argv` starts: a configured runner comes first there.
    pub subject: PathBuf,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// What to set, or remove, on top of the front end's own environment.
    pub env: BTreeMap<String, Option<String>>,
}

impl Unit {
    pub fn directories(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.dir.as_path()).chain(self.doc_variant.as_deref())
    }
}

impl Plan {
    /// Every directory the build may write a unit to.
    pub fn directories(&self) -> BTreeSet<&Path> {
        self.units.iter().flat_map(Unit::directories).collect()
    }

    /// The directories one root needs: its own and those of all it depends on.
    /// `None` if the plan has no such unit.
    pub fn closure(&self, root: u64) -> Option<BTreeSet<&Path>> {
        let units: BTreeMap<u64, &Unit> = self.units.iter().map(|u| (u.index, u)).collect();
        let mut seen = BTreeSet::from([root]);
        let mut todo = vec![root];
        let mut directories = BTreeSet::new();
        while let Some(index) = todo.pop() {
            let unit = units.get(&index)?;
            directories.extend(unit.directories());
            todo.extend(
                unit.deps
                    .iter()
                    .map(|dep| dep.unit)
                    .filter(|dep| seen.insert(*dep)),
            );
        }
        Some(directories)
    }
}

/// One of the files this crate defines.
pub trait Document: Serialize + DeserializeOwned {
    const NAME: &'static str;
}

impl Document for Request {
    const NAME: &'static str = "build request";
}

impl Document for Plan {
    const NAME: &'static str = "build plan";
}

impl Document for Outcome {
    const NAME: &'static str = "build outcome";
}

/// The version comes first and is read alone, so a file of another format is
/// refused for that and not for the field that happened to change.
#[derive(Deserialize)]
struct Version {
    format: u32,
}

#[derive(Serialize)]
struct Envelope<'a, T> {
    format: u32,
    document: &'a T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnedEnvelope<T> {
    #[serde(rename = "format")]
    _format: u32,
    document: T,
}

/// Write `document` to `path`, replacing what is there. The file is complete
/// and on disk when this returns, and a reader never sees half of it.
pub fn write<T: Document>(path: &Path, document: &T) -> Result<(), Error> {
    let fail = |cause| Error {
        action: "write",
        document: T::NAME,
        path: path.to_owned(),
        cause,
    };
    let text = serde_json::to_vec(&Envelope {
        format: FORMAT,
        document,
    })
    .map_err(|error| fail(Cause::Json(error)))?;
    replace(path, &text).map_err(|error| fail(Cause::Io(error)))
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidFilename))?;
    let mut partial = name.to_owned();
    partial.push(format!(".partial-{}", std::process::id()));
    let partial = path.with_file_name(partial);
    let written = File::create(&partial)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&partial, path));
    if written.is_err() {
        std::fs::remove_file(&partial).ok();
        return written;
    }
    // The rename itself is durable only once the directory is.
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    File::open(directory)?.sync_all()
}

/// Read a document that [`write()`] wrote.
pub fn read<T: Document>(path: &Path) -> Result<T, Error> {
    let fail = |cause| Error {
        action: "read",
        document: T::NAME,
        path: path.to_owned(),
        cause,
    };
    let bytes = std::fs::read(path).map_err(|error| fail(Cause::Io(error)))?;
    let version: Version =
        serde_json::from_slice(&bytes).map_err(|error| fail(Cause::Json(error)))?;
    if version.format != FORMAT {
        return Err(fail(Cause::Format(version.format)));
    }
    let envelope: OwnedEnvelope<T> =
        serde_json::from_slice(&bytes).map_err(|error| fail(Cause::Json(error)))?;
    Ok(envelope.document)
}

/// Why a document couldn't be read or written.
#[derive(Debug)]
pub struct Error {
    action: &'static str,
    document: &'static str,
    path: PathBuf,
    cause: Cause,
}

#[derive(Debug)]
enum Cause {
    Io(io::Error),
    Json(serde_json::Error),
    Format(u32),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot {} the {} {}: ",
            self.action,
            self.document,
            brokkr_paths::path(&self.path)
        )?;
        match &self.cause {
            Cause::Io(error) => fmt::Display::fmt(error, f),
            Cause::Json(error) => fmt::Display::fmt(error, f),
            Cause::Format(found) => write!(
                f,
                "it has format {found} and this program reads {FORMAT}; brokkr and {FRONT_END} \
                 need compatible build formats"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.cause {
            Cause::Io(error) => Some(error),
            Cause::Json(error) => Some(error),
            Cause::Format(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    brokkr_test_scratch::declare!(SCRATCH, root = "../..");

    fn unit(index: u64, deps: &[u64]) -> Unit {
        Unit {
            index,
            package_id: format!("path+file:///w/p{index}#0.1.0"),
            package: format!("p{index}"),
            target: format!("p{index}"),
            kind: TargetKind::Lib,
            mode: Mode::Build,
            platform: "x86_64-unknown-linux-gnu".to_owned(),
            std: false,
            profile: "dev".to_owned(),
            features: Vec::new(),
            hash: format!("{index:016x}"),
            dir: PathBuf::from(format!("/t/debug/build/p{index}/{index:016x}")),
            shared_dir: false,
            doc_variant: None,
            incremental: None,
            outputs: Vec::new(),
            deps: deps
                .iter()
                .map(|&unit| Dep {
                    unit,
                    name: format!("p{unit}"),
                    kinds: vec![DepKind::Normal],
                })
                .collect(),
        }
    }

    fn plan(units: Vec<Unit>) -> Plan {
        Plan {
            cargo: "1.0.0".to_owned(),
            rustc: "rustc 1.0.0".to_owned(),
            domain_roots: 1,
            domain_units: units.len(),
            widened: false,
            unmatched: Vec::new(),
            roots: vec![0],
            units,
        }
    }

    fn outcome() -> Outcome {
        Outcome {
            timings: None,
            error: None,
            compiled: vec![Compiled {
                unit: 3,
                succeeded: true,
            }],
            programs: Vec::new(),
            doctests: Vec::new(),
        }
    }

    #[test]
    fn a_closure_has_what_the_root_needs_and_nothing_else() {
        // 0 and 4 are roots; both use 2, and 1 and 2 share 3.
        let plan = plan(vec![
            unit(0, &[1, 2]),
            unit(1, &[3]),
            unit(2, &[3]),
            unit(3, &[]),
            unit(4, &[2]),
        ]);
        let of = |root| -> Vec<String> {
            plan.closure(root)
                .unwrap()
                .iter()
                .map(|dir| dir.to_str().unwrap()[15..17].to_owned())
                .collect()
        };
        assert_eq!(of(0), ["p0", "p1", "p2", "p3"]);
        assert_eq!(of(4), ["p2", "p3", "p4"]);
        assert_eq!(plan.directories().len(), 5);
        assert!(plan.closure(9).is_none());
    }

    #[test]
    fn a_written_document_reads_back_and_leaves_no_partial_file() {
        let dir = SCRATCH.dir("build-plan", "round_trip");
        let path = dir.join("outcome.json");
        std::fs::write(&path, "an earlier file").unwrap();
        write(&path, &outcome()).unwrap();
        assert_eq!(read::<Outcome>(&path).unwrap(), outcome());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn another_format_is_refused_by_number() {
        let path = SCRATCH.dir("build-plan", "format").join("plan.json");
        let newer = FORMAT + 1;
        std::fs::write(&path, format!("{{\"format\":{newer},\"new\":[]}}")).unwrap();
        let error = read::<Plan>(&path).unwrap_err().to_string();
        assert!(error.contains(&format!("it has format {newer}")), "{error}");
        assert!(error.contains("build plan"), "{error}");
    }

    #[test]
    fn an_unknown_field_is_refused() {
        let path = SCRATCH.dir("build-plan", "unknown").join("outcome.json");
        let mut text = serde_json::to_value(Envelope {
            format: FORMAT,
            document: &outcome(),
        })
        .unwrap();
        text["document"]["surprise"] = true.into();
        std::fs::write(&path, text.to_string()).unwrap();
        let error = read::<Outcome>(&path).unwrap_err().to_string();
        assert!(error.contains("surprise"), "{error}");
    }
}
