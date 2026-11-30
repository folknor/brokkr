//! Shared Cargo metadata model and its indexed dependency graph.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, Metadata};
use std::hash::Hash;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Deserializer, Serialize};

use crate::error::DevError;
use crate::output;
use crate::rustflags::{self, Platform};

/// The Cargo metadata query whose result a caller needs.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct Query {
    pub(crate) no_deps: bool,
    pub(crate) platform: Option<String>,
    pub(crate) locked: bool,
    pub(crate) all_features: bool,
}

impl Query {
    pub(crate) fn workspace() -> Self {
        Self {
            no_deps: true,
            ..Self::default()
        }
    }

    pub(crate) fn resolving() -> Self {
        Self::default()
    }

    /// The cargo argv (without the `cargo` program) this query runs. The one
    /// construction both the loader and `--commands` displays read, so a
    /// displayed line cannot drift from the subprocess.
    pub(crate) fn cargo_args(&self) -> Vec<String> {
        let mut args = vec![
            "metadata".to_owned(),
            "--format-version".to_owned(),
            "1".to_owned(),
        ];
        if self.no_deps {
            args.push("--no-deps".to_owned());
        }
        if let Some(platform) = &self.platform {
            args.push("--filter-platform".to_owned());
            args.push(platform.clone());
        }
        if self.locked {
            args.push("--locked".to_owned());
        }
        if self.all_features {
            args.push("--all-features".to_owned());
        }
        args
    }

    /// `cargo <args>` as a display line.
    pub(crate) fn display(&self) -> String {
        format!("cargo {}", self.cargo_args().join(" "))
    }
}

/// Inputs shared by metadata and compiler probes. Keep the supplied cwd as
/// well as its current referent, since the launch still uses the supplied path.
#[derive(Eq, Hash, PartialEq)]
pub(super) struct ProbeContext {
    root: PathBuf,
    physical_root: Option<PathBuf>,
    directory: Option<(u64, u64)>,
    env: BTreeMap<OsString, OsString>,
    toolchain_file: Option<(PathBuf, FileStamp)>,
    programs: Vec<Vec<(PathBuf, FileStamp)>>,
}

impl ProbeContext {
    pub(super) fn new<'a>(
        root: &Path,
        env: &[(&str, &str)],
        programs: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut effective: BTreeMap<_, _> = std::env::vars_os().collect();
        effective.extend(
            env.iter()
                .map(|&(name, value)| (OsString::from(name), OsString::from(value))),
        );
        let physical_root = root.canonicalize().ok();
        let cwd = physical_root.as_deref().unwrap_or(root);
        let directory = fs::metadata(cwd).ok().map(|info| (info.dev(), info.ino()));
        let toolchain_file = cwd.ancestors().find_map(|dir| {
            ["rust-toolchain", "rust-toolchain.toml"]
                .into_iter()
                .find_map(|name| {
                    let path = dir.join(name);
                    FileStamp::at(&path).map(|stamp| (path, stamp))
                })
        });
        let path = effective.get(OsStr::new("PATH")).map(OsString::as_os_str);
        let programs = programs
            .into_iter()
            .map(|program| executable_stamps(cwd, program, path))
            .collect();
        Self {
            root: root.to_owned(),
            physical_root,
            directory,
            env: effective,
            toolchain_file,
            programs,
        }
    }

    fn metadata_inputs(&self, locked: bool) -> Vec<(PathBuf, FileStamp)> {
        let cwd = self.physical_root.as_deref().unwrap_or(&self.root);
        let manifests = cwd.ancestors().map(|dir| dir.join("Cargo.toml"));
        // An unlocked probe can create Cargo.lock itself. Cache it as the
        // invocation's snapshot without making its own write force another query.
        let locks = cwd
            .ancestors()
            .filter(|_| locked)
            .map(|dir| dir.join("Cargo.lock"));
        manifests
            .chain(locks)
            .filter_map(|path| FileStamp::at(&path).map(|stamp| (path, stamp)))
            .collect()
    }

    fn config_inputs(&self) -> Result<Vec<(PathBuf, String)>, DevError> {
        let cwd = self.physical_root.as_deref().unwrap_or(&self.root);
        let home = crate::user_dirs::cargo_home(cwd, |key| self.env.get(OsStr::new(key)).cloned())?;
        rustflags::read_config_texts_from(cwd, &home)
    }
}

/// A stat-only cache discriminator. The child still owns executable lookup.
#[derive(Eq, Hash, PartialEq)]
struct FileStamp {
    device: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
}

impl FileStamp {
    fn at(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().map(|info| Self::from_stat(&info))
    }

    fn from_stat(info: &Metadata) -> Self {
        Self {
            device: info.dev(),
            inode: info.ino(),
            size: info.size(),
            changed: (info.ctime(), info.ctime_nsec()),
        }
    }
}

fn executable_stamps(cwd: &Path, program: &str, path: Option<&OsStr>) -> Vec<(PathBuf, FileStamp)> {
    if program.contains('/') {
        let path = cwd.join(program);
        return FileStamp::at(&path)
            .map(|stamp| (path, stamp))
            .into_iter()
            .collect();
    }
    // Stamp every regular candidate. Exec can skip an earlier one because
    // of permissions, mount policy or a missing interpreter. A stat snapshot
    // cannot tell which file exec used or detect changes outside these files.
    let path = path.unwrap_or_else(|| OsStr::new("/bin:/usr/bin"));
    std::env::split_paths(path)
        .filter_map(|dir| {
            let candidate = cwd.join(dir).join(program);
            let info = fs::metadata(&candidate).ok()?;
            info.is_file()
                .then(|| (candidate, FileStamp::from_stat(&info)))
        })
        .collect()
}

type ProbeSlot<V> = Arc<Mutex<Option<Arc<V>>>>;

/// Share a successful probe within one command. Only the key's slot is held
/// while the child runs. Each failed caller retains its own error and the
/// next caller may retry the slot.
pub(super) struct ProbeCache<K, V>(Mutex<HashMap<K, ProbeSlot<V>>>);

impl<K: Eq + Hash, V> ProbeCache<K, V> {
    pub(super) fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    pub(super) fn get_or_probe(
        &self,
        key: K,
        probe: impl FnOnce() -> Result<V, DevError>,
    ) -> Result<Arc<V>, DevError> {
        let slot = {
            let mut slots = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(slots.entry(key).or_default())
        };
        let mut value = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = &*value {
            return Ok(Arc::clone(existing));
        }
        let result = Arc::new(probe()?);
        *value = Some(Arc::clone(&result));
        Ok(result)
    }
}

#[derive(Eq, Hash, PartialEq)]
struct MetadataKey {
    context: ProbeContext,
    query: Query,
    inputs: Vec<(PathBuf, FileStamp)>,
    configs: Vec<(PathBuf, String)>,
}

impl MetadataKey {
    fn new(context: ProbeContext, query: Query) -> Result<Self, DevError> {
        let configs = context.config_inputs()?;
        let inputs = context.metadata_inputs(query.locked);
        Ok(Self {
            context,
            query,
            inputs,
            configs,
        })
    }
}

static CACHE: OnceLock<ProbeCache<MetadataKey, CargoMetadata>> = OnceLock::new();

/// Reuse the successful snapshot for callers observing a stable tree and
/// toolchain. The key uses directory and file identities and the text of
/// the selected Cargo config files and their includes. Use [`load_fresh`]
/// after changing member or path manifests, auto-discovered targets or
/// rustup's selected toolchain.
pub(crate) fn load(
    root: &Path,
    query: Query,
    env: &[(&str, &str)],
    phase: Option<crate::cargo_env::Phase>,
) -> Result<Arc<CargoMetadata>, DevError> {
    let probe_query = query.clone();
    with_workspace_target(root, &probe_query, env, |env| {
        let context = ProbeContext::new(root, env, ["cargo"]);
        let Ok(key) = MetadataKey::new(context, query) else {
            // When discovery cannot model the inputs, let Cargo decide
            // whether the query succeeds and keep that result uncached.
            return load_uncached(root, &probe_query, env, phase).map(Arc::new);
        };
        // Metadata skips [cargo_env] evaluation. Phase is attribution for
        // the actual launch, and its failure is returned to that caller.
        CACHE
            .get_or_init(ProbeCache::new)
            .get_or_probe(key, || load_uncached(root, &probe_query, env, phase))
    })
}

/// Run the query now, neither reading nor filling the cache, for a caller
/// that asks the same question repeatedly within one invocation and needs
/// each answer to reflect the tree at that moment.
pub(crate) fn load_fresh(
    root: &Path,
    query: &Query,
    env: &[(&str, &str)],
    phase: Option<crate::cargo_env::Phase>,
) -> Result<CargoMetadata, DevError> {
    with_workspace_target(root, query, env, |env| {
        load_uncached(root, query, env, phase)
    })
}

fn with_workspace_target<T>(
    root: &Path,
    query: &Query,
    env: &[(&str, &str)],
    run: impl FnOnce(&[(&str, &str)]) -> Result<T, DevError>,
) -> Result<T, DevError> {
    // Workspace discovery should report the build's worktree directories,
    // the same pair the builds pin. A caller can already have pinned a more
    // specific target dir; any key the caller supplied keeps its value.
    if !query.no_deps || env.iter().any(|&(key, _)| key == "CARGO_TARGET_DIR") {
        return run(env);
    }
    let pins = crate::build_purpose::environment::metadata_worktree_env(root)?;
    if pins.is_empty() {
        return run(env);
    }
    let mut merged = env.to_vec();
    for (key, value) in &pins {
        if !env.iter().any(|&(supplied, _)| supplied == key.as_str()) {
            merged.push((key.as_str(), value.as_str()));
        }
    }
    run(&merged)
}

pub(crate) fn clone_error(error: &DevError) -> DevError {
    match error {
        DevError::Io(error) => DevError::Io(std::io::Error::new(error.kind(), error.to_string())),
        DevError::IoContext {
            action,
            path,
            source,
        } => DevError::IoContext {
            action: action.clone(),
            path: path.clone(),
            source: Arc::clone(source),
        },
        DevError::Config(message) => DevError::Config(message.clone()),
        DevError::Usage(message) => DevError::Usage(message.clone()),
        DevError::WrongProject {
            command,
            expected,
            current,
        } => DevError::WrongProject {
            command: command.clone(),
            expected: expected.clone(),
            current: current.clone(),
        },
        DevError::Internal(message) => DevError::Internal(message.clone()),
        DevError::Build(message) => DevError::Build(message.clone()),
        DevError::ContractViolation(message) => DevError::ContractViolation(message.clone()),
        DevError::Preflight(failures) => DevError::Preflight(failures.clone()),
        DevError::Subprocess {
            program,
            ending,
            stderr,
        } => DevError::Subprocess {
            program: program.clone(),
            ending: *ending,
            stderr: stderr.clone(),
        },
        DevError::ChildFailure { program, failure } => DevError::ChildFailure {
            program: program.clone(),
            failure: *failure,
        },
        DevError::Spawn { program, error } => DevError::Spawn {
            program: program.clone(),
            error: std::io::Error::new(error.kind(), error.to_string()),
        },
        DevError::Wait { program, failure } => DevError::Wait {
            program: program.clone(),
            failure: failure.clone(),
        },
        DevError::Reported(label) => DevError::Reported(label.clone()),
        DevError::Refused(label) => DevError::Refused(label.clone()),
        DevError::Lock(crate::error::LockError::Other(message)) => {
            DevError::Lock(crate::error::LockError::Other(message.clone()))
        }
        DevError::Lock(crate::error::LockError::Acquisition(refusal)) => DevError::Lock(
            crate::error::LockError::Acquisition(clone_lock_refusal(refusal)),
        ),
        DevError::Database(message) => DevError::Database(message.clone()),
        DevError::Sqlite(source) => DevError::Sqlite(Arc::clone(source)),
        DevError::Verify(message) => DevError::Verify(message.clone()),
        DevError::ExitCode(code) => DevError::ExitCode(*code),
        DevError::CargoEnv(label) => DevError::CargoEnv(label.clone()),
        DevError::Interrupted => DevError::Interrupted,
    }
}

fn clone_lock_refusal(refusal: &crate::error::AcquireRefusal) -> crate::error::AcquireRefusal {
    use crate::error::AcquireRefusal;

    let clone_io = |error: &std::io::Error| std::io::Error::new(error.kind(), error.to_string());
    match refusal {
        AcquireRefusal::NestedDescendant { command } => AcquireRefusal::NestedDescendant {
            command: command.clone(),
        },
        AcquireRefusal::Busy { holder } => AcquireRefusal::Busy {
            holder: holder.clone(),
        },
        AcquireRefusal::QueueBusy => AcquireRefusal::QueueBusy,
        AcquireRefusal::QueueAdmit { source } => AcquireRefusal::QueueAdmit {
            source: clone_io(source),
        },
        AcquireRefusal::InsideCompilation { marker } => {
            AcquireRefusal::InsideCompilation { marker }
        }
        AcquireRefusal::DiskGate(failures) => AcquireRefusal::DiskGate(failures.clone()),
        AcquireRefusal::DrainTimeout { waited } => AcquireRefusal::DrainTimeout { waited: *waited },
        AcquireRefusal::LockFileOpen { path, source } => AcquireRefusal::LockFileOpen {
            path: path.clone(),
            source: clone_io(source),
        },
        AcquireRefusal::LockFlock { source } => AcquireRefusal::LockFlock {
            source: clone_io(source),
        },
        AcquireRefusal::CompileLeaseOpen { path, source } => AcquireRefusal::CompileLeaseOpen {
            path: path.clone(),
            source: clone_io(source),
        },
        AcquireRefusal::CompileLeaseFlock { path, source } => AcquireRefusal::CompileLeaseFlock {
            path: path.clone(),
            source: clone_io(source),
        },
        AcquireRefusal::MetadataPublish { stage, source } => AcquireRefusal::MetadataPublish {
            stage: *stage,
            source: clone_io(source),
        },
        AcquireRefusal::Entropy { purpose } => AcquireRefusal::Entropy { purpose: *purpose },
        AcquireRefusal::SocketBind { path, source } => AcquireRefusal::SocketBind {
            path: path.clone(),
            source: clone_io(source),
        },
        AcquireRefusal::SocketDirectory { reason } => AcquireRefusal::SocketDirectory {
            reason: reason.clone(),
        },
        AcquireRefusal::ServiceThread { source } => AcquireRefusal::ServiceThread {
            source: clone_io(source),
        },
        AcquireRefusal::QueueJoin { source } => AcquireRefusal::QueueJoin {
            source: clone_io(source),
        },
        AcquireRefusal::QueueClaim { source } => AcquireRefusal::QueueClaim {
            source: clone_io(source),
        },
    }
}

fn load_uncached(
    root: &Path,
    query: &Query,
    env: &[(&str, &str)],
    phase: Option<crate::cargo_env::Phase>,
) -> Result<CargoMetadata, DevError> {
    if !root.ancestors().any(|dir| dir.join("Cargo.toml").exists()) {
        let mut message = format!(
            "no Cargo.toml in {} or any parent - brokkr runs cargo in the working \
             directory, and this one is not a Rust tree",
            crate::output::path(root)
        );
        if root.join("brokkr.toml").exists() {
            message.push_str(
                ". This directory holds the brokkr.toml governing a checkout beside it; \
                 run the command from inside that checkout, not from here",
            );
        }
        return Err(DevError::Usage(message));
    }

    let args = query.cargo_args();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let invocation = format!("cargo {} in {}", args.join(" "), output::path(root));
    let captured = output::run_cargo(&args, root, env, phase)
        .and_then(|captured| {
            captured.check_success("cargo")?;
            Ok(captured)
        })
        .map_err(|error| metadata_command_error(error, &invocation, query.locked))?;
    decode(&captured.stdout, query, &invocation)
}

fn metadata_command_error(error: DevError, invocation: &str, locked: bool) -> DevError {
    match error {
        DevError::Subprocess {
            ending, mut stderr, ..
        } => {
            if locked {
                if !stderr.is_empty() {
                    stderr.push('\n');
                }
                stderr.push_str(
                    "This `--locked` query leaves Cargo.lock unchanged. If Cargo reports a missing \
                     or out-of-date lockfile, update it in the queried workspace before retrying.",
                );
            }
            DevError::Subprocess {
                program: invocation.to_owned(),
                ending,
                stderr,
            }
        }
        DevError::Spawn { error, .. } => DevError::Spawn {
            program: invocation.to_owned(),
            error,
        },
        DevError::Wait { failure, .. } => DevError::Wait {
            program: invocation.to_owned(),
            failure,
        },
        DevError::ChildFailure { failure, .. } => DevError::ChildFailure {
            program: invocation.to_owned(),
            failure,
        },
        other => other,
    }
}

fn decode(stdout: &[u8], query: &Query, invocation: &str) -> Result<CargoMetadata, DevError> {
    let json = std::str::from_utf8(stdout).map_err(|error| {
        DevError::ContractViolation(format!("{invocation} returned non-UTF-8 JSON: {error}"))
    })?;
    let raw: RawCargoMetadata = serde_json::from_str(json).map_err(|error| {
        DevError::ContractViolation(format!("{invocation} returned invalid JSON: {error}"))
    })?;
    raw.validate(query).map_err(|error| {
        DevError::ContractViolation(format!("{invocation} returned invalid metadata: {error}"))
    })?;
    let mut metadata = CargoMetadata::from_raw(raw);
    metadata.raw_json = Some(Arc::from(json));
    Ok(metadata)
}

/// Cargo's opaque package identity. Names and versions are not unique in a
/// resolved graph, so phase code keys graph operations by this type.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub(crate) struct PackageId(String);

impl From<&str> for PackageId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for PackageId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Display for PackageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Cargo dependency kind shared by metadata edges, declared dependencies,
/// manifest tables, and dependency-rule diagnostics.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum DependencyKind {
    Normal,
    Dev,
    Build,
    // Cargo may report a kind outside this policy enum. Config accepts
    // only the kinds from parse_config, and the snapshot keeps the wire JSON.
    Unknown,
}

impl DependencyKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Dev => "dev",
            Self::Build => "build",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn from_metadata(value: Option<&str>) -> Self {
        value.map_or(Self::Normal, |kind| {
            Self::parse_config(kind).unwrap_or(Self::Unknown)
        })
    }

    pub(crate) fn parse_config(value: &str) -> Option<Self> {
        [Self::Normal, Self::Dev, Self::Build]
            .into_iter()
            .find(|kind| kind.as_str() == value)
    }

    pub(crate) fn is_normal(self) -> bool {
        self == Self::Normal
    }
}

fn deserialize_cargo_kind<'de, D>(deserializer: D) -> Result<DependencyKind, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(DependencyKind::from_metadata(value.as_deref()))
}

fn unknown_kind() -> DependencyKind {
    DependencyKind::Unknown
}

/// Track whether Cargo sent a nullable field. Serde otherwise maps both an
/// omitted field and an explicit JSON null to None.
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct RawCargoMetadata {
    packages: Vec<CargoPackage>,
    workspace_members: Vec<PackageId>,
    #[serde(default)]
    workspace_default_members: Option<Vec<PackageId>>,
    /// Cargo writes null under `--no-deps`.
    #[serde(default, deserialize_with = "present")]
    resolve: Option<Option<CargoResolve>>,
    #[serde(default)]
    workspace_root: String,
    #[serde(default)]
    target_directory: String,
    #[serde(default)]
    build_directory: Option<String>,
}

impl RawCargoMetadata {
    fn validate(&self, query: &Query) -> Result<(), String> {
        validate_path("workspace_root", Path::new(&self.workspace_root))?;
        validate_path("target_directory", Path::new(&self.target_directory))?;
        if let Some(path) = &self.build_directory {
            validate_path("build_directory", Path::new(path))?;
        }

        let mut packages = HashSet::new();
        for package in &self.packages {
            if package.id.0.is_empty() || !packages.insert(&package.id) {
                return Err(format!("empty or duplicate package ID {:?}", package.id.0));
            }
            if package.source.as_deref() == Some("") {
                return Err(format!(
                    "package {} has missing or empty source",
                    package.id
                ));
            }
            if package.version.is_empty() {
                return Err(format!(
                    "package {} has missing or empty version",
                    package.id
                ));
            }
            validate_path("manifest_path", Path::new(&package.manifest_path))
                .map_err(|error| format!("package {}: {error}", package.id))?;
            for target in &package.targets {
                validate_path("src_path", Path::new(&target.src_path)).map_err(|error| {
                    format!(
                        "target {:?} of package {}: {error}",
                        target.name, package.id
                    )
                })?;
            }
            for dep in &package.dependencies {
                if dep.req.is_empty() {
                    return Err(format!(
                        "dependency {:?} of package {} has missing or empty req",
                        dep.name, package.id
                    ));
                }
                if let Some(path) = &dep.path {
                    validate_path("dependency path", path).map_err(|error| {
                        format!(
                            "dependency {:?} of package {}: {error}",
                            dep.name, package.id
                        )
                    })?;
                }
            }
        }
        let members: HashSet<_> = self.workspace_members.iter().collect();
        for id in &self.workspace_members {
            if !packages.contains(id) {
                return Err(format!("workspace member {id} has no package"));
            }
        }
        if let Some(defaults) = &self.workspace_default_members {
            for id in defaults {
                if !members.contains(id) {
                    return Err(format!("default member {id} is outside the workspace"));
                }
            }
        }

        match (&self.resolve, query.no_deps) {
            (None, _) => Err("missing resolve field".into()),
            (Some(None), true) => Ok(()),
            (Some(Some(_)), true) => Err("--no-deps query returned a resolve graph".into()),
            (Some(None), false) => Err("resolving query returned no resolve graph".into()),
            (Some(Some(resolve)), false) => resolve.validate(&packages, &self.workspace_members),
        }
    }
}

fn validate_path(field: &str, path: &Path) -> Result<(), String> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(format!("{field} must be an absolute path, got {path:?}"))
    }
}

/// Typed workspace, target, package, and resolve facts with an index built
/// once as JSON is deserialized.
///
/// Metadata format v1 reports paths as JSON strings. The projection retains
/// Cargo's text. Lossless OS paths need a representation in the wire format.
#[derive(Clone)]
pub(crate) struct CargoMetadata {
    pub(crate) packages: Vec<CargoPackage>,
    pub(crate) workspace_root: String,
    pub(crate) target_directory: String,
    /// Where cargo keeps intermediate artifacts, when it reports one apart
    /// from `target_directory` (`build.build-dir`).
    pub(crate) build_directory: Option<String>,
    pub(crate) workspace_members: Vec<PackageId>,
    pub(crate) workspace_default_members: Option<Vec<PackageId>>,
    /// Original JSON for engines such as guppy that consume Cargo's complete
    /// wire format. Core brokkr consumers use the typed fields above.
    raw_json: Option<Arc<str>>,
    resolve: Option<CargoResolve>,
    /// Parsed once for the resolving snapshot and shared by its projections.
    sources: Arc<HashMap<PackageId, PackageSource>>,
    graph: Graph,
}

impl<'de> Deserialize<'de> for CargoMetadata {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // The bounded `env` diagnostic also reads this projection and checks
        // its target directory separately. Live queries use `decode` to
        // validate paths and the requested graph mode before indexing.
        let mut raw = RawCargoMetadata::deserialize(deserializer)?;
        // This projection also accepts synthetic graphs with no source field.
        // Live metadata uses decode and checks for the missing field sentinel.
        for package in &mut raw.packages {
            if package.source.as_deref() == Some("") {
                package.source = None;
            }
        }
        Ok(Self::from_raw(raw))
    }
}

impl CargoMetadata {
    fn from_raw(raw: RawCargoMetadata) -> Self {
        let resolve = raw.resolve.flatten();
        let graph = Graph::build(&raw.packages, &raw.workspace_members, resolve.as_ref());
        let sources = raw
            .packages
            .iter()
            .map(|package| {
                let source = PackageSource::parse(
                    package.source.as_deref(),
                    graph.members.contains(&package.id),
                );
                (package.id.clone(), source)
            })
            .collect();
        Self {
            packages: raw.packages,
            workspace_root: raw.workspace_root,
            target_directory: raw.target_directory,
            build_directory: raw.build_directory,
            workspace_members: raw.workspace_members,
            workspace_default_members: raw.workspace_default_members,
            raw_json: None,
            resolve,
            sources: Arc::new(sources),
            graph,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(
        packages: Vec<CargoPackage>,
        workspace_members: &[PackageId],
        resolve: &CargoResolve,
        workspace_root: String,
    ) -> Self {
        Self::from_raw(RawCargoMetadata {
            packages,
            workspace_root,
            target_directory: String::new(),
            build_directory: None,
            workspace_members: workspace_members.to_vec(),
            workspace_default_members: None,
            resolve: Some(Some(resolve.clone())),
        })
    }

    /// Project the resolved edges to a single target. This can filter the
    /// available edges, but Cargo's target-specific feature resolver can
    /// select a different set of edges before it writes metadata.
    /// Cargo can also emit every kind for a package pair where one kind
    /// matches. Filtering each kind keeps an inactive Normal edge out of
    /// the audit when a Dev or Build edge to the same package stays active.
    pub(crate) fn filtered_for_platform(
        &self,
        triple: Option<&str>,
        platform: Platform<'_>,
    ) -> (Self, Projection) {
        let mut projection = Projection {
            target: triple.map(str::to_owned),
            undecided_selectors: BTreeSet::new(),
        };
        let Some(resolve) = &self.resolve else {
            return (self.clone(), projection);
        };
        let mut selectors = HashMap::new();
        let mut reachable = HashSet::new();
        let mut queue: VecDeque<_> = self
            .workspace_members
            .iter()
            .filter(|&id| reachable.insert(id))
            .collect();
        let mut nodes = Vec::new();
        while let Some(id) = queue.pop_front() {
            let Some(&index) = self.graph.node_indexes.get(id) else {
                continue;
            };
            let node = &resolve.nodes[index];
            let mut deps = Vec::new();
            for dep in &node.deps {
                let dep_kinds: Vec<_> = dep
                    .dep_kinds
                    .iter()
                    .filter(|kind| {
                        let Some(selector) = kind.target() else {
                            return true;
                        };
                        *selectors
                            .entry(selector)
                            .or_insert_with(|| projection.retains(selector, triple, platform))
                    })
                    .cloned()
                    .collect();
                if dep_kinds.is_empty() {
                    // Kindless edges still have an identity in the original
                    // resolve. They supply no selector or kind to project.
                    continue;
                }
                if reachable.insert(&dep.pkg) {
                    queue.push_back(&dep.pkg);
                }
                deps.push(NodeDep {
                    pkg: dep.pkg.clone(),
                    dep_kinds,
                });
            }
            nodes.push(ResolveNode {
                id: id.clone(),
                deps,
            });
        }
        let packages = self
            .packages
            .iter()
            .filter(|package| reachable.contains(&package.id))
            .cloned()
            .collect::<Vec<_>>();
        let resolve = CargoResolve {
            root: resolve.root.clone(),
            nodes,
        };
        let graph = Graph::build(&packages, &self.workspace_members, Some(&resolve));
        (
            Self {
                packages,
                workspace_root: self.workspace_root.clone(),
                target_directory: self.target_directory.clone(),
                build_directory: self.build_directory.clone(),
                workspace_members: self.workspace_members.clone(),
                workspace_default_members: self.workspace_default_members.clone(),
                raw_json: None,
                resolve: Some(resolve),
                sources: Arc::clone(&self.sources),
                graph,
            },
            projection,
        )
    }

    pub(crate) fn raw_json(&self) -> Option<&str> {
        self.raw_json.as_deref()
    }

    pub(crate) fn workspace_member_name_map(&self) -> HashMap<String, String> {
        self.packages
            .iter()
            .filter(|package| self.is_member(&package.id))
            .map(|package| (package.id.to_string(), package.name.clone()))
            .collect()
    }

    pub(crate) fn default_member_ids(&self) -> Vec<String> {
        self.workspace_default_members
            .as_ref()
            .unwrap_or(&self.workspace_members)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    pub(crate) fn members_are_all_default(&self) -> bool {
        let Some(defaults) = &self.workspace_default_members else {
            return false;
        };
        let members: HashSet<&PackageId> = self.workspace_members.iter().collect();
        let defaults: HashSet<&PackageId> = defaults.iter().collect();
        members == defaults
    }

    pub(crate) fn member_manifests(&self) -> HashMap<PathBuf, String> {
        self.packages
            .iter()
            .filter(|package| self.is_member(&package.id))
            .map(|package| {
                (
                    PathBuf::from(&package.manifest_path),
                    package.id.to_string(),
                )
            })
            .collect()
    }

    pub(crate) fn is_member(&self, id: &PackageId) -> bool {
        self.graph.members.contains(id)
    }

    pub(crate) fn package(&self, id: &PackageId) -> Option<&CargoPackage> {
        self.graph
            .package_indexes
            .get(id)
            .and_then(|&index| self.packages.get(index))
    }

    pub(crate) fn name(&self, id: &PackageId) -> Option<&str> {
        self.package(id).map(|package| package.name.as_str())
    }

    pub(crate) fn version(&self, id: &PackageId) -> Option<&str> {
        self.package(id).map(|package| package.version.as_str())
    }

    pub(crate) fn label(&self, id: &PackageId) -> String {
        match (self.name(id), self.version(id)) {
            (Some(name), Some(version)) => format!("{name} {version}"),
            _ => id.to_string(),
        }
    }

    pub(crate) fn normal_parents(&self, id: &PackageId) -> &[PackageId] {
        self.graph
            .normal_parents
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub(crate) fn resolved_dependencies(&self, id: &PackageId) -> &[ResolvedDependency] {
        self.graph
            .resolved_dependencies
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Cargo's direct dependency identities, including edges without kind
    /// entries. Use these for identity checks that do not depend on kind.
    pub(crate) fn direct_dependency_ids(&self, id: &PackageId) -> impl Iterator<Item = &PackageId> {
        self.graph
            .node_indexes
            .get(id)
            .and_then(|&index| self.resolve.as_ref()?.nodes.get(index))
            .into_iter()
            .flat_map(|node| &node.deps)
            .map(|dep| &dep.pkg)
    }

    pub(crate) fn source(&self, id: &PackageId) -> Option<&PackageSource> {
        if !self.graph.package_indexes.contains_key(id) {
            return None;
        }
        self.sources.get(id)
    }

    /// Members and packages reachable from them using only Normal edges.
    pub(crate) fn normal_reachable_from_members(&self) -> HashSet<&PackageId> {
        let mut queue: VecDeque<_> = self.workspace_members.iter().collect();
        let mut reachable = HashSet::new();
        while let Some(id) = queue.pop_front() {
            if reachable.insert(id) {
                queue.extend(
                    self.resolved_dependencies(id)
                        .iter()
                        .filter(|dep| dep.kind.is_normal())
                        .map(|dep| &dep.package),
                );
            }
        }
        reachable
    }

    /// Workspace-direct anchors above a pin. A nonmember needs visiting
    /// only once because blame records the anchor rather than each route.
    pub(crate) fn normal_workspace_anchors(&self, target: &PackageId) -> BTreeSet<&PackageId> {
        let mut queue: VecDeque<_> = self.normal_parents(target).iter().collect();
        let mut visited = HashSet::from([target]);
        let mut anchors = BTreeSet::new();
        while let Some(id) = queue.pop_front() {
            if self.is_member(id) || !visited.insert(id) {
                continue;
            }
            for parent in self.normal_parents(id) {
                if self.is_member(parent) {
                    anchors.insert(id);
                } else {
                    queue.push_back(parent);
                }
            }
        }
        anchors
    }

    /// Visit all simple Normal paths, tail first, ending at the first member.
    /// Converging routes can produce exponentially many paths. Keep ancestry
    /// per route because focus promises every chain through a shared node.
    /// Only the active route and its parent iterators are held by the walk.
    pub(crate) fn visit_normal_paths_to_members<'a>(
        &'a self,
        target: &'a PackageId,
        reachable: &HashSet<&PackageId>,
        mut visit: impl FnMut(&[&'a PackageId]),
    ) {
        if self.is_member(target) {
            visit(&[target]);
            return;
        }
        let mut path = vec![target];
        let mut active = HashSet::from([target]);
        let mut parents = vec![self.normal_parents(target).iter()];
        while let Some(frame) = parents.last_mut() {
            let Some(parent) = frame.next() else {
                parents.pop();
                if let Some(id) = path.pop() {
                    active.remove(id);
                }
                continue;
            };
            if !reachable.contains(parent) || active.contains(parent) {
                continue;
            }
            path.push(parent);
            if self.is_member(parent) {
                visit(&path);
                path.pop();
            } else {
                active.insert(parent);
                parents.push(self.normal_parents(parent).iter());
            }
        }
    }
}

/// Provenance of a resolved package. Cargo encodes both local cases as null,
/// so only the graph can distinguish a workspace member from a path dependency.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum PackageSource {
    CratesIo,
    Registry(String),
    Git(Box<GitSource>),
    Path,
    Member,
    Unknown(String),
}

impl PackageSource {
    pub(crate) fn parse(source: Option<&str>, member: bool) -> Self {
        if member {
            return Self::Member;
        }
        let Some(source) = source else {
            return Self::Path;
        };
        if matches!(
            source,
            "registry+https://github.com/rust-lang/crates.io-index"
                | "sparse+https://index.crates.io/"
        ) {
            return Self::CratesIo;
        }
        if let Some(body) = source.strip_prefix("git+")
            && let Some(git) = GitSource::parse(source, body)
        {
            return Self::Git(Box::new(git));
        }
        if let Some(url) = source
            .strip_prefix("registry+")
            .or_else(|| source.strip_prefix("sparse+"))
            .filter(|url| !url.is_empty())
        {
            return Self::Registry(url.to_owned());
        }
        Self::Unknown(source.to_owned())
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Self::CratesIo => "crates.io".into(),
            Self::Registry(url) => format!("registry={url}"),
            Self::Git(git) => git.raw.clone(),
            Self::Path => "path".into(),
            Self::Member => "workspace".into(),
            Self::Unknown(raw) => raw.clone(),
        }
    }
}

/// A requested Git ref, distinct from the commit Cargo resolved.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(crate) enum GitRef {
    Branch(String),
    Tag(String),
    Rev(String),
    DefaultBranch,
}

/// The parsed fields of `git+URL[?branch=NAME|tag=NAME|rev=SHA]#SHA`.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct GitSource {
    // Keep Cargo's spelling for the published focus source label.
    raw: String,
    pub(crate) url: String,
    pub(crate) requested_ref: GitRef,
    pub(crate) resolved_rev: Option<String>,
    pub(crate) requested_rev: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) tag: Option<String>,
}

impl GitSource {
    fn parse(raw: &str, body: &str) -> Option<Self> {
        let (url_and_query, fragment) = body
            .split_once('#')
            .map_or((body, None), |(url, fragment)| (url, Some(fragment)));
        let (url, query) = url_and_query.split_once('?').unwrap_or((url_and_query, ""));
        if url.is_empty() {
            return None;
        }

        let mut branch = None;
        let mut tag = None;
        let mut requested_rev = None;
        for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
            if value.is_empty() {
                continue;
            }
            match key {
                "branch" => branch = Some(value.to_owned()),
                "tag" => tag = Some(value.to_owned()),
                "rev" => requested_rev = Some(value.to_owned()),
                _ => {}
            }
        }
        // Cargo emits one ref selector. Keep deps' precedence if metadata
        // supplies several, and keep their values in Cargo's URL spelling.
        let requested_ref = tag
            .clone()
            .map(GitRef::Tag)
            .or_else(|| branch.clone().map(GitRef::Branch))
            .or_else(|| requested_rev.clone().map(GitRef::Rev))
            .unwrap_or(GitRef::DefaultBranch);
        Some(Self {
            raw: raw.to_owned(),
            url: url.to_owned(),
            requested_ref,
            resolved_rev: fragment.filter(|sha| !sha.is_empty()).map(str::to_owned),
            requested_rev,
            branch,
            tag,
        })
    }
}

/// Indexed package identities, membership and reverse Normal-kind edges
/// for one Cargo metadata view.
#[derive(Clone)]
pub(crate) struct Graph {
    package_indexes: HashMap<PackageId, usize>,
    node_indexes: HashMap<PackageId, usize>,
    members: HashSet<PackageId>,
    normal_parents: HashMap<PackageId, Vec<PackageId>>,
    resolved_dependencies: HashMap<PackageId, Vec<ResolvedDependency>>,
}

#[derive(Clone)]
pub(crate) struct ResolvedDependency {
    pub(crate) package: PackageId,
    pub(crate) kind: DependencyKind,
}

impl Graph {
    fn build(
        packages: &[CargoPackage],
        members: &[PackageId],
        resolve: Option<&CargoResolve>,
    ) -> Self {
        let members: HashSet<PackageId> = members.iter().cloned().collect();
        let package_indexes: HashMap<PackageId, usize> = packages
            .iter()
            .enumerate()
            .map(|(index, package)| (package.id.clone(), index))
            .collect();
        let mut parents: HashMap<PackageId, BTreeSet<PackageId>> = HashMap::new();
        let mut edges: HashMap<PackageId, BTreeSet<(PackageId, DependencyKind)>> = HashMap::new();
        let mut node_indexes = HashMap::new();
        for (index, node) in resolve
            .into_iter()
            .flat_map(|resolve| &resolve.nodes)
            .enumerate()
        {
            node_indexes.insert(node.id.clone(), index);
            for dep in &node.deps {
                for dep_kind in &dep.dep_kinds {
                    let kind = dep_kind.kind();
                    edges
                        .entry(node.id.clone())
                        .or_default()
                        .insert((dep.pkg.clone(), kind));
                    if kind.is_normal() {
                        parents
                            .entry(dep.pkg.clone())
                            .or_default()
                            .insert(node.id.clone());
                    }
                }
            }
        }
        let normal_parents = parents
            .into_iter()
            .map(|(id, parents)| (id, parents.into_iter().collect()))
            .collect();
        let resolved_dependencies = edges
            .into_iter()
            .map(|(id, edges)| {
                (
                    id,
                    edges
                        .into_iter()
                        .map(|(package, kind)| ResolvedDependency { package, kind })
                        .collect(),
                )
            })
            .collect();

        Self {
            package_indexes,
            node_indexes,
            members,
            normal_parents,
            resolved_dependencies,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Projection {
    pub(crate) target: Option<String>,
    pub(crate) undecided_selectors: BTreeSet<String>,
}

impl Projection {
    fn retains(&mut self, selector: &str, triple: Option<&str>, platform: Platform<'_>) -> bool {
        if let Some(applies) = target_applies(selector, triple, platform) {
            return applies;
        }
        // Keep uncertain edges so the audit can show their potential paths.
        self.undecided_selectors.insert(selector.to_owned());
        true
    }
}

fn target_applies(selector: &str, triple: Option<&str>, platform: Platform<'_>) -> Option<bool> {
    if let Some(expression) = selector
        .strip_prefix("cfg(")
        .and_then(|value| value.strip_suffix(')'))
    {
        return rustflags::eval_cfg_on(expression, platform);
    }
    triple.map(|triple| selector == triple)
}

#[derive(Clone, Deserialize)]
pub(crate) struct CargoPackage {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) version: String,
    pub(crate) id: PackageId,
    #[serde(default = "missing_source")]
    pub(crate) source: Option<String>,
    #[serde(default)]
    pub(crate) manifest_path: String,
    #[serde(default)]
    pub(crate) links: Option<String>,
    #[serde(default)]
    pub(crate) publish: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) dependencies: Vec<PackageDep>,
    #[serde(default)]
    pub(crate) targets: Vec<CargoTarget>,
    #[serde(default)]
    pub(crate) features: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub(crate) authors: Vec<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) homepage: Option<String>,
    #[serde(default)]
    pub(crate) license: Option<String>,
    #[serde(default)]
    pub(crate) license_file: Option<String>,
    #[serde(default)]
    pub(crate) repository: Option<String>,
    #[serde(default)]
    pub(crate) rust_version: Option<String>,
}

// Cargo's non-null source IDs are nonempty. Keep an omitted field separate
// from the null it writes for local packages without widening CargoPackage.
fn missing_source() -> Option<String> {
    Some(String::new())
}

#[derive(Clone, Deserialize)]
pub(crate) struct CargoTarget {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) kind: Vec<String>,
    /// The target's root source file (absolute).
    #[serde(default)]
    pub(crate) src_path: String,
    /// The target's `required-features`: cargo skips building (and
    /// installing) it unless every one is enabled.
    #[serde(default, rename = "required-features")]
    pub(crate) required_features: Vec<String>,
    #[serde(default)]
    pub(crate) crate_types: Vec<String>,
    #[serde(default)]
    pub(crate) doctest: Option<bool>,
}

/// One entry of `packages[].dependencies`.
#[derive(Clone, Deserialize)]
pub(crate) struct PackageDep {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) rename: Option<String>,
    // The shared policy enum is used for config and manifest rules. A
    // declared kind outside that enum is still available in the wire JSON.
    // Cargo writes null for Normal. Missing data does not establish a kind.
    #[serde(default = "unknown_kind", deserialize_with = "deserialize_cargo_kind")]
    pub(crate) kind: DependencyKind,
    #[serde(default)]
    pub(crate) target: Option<String>,
    #[serde(default)]
    pub(crate) optional: bool,
    /// Absolute directory of a local path dependency.
    #[serde(default)]
    pub(crate) path: Option<PathBuf>,
    /// Cargo uses `*` for both an implicit and an explicit wildcard.
    #[serde(default)]
    pub(crate) req: String,
}

impl PackageDep {
    pub(crate) fn unknown_kind_error(&self, from: &str, operation: &str) -> DevError {
        DevError::ContractViolation(format!(
            "cargo metadata returned an unrecognized dependency kind for {from} -> {} while {operation}",
            self.name,
        ))
    }
}

#[derive(Clone, Deserialize, Default)]
pub(crate) struct CargoResolve {
    #[serde(default)]
    pub(crate) root: Option<PackageId>,
    pub(crate) nodes: Vec<ResolveNode>,
}

impl CargoResolve {
    fn validate(
        &self,
        packages: &HashSet<&PackageId>,
        members: &[PackageId],
    ) -> Result<(), String> {
        let mut nodes = HashSet::new();
        for node in &self.nodes {
            if !packages.contains(&node.id) {
                return Err(format!("resolve node {} has no package", node.id));
            }
            if !nodes.insert(&node.id) {
                return Err(format!("duplicate resolve node {}", node.id));
            }
        }
        if let Some(root) = &self.root
            && !nodes.contains(root)
        {
            return Err(format!("resolve root {root} has no node"));
        }
        for member in members {
            if !nodes.contains(member) {
                return Err(format!("workspace member {member} has no resolve node"));
            }
        }
        for node in &self.nodes {
            for dep in &node.deps {
                if !nodes.contains(&dep.pkg) {
                    return Err(format!(
                        "resolve edge {} -> {} has no target node",
                        node.id, dep.pkg
                    ));
                }
                for kind in &dep.dep_kinds {
                    if kind.kind.is_none() || kind.target.is_none() {
                        return Err(format!(
                            "resolve edge {} -> {} is missing a kind or target field",
                            node.id, dep.pkg
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct ResolveNode {
    pub(crate) id: PackageId,
    pub(crate) deps: Vec<NodeDep>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct NodeDep {
    pub(crate) pkg: PackageId,
    // Cargo can emit an empty array for an artifact dependency. Require the
    // array itself, and infer no kind when it is empty.
    pub(crate) dep_kinds: Vec<DepKind>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct DepKind {
    // Keep new Cargo kinds in the resolve even when graph policy treats all
    // of them alike. A filtered snapshot drops the original wire JSON.
    #[serde(default, deserialize_with = "present")]
    kind: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    target: Option<Option<String>>,
}

impl DepKind {
    fn kind(&self) -> DependencyKind {
        // Live decode requires the field. Synthetic graphs can omit it
        // when constructing a Normal edge.
        DependencyKind::from_metadata(self.kind.as_ref().and_then(Option::as_deref))
    }

    fn target(&self) -> Option<&str> {
        self.target.as_ref().and_then(Option::as_deref)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn key_b_completes_while_key_a_is_blocked() {
        use std::sync::mpsc;
        use std::time::Duration;

        let cache = ProbeCache::new();
        std::thread::scope(|threads| {
            let deadline = Duration::from_secs(5);
            let (started_a, wait_for_a) = mpsc::channel();
            let (release_a, block_a) = mpsc::channel();
            let (finished_b, wait_for_b) = mpsc::channel();
            let cache = &cache;
            let a = threads.spawn(move || {
                cache.get_or_probe("a", || {
                    started_a.send(()).unwrap();
                    block_a.recv().unwrap();
                    Ok(1)
                })
            });
            wait_for_a.recv_timeout(deadline).unwrap();
            let b = threads.spawn(move || {
                let value = cache.get_or_probe("b", || Ok(2)).unwrap();
                finished_b.send(*value).ok();
            });

            // Always release A before asserting so a regression fails the
            // test without leaving either scoped thread stuck.
            let b_while_a_blocked = wait_for_b.recv_timeout(deadline);
            release_a.send(()).unwrap();
            assert_eq!(b_while_a_blocked.unwrap(), 2);
            b.join().unwrap();
            assert_eq!(*a.join().unwrap().unwrap(), 1);
        });
    }

    #[test]
    fn a_failed_probe_is_retried_and_a_success_is_shared() {
        let cache = ProbeCache::new();
        let error = cache.get_or_probe("a", || Err(DevError::Interrupted));
        assert!(matches!(error, Err(DevError::Interrupted)));
        let first = cache.get_or_probe("a", || Ok(1)).unwrap();
        let second = cache.get_or_probe("a", || Ok(2)).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn an_include_only_edit_invalidates_the_metadata_cache() {
        let root = crate::test_scratch::cargo_fixture("metadata-config-include");
        let config = root.join(".cargo");
        fs::create_dir(&config).unwrap();
        fs::write(config.join("config.toml"), "include = [\"target.toml\"]\n").unwrap();
        let included = config.join("target.toml");
        fs::write(&included, "[build]\ntarget-dir = \"old\"\n").unwrap();
        let key = || {
            let context = ProbeContext::new(&root, &[("CARGO_HOME", "empty-home")], ["cargo"]);
            MetadataKey::new(context, Query::resolving()).unwrap()
        };

        let cache = ProbeCache::new();
        let first = cache.get_or_probe(key(), || Ok("old")).unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &cache.get_or_probe(key(), || Ok("unused")).unwrap(),
        ));

        fs::write(included, "[build]\ntarget-dir = \"new\"\n").unwrap();
        assert_eq!(*cache.get_or_probe(key(), || Ok("new")).unwrap(), "new");
    }

    #[test]
    fn workspace_probes_preserve_explicit_target_dirs() {
        let root = crate::test_scratch::cargo_fixture("metadata-workspace-target");
        let expected = root.join("target");
        with_workspace_target(&root, &Query::workspace(), &[], |env| {
            let dir = expected.to_str().unwrap();
            assert_eq!(
                env,
                &[("CARGO_TARGET_DIR", dir), ("CARGO_BUILD_BUILD_DIR", dir)]
            );
            Ok(())
        })
        .unwrap();
        let explicit = [("CARGO_TARGET_DIR", "/explicit-target")];
        with_workspace_target(&root, &Query::workspace(), &explicit, |env| {
            assert_eq!(env, explicit.as_slice());
            Ok(())
        })
        .unwrap();
        with_workspace_target(&root, &Query::resolving(), &[], |env| {
            assert!(env.is_empty());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one projection checked against every platform filter
    fn projection_matches_cargo_filter_platform() {
        use crate::rustflags::EffectiveEnv;
        use crate::target_platform::TargetFacts;

        let _serial = crate::test_scratch::process_global_lock();
        let root = crate::test_scratch::cargo_fixture("metadata-platform-projection");
        // One workspace member with external path dependencies. Its default
        // feature enables a Linux-only optional dependency. The test_support
        // pair stays present on Windows through its unconditional Dev kind.
        let app_manifest = r#"
[workspace]

[features]
default = ["dep:linux_dep"]

[dev-dependencies]
test_support = { path = "../test_support" }

[target.'cfg(target_os = "linux")'.dependencies]
linux_dep = { path = "../linux_dep", optional = true }
test_support = { path = "../test_support" }

[target.x86_64-pc-windows-msvc.dependencies]
windows_dep = { path = "../windows_dep" }
"#;
        for (name, manifest) in [
            ("app", app_manifest),
            (
                "linux_dep",
                "[dependencies]\nleaf = { path = \"../leaf\" }\n",
            ),
            ("windows_dep", ""),
            ("leaf", ""),
            ("test_support", ""),
        ] {
            let dir = root.join(name);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
            fs::write(
                dir.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\
                     edition = \"2024\"\n{manifest}"
                ),
            )
            .unwrap();
        }
        let app = root.join("app");
        let env = [
            ("CARGO_HOME", "cargo-home"),
            ("CARGO_NET_OFFLINE", "true"),
            ("CARGO_TARGET_DIR", "target"),
            ("CARGO_BUILD_BUILD_DIR", "target"),
        ];
        let all = load_fresh(&app, &Query::resolving(), &env, None).unwrap();
        assert_eq!(all.packages.len(), 5);

        let package_ids = |metadata: &CargoMetadata| {
            metadata
                .packages
                .iter()
                .map(|pkg| pkg.id.clone())
                .collect::<BTreeSet<_>>()
        };
        let effective_env = EffectiveEnv::new(&env);
        let files = rustflags::read_config_files_under(&app, effective_env).unwrap();
        let cases: [(&str, &[&str], &[&str]); 2] = [
            (
                "x86_64-unknown-linux-gnu",
                &["app", "leaf", "linux_dep", "test_support"],
                &["app", "leaf", "linux_dep", "test_support"],
            ),
            (
                "x86_64-pc-windows-msvc",
                &["app", "test_support", "windows_dep"],
                &["app", "windows_dep"],
            ),
        ];
        for (triple, expected_packages, expected_normal) in cases {
            let query = Query {
                platform: Some(triple.to_owned()),
                locked: true,
                ..Query::resolving()
            };
            let cargo = load_fresh(&app, &query, &env, None).unwrap();
            let facts = TargetFacts::query(&app, triple, effective_env, &files).unwrap();
            let (projected, report) =
                all.filtered_for_platform(Some(triple), Platform::Target(&facts));
            assert!(report.undecided_selectors.is_empty(), "{triple}");
            let cargo_names: BTreeSet<_> =
                cargo.packages.iter().map(|pkg| pkg.name.as_str()).collect();
            assert_eq!(
                cargo_names,
                expected_packages.iter().copied().collect::<BTreeSet<_>>(),
                "{triple}"
            );
            assert_eq!(package_ids(&projected), package_ids(&cargo), "{triple}");
            let mut cargo_edges = resolve_edges(&cargo);
            if triple == "x86_64-pc-windows-msvc" {
                // Cargo can keep the inactive Normal kind because the Dev
                // declaration keeps the pair. Only that exact kind can
                // differ from the audit projection.
                let package_id = |name: &str| {
                    &cargo
                        .packages
                        .iter()
                        .find(|pkg| pkg.name == name)
                        .unwrap()
                        .id
                };
                cargo_edges.get_mut(package_id("app")).unwrap().remove(&(
                    package_id("test_support"),
                    DependencyKind::Normal,
                    Some("cfg(target_os = \"linux\")"),
                ));
            }
            assert_eq!(resolve_edges(&projected), cargo_edges, "{triple}");
            let reachable = projected.normal_reachable_from_members();
            let normal_names: BTreeSet<_> = projected
                .packages
                .iter()
                .filter(|pkg| reachable.contains(&pkg.id))
                .map(|pkg| pkg.name.as_str())
                .collect();
            assert_eq!(
                normal_names,
                expected_normal.iter().copied().collect::<BTreeSet<_>>(),
                "{triple}"
            );
        }
    }

    type ResolveEdge<'a> = (&'a PackageId, DependencyKind, Option<&'a str>);

    fn resolve_edges(metadata: &CargoMetadata) -> BTreeMap<&PackageId, BTreeSet<ResolveEdge<'_>>> {
        metadata
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .map(|node| {
                let edges = node.deps.iter().flat_map(|dep| {
                    dep.dep_kinds
                        .iter()
                        .map(move |kind| (&dep.pkg, kind.kind(), kind.target()))
                });
                (&node.id, edges.collect())
            })
            .collect()
    }

    const INVOCATION: &str = "cargo metadata --format-version 1 in /workspace";

    fn resolving_document() -> serde_json::Value {
        serde_json::json!({
            "workspace_root": "/workspace",
            "target_directory": "/workspace/target",
            "workspace_members": ["app"],
            "workspace_default_members": ["app"],
            "packages": [
                {
                    "id": "app", "name": "app", "version": "0.1.0", "source": null,
                    "manifest_path": "/workspace/Cargo.toml",
                    "targets": [{ "name": "app", "src_path": "/workspace/src/lib.rs" }],
                    "dependencies": [{ "name": "dep", "kind": "future-dep", "req": "*" }]
                },
                {
                    "id": "dep", "name": "dep", "version": "0.1.0",
                    "manifest_path": "/dep/Cargo.toml",
                    "source": "future+https://example.invalid/dep"
                }
            ],
            "resolve": { "root": "app", "nodes": [
                { "id": "app", "deps": [
                    { "pkg": "dep", "dep_kinds": [{ "kind": "future-dep", "target": null }] }
                ] },
                { "id": "dep", "deps": [] }
            ] }
        })
    }

    #[test]
    fn live_decode_requires_usable_paths_and_graph_references() {
        for (pointer, value, diagnostic) in [
            ("/workspace_root", "", "workspace_root"),
            ("/target_directory", "relative", "target_directory"),
            ("/packages/0/manifest_path", "", "manifest_path"),
            ("/packages/0/targets/0/src_path", "", "src_path"),
            ("/workspace_members/0", "missing", "has no package"),
            (
                "/workspace_default_members/0",
                "dep",
                "is outside the workspace",
            ),
            ("/resolve/root", "missing", "has no node"),
            ("/resolve/nodes/1/id", "missing", "has no package"),
            (
                "/resolve/nodes/0/deps/0/pkg",
                "missing",
                "has no target node",
            ),
        ] {
            let mut document = resolving_document();
            *document.pointer_mut(pointer).unwrap() = value.into();
            let error = decode(
                document.to_string().as_bytes(),
                &Query::resolving(),
                INVOCATION,
            )
            .err()
            .unwrap()
            .to_string();
            assert!(
                error.contains(INVOCATION) && error.contains(diagnostic),
                "{error}"
            );
        }

        let mut document = resolving_document();
        let removed = document.as_object_mut().unwrap().remove("target_directory");
        assert!(removed.is_some());
        let error = decode(
            document.to_string().as_bytes(),
            &Query::resolving(),
            INVOCATION,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("target_directory"), "{error}");

        let error = decode(b"not JSON", &Query::resolving(), INVOCATION)
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains(INVOCATION) && error.contains("invalid JSON"),
            "{error}"
        );
    }

    #[test]
    fn query_mode_distinguishes_workspace_facts_from_a_resolve() {
        let mut document = resolving_document();
        assert!(
            decode(
                document.to_string().as_bytes(),
                &Query::workspace(),
                INVOCATION
            )
            .is_err()
        );
        document["resolve"] = serde_json::Value::Null;
        let json = document.to_string();
        let workspace = decode(json.as_bytes(), &Query::workspace(), INVOCATION).unwrap();
        assert!(workspace.resolve.is_none());
        let error = decode(json.as_bytes(), &Query::resolving(), INVOCATION)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("no resolve graph"), "{error}");

        document["resolve"] = serde_json::json!({ "root": "app" });
        let error = decode(
            document.to_string().as_bytes(),
            &Query::resolving(),
            INVOCATION,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("missing field `nodes`"), "{error}");
    }

    #[test]
    fn wire_kinds_and_sources_survive_policy_classification() {
        let document = resolving_document().to_string();
        let metadata = decode(document.as_bytes(), &Query::resolving(), INVOCATION).unwrap();
        assert_eq!(metadata.raw_json(), Some(document.as_str()));
        assert_eq!(
            metadata.packages[0].dependencies[0].kind,
            DependencyKind::Unknown
        );
        assert_eq!(DependencyKind::parse_config("future-dep"), None);
        for kind in [
            DependencyKind::Normal,
            DependencyKind::Dev,
            DependencyKind::Build,
        ] {
            assert_eq!(DependencyKind::parse_config(kind.as_str()), Some(kind));
            assert_eq!(DependencyKind::from_metadata(Some(kind.as_str())), kind);
        }

        let triple = "x86_64-unknown-linux-gnu";
        let (platform, _) =
            metadata.filtered_for_platform(Some(triple), Platform::Unknown(Some(triple)));
        let resolve = platform.resolve.unwrap();
        let kind = &resolve.nodes[0].deps[0].dep_kinds[0];
        assert_eq!(
            kind.kind.as_ref().and_then(Option::as_deref),
            Some("future-dep")
        );
        assert_eq!(kind.kind(), DependencyKind::Unknown);
        assert_eq!(
            platform.packages[1].source.as_deref(),
            Some("future+https://example.invalid/dep")
        );
    }

    #[test]
    fn a_dependency_without_kind_entries_still_has_an_identity() {
        let mut document = resolving_document();
        document["resolve"]["nodes"][0]["deps"][0]["dep_kinds"] = serde_json::json!([]);
        let json = document.to_string();
        let metadata = decode(json.as_bytes(), &Query::resolving(), INVOCATION).unwrap();
        let app = PackageId::from("app");
        assert_eq!(
            metadata.direct_dependency_ids(&app).next(),
            Some(&PackageId::from("dep"))
        );
        assert!(metadata.resolved_dependencies(&app).is_empty());
    }

    #[test]
    fn metadata_deserialization_builds_one_typed_graph() {
        let json = serde_json::json!({
            "packages": [
                { "name": "app", "id": "member" },
                { "name": "transitive", "id": "transitive" },
                { "name": "leaf", "id": "leaf" },
                { "name": "dev-only", "id": "dev-only" },
                { "name": "registry-crate", "id": "registry", "source": "registry+https://example.com/index" },
                { "name": "git-crate", "id": "git", "source": "git+https://example.com/repo#abc" },
                { "name": "path-crate", "id": "path" }
            ],
            "workspace_members": ["member"],
            "resolve": {
                "nodes": [
                    { "id": "transitive", "deps": [
                        { "pkg": "leaf", "dep_kinds": [{ "kind": null }] }
                    ] },
                    { "id": "member", "deps": [
                        { "pkg": "transitive", "dep_kinds": [{ "kind": null }] },
                        { "pkg": "dev-only", "dep_kinds": [{ "kind": "dev" }] }
                    ] }
                ]
            },
            "workspace_root": "/workspace"
        });
        let metadata: CargoMetadata = serde_json::from_value(json).unwrap();

        assert!(metadata.is_member(&PackageId::from("member")));
        assert_eq!(
            metadata.normal_parents(&PackageId::from("leaf")),
            &[PackageId::from("transitive")]
        );
        assert!(
            metadata
                .normal_parents(&PackageId::from("dev-only"))
                .is_empty()
        );
        assert_eq!(
            metadata.source(&PackageId::from("member")),
            Some(&PackageSource::Member)
        );
        assert_eq!(
            metadata.source(&PackageId::from("registry")),
            Some(&PackageSource::Registry("https://example.com/index".into()))
        );
        assert!(matches!(
            metadata.source(&PackageId::from("git")),
            Some(PackageSource::Git(_))
        ));
        assert_eq!(
            metadata.source(&PackageId::from("path")),
            Some(&PackageSource::Path)
        );
        let mut paths = Vec::new();
        metadata.visit_normal_paths_to_members(
            &PackageId::from("leaf"),
            &metadata.normal_reachable_from_members(),
            |path| paths.push(path.iter().map(|&id| id.clone()).collect::<Vec<_>>()),
        );
        assert_eq!(
            paths,
            vec![vec![
                PackageId::from("leaf"),
                PackageId::from("transitive"),
                PackageId::from("member"),
            ]]
        );
    }

    // Order must not matter: Cargo promises the same package IDs in both
    // lists, not the same sequence.
    #[test]
    fn whole_workspace_is_recognized_regardless_of_order() {
        let metadata: CargoMetadata = serde_json::from_value(serde_json::json!({
            "packages": [],
            "workspace_members": ["id-a", "id-b"],
            "workspace_default_members": ["id-b", "id-a"]
        }))
        .unwrap();
        assert!(metadata.members_are_all_default());
    }

    // A default-members subset means bare cargo selection builds less than
    // the workspace.
    #[test]
    fn a_default_members_subset_is_not_the_whole_workspace() {
        let metadata: CargoMetadata = serde_json::from_value(serde_json::json!({
            "packages": [],
            "workspace_members": ["id-a", "id-b"],
            "workspace_default_members": ["id-a"]
        }))
        .unwrap();
        assert!(!metadata.members_are_all_default());
    }

    // Older Cargo omits this field; selection remains conservative.
    #[test]
    fn missing_default_members_is_not_the_whole_workspace() {
        let metadata: CargoMetadata = serde_json::from_value(serde_json::json!({
            "packages": [],
            "workspace_members": ["id-a"]
        }))
        .unwrap();
        assert!(!metadata.members_are_all_default());
        assert_eq!(metadata.default_member_ids(), vec!["id-a"]);
    }
}
