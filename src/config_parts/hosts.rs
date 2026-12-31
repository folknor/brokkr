//! Hostname sections: the host schema, its datasets and their validation,
//! which section the running host selects, and the paths it resolves to.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::de;
use serde::{Deserialize, Deserializer};

use super::DevConfig;
use super::keys::is_host_key;
use crate::datasets::registry::{BASE_SNAPSHOT, FileKind, RegisteredFile, SNAPSHOT, SequenceKey};
use crate::datasets::{Bbox, ElementIdList};
use crate::error::DevError;
pub(crate) use crate::host::hostname::hostname;
use crate::preflight::{FileDigest, TreeDigestVersion, Xxh128};

/// Decode every hostname section and validate its datasets. A retired
/// dataset key is refused first, naming its remedy, before any host schema
/// could report it as merely unknown.
pub(super) fn parse(table: &toml::Table) -> Result<HashMap<String, HostConfig>, DevError> {
    refuse_retired_sha256(table)?;
    let hosts = parse_hosts(table)?;
    validate_datasets(&hosts)?;
    Ok(hosts)
}

/// Whether `value` decodes as a non-empty host section: how the key grammar
/// lets a legacy `[program]` host keep its precedence.
pub(super) fn is_host_section(key: &str, value: &toml::Value) -> bool {
    parse_host_config(key, value).is_ok()
}

/// A single PBF file entry (one variant like raw, indexed, altw).
///
/// `locations_on_ways` and `force_sorted` are assertions about *this file*:
/// one says the PBF carries node coordinates embedded in ways, the other that
/// its nodes are monotonic. brokkr reads neither; elivagar's own tools read
/// them from the composed config.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub struct PbfEntry {
    pub file: String,
    pub xxhash: Option<FileDigest>,
    pub seq: Option<u64>,
    #[serde(default)]
    pub locations_on_ways: bool,
    #[serde(default)]
    pub force_sorted: bool,
    /// Load-time validation for the retired built-in corpus. Retain the
    /// schema and its verdict checks for existing composed configs.
    #[serde(default)]
    pub expect: PbfExpect,
}

/// A `check` verdict a file is expected to give.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckVerdict {
    /// The check passes: exit 0.
    Clean,
    /// The check reports violations: exit 1.
    Violations,
}

/// A `diff` verdict a pair of inputs is expected to give.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffVerdict {
    /// No differences: exit 0.
    Same,
    /// Differences found: exit 1.
    Differs,
}

/// `[..pbf.<variant>.expect]` validates legacy per-file verdicts on load.
/// Include composition keeps them when only `file` is overridden.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
#[allow(dead_code)]
pub struct PbfExpect {
    /// Covers `check-refs` without `--check-relations` only: a relation
    /// check can find violations on a file whose way refs are clean.
    pub check_refs: Option<CheckVerdict>,
    /// Covers `check-refs --check-relations`.
    pub check_refs_relations: Option<CheckVerdict>,
    /// Covers `check-ids` with and without `--full`.
    pub check_ids: Option<CheckVerdict>,
    pub check_index: Option<CheckVerdict>,
    /// Covers `check-locations` without `--agreement` only.
    pub check_locations: Option<CheckVerdict>,
    /// Covers `check-locations --agreement`: a file clean under the plain
    /// check can still fail agreement.
    pub check_locations_agreement: Option<CheckVerdict>,
    /// `diff` of this file against itself with the OSC of that sequence
    /// applied, keyed by the OSC sequence in the same snapshot's `osc` table.
    #[serde(default)]
    pub diff: BTreeMap<String, DiffVerdict>,
}

/// An unordered pair of PBF file digests, stored smaller first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DigestPair(FileDigest, FileDigest);

impl DigestPair {
    pub fn new(a: FileDigest, b: FileDigest) -> Self {
        if a <= b { Self(a, b) } else { Self(b, a) }
    }
}

impl std::fmt::Display for DigestPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}+{}", self.0, self.1)
    }
}

impl FromStr for DigestPair {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (a, b) = s.split_once('+').ok_or_else(|| {
            format!("'{s}' is not a digest pair: write two XXH128 digests joined by '+'")
        })?;
        let a: FileDigest = a.parse().map_err(|e| format!("'{s}': {e}"))?;
        let b: FileDigest = b.parse().map_err(|e| format!("'{s}': {e}"))?;
        Ok(Self::new(a, b))
    }
}

/// `[..datasets.<name>.expect]` validates legacy verdicts on load.
/// Each pair addresses two PBF files by content, independent of their names.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
#[allow(dead_code)]
pub struct DatasetExpect {
    /// `diff-snapshots` between the two files whose registered digests the
    /// key names, `"<xxhash>+<xxhash>"` in either order.
    #[serde(default, deserialize_with = "deserialize_pair_map")]
    pub diff_snapshots: BTreeMap<DigestPair, DiffVerdict>,
}

fn deserialize_pair_map<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<DigestPair, DiffVerdict>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = BTreeMap::<String, DiffVerdict>::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    for (key, verdict) in raw {
        let pair: DigestPair = key.parse().map_err(de::Error::custom)?;
        if out.insert(pair, verdict).is_some() {
            return Err(de::Error::custom(format!(
                "expect.diff-snapshots names the pair {pair} twice"
            )));
        }
    }
    Ok(out)
}

/// A historical snapshot of a dataset - a different point-in-time capture
/// of the same region, available in the script-bench resolved view.
///
/// Snapshots are NOT variants in the `pbf.raw` / `pbf.indexed` sense - those
/// are transforms of one PBF. A snapshot is a different PBF (e.g. a different
/// weekly planet dump). Each snapshot can carry its own pbf variants and its
/// own OSC chain anchored at its own replication seq.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub struct Snapshot {
    pub download_date: Option<String>,
    pub seq: Option<u64>,
    /// PBF variants keyed by name (e.g. "raw", "indexed").
    #[serde(default)]
    pub pbf: HashMap<String, PbfEntry>,
    /// OSC files keyed by sequence number, available in the resolved view.
    #[serde(default)]
    pub osc: HashMap<SequenceKey, RegisteredFile>,
}

/// A dataset with structured PBF variants, multiple OSC entries, and zero
/// or more historical snapshots.
///
/// The top-level `pbf` and `osc` tables are the dataset's "primary" snapshot
/// (referenced as `base` in dataset resolution). Additional
/// snapshots live under `snapshot.<key>` with their own pbf/osc tables.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub struct Dataset {
    pub origin: Option<String>,
    pub download_date: Option<String>,
    /// Validated longitude/latitude bounds in
    /// `lon_min,lat_min,lon_max,lat_max` order.
    pub bbox: Option<Bbox>,
    /// IDs a getid script bench requests. Parsed only to validate at load:
    /// no built-in command reads it, and the resolved view preserves the
    /// configured list for scripts.
    #[serde(default)]
    pub getid_ids: Option<ElementIdList>,
    /// IDs a getparents script bench requests. Parsed only to validate at
    /// load, like `getid_ids`.
    #[serde(default)]
    pub getparents_ids: Option<ElementIdList>,
    /// Retired: the ingested-store directory the retired nidhogg commands
    /// served and ingested into. Still accepted so a config that sets it
    /// loads; no built-in command reads it, and a script bench still sees it
    /// in the resolved view.
    pub data_dir: Option<String>,
    /// PBF variants keyed by name (e.g. "raw", "indexed", "altw").
    /// These are the variants of the dataset's primary (legacy / `base`) snapshot.
    #[serde(default)]
    pub pbf: HashMap<String, PbfEntry>,
    /// OSC files keyed by sequence number, anchored to the primary PBF.
    #[serde(default)]
    pub osc: HashMap<SequenceKey, RegisteredFile>,
    /// PMTiles archives keyed by variant name (e.g. "elivagar").
    #[serde(default)]
    pub pmtiles: HashMap<String, RegisteredFile>,
    /// GeoJSON extract regions keyed by name (pbfhogg): dataset-level like
    /// `bbox`, shared by every variant and snapshot.
    #[serde(default)]
    pub polygon: HashMap<String, RegisteredFile>,
    /// Additional historical snapshots keyed by snapshot name (e.g. a date
    /// like "20260411"). The reserved name "base" is rejected at parse time
    /// because it's the CLI sentinel for the legacy top-level data.
    #[serde(default)]
    pub snapshot: HashMap<String, Snapshot>,
    /// Load-time validation for the retired built-in pair expectations.
    #[serde(default)]
    pub expect: DatasetExpect,
    /// A plain out-of-git input: one path, one digest, no variant structure.
    ///
    /// The map-data fields above describe a dataset that HAS variants - a PBF
    /// in three forms, a run of OSC deltas anchored to it. A delivered archive
    /// has none of that: it is a path, and the only question worth asking is
    /// whether what is under it drifted since a row was recorded against it.
    ///
    /// May name a DIRECTORY. Deliveries frequently are one (a Databento
    /// delivery is two `.csv.zst` archives beside three JSON descriptors, and
    /// the consuming CLI takes the directory), and a pin that could only name
    /// one file inside it would leave the real input unpinned while reading as
    /// verified. See [`crate::preflight::digest::cached_path_digest`].
    ///
    /// This is not a substitute for the run's own content verification, which
    /// asks a different question - whether the data is what the ledger says.
    /// This asks whether the bytes moved under a recorded row.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Expected XXH128 digest of [`Dataset::path`], parsed as 32 hexadecimal
    /// digits. The runtime determines whether this digest covers a file or a
    /// directory tree from the path on disk.
    ///
    /// XXH128 is brokkr's standard content digest, NOT the SHA-256 that delivery
    /// manifests carry, so transcribing a manifest is not enough - register the
    /// digest brokkr reports. A second hash implementation would buy nothing
    /// against what this defends (drift, not tampering) and would forfeit the
    /// mtime cache that keeps a multi-gigabyte delivery from being re-read.
    ///
    /// Optional, because the digest has to be read off this machine before it
    /// can be registered: `brokkr env --hash` lists an entry without one and
    /// prints the digest computed from disk, ready to paste back.
    #[serde(default)]
    pub xxh128: Option<Xxh128>,
    /// Directory codec for the plain path. Bare pins use the legacy codec
    /// unless this dataset opts into another version.
    #[serde(default)]
    pub tree_digest: TreeDigestVersion,
}

impl DevConfig {
    /// Worktree retention for `hostname`, or the default.
    pub fn worktree_keep(&self, hostname: &str) -> usize {
        self.hosts
            .get(hostname)
            .and_then(|h| h.worktree_keep.map(std::num::NonZeroUsize::get))
            .unwrap_or(crate::worktree_record::DEFAULT_KEEP)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub struct HostConfig {
    pub data: Option<String>,
    pub scratch: Option<String>,
    /// elivagar's durable tilegen output store. The parser accepts it as
    /// host content, and the resolved view defaults it to `data/tilegen`.
    pub output: Option<String>,
    pub target: Option<String>,
    /// How many persistent `--commit` worktrees to keep for this project
    /// before the least-recently-used ones are evicted. Defaults to
    /// [`crate::worktree_record::DEFAULT_KEEP`]. Per host because the disk is a
    /// host property; per project because the store is - so the disk-wide total
    /// is this times the number of projects in play, which is why it is a
    /// growth damper rather than a bound.
    pub worktree_keep: Option<std::num::NonZeroUsize>,
    /// The most that brokkr's builds of every project may take together
    /// (`crate::build_store`). No limit when absent.
    pub build_budget: Option<ByteSize>,
    /// The share of a filesystem that brokkr keeps free by evicting builds.
    pub build_free_percent: Option<FreePercent>,
    /// Retired pbfhogg verify cache budget. Its presence counts toward a
    /// nonempty host and its value keeps the original byte-size validation.
    /// Script benches can still read the composed string.
    pub verify_reference_budget: Option<ByteSize>,
    /// A port for the project's own tools: nidhogg's read it from the
    /// composed config. No built-in command reads it; a script bench sees it
    /// in the resolved view.
    pub port: Option<u16>,
    pub drives: Option<DriveConfig>,
    /// Host features that script bench builds start with
    /// before adding their own requested features.
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub datasets: HashMap<String, Dataset>,
    /// `[<host>.tilegen.<name>]` blocks. elivagar's own tools read them, a
    /// script bench through the resolved view; brokkr keeps them as opaque
    /// tables so a host that declares one loads.
    #[serde(default)]
    pub tilegen: toml::Table,
}

/// A whole share of a filesystem, 0 to 90. Zero turns the floor off.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(try_from = "u8")]
pub struct FreePercent(u8);

impl FreePercent {
    pub(crate) fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for FreePercent {
    type Error = String;

    fn try_from(percent: u8) -> Result<Self, Self::Error> {
        if percent <= 90 {
            Ok(Self(percent))
        } else {
            Err(format!("expected a percentage from 0 to 90, got {percent}"))
        }
    }
}

/// The accepted syntax for a byte size: raw bytes or an
/// `M`/`G` (MiB/GiB) suffix. Validation retains the platform-size bound.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ByteSize(usize);

impl ByteSize {
    pub(crate) fn bytes(self) -> u64 {
        self.0 as u64
    }
}

impl std::str::FromStr for ByteSize {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        const MIB: usize = 1_024 * 1_024;

        let value = value.trim();
        let (digits, multiplier) = if let Some(digits) =
            value.strip_suffix('M').or_else(|| value.strip_suffix('m'))
        {
            (digits, MIB)
        } else if let Some(digits) = value.strip_suffix('G').or_else(|| value.strip_suffix('g')) {
            (digits, MIB * 1_024)
        } else {
            (value, 1)
        };
        let digits = digits
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("expected bytes, MiB (M), or GiB (G), got {value:?}"))?;
        digits
            .checked_mul(multiplier)
            .map(Self)
            .ok_or_else(|| format!("byte size overflows this platform: {value:?}"))
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;

        let value = String::deserialize(deserializer)?;
        value.parse().map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriveConfig {
    pub source: Option<String>,
    pub data: Option<String>,
    pub scratch: Option<String>,
    pub target: Option<String>,
}

#[allow(dead_code)]
pub struct ResolvedPaths {
    pub hostname: String,
    pub data_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub drives: Option<DriveConfig>,
    pub features: Vec<String>,
    pub datasets: HashMap<String, Dataset>,
}

/// Every other top-level table is a hostname section. The table shape is
/// ambiguous by design: hostnames are open-ended, so section-name typos are
/// caught by the host schema (and empty, no-op host sections are refused).
fn parse_hosts(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<HashMap<String, HostConfig>, DevError> {
    let mut out = HashMap::new();

    // The explicit namespace provides a spelling for hostnames that collide
    // with reserved section names such as `test`, `check` or `bin`.
    if let Some(value) = table.get("host") {
        let hosts = value
            .as_table()
            .ok_or_else(|| DevError::Config("[host] must be a table keyed by hostname".into()))?;
        if hosts.is_empty() {
            return Err(DevError::Config(
                "[host] is empty; add a hostname table or remove it.".into(),
            ));
        }
        for (key, value) in hosts {
            if !value.is_table() {
                return Err(DevError::Config(format!(
                    "[host.{key}] must be a host configuration table"
                )));
            }
            let section = format!("host.{key}");
            out.insert(key.clone(), parse_host_config(&section, value)?);
        }
    }

    for (key, value) in table {
        if !is_host_key(key, value) {
            continue;
        }
        if !value.is_table() {
            return Err(DevError::Config(format!(
                "unknown top-level key '{key}' in brokkr.toml; expected a hostname table"
            )));
        }
        if out.contains_key(key) {
            return Err(DevError::Config(format!(
                "host '{key}' is configured both as [{key}] and [host.{key}]; keep one spelling."
            )));
        }
        out.insert(key.clone(), parse_host_config(key, value)?);
    }
    Ok(out)
}

/// Select the raw host table and retain its key path for bench pin provenance.
/// Stored run configs can predate current validation. For those tables the
/// explicit namespace still wins, and other raw host fields stay available.
pub(crate) fn raw_host_section<'a>(
    composed: &'a toml::Table,
    hostname: &str,
) -> (Vec<String>, Option<&'a toml::Table>) {
    if let Some(section) = composed
        .get("host")
        .and_then(toml::Value::as_table)
        .and_then(|hosts| hosts.get(hostname))
        .and_then(toml::Value::as_table)
    {
        return (vec!["host".into(), hostname.to_owned()], Some(section));
    }
    let section = composed
        .get(hostname)
        .filter(|value| is_host_key(hostname, value))
        .and_then(toml::Value::as_table);
    (vec![hostname.to_owned()], section)
}

/// Judge one host section as a config load judges `[host.<name>]`: its
/// schema, then its datasets. How a contract test's synthetic host is held to
/// what a real one may declare.
pub(crate) fn check_host_section(name: &str, value: &toml::Value) -> Result<(), DevError> {
    let section = format!("host.{name}");
    let host = parse_host_config(&section, value)?;
    let hosts: HashMap<String, HostConfig> = std::iter::once((section, host)).collect();
    validate_datasets(&hosts)
}

fn parse_host_config(section: &str, value: &toml::Value) -> Result<HostConfig, DevError> {
    let hc: HostConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("{section}: {e}")))?;
    let drive_settings_present = hc.drives.as_ref().is_some_and(|drives| {
        drives.source.is_some()
            || drives.data.is_some()
            || drives.scratch.is_some()
            || drives.target.is_some()
    });
    // A retired verify_reference_budget still counts as host content after
    // typed validation above.
    if hc.data.is_none()
        && hc.scratch.is_none()
        && hc.output.is_none()
        && hc.target.is_none()
        && hc.worktree_keep.is_none()
        && hc.build_budget.is_none()
        && hc.build_free_percent.is_none()
        && hc.verify_reference_budget.is_none()
        && hc.port.is_none()
        && !drive_settings_present
        && hc.features.is_empty()
        && hc.datasets.is_empty()
        && hc.tilegen.is_empty()
    {
        return Err(DevError::Config(format!(
            "[{section}] is an empty host section; set at least one host option or remove it."
        )));
    }
    Ok(hc)
}

/// Give a migration remedy at the fields where a dataset takes a pin.
/// Dataset, snapshot and file-entry map keys are names, so inspect their
/// values for the retired field and let serde validate the rest.
fn refuse_retired_sha256(table: &toml::Table) -> Result<(), DevError> {
    fn refuse_pin(entry: &toml::Value, at: &str, pin: &str) -> Result<(), DevError> {
        if entry.get("sha256").is_some() {
            return Err(DevError::Config(format!(
                "{at}.sha256: the `sha256` key is retired. If the value is already a 32-hex \
                 XXH128 digest, rename the key to `{pin}`. Otherwise delete it, run \
                 `brokkr env --hash`, and use the computed XXH128 digest as `{pin}`."
            )));
        }
        Ok(())
    }

    fn refuse_file_pins(value: &toml::Value, at: &str, kinds: &[&str]) -> Result<(), DevError> {
        for kind in kinds {
            if let Some(entries) = value.get(*kind).and_then(toml::Value::as_table) {
                for (name, entry) in entries {
                    refuse_pin(entry, &format!("{at}.{kind}.{name}"), "xxhash")?;
                }
            }
        }
        Ok(())
    }

    let explicit = table
        .get("host")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .map(|(name, value)| (format!("host.{name}"), value));
    let legacy = table
        .iter()
        .filter(|(key, value)| is_host_key(key, value))
        .map(|(name, value)| (name.clone(), value));
    for (host, section) in explicit.chain(legacy) {
        if let Some(datasets) = section.get("datasets").and_then(toml::Value::as_table) {
            for (name, dataset) in datasets {
                let at = format!("{host}.datasets.{name}");
                refuse_pin(dataset, &at, "xxh128")?;
                refuse_file_pins(dataset, &at, &["pbf", "osc", "pmtiles", "polygon"])?;
                if let Some(snapshots) = dataset.get("snapshot").and_then(toml::Value::as_table) {
                    for (key, snapshot) in snapshots {
                        let at = format!("{at}.snapshot.{key}");
                        refuse_file_pins(snapshot, &at, &["pbf", "osc"])?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Validate all datasets across all hosts for empty file names and snapshot
/// key constraints.
fn validate_datasets(hosts: &HashMap<String, HostConfig>) -> Result<(), DevError> {
    for (host, hc) in hosts {
        for (ds_name, ds) in &hc.datasets {
            for key in ds.snapshot.keys() {
                validate_snapshot_key(key).map_err(|e| {
                    DevError::Config(format!("{host}.datasets.{ds_name}.{SNAPSHOT}.{key}: {e}"))
                })?;
            }
            for entry in ds.files() {
                let at = || {
                    format!(
                        "{host}.datasets.{ds_name}.{}",
                        entry.key.segments().join(".")
                    )
                };
                if entry.key.kind == FileKind::Polygon {
                    validate_polygon_name(entry.key.name)
                        .map_err(|e| DevError::Config(format!("{}: {e}", at())))?;
                }
                // File names are literal, including names made of spaces.
                if entry.file.is_empty() {
                    return Err(DevError::Config(format!("{}: file name is empty", at())));
                }
            }
        }
    }
    Ok(())
}

/// Validate a snapshot key matches `[a-zA-Z0-9_-]+` and is not the reserved
/// sentinel `base` (which the CLI uses to refer to the dataset's legacy
/// top-level pbf/osc data).
pub(crate) fn validate_snapshot_key(key: &str) -> Result<(), String> {
    if key == BASE_SNAPSHOT {
        return Err(format!(
            "'{BASE_SNAPSHOT}' is a reserved snapshot name (CLI sentinel for the dataset's primary data)"
        ));
    }
    if key.is_empty() {
        return Err("snapshot key must not be empty".into());
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!(
            "snapshot key '{key}' must match [a-zA-Z0-9_-]+ (no spaces, dots, or other special characters)"
        ));
    }
    Ok(())
}

/// Validate a dataset polygon name: `[a-zA-Z0-9_-]+`, since it names verify
/// directories, multi-extract outputs and results qualifiers.
fn validate_polygon_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!(
            "polygon name '{name}' must match [a-zA-Z0-9_-]+ (no spaces, dots, or other special \
             characters)"
        ));
    }
    Ok(())
}

/// Return the current host's base feature list for script benches.
pub fn host_features(config: &DevConfig) -> Vec<String> {
    // Features are optional on callers that can build without a host name.
    // Commands that need host paths or a recorded name return the read error.
    let Ok(name) = hostname() else {
        return Vec::new();
    };
    select_host(config, &name)
        .configured()
        .map(|h| h.features.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Host selection and paths
// ---------------------------------------------------------------------------

/// The selected validated host, or why its settings use the defaults.
pub(crate) enum HostSelection<'a> {
    Matched(&'a HostConfig),
    NoSections,
    Unmatched(&'a HashMap<String, HostConfig>),
}

pub(crate) fn select_host<'a>(config: &'a DevConfig, hostname: &str) -> HostSelection<'a> {
    match config.hosts.get(hostname) {
        Some(host) => HostSelection::Matched(host),
        None if config.hosts.is_empty() => HostSelection::NoSections,
        None => HostSelection::Unmatched(&config.hosts),
    }
}

impl<'a> HostSelection<'a> {
    fn configured(&self) -> Option<&'a HostConfig> {
        match self {
            Self::Matched(host) => Some(*host),
            Self::NoSections | Self::Unmatched(_) => None,
        }
    }

    /// `env` asks for this note. Ordinary commands use the defaults quietly
    /// because sharing config across hosts, including CI, is expected.
    pub(crate) fn unmatched_note(&self, hostname: &str) -> Option<String> {
        let Self::Unmatched(hosts) = self else {
            return None;
        };
        let mut configured = hosts.keys().map(String::as_str).collect::<Vec<_>>();
        configured.sort_unstable();
        Some(format!(
            "no host section matches this machine ({hostname:?}); configured host sections: {}",
            configured.join(", ")
        ))
    }

    pub(crate) fn resolve_paths(&self, hostname: &str, project_root: &Path) -> ResolvedPaths {
        let host = self.configured();
        let dirs = HostDataPaths::from_validated(host);
        ResolvedPaths {
            hostname: hostname.to_owned(),
            data_dir: dirs.data_dir(project_root),
            scratch_dir: dirs.scratch_dir(project_root),
            drives: host.and_then(|h| h.drives.clone()),
            features: host.map(|h| h.features.clone()).unwrap_or_default(),
            datasets: host.map(|h| h.datasets.clone()).unwrap_or_default(),
        }
    }
}

/// Data paths as configured, with absence kept until a role's default is applied.
/// Live commands start with a validated host. The bench view starts with the
/// raw table so it can also project stored configurations and opaque values.
pub(crate) struct HostDataPaths<'a> {
    data: Option<&'a str>,
    scratch: Option<&'a str>,
    output: Option<&'a str>,
}

impl<'a> HostDataPaths<'a> {
    fn from_validated(host: Option<&'a HostConfig>) -> Self {
        Self {
            data: host.and_then(|h| h.data.as_deref()),
            scratch: host.and_then(|h| h.scratch.as_deref()),
            output: host.and_then(|h| h.output.as_deref()),
        }
    }

    pub(crate) fn from_raw(host: Option<&'a toml::Table>) -> Self {
        let path = |key: &str| host.and_then(|h| h.get(key)).and_then(toml::Value::as_str);
        Self {
            data: path("data"),
            scratch: path("scratch"),
            output: path("output"),
        }
    }

    // These paths are anchored independently at the project root. Preserve
    // their components so the filesystem can follow a link before `..`.
    pub(crate) fn data_dir(&self, root: &Path) -> PathBuf {
        root.join(self.data.unwrap_or("data"))
    }

    pub(crate) fn scratch_dir(&self, root: &Path) -> PathBuf {
        // Bench scripts read this spelling through config().host.scratch.
        // Filesystem callers need the same components when they open it.
        root.join(self.scratch.unwrap_or("data/scratch"))
    }

    pub(crate) fn output_dir(&self, root: &Path) -> PathBuf {
        root.join(self.output.unwrap_or("data/tilegen"))
    }
}

/// Resolve host-specific paths from config alone. A command that needs a
/// Cargo target directory queries the checkout it acts on separately.
pub fn resolve_paths(config: &DevConfig, hostname: &str, project_root: &Path) -> ResolvedPaths {
    select_host(config, hostname).resolve_paths(hostname, project_root)
}

/// The host section's `target` (relative to `project_root`), else `cargo`,
/// the target dir cargo metadata reports for the tree acted on. Read by
/// `brokkr env`'s storage report alone. This path does not select where a
/// build writes or which destinations its recipe checks for free space.
pub fn host_target_dir(
    config: &DevConfig,
    hostname: &str,
    project_root: &Path,
    cargo: &Path,
) -> PathBuf {
    let host = select_host(config, hostname).configured();
    match host.and_then(|h| h.target.as_deref()) {
        Some(t) => project_root.join(t),
        None => cargo.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::needless_pass_by_value,
        clippy::useless_vec
    )]
    use super::*;
    use crate::config::test_support::*;

    #[test]
    fn host_datasets_resolved() {
        let mut pbf = HashMap::new();
        pbf.insert(
            "indexed".into(),
            PbfEntry {
                file: "dk-indexed.osm.pbf".into(),
                seq: Some(4704),
                ..Default::default()
            },
        );
        let mut host_ds = HashMap::new();
        host_ds.insert(
            "dk".into(),
            Dataset {
                bbox: Some("1,2,3,4".parse().unwrap()),
                pbf,
                ..empty_dataset()
            },
        );
        let mut hosts = HashMap::new();
        hosts.insert(
            "myhost".into(),
            HostConfig {
                data: None,
                scratch: None,
                output: None,
                target: None,
                port: None,
                drives: None,
                features: Vec::new(),
                datasets: host_ds,
                tilegen: toml::Table::new(),
                worktree_keep: None,
                build_budget: None,
                build_free_percent: None,
                verify_reference_budget: None,
            },
        );
        let config = make_config(hosts);
        let resolved = resolve_paths(&config, "myhost", Path::new("/proj"));
        let dk = resolved.datasets.get("dk").unwrap();
        assert_eq!(dk.pbf.get("indexed").unwrap().file, "dk-indexed.osm.pbf");
        assert_eq!(
            dk.bbox
                .as_ref()
                .map(crate::datasets::Bbox::to_string)
                .as_deref(),
            Some("1,2,3,4")
        );
    }

    #[test]
    fn build_limits_alone_make_a_host_section() {
        let parse = |body: &str| {
            let root: toml::Table = toml::from_str(&format!("[h]\n{body}")).unwrap();
            parse_hosts(&root)
        };
        let hosts = parse("build_budget = \"300G\"").unwrap();
        assert_eq!(hosts["h"].build_budget.unwrap().bytes(), 300 << 30);
        let hosts = parse("build_free_percent = 0").unwrap();
        assert_eq!(hosts["h"].build_free_percent.unwrap().get(), 0);
        for bad in ["build_free_percent = 91", "build_budget = \"lots\""] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_host_gets_empty_datasets() {
        let config = make_config(HashMap::new());
        let resolved = resolve_paths(&config, "unknown", Path::new("/proj"));
        assert!(resolved.datasets.is_empty());
    }

    /// The host section's `target`, relative to the project root, else the
    /// cargo target dir handed in: what env reports and clean looks under.
    #[test]
    fn host_target_dir_is_the_host_override_else_cargos() {
        let cargo = Path::new("/cargo-target");
        let none = make_config(HashMap::new());
        assert_eq!(
            host_target_dir(&none, "myhost", Path::new("/proj"), cargo),
            cargo
        );
        let mut hosts = HashMap::new();
        hosts.insert(
            "myhost".into(),
            HostConfig {
                data: None,
                scratch: None,
                output: None,
                target: Some("fast/target".into()),
                port: None,
                drives: None,
                features: Vec::new(),
                datasets: HashMap::new(),
                tilegen: toml::Table::new(),
                worktree_keep: None,
                build_budget: None,
                build_free_percent: None,
                verify_reference_budget: None,
            },
        );
        let config = make_config(hosts);
        assert_eq!(
            host_target_dir(&config, "myhost", Path::new("/proj"), cargo),
            Path::new("/proj/fast/target")
        );
        assert_eq!(
            host_target_dir(&config, "otherhost", Path::new("/proj"), cargo),
            cargo
        );
    }

    #[test]
    fn multiple_pbf_variants() {
        let mut pbf = HashMap::new();
        pbf.insert(
            "raw".into(),
            PbfEntry {
                file: "dk-raw.osm.pbf".into(),
                xxhash: Some(pin('a')),
                seq: Some(4704),
                ..Default::default()
            },
        );
        pbf.insert(
            "indexed".into(),
            PbfEntry {
                file: "dk-indexed.osm.pbf".into(),
                xxhash: Some(pin('b')),
                ..Default::default()
            },
        );
        pbf.insert(
            "locations".into(),
            PbfEntry {
                file: "dk-locations.osm.pbf".into(),
                ..Default::default()
            },
        );
        let mut host_ds = HashMap::new();
        host_ds.insert(
            "dk".into(),
            Dataset {
                pbf,
                ..empty_dataset()
            },
        );
        let mut hosts = HashMap::new();
        hosts.insert(
            "myhost".into(),
            HostConfig {
                data: None,
                scratch: None,
                output: None,
                target: None,
                port: None,
                drives: None,
                features: Vec::new(),
                datasets: host_ds,
                tilegen: toml::Table::new(),
                worktree_keep: None,
                build_budget: None,
                build_free_percent: None,
                verify_reference_budget: None,
            },
        );
        let config = make_config(hosts);
        let resolved = resolve_paths(&config, "myhost", Path::new("/proj"));
        let dk = resolved.datasets.get("dk").unwrap();
        assert_eq!(dk.pbf.len(), 3);
        assert_eq!(dk.pbf.get("raw").unwrap().xxhash, Some(pin('a')));
        assert_eq!(dk.pbf.get("indexed").unwrap().xxhash, Some(pin('b')));
    }

    #[test]
    fn multiple_osc_entries() {
        let mut osc = HashMap::new();
        osc.insert(
            "4705".into(),
            RegisteredFile {
                file: "dk-4705.osc.gz".into(),
                xxhash: Some(pin('c')),
            },
        );
        osc.insert(
            "4706".into(),
            RegisteredFile {
                file: "dk-4706.osc.gz".into(),
                xxhash: None,
            },
        );
        let mut host_ds = HashMap::new();
        host_ds.insert(
            "dk".into(),
            Dataset {
                osc,
                ..empty_dataset()
            },
        );
        let mut hosts = HashMap::new();
        hosts.insert(
            "myhost".into(),
            HostConfig {
                data: None,
                scratch: None,
                output: None,
                target: None,
                port: None,
                drives: None,
                features: Vec::new(),
                datasets: host_ds,
                tilegen: toml::Table::new(),
                worktree_keep: None,
                build_budget: None,
                build_free_percent: None,
                verify_reference_budget: None,
            },
        );
        let config = make_config(hosts);
        let resolved = resolve_paths(&config, "myhost", Path::new("/proj"));
        let dk = resolved.datasets.get("dk").unwrap();
        assert_eq!(dk.osc.len(), 2);
        assert_eq!(dk.osc.get("4705").unwrap().file, "dk-4705.osc.gz");
    }

    #[test]
    fn parse_nested_dataset_from_toml() {
        let toml_str = r#"
project = "pbfhogg"

[myhost.datasets.denmark]
origin = "Geofabrik"
download_date = "2026-02-20"
bbox = "8.0,54.5,13.0,58.0"

[myhost.datasets.denmark.pbf.raw]
file = "dk-raw.osm.pbf"
xxhash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
seq = 4704

[myhost.datasets.denmark.pbf.indexed]
file = "dk-indexed.osm.pbf"
xxhash = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"

[myhost.datasets.denmark.osc.4705]
file = "dk-4705.osc.gz"
xxhash = "cccccccccccccccccccccccccccccccc"
"#;
        let root: toml::Value = toml::from_str(toml_str).unwrap();
        let table = root.as_table().unwrap();
        let hosts = parse_hosts(table).unwrap();
        let host = hosts.get("myhost").unwrap();
        let dk = host.datasets.get("denmark").unwrap();
        assert_eq!(dk.origin.as_deref(), Some("Geofabrik"));
        assert_eq!(dk.download_date.as_deref(), Some("2026-02-20"));
        assert_eq!(
            dk.bbox
                .as_ref()
                .map(crate::datasets::Bbox::to_string)
                .as_deref(),
            Some("8.0,54.5,13.0,58.0")
        );
        assert_eq!(dk.pbf.get("raw").unwrap().file, "dk-raw.osm.pbf");
        assert_eq!(dk.pbf.get("raw").unwrap().seq, Some(4704));
        // Upper-case hex is accepted and normalised to lower case.
        assert_eq!(dk.pbf.get("indexed").unwrap().xxhash, Some(pin('b')));
        assert_eq!(dk.osc.get("4705").unwrap().file, "dk-4705.osc.gz");
        assert_eq!(dk.getid_ids, None);
        assert_eq!(dk.getparents_ids, None);
    }

    #[test]
    fn retired_pbfhogg_expectations_still_parse_and_validate() {
        let parse = |body: &str| {
            let root: toml::Value = toml::from_str(body).unwrap();
            parse_hosts(root.as_table().unwrap())
        };
        let body = r#"
project = "pbfhogg"
[h.datasets.de.pbf.raw]
file = "de.pbf"
[h.datasets.de.pbf.raw.expect]
check-refs = "clean"
check-refs-relations = "violations"
check-ids = "clean"
check-index = "clean"
check-locations = "clean"
check-locations-agreement = "violations"
diff = { "123" = "differs" }
[h.datasets.de.expect.diff-snapshots]
"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa+BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB" = "same"
"#;
        let hosts = parse(body).unwrap();
        let ds = &hosts["h"].datasets["de"];
        assert_eq!(ds.pbf["raw"].expect.check_refs, Some(CheckVerdict::Clean));
        assert_eq!(ds.pbf["raw"].expect.diff["123"], DiffVerdict::Differs);
        assert_eq!(ds.expect.diff_snapshots.len(), 1);
        for bad in [
            body.replace("check-refs =", "unknown-check ="),
            body.replace("check-refs = \"clean\"", "check-refs = \"maybe\""),
            body.replace("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "bad-digest"),
            format!(
                "{body}\n\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb+aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" = \"same\"\n"
            ),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn dataset_bench_id_lists_parse_and_refuse_bad_entries() {
        let parse = |line: &str| {
            let toml_str = format!("project = \"pbfhogg\"\n[h.datasets.de]\n{line}\n");
            let root: toml::Value = toml::from_str(&toml_str).unwrap();
            parse_hosts(root.as_table().unwrap())
        };
        let hosts = parse(r#"getid_ids = ["n1", "w2", "r3"]"#).unwrap();
        let de = hosts.get("h").unwrap().datasets.get("de").unwrap();
        assert_eq!(
            de.getid_ids
                .as_ref()
                .map(crate::datasets::ElementIdList::args),
            Some(vec!["n1".to_owned(), "w2".to_owned(), "r3".to_owned()])
        );
        for bad in [
            "getid_ids = []",
            r#"getparents_ids = ["n-1"]"#,
            r#"getparents_ids = ["n1", "n1"]"#,
            r#"getid_ids = ["x1"]"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parse_dataset_with_snapshot_table() {
        let toml_str = r#"
project = "pbfhogg"

[myhost.datasets.planet]
origin = "planet.openstreetmap.org"

[myhost.datasets.planet.pbf.raw]
file = "planet-base.osm.pbf"

[myhost.datasets.planet.snapshot.20260411]
download_date = "2026-04-11"
seq = 4969

[myhost.datasets.planet.snapshot.20260411.pbf.raw]
file = "planet-20260411.osm.pbf"
xxhash = "000000000000000000000000deadbeef"

[myhost.datasets.planet.snapshot.20260411.pbf.indexed]
file = "planet-20260411-with-indexdata.osm.pbf"
xxhash = "000000000000000000000000feedface"
"#;
        let root: toml::Value = toml::from_str(toml_str).unwrap();
        let table = root.as_table().unwrap();
        let hosts = parse_hosts(table).unwrap();
        let host = hosts.get("myhost").unwrap();
        let planet = host.datasets.get("planet").unwrap();
        assert_eq!(planet.pbf.get("raw").unwrap().file, "planet-base.osm.pbf");
        let snap = planet.snapshot.get("20260411").unwrap();
        assert_eq!(snap.download_date.as_deref(), Some("2026-04-11"));
        assert_eq!(snap.seq, Some(4969));
        assert_eq!(snap.pbf.get("raw").unwrap().file, "planet-20260411.osm.pbf");
        assert_eq!(
            snap.pbf.get("raw").unwrap().xxhash,
            Some("000000000000000000000000deadbeef".parse().unwrap())
        );
        assert_eq!(
            snap.pbf.get("indexed").unwrap().file,
            "planet-20260411-with-indexdata.osm.pbf"
        );
    }

    #[test]
    fn snapshot_named_base_is_rejected() {
        let mut hc = HostConfig {
            data: None,
            scratch: None,
            output: None,
            target: None,
            port: None,
            drives: None,
            features: Vec::new(),
            datasets: HashMap::new(),
            tilegen: toml::Table::new(),
            worktree_keep: None,
            build_budget: None,
            build_free_percent: None,
            verify_reference_budget: None,
        };
        let mut ds = Dataset {
            origin: None,
            download_date: None,
            bbox: None,
            getid_ids: None,
            getparents_ids: None,
            data_dir: None,
            pbf: HashMap::new(),
            osc: HashMap::new(),
            pmtiles: HashMap::new(),
            polygon: HashMap::new(),
            snapshot: HashMap::new(),
            expect: DatasetExpect::default(),
            path: None,
            xxh128: None,
            tree_digest: TreeDigestVersion::Legacy,
        };
        ds.snapshot.insert(
            "base".into(),
            Snapshot {
                download_date: None,
                seq: None,
                pbf: HashMap::new(),
                osc: HashMap::new(),
            },
        );
        hc.datasets.insert("planet".into(), ds);
        let mut hosts = HashMap::new();
        hosts.insert("myhost".into(), hc);

        let err = validate_datasets(&hosts).unwrap_err().to_string();
        assert!(
            err.contains("'base' is a reserved snapshot name"),
            "got: {err}"
        );
    }

    #[test]
    fn snapshot_key_with_invalid_chars_rejected() {
        let mut hc = HostConfig {
            data: None,
            scratch: None,
            output: None,
            target: None,
            port: None,
            drives: None,
            features: Vec::new(),
            datasets: HashMap::new(),
            tilegen: toml::Table::new(),
            worktree_keep: None,
            build_budget: None,
            build_free_percent: None,
            verify_reference_budget: None,
        };
        let mut ds = Dataset {
            origin: None,
            download_date: None,
            bbox: None,
            getid_ids: None,
            getparents_ids: None,
            data_dir: None,
            pbf: HashMap::new(),
            osc: HashMap::new(),
            pmtiles: HashMap::new(),
            polygon: HashMap::new(),
            snapshot: HashMap::new(),
            expect: DatasetExpect::default(),
            path: None,
            xxh128: None,
            tree_digest: TreeDigestVersion::Legacy,
        };
        ds.snapshot.insert(
            "bad key".into(),
            Snapshot {
                download_date: None,
                seq: None,
                pbf: HashMap::new(),
                osc: HashMap::new(),
            },
        );
        hc.datasets.insert("planet".into(), ds);
        let mut hosts = HashMap::new();
        hosts.insert("myhost".into(), hc);

        let err = validate_datasets(&hosts).unwrap_err().to_string();
        assert!(err.contains("[a-zA-Z0-9_-]+"), "got: {err}");
    }

    #[test]
    fn the_retired_sha256_key_is_refused_with_the_remedy() {
        let toml_str = r#"
project = "pbfhogg"

[myhost.datasets.dk.snapshot.s1.pbf.raw]
file = "test.pbf"
sha256 = "aaa"
"#;
        let root: toml::Value = toml::from_str(toml_str).unwrap();
        let table = root.as_table().unwrap();
        let err = refuse_retired_sha256(table).unwrap_err().to_string();
        assert!(
            err.contains("myhost.datasets.dk.snapshot.s1.pbf.raw.sha256"),
            "{err}"
        );
        assert!(err.contains("brokkr env"), "{err}");

        // The explicit host spelling gets the same named refusal.
        let explicit: toml::Table =
            toml::from_str("[host.test.datasets.dk.pbf.raw]\nfile = \"f\"\nsha256 = \"aaa\"\n")
                .unwrap();
        let err = refuse_retired_sha256(&explicit).unwrap_err().to_string();
        assert!(
            err.contains("host.test.datasets.dk.pbf.raw.sha256"),
            "{err}"
        );
    }

    #[test]
    fn a_short_or_sha256_length_digest_is_refused() {
        let sha256_length = "a".repeat(64);
        for value in ["bbb", sha256_length.as_str()] {
            let toml_str = format!(
                "project = \"pbfhogg\"\n[myhost.datasets.dk.pbf.raw]\nfile = \"t.pbf\"\nxxhash = \"{value}\"\n"
            );
            let root: toml::Value = toml::from_str(&toml_str).unwrap();
            assert!(
                parse_hosts(root.as_table().unwrap()).is_err(),
                "{value} accepted"
            );
        }
    }

    #[test]
    fn parse_no_host_section() {
        let toml_str = r#"project = "pbfhogg""#;
        let root: toml::Value = toml::from_str(toml_str).unwrap();
        let table = root.as_table().unwrap();
        let hosts = parse_hosts(table).unwrap();
        assert!(hosts.is_empty());
    }

    #[test]
    fn parse_pmtiles_entries() {
        let toml_str = r#"
project = "nidhogg"

[myhost.datasets.denmark.pmtiles.elivagar]
file = "denmark-elivagar.pmtiles"
xxhash = "dddddddddddddddddddddddddddddddd"
"#;
        let root: toml::Value = toml::from_str(toml_str).unwrap();
        let table = root.as_table().unwrap();
        let hosts = parse_hosts(table).unwrap();
        let host = hosts.get("myhost").unwrap();
        let dk = host.datasets.get("denmark").unwrap();
        assert_eq!(dk.pmtiles.len(), 1);
        assert_eq!(
            dk.pmtiles.get("elivagar").unwrap().file,
            "denmark-elivagar.pmtiles"
        );
        assert_eq!(dk.pmtiles.get("elivagar").unwrap().xxhash, Some(pin('d')));
    }

    #[test]
    fn dependency_rule_is_not_treated_as_host_section() {
        let table = root_table(
            r#"
project = "ratatoskr"

[[dependency_rule]]
from = "app"
forbid = "db"
"#,
        );
        let hosts = parse_hosts(&table).unwrap();
        assert!(hosts.is_empty());
    }
}

#[cfg(test)]
mod retired_dataset_pin_tests {
    #![allow(clippy::unwrap_used)]
    use crate::config::test_support::parse_dev_config;

    #[test]
    fn sha256_can_name_a_dataset_snapshot_or_file_entry() {
        let table: toml::Table = toml::from_str(
            r#"
            [legacy.datasets.sha256.pbf.sha256]
            file = "base.pbf"
            expect.diff.sha256 = "same"
            [legacy.datasets.sha256.osc.sha256]
            file = "base.osc"
            [legacy.datasets.sha256.snapshot.sha256.pbf.sha256]
            file = "snapshot.pbf"
            [host.explicit.datasets.sha256.pmtiles.sha256]
            file = "test.pmtiles"
            [host.explicit.datasets.sha256.polygon.sha256]
            file = "region.json"
            "#,
        )
        .unwrap();
        let cfg = parse_dev_config(&table).unwrap();
        let dataset = &cfg.hosts["legacy"].datasets["sha256"];
        assert_eq!(dataset.pbf["sha256"].file, "base.pbf");
        assert_eq!(dataset.osc["sha256"].file, "base.osc");
        assert_eq!(
            dataset.snapshot["sha256"].pbf["sha256"].file,
            "snapshot.pbf"
        );
        let dataset = &cfg.hosts["explicit"].datasets["sha256"];
        assert_eq!(dataset.pmtiles["sha256"].file, "test.pmtiles");
        assert_eq!(dataset.polygon["sha256"].file, "region.json");
    }

    #[test]
    fn retired_pin_remedy_matches_the_entry_shape() {
        for (section, input, pin) in [
            ("host.test.datasets.x", r#"path = "delivery""#, "xxh128"),
            (
                "host.test.datasets.x.polygon.sha256",
                r#"file = "region.json""#,
                "xxhash",
            ),
            (
                "host.test.datasets.x.snapshot.sha256.osc.1",
                r#"file = "delta.osc""#,
                "xxhash",
            ),
        ] {
            let input = format!("[{section}]\n{input}\nsha256 = \"old\"");
            let table: toml::Table = toml::from_str(&input).unwrap();
            let error = parse_dev_config(&table).unwrap_err().to_string();
            assert!(error.contains(&format!("{section}.sha256")), "{error}");
            assert!(
                error.contains(&format!("rename the key to `{pin}`")),
                "{error}"
            );
        }
    }
}
