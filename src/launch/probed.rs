//! Cargo's recorded launch environment and the executable it identified.
//! A direct launch uses the record only after checking freshness and matching
//! the helper's executable identity and digest against the build and snapshot.
//! The probe and saved serve files both decode into a map of unique OS
//! assignments. Reject an entry that the map could only store by dropping
//! it or choosing among duplicates. Each file has its own framing.

use crate::output::ConsoleSession;
use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::maintenance::{Candidate, Location, Scan};
use crate::process::spawn::FullEnv;
use brokkr_child_env::{JOBSERVER_KEYS, WITH_ARTIFACT_ENV, WITH_EXE_ENV, detached_keys};

use super::{protocol, runner::Preflight};

const ENV_MAGIC: &[u8] = b"brokkr-launch-env-v1\0";

/// A validated record, with cargo's jobserver variables removed, and whether
/// the process it starts stays under the hold or outlives it. Composition is
/// the one place the jobserver and ownership rules apply to a snapshot.
#[derive(Debug, Clone)]
pub(crate) struct FrozenEnv {
    env: FullEnv,
    detached: bool,
}

impl FrozenEnv {
    fn from_record(mut env: FullEnv) -> Self {
        for key in JOBSERVER_KEYS {
            env.remove(OsStr::new(key));
        }
        Self {
            env,
            detached: false,
        }
    }

    /// The invoking environment, for a command program that has no Cargo
    /// record: what `run` would hand it.
    pub(crate) fn inherited() -> Self {
        Self::from_record(FullEnv::inherited())
    }

    /// For a process that outlives the hold (a `brokkr serve` server and its
    /// peer): drop every variable that ties a process to a hold, a run, a
    /// sidecar or a harness, now and again after any later additions, and
    /// add no jobserver variables: the server outlives the make job whose
    /// tokens they name. The probe recorded the hold's capability.
    /// A server that keeps it could compile under that hold. The supervisor
    /// drops the same keys in `spawn_detached`.
    pub(crate) fn detach(&mut self) {
        scrub_detached(&mut self.env);
        self.detached = true;
    }

    pub(crate) fn with_additions<K, V>(
        &self,
        additions: impl IntoIterator<Item = (K, V)>,
    ) -> FullEnv
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        self.compose(crate::startup::var_os, additions)
    }

    fn compose<K, V>(
        &self,
        live: impl Fn(&'static str) -> Option<OsString>,
        additions: impl IntoIterator<Item = (K, V)>,
    ) -> FullEnv
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        let mut env = self.env.clone();
        if !self.detached {
            env.extend(
                JOBSERVER_KEYS
                    .into_iter()
                    .filter_map(|key| live(key).map(|v| (key.into(), v))),
            );
        }
        env.extend(
            additions
                .into_iter()
                .map(|(key, value)| (key.into(), value.into())),
        );
        if self.detached {
            scrub_detached(&mut env);
        } else {
            // The snapshot gets its own cohort and the current hold's
            // capability at its spawn, as any ordinary child does, over what
            // the record carried, a Cargo `[env]` override included. The
            // build and probe instead share one frozen cohort: they are one
            // Cargo transaction, and a crate reading the cohort through
            // `env!` would see a changed input and refuse the probe.
            env.stamp_at_spawn();
        }
        env
    }

    /// An explicit value for a peer plan, such as a serve's carrier token or
    /// a stack member's env addition.
    pub(crate) fn set(&mut self, name: impl Into<OsString>, value: impl Into<OsString>) {
        self.env.insert(name.into(), value.into());
    }

    /// Drop each of `names`: another stack member's private variables
    /// (`[stack.NAME.MEMBER] env_private`).
    pub(crate) fn remove_all<'a>(&mut self, names: impl IntoIterator<Item = &'a String>) {
        for name in names {
            self.env.remove(OsStr::new(name));
        }
    }
}

fn scrub_detached(env: &mut FullEnv) {
    for key in detached_keys().chain(JOBSERVER_KEYS) {
        env.remove(OsStr::new(key));
    }
}

/// One verified snapshot and the environment cargo computed for it.
/// The command hold serializes brokkr's snapshot writers. Execution uses
/// the published path, which programs can observe in argv and procfs.
#[derive(Debug, Clone)]
pub(crate) struct Program {
    pub(crate) path: PathBuf,
    pub(crate) env: FrozenEnv,
}

#[derive(Debug)]
pub(crate) struct Probe {
    console: ConsoleSession,
    record: PathBuf,
    config_arg: String,
}

/// The probe record namespace, also used for crash recovery.
const PROBES_DIR: &str = "probes";

impl Probe {
    pub(crate) fn prepare(
        console: &ConsoleSession,
        _hold: &crate::lockfile::LockGuard,
        root: &Path,
        env: &FullEnv,
        inline_rustflags: bool,
    ) -> Result<Self, DevError> {
        let (triple, string) = direct_runner(super::runner::preflight_with_rustflags_config(
            console,
            root,
            crate::rustflags::EffectiveEnv::full(env),
            inline_rustflags,
        )?)?;
        let helper = std::path::absolute(super::helper::path(console)?)?;
        let launch = crate::user_dirs::launch_dir().ok_or_else(|| {
            DevError::Config("cannot write a launch probe: $HOME is not set".into())
        })?;
        let base = std::path::absolute(launch.join(PROBES_DIR))?;
        std::fs::create_dir_all(&base)
            .map_err(|e| DevError::io_at("cannot create launch probe directory", &base, e))?;
        // A random name the helper creates exclusively. Drop unlinks it
        // unconditionally, so it must never name another probe's record.
        let id = brokkr_lock::RunToken::try_mint()?;
        let record = base.join(format!("{}.probe", id.as_str()));
        // The runner setting is TOML text. runner_config checks the helper
        // and probe paths at that boundary. The receipt itself carries bytes.
        let config_arg =
            super::runner_config(&triple, &helper, protocol::PROBE_MODE, &record, string)?;
        Ok(Self {
            console: console.clone(),
            record,
            config_arg,
        })
    }

    pub(crate) fn config_args(&self) -> [String; 2] {
        ["--config".into(), self.config_arg.clone()]
    }

    pub(crate) fn finish(
        &self,
        stdout: &[u8],
        built: &Path,
        snapshot: &Path,
    ) -> Result<FrozenEnv, DevError> {
        require_fresh(stdout)?;
        let bytes = read_env_file(&self.record).map_err(|error| {
            DevError::io_at("cannot read Cargo launch probe record", &self.record, error)
        })?;
        let record = Record::parse(&bytes).map_err(|why| {
            DevError::Refused(format!(
                "malformed cargo launch probe record {}: {why}",
                crate::output::path(&self.record)
            ))
        })?;
        verify_executable(&record, built, snapshot)?;
        Ok(FrozenEnv::from_record(record.env))
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let console = &self.console;
        super::remove_launch_file(console, &self.record);
    }
}

fn direct_runner(preflight: Preflight) -> Result<(String, bool), DevError> {
    match preflight {
        Preflight::Ready {
            triple,
            runner,
            string,
        } if runner.is_empty() => Ok((triple, string)),
        Preflight::Ready { runner, .. } => Err(DevError::Refused(format!(
            "a probed launch requires direct execution, but cargo config selects runner {runner:?}"
        ))),
        Preflight::Blocked(why) => Err(DevError::Refused(format!(
            "cannot install the cargo launch probe: {why}"
        ))),
    }
}

struct Record {
    cwd: PathBuf,
    exe: PathBuf,
    identity: protocol::ProbeIdentity,
    env: FullEnv,
}

impl Record {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let mut tokens =
            protocol::tokens(bytes, protocol::PROBE_MAGIC).map_err(|error| match error {
                protocol::RecordError::Magic => "invalid magic at byte 0".to_owned(),
                protocol::RecordError::Truncated => {
                    format!("missing terminating NUL at byte {}", bytes.len())
                }
            })?;
        let mut path = |tag: &[u8], field: usize| {
            let expected = String::from_utf8_lossy(tag);
            if tokens.next() != Some(tag) {
                return Err(format!("field {field}: expected {expected}"));
            }
            let value = tokens
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("field {field}: missing {expected} path"))?;
            Ok(PathBuf::from(OsStr::from_bytes(value)))
        };
        let cwd = path(protocol::CWD, 1)?;
        if !cwd.is_absolute() {
            return Err("field 1: cwd must be absolute".into());
        }
        let exe = path(protocol::EXE, 2)?;
        if tokens.next() != Some(protocol::PROBE_IDENTITY) {
            return Err("field 3: expected identity".into());
        }
        let identity = tokens
            .next()
            .and_then(protocol::ProbeIdentity::decode)
            .ok_or("field 3: invalid executable identity")?;
        let mut env = FullEnv::new();
        let mut field = 4;
        loop {
            let tag = tokens.next().ok_or("missing probe terminator")?;
            if tag == protocol::PROBE_END {
                if tokens.next().is_some() {
                    return Err("data after probe terminator".into());
                }
                break;
            }
            if tag != protocol::ENV {
                return Err(format!(
                    "field {field}: expected env, got {:?}",
                    String::from_utf8_lossy(tag)
                ));
            }
            let value = tokens
                .next()
                .ok_or_else(|| format!("field {field}: missing env value"))?;
            insert_entry(&mut env, value)
                .ok_or_else(|| format!("field {field}: invalid or repeated env assignment"))?;
            field += 1;
        }
        Ok(Self {
            cwd,
            exe,
            identity,
            env,
        })
    }
}

fn insert_entry(env: &mut FullEnv, entry: &[u8]) -> Option<()> {
    let (key, value) = protocol::split_env_assignment(entry)?;
    let key = OsStr::from_bytes(key);
    let value = OsStr::from_bytes(value);
    env.insert(key.to_owned(), value.to_owned())
        .is_none()
        .then_some(())
}

fn require_fresh(stdout: &[u8]) -> Result<(), DevError> {
    let mut artifact = false;
    for (index, line) in String::from_utf8_lossy(stdout).lines().enumerate() {
        let record =
            crate::cargo_json::parse_cargo_json_line(line, index + 1).map_err(DevError::Build)?;
        let Some(record) = record else { continue };
        if record["reason"] == "compiler-artifact" {
            artifact = true;
            if record["fresh"].as_bool() != Some(true) {
                return Err(DevError::Refused(format!(
                    "Cargo rebuilt {} during the launch probe after the build finished, \
                     probably because its sources changed in the meantime. Rerun the command.",
                    record["target"]["name"]
                        .as_str()
                        .unwrap_or("an unnamed target")
                )));
            }
        }
    }
    if !artifact {
        return Err(DevError::Refused(
            "cargo launch probe reported no compiler artifacts".into(),
        ));
    }
    Ok(())
}

fn verify_executable(record: &Record, built: &Path, snapshot: &Path) -> Result<(), DevError> {
    // Cargo may recreate the uplifted executable during a fresh run. Compare
    // its identity at runner handoff with what the build path names now.
    let probed = record.cwd.join(&record.exe);
    let refused = |why: &str| {
        DevError::Refused(format!(
            "cargo's launch probe {why} (probe {}, build {}, snapshot {})",
            crate::output::path(&probed),
            crate::output::path(built),
            crate::output::path(snapshot),
        ))
    };
    let open = |path: &Path, flags| {
        std::fs::File::options()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .and_then(|file| file.metadata().map(|meta| (file, meta)))
            .map_err(|error| DevError::io_at("cannot inspect launch probe executable", path, error))
    };
    // O_PATH keeps the build-side check metadata-only. Nonblocking reads
    // let a FIFO replacement fail the regular-file check without waiting.
    let (_built_file, built_meta) = open(built, libc::O_PATH)?;
    if !built_meta.is_file()
        || (record.identity.device, record.identity.inode) != (built_meta.dev(), built_meta.ino())
    {
        return Err(refused("selected a different file from the build"));
    }
    let (mut snapshot_file, snapshot_meta) = open(snapshot, libc::O_NONBLOCK)?;
    if !snapshot_meta.is_file() {
        return Err(refused("expected a regular snapshot file"));
    }
    let mut hash = protocol::sha256::Sha256State::new();
    let mut remaining = snapshot_meta.len();
    let mut buf = [0; 8192];
    let read_failed = |error| DevError::io_at("cannot read launch probe snapshot", snapshot, error);
    while remaining > 0 {
        let count = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        snapshot_file
            .read_exact(&mut buf[..count])
            .map_err(read_failed)?;
        hash.update(&buf[..count]);
        remaining -= u64::try_from(count).unwrap_or(u64::MAX);
    }
    let stamp = |meta: &std::fs::Metadata| {
        (
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        )
    };
    if stamp(&snapshot_meta) != stamp(&snapshot_file.metadata().map_err(read_failed)?) {
        return Err(refused("found the snapshot changed while being read"));
    }
    if hash.finish() != record.identity.digest {
        return Err(refused("selected bytes different from the snapshot"));
    }
    Ok(())
}

/// Save the composed server launch map privately before publishing a serve.
/// The detached supervisor uses this map as its entire child environment.
pub(crate) fn save_env(path: &Path, env: &FullEnv) -> Result<(), DevError> {
    write_private(path, &encode_env(env)?)
}

/// The most a probe record or saved launch environment may hold. A default
/// 8 MiB stack gives execve a 2 MiB budget for arguments and environment, so
/// this leaves room for a composed map while bounding what a read buffers.
const ENV_FILE_LIMIT: u64 = 16 << 20;

/// Read a probe record or saved environment: a regular file, never waited on
/// as a FIFO, within [`ENV_FILE_LIMIT`].
fn read_env_file(path: &Path) -> std::io::Result<Vec<u8>> {
    crate::fs_probe::read_regular(path, crate::fs_probe::LeafSymlinks::Follow, ENV_FILE_LIMIT)?
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "expected a regular file")
        })
}

pub(crate) fn load_env(path: &Path) -> Result<FullEnv, DevError> {
    let bytes = read_env_file(path)
        .map_err(|error| DevError::io_at("cannot read saved launch environment", path, error))?;
    decode_env(&bytes)
        .ok_or_else(|| DevError::Refused("the saved launch environment is malformed".into()))
}

fn encode_env(env: &FullEnv) -> Result<Vec<u8>, DevError> {
    let mut bytes = ENV_MAGIC.to_vec();
    for (key, value) in env {
        let (key, value) = (key.as_bytes(), value.as_bytes());
        if !protocol::valid_env_key(key) || key.contains(&0) || value.contains(&0) {
            return Err(DevError::Refused(
                "the launch environment has an invalid entry".into(),
            ));
        }
        let entry = key.len() as u64 + value.len() as u64 + 2;
        if bytes.len() as u64 + entry > ENV_FILE_LIMIT {
            return Err(DevError::Refused(format!(
                "the launch environment exceeds the {ENV_FILE_LIMIT}-byte limit"
            )));
        }
        bytes.extend_from_slice(key);
        bytes.push(b'=');
        bytes.extend_from_slice(value);
        bytes.push(0);
    }
    Ok(bytes)
}

fn decode_env(bytes: &[u8]) -> Option<FullEnv> {
    let mut env = FullEnv::new();
    for entry in protocol::tokens(bytes, ENV_MAGIC).ok()? {
        insert_entry(&mut env, entry)?;
    }
    Some(env)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), DevError> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| DevError::io_at("cannot create private launch file", path, e))?
        .write_all(bytes)
        .map_err(|e| DevError::io_at("cannot write private launch file", path, e))?;
    Ok(())
}

pub(crate) fn peer_additions(launcher: &Path, artifact: &Path) -> [(OsString, OsString); 2] {
    [
        (WITH_EXE_ENV.into(), launcher.as_os_str().to_owned()),
        (WITH_ARTIFACT_ENV.into(), artifact.as_os_str().to_owned()),
    ]
}

/// `base` is the exact environment the outer program starts with: the peer
/// launcher applies what its caller changed relative to it over the peer's
/// own record.
fn peer_plan(snapshot: &Path, env: &FrozenEnv, base: &FullEnv) -> Result<Vec<u8>, DevError> {
    let pairs = |env: &FullEnv| {
        env.iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    };
    super::encode(&super::PeerPlan {
        exe: std::path::absolute(snapshot)?,
        base: pairs(base),
        sets: pairs(&env.env),
    })
}

/// Where the peer launcher in `dir` lives, known before it is installed so
/// the outer program's environment, which names it, can be its plan's base.
pub(crate) fn peer_launcher_path(dir: &Path) -> PathBuf {
    dir.join(protocol::PEER_NAME)
}

/// Install a peer launcher in `dir`, a private directory belonging to this
/// launch, at [`peer_launcher_path`]. `base` is the outer program's starting
/// environment.
pub(crate) fn place_peer(
    console: &ConsoleSession,
    program: &Program,
    dir: &Path,
    base: &FullEnv,
) -> Result<(), DevError> {
    let helper = super::helper::path(console)?;
    let plan = peer_plan(&program.path, &program.env, base)?;
    std::fs::create_dir_all(dir)
        .map_err(|e| DevError::io_at("cannot create peer launch directory", dir, e))?;
    let launcher = peer_launcher_path(dir);
    write_private(
        &super::with_suffix(&launcher, protocol::PEER_PLAN_SUFFIX),
        &plan,
    )?;
    std::fs::copy(helper, &launcher)
        .map_err(|e| DevError::io_at("cannot copy peer launcher to", &launcher, e))?;
    Ok(())
}

pub(crate) fn peer_directory(snapshot: &Path) -> Result<PathBuf, DevError> {
    let parent = snapshot
        .parent()
        .ok_or_else(|| DevError::Internal("a peer snapshot has no directory".into()))?;
    let dir = parent.join(protocol::PEER_DIR);
    Ok(if dir == snapshot {
        parent.join(protocol::PEER_ALTERNATE_DIR)
    } else {
        dir
    })
}

/// A fresh hold can recover foreground launchers here from any project.
const FOREGROUND_PEERS_DIR: &str = "peers";

pub(super) fn scan_leftovers(scan: &mut Scan<'_>, launch: &Location) {
    scan.matching(&launch.join(PROBES_DIR), Candidate::Leftover, |_, kind| {
        kind.is_file()
    });
    scan.matching(
        &launch.join(FOREGROUND_PEERS_DIR),
        Candidate::Leftover,
        |name, kind| kind.is_dir() && brokkr_lock::RunToken::parse(name).is_some(),
    );
}

/// Earlier foreground launches put their launcher beside the snapshot. A
/// snapshot executable can have either of these names and remains in place.
pub(crate) fn scan_snapshot_peers(scan: &mut Scan<'_>, snapshot: &Location) {
    scan.named_directories(
        snapshot,
        &[protocol::PEER_DIR, protocol::PEER_ALTERNATE_DIR],
    );
}

/// A foreground run's peer plan belongs to that run and is removed on exit.
pub(crate) struct PeerLauncher {
    console: ConsoleSession,
    dir: PathBuf,
    pub(crate) path: PathBuf,
}

impl PeerLauncher {
    /// Reserve the launcher's private directory; [`Self::install`] writes it.
    pub(crate) fn new(console: &ConsoleSession) -> Result<Self, DevError> {
        let launch = crate::user_dirs::launch_dir().ok_or_else(|| {
            DevError::Config("cannot write a peer launcher: $HOME is not set".into())
        })?;
        let base = std::path::absolute(launch.join(FOREGROUND_PEERS_DIR))?;
        crate::runnables::ensure_cache_dir(&base)?;
        let id = brokkr_lock::RunToken::try_mint()?;
        let dir = base.join(id.as_str());
        std::fs::create_dir(&dir)
            .map_err(|e| DevError::io_at("cannot create peer launch directory", &dir, e))?;
        let path = peer_launcher_path(&dir);
        Ok(Self {
            console: console.clone(),
            dir,
            path,
        })
    }

    /// Write the plan and the launcher, `base` being the outer program's
    /// exact starting environment.
    pub(crate) fn install(
        &self,
        console: &ConsoleSession,
        program: &Program,
        base: &FullEnv,
    ) -> Result<(), DevError> {
        place_peer(console, program, &self.dir, base)
    }
}

impl Drop for PeerLauncher {
    fn drop(&mut self) {
        let console = &self.console;
        if let Err(error) = std::fs::remove_dir_all(&self.dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            console.warn(&format!("could not remove peer launch plan: {error}"));
        }
    }
}

#[cfg(test)]
pub(crate) fn test_env() -> FrozenEnv {
    FrozenEnv::from_record(FullEnv::new())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::ffi::OsStringExt as _;

    #[test]
    fn probe_preserves_os_bytes_and_resolves_relative_exe() {
        let identity = protocol::ProbeIdentity {
            device: 9,
            inode: 42,
            digest: [23; 32],
        };
        let bytes = [
            b"brokkr-launch-probe-v3\0cwd\0/root/\xff\0exe\0target/a\0identity\0".as_slice(),
            &identity.encode(),
            b"\0env\0K\xff=v\xff=2\0env\0EMPTY=\0end\0",
        ]
        .concat();
        for end in 0..bytes.len() {
            assert!(Record::parse(&bytes[..end]).is_err());
        }
        let body = bytes.strip_suffix(b"end\0").unwrap();
        assert!(Record::parse(&[bytes.as_slice(), b"end\0"].concat()).is_err());
        let record = Record::parse(&bytes).unwrap();
        assert_eq!(
            record.cwd.join(record.exe).as_os_str().as_bytes(),
            b"/root/\xff/target/a"
        );
        assert_eq!(
            record.env[OsStr::from_bytes(b"K\xff")].as_bytes(),
            b"v\xff=2"
        );
        assert_eq!(record.identity.device, identity.device);
        assert_eq!(record.identity.inode, identity.inode);
        assert_eq!(record.identity.digest, identity.digest);
        assert!(record.env[OsStr::new("EMPTY")].is_empty());
        assert_eq!(
            Record::parse(&bytes[..bytes.len() - 1]).err(),
            Some(format!(
                "missing terminating NUL at byte {}",
                bytes.len() - 1
            ))
        );
        for (invalid, reason) in [
            (
                b"env\0EMPTY=2\0".as_slice(),
                "invalid or repeated env assignment",
            ),
            (b"env\0=x\0", "invalid or repeated env assignment"),
            (b"env\0BAD\0", "invalid or repeated env assignment"),
            (b"env\0", "missing env value"),
            (b"bad\0x\0", "expected env, got \"bad\""),
        ] {
            assert_eq!(
                Record::parse(&[body, invalid].concat()).err(),
                Some(format!("field 6: {reason}"))
            );
        }
        assert_eq!(
            Record::parse(b"brokkr-launch-probe-v3\0cwd\0relative\0exe\0a\0")
                .err()
                .as_deref(),
            Some("field 1: cwd must be absolute")
        );
        assert_eq!(
            Record::parse(b"brokkr-launch-probe-v3\0cwd\0/root\0")
                .err()
                .as_deref(),
            Some("field 2: expected exe")
        );
    }

    #[cfg(launch_helper)]
    #[test]
    fn the_embedded_helper_writes_a_decodable_probe_record() {
        let root = crate::test_scratch::SCRATCH
            .dir("launch", "probe-round-trip")
            .canonicalize()
            .unwrap();
        let helper = root.join("brokkr-launch");
        super::super::write_test_helper(&helper).unwrap();
        let record = root.join("record.probe");
        let exe = OsStr::from_bytes(b"target/\xff");
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join(exe), b"probe executable").unwrap();
        let key = OsStr::from_bytes(b"K\xff");
        let value = OsStr::from_bytes(b"a\xff=b");
        let output = std::process::Command::new(&helper)
            .current_dir(&root)
            .env_clear()
            .env(key, value)
            .env("EMPTY", "")
            .arg("--probe")
            .arg(&record)
            .arg(exe)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let record = Record::parse(&std::fs::read(record).unwrap()).unwrap();
        assert_eq!(record.cwd, root);
        assert_eq!(record.exe, Path::new(exe));
        verify_executable(&record, &root.join(exe), &root.join(exe)).unwrap();
        assert_eq!(
            record.env,
            FullEnv::from([
                (key.to_owned(), value.to_owned()),
                ("EMPTY".into(), "".into()),
            ])
        );
    }

    #[test]
    fn every_artifact_must_be_fresh() {
        let fresh = b"{\"reason\":\"compiler-artifact\",\"fresh\":true}\n";
        assert!(require_fresh(&[fresh.as_slice(), fresh].concat()).is_ok());
        for other in [
            b"{\"reason\":\"compiler-artifact\",\"fresh\":false}\n".as_slice(),
            b"{\"reason\":\"compiler-artifact\"}\n",
            b"{\"reason\":\"compiler-artifact\",\"fresh\":\"true\"}\n",
            b"{\"reason\":\"compiler-artifact\",broken\n",
        ] {
            assert!(require_fresh(&[fresh.as_slice(), other].concat()).is_err());
        }
        assert!(require_fresh(b"{\"reason\":\"build-finished\",\"success\":true}\n").is_err());
    }

    #[test]
    fn same_file_and_same_snapshot_bytes_are_both_required() {
        let dir = crate::test_scratch::SCRATCH.dir("launch", "probe-executable");
        let built = dir.join("built");
        let alias = dir.join("alias");
        let snapshot = dir.join("snapshot");
        std::fs::write(&built, b"same").unwrap();
        std::fs::hard_link(&built, &alias).unwrap();
        std::fs::copy(&built, &snapshot).unwrap();
        let meta = std::fs::metadata(&alias).unwrap();
        let mut hash = protocol::sha256::Sha256State::new();
        hash.update(b"same");
        let record = Record {
            cwd: dir.clone(),
            exe: alias,
            identity: protocol::ProbeIdentity {
                device: meta.dev(),
                inode: meta.ino(),
                digest: hash.finish(),
            },
            env: FullEnv::new(),
        };
        assert!(verify_executable(&record, &built, &snapshot).is_ok());
        assert!(verify_executable(&record, &snapshot, &snapshot).is_err());
        std::fs::write(&snapshot, b"diff").unwrap();
        assert!(verify_executable(&record, &built, &snapshot).is_err());
        std::fs::write(&snapshot, b"same plus").unwrap();
        assert!(verify_executable(&record, &built, &snapshot).is_err());
    }

    #[test]
    fn a_missing_or_malformed_probe_names_the_record_even_when_cargo_reports_fresh() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("launch", "missing-probe");
        let probe = Probe {
            console: console.clone(),
            record: dir.join("unwritten"),
            config_arg: String::new(),
        };
        let fresh = b"{\"reason\":\"compiler-artifact\",\"fresh\":true}\n";
        let finish = || probe.finish(fresh, &dir.join("built"), &dir.join("snapshot"));
        assert!(matches!(
            finish(),
            Err(DevError::IoContext { action, path: Some(path), source })
                if action == "cannot read Cargo launch probe record"
                    && path == probe.record
                    && source.raw_os_error() == Some(libc::ENOENT)
        ));
        std::fs::write(&probe.record, b"brokkr-launch-probe-v3\0cwd\0/root\0").unwrap();
        assert!(matches!(finish(), Err(DevError::Refused(reason))
            if reason.contains("unwritten") && reason.contains("field 2: expected exe")));
    }

    /// A served program outlives the hold its probe ran under, so the hold's
    /// capability and cohort, which the probe recorded, must not reach it.
    #[test]
    fn a_detached_record_carries_nothing_of_the_hold() {
        use brokkr_child_env::{
            CAPABILITY_ENV, EXEC_ENV, HARNESS_ARTEFACT_DIR_ENV, HOLD_CWD_ENV, HOLD_HOME_ENV,
            LEASE_MARKER_ENV, MARKER_FIFO_ENV, RUSTC_INFO_CACHE_ENV, TEST_RUN_ENV,
        };

        let dropped = [
            (CAPABILITY_ENV, "nonce"),
            (HOLD_HOME_ENV, "state"),
            (HOLD_CWD_ENV, "/work"),
            (EXEC_ENV, "cohort"),
            (TEST_RUN_ENV, "token"),
            (LEASE_MARKER_ENV, "1"),
            (MARKER_FIFO_ENV, "/fifo"),
            (HARNESS_ARTEFACT_DIR_ENV, ""),
        ];
        let mut frozen = FrozenEnv::from_record(
            dropped
                .into_iter()
                .chain([("CARGO_PKG_NAME", "app"), (RUSTC_INFO_CACHE_ENV, "0")])
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        );
        frozen.detach();
        // Neither the live jobserver nor an addition brings a dropped key back.
        let env = frozen.compose(
            |_| Some("live jobs".into()),
            [(EXEC_ENV, "added"), ("MAKEFLAGS", "added")],
        );
        for (key, _) in dropped {
            assert!(!env.contains_key(OsStr::new(key)), "{key} survived");
        }
        for key in JOBSERVER_KEYS {
            assert!(!env.contains_key(OsStr::new(key)), "{key} survived");
        }
        assert_eq!(
            env.get(OsStr::new("CARGO_PKG_NAME"))
                .map(OsString::as_os_str),
            Some(OsStr::new("app"))
        );
        assert_eq!(
            env.get(OsStr::new(RUSTC_INFO_CACHE_ENV))
                .map(OsString::as_os_str),
            Some(OsStr::new("0")),
        );
    }

    #[test]
    fn only_live_jobserver_keys_and_explicit_additions_join_the_record() {
        let frozen = FrozenEnv::from_record(FullEnv::from([
            ("LD_LIBRARY_PATH".into(), "/cargo:/original".into()),
            ("NATIVE".into(), OsString::from_vec(vec![0xff])),
            ("MAKEFLAGS".into(), "cargo's makeflags".into()),
            ("MFLAGS".into(), "cargo's mflags".into()),
            ("CARGO_MAKEFLAGS".into(), "cargo's jobserver".into()),
        ]));
        let live = |key| match key {
            "MAKEFLAGS" => Some("live".into()),
            "CARGO_MAKEFLAGS" => Some("live cargo".into()),
            _ => None,
        };
        let env = frozen.compose(
            live,
            [
                ("LD_LIBRARY_PATH", "/call"),
                ("CARGO_MAKEFLAGS", "explicit"),
            ],
        );
        assert_eq!(
            env,
            FullEnv::from([
                ("LD_LIBRARY_PATH".into(), "/call".into()),
                ("NATIVE".into(), OsString::from_vec(vec![0xff])),
                ("MAKEFLAGS".into(), "live".into()),
                ("CARGO_MAKEFLAGS".into(), "explicit".into()),
            ])
        );
    }

    #[test]
    fn peer_plan_merges_over_the_outer_base_keeping_jobserver_and_pinning_ownership() {
        let frozen = FrozenEnv::from_record(FullEnv::from([(
            "NATIVE".into(),
            OsString::from_vec(vec![0xff]),
        )]));
        let base = FullEnv::from([("OUTER".into(), "o".into())]);
        let expected = b"brokkr-launch-plan-v1\0exe\0/snapshot/peer\0env\0merge\0\
            keep\0MAKEFLAGS\0keep\0MFLAGS\0keep\0CARGO_MAKEFLAGS\0\
            pin\0BROKKR_HOLD_NONCE\0pin\0BROKKR_HOLD_HOME\0pin\0BROKKR_HOLD_CWD\0\
            pin\0BROKKR_EXEC\0pin\0BROKKR_TEST_RUN\0\
            pin\0BROKKR_COMPILE_LEASE\0pin\0BROKKR_MARKER_FIFO\0pin\0BROKKR_SERVE\0\
            pin\0BROKKR_STACK_OP\0pin\0BROKKR_HARNESS_ARTEFACT_DIR\0base\0OUTER=o\0set\0NATIVE=\xff\0";
        assert_eq!(
            peer_plan(Path::new("/snapshot/peer"), &frozen, &base).unwrap(),
            expected.as_slice()
        );
    }

    /// The real helper in peer mode, launching `env` to print what it got:
    /// the caller's changes over the outer base win, untouched keys fall to
    /// the peer's record, jobserver keys come from the caller and ownership
    /// keys from the record.
    #[cfg(launch_helper)]
    #[test]
    fn the_peer_launcher_applies_the_callers_changes_over_the_record() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("launch", "peer-merge");
        let pairs = |list: &[(&str, &str)]| -> FullEnv {
            list.iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect()
        };
        let program = Program {
            path: "/usr/bin/env".into(),
            env: FrozenEnv::from_record(pairs(&[
                ("UNTOUCHED", "record"),
                ("CHANGED", "record"),
                ("DROPPED", "record"),
                ("PEER_ONLY", "record"),
                ("BROKKR_SERVE", "peer token"),
            ])),
        };
        let base = pairs(&[
            ("UNTOUCHED", "outer"),
            ("CHANGED", "outer"),
            ("DROPPED", "outer"),
            ("OUTER_ONLY", "outer"),
            ("BROKKR_SERVE", "outer token"),
            ("MAKEFLAGS", "outer jobs"),
            ("BROKKR_WITH_EXE", "/launcher"),
        ]);
        place_peer(console, &program, &dir, &base).unwrap();
        let live = pairs(&[
            ("UNTOUCHED", "outer"),
            ("CHANGED", "caller"),
            ("OUTER_ONLY", "outer"),
            ("NEW", "caller"),
            ("BROKKR_SERVE", "forged"),
            ("BROKKR_EXEC", "forged"),
            ("MAKEFLAGS", "live jobs"),
            ("BROKKR_WITH_EXE", "/launcher"),
        ]);
        let out = std::process::Command::new(peer_launcher_path(&dir))
            .env_clear()
            .envs(&live)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut got: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        got.sort();
        assert_eq!(
            got,
            [
                "BROKKR_SERVE=peer token",
                "CHANGED=caller",
                "MAKEFLAGS=live jobs",
                "NEW=caller",
                "PEER_ONLY=record",
                "UNTOUCHED=record",
            ]
        );
    }

    #[test]
    fn saved_environment_round_trips_empty_and_non_utf8_values() {
        let env = FullEnv::from([
            (OsString::from_vec(vec![0xff]), "a=b".into()),
            ("EMPTY".into(), "".into()),
        ]);
        let encoded = encode_env(&env).unwrap();
        assert_eq!(decode_env(&encoded), Some(env));
        assert!(decode_env(&encoded[..encoded.len() - 1]).is_none());
        assert!(decode_env(&[ENV_MAGIC, b"X=1\0X=2\0"].concat()).is_none());
        assert_eq!(decode_env(ENV_MAGIC), Some(FullEnv::new()));
    }

    #[test]
    fn direct_launch_refuses_wrappers_and_blocked_preflight() {
        let ready = |runner| Preflight::Ready {
            triple: "triple".into(),
            runner,
            string: true,
        };
        assert_eq!(
            direct_runner(ready(vec![])).unwrap(),
            ("triple".into(), true)
        );
        assert!(direct_runner(ready(vec!["wrapper".into()])).is_err());
        assert!(direct_runner(Preflight::Blocked("config".into())).is_err());
    }
}
