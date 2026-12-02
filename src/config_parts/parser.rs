// `load`, `load_user_only` and every table's parser and validator: host
// sections, textlint presets, script checks, `[[check]]`, `[test]` profiles
// and quarantine, install steps and datasets. `include!`d into `config.rs`.

use crate::datasets::registry::{BASE_SNAPSHOT, FileKind, SNAPSHOT};

pub(crate) use crate::host::hostname::hostname;

/// The obligations a profile claim places on config validation and check
/// execution. Keep the complete-claim policy here so parsers and phases ask
/// the same named question instead of interpreting `Certifies::Complete`
/// independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Claim(Option<Certifies>);

impl Claim {
    pub(crate) const fn new(certifies: Option<Certifies>) -> Self {
        Self(certifies)
    }

    const fn is_complete(self) -> bool {
        matches!(self.0, Some(Certifies::Complete))
    }

    pub(crate) const fn allows_skipping_phases(self) -> bool {
        matches!(self.0, Some(Certifies::Partial))
    }

    pub(crate) const fn refuses_scoping(self) -> bool {
        self.is_complete()
    }

    pub(crate) const fn refuses_trailing_args(self) -> bool {
        self.is_complete()
    }

    pub(crate) const fn enumerates_universe(self) -> bool {
        self.is_complete()
    }

    pub(crate) const fn requires_attribution(self) -> bool {
        self.is_complete()
    }

    /// Whether a gate-priced phase with this cadence runs under this claim.
    pub(crate) fn runs(self, cadence: Cadence) -> bool {
        match cadence {
            Cadence::Off => false,
            Cadence::Gate => self.enumerates_universe(),
            Cadence::Always => true,
        }
    }
}

/// Load `brokkr.toml` from the project root directory, with the user-wide
/// config composed beneath its include layers. The tuple carries project
/// identity, shared settings, and the project-owned section in that order.
#[cfg(test)]
pub fn load(
    console: &ConsoleSession,
    project_root: &Path,
) -> Result<(Project, DevConfig, project_config::ProjectConfig), DevError> {
    let (project, config, project_config, _) = load_with_sources(console, project_root)?;
    Ok((project, config, project_config))
}

/// Parse a normal config from the user-wide layer alone, for a check run in a
/// tree without `brokkr.toml`.
pub fn load_user_only(console: &ConsoleSession) -> Result<DevConfig, DevError> {
    let (root, sources) = compose_user_only(console)?;
    parse_dev_config(&root, &sources)
}

fn parse_project(table: &toml::Table) -> Result<Project, DevError> {
    let project_str = table
        .get("project")
        .and_then(|v| v.as_str())
        .ok_or_else(|| DevError::Config("brokkr.toml missing required 'project' field".into()))?;

    let project = Project::from_builtin_name(project_str)
        .unwrap_or_else(|| Project::Other(project_str.to_owned()));
    Ok(project)
}

/// Parse the shared sections of a composed table. `sources` is the
/// composition's provenance, which locates the file behind a bench's script.
fn parse_dev_config(table: &toml::Table, sources: &ConfigSources) -> Result<DevConfig, DevError> {
    let dependency_rules = parse_dependency_rules(table)?;
    let check = parse_check(table)?;
    let test = parse_test(table)?;
    let quarantine = parse_quarantine(table)?;
    validate_check_against_test(&check, test.as_ref())?;
    let lint_sweeps = parse_lint_sweeps(table, &check, test.as_ref())?;
    let capture_env = parse_capture_env(table)?;
    let gremlins = parse_gremlins(table)?;
    let header = parse_header(table)?;
    let textlint = parse_textlint(table)?;
    let script_checks = parse_script_checks(table)?;
    let manifest = parse_manifest(table)?.filter(crate::manifest::enabled);
    let rustdoc = parse_rustdoc(table)?;
    let deps = parse_deps(table)?;
    let lints = parse_lints(table)?;
    let bin = parse_bin(table)?;
    let programs = parse_programs(table)?;
    let install_steps = parse_install_steps(table)?;
    let member_check = parse_member_check(table, bin.as_ref())?;
    let fixture_lints = parse_fixture_lints(table)?;
    let disable_toolchain = parse_disable_toolchain(table)?;
    let strip_rustflags = parse_strip_rustflags(table)?;
    let fmt_check = parse_fmt_check(table)?;
    let cargo_env = parse_cargo_env(table, &capture_env)?;
    let (benches, bench_lib) = bench::parse(table, sources)?;
    let bench_registry = bench::parse_registry(table, sources, bench_lib.as_deref())?;
    let bench_tests = bench::parse_tests(table, sources)?;
    refuse_retired_sha256(table)?;
    let hosts = parse_hosts(table)?;
    validate_datasets(&hosts)?;

    Ok(DevConfig {
        hosts,
        dependency_rules,
        check,
        lint_sweeps,
        test,
        quarantine,
        capture_env,
        gremlins,
        header,
        textlint,
        script_checks,
        manifest,
        rustdoc,
        deps,
        lints,
        bin,
        programs,
        install_steps,
        member_check,
        fixture_lints,
        disable_toolchain,
        strip_rustflags,
        fmt_check,
        cargo_env,
        benches,
        bench_lib,
        bench_registry,
        bench_tests,
        included_config_files: Vec::new(),
        results_server: sources
            .user_layer()
            .and_then(|user| user.results_server.clone()),
    })
}

/// Parse the optional `[cargo_env]` table: variable name -> a shell command
/// string, or an inline table `{ command = "...", if_exists = "path" }`.
///
/// Refused: a name that is not an environment variable name; one in a
/// namespace brokkr, cargo, rustc, rustup or the loader owns (the run's own
/// plumbing would be displaced); a blank command; and a name a `capture_env`
/// pattern matches - capture reads brokkr's inherited environment, which never
/// carries the per-invocation value, so it would record a stale one. In the
/// table form: a missing or blank `command`, a blank or absolute `if_exists`
/// (it names a path in the tree cargo runs in, so it must be relative to that
/// tree), and any other key.
fn parse_cargo_env(
    table: &toml::map::Map<String, toml::Value>,
    capture_env: &[String],
) -> Result<std::collections::BTreeMap<String, crate::cargo_env::Entry>, DevError> {
    let mut out = std::collections::BTreeMap::new();
    let Some(value) = table.get("cargo_env") else {
        return Ok(out);
    };
    let entries = value.as_table().ok_or_else(|| {
        DevError::Config("[cargo_env] must be a table of NAME = \"command\"".into())
    })?;
    for (name, value) in entries {
        let valid = name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(DevError::Config(format!(
                "[cargo_env] {name:?} is not an environment variable name"
            )));
        }
        // Install root selection relies on CARGO_INSTALL_ROOT remaining reserved.
        let owned = [crate::child_env::BROKKR_PREFIX, "CARGO", "RUST", "LD_"]
            .iter()
            .any(|p| name.starts_with(p))
            || matches!(name.as_str(), "PATH" | "HOME");
        if owned {
            return Err(DevError::Config(format!(
                "[cargo_env] {name}: the name belongs to brokkr, cargo, rustc or the loader - pick a project-owned name"
            )));
        }
        let entry = parse_cargo_env_entry(name, value)?;
        if let Some(pattern) = capture_env
            .iter()
            .find(|p| matches_capture(name, std::slice::from_ref(*p)))
        {
            return Err(DevError::Config(format!(
                "[cargo_env] {name} is matched by capture_env {pattern:?}: capture reads brokkr's own environment, \
                 which never carries the value brokkr computes per cargo invocation"
            )));
        }
        out.insert(name.clone(), entry);
    }
    Ok(out)
}

/// One `[cargo_env]` value: a command string, or the inline table form.
fn parse_cargo_env_entry(
    name: &str,
    value: &toml::Value,
) -> Result<crate::cargo_env::Entry, DevError> {
    let blank_command = || {
        DevError::Config(format!(
            "[cargo_env] {name}: the command must be a non-blank string"
        ))
    };
    match value {
        toml::Value::String(command) if !command.trim().is_empty() => Ok(crate::cargo_env::Entry {
            command: command.clone(),
            if_exists: None,
        }),
        toml::Value::String(_) => Err(blank_command()),
        toml::Value::Table(t) => {
            if let Some(key) = t
                .keys()
                .find(|k| !matches!(k.as_str(), "command" | "if_exists"))
            {
                return Err(DevError::Config(format!(
                    "[cargo_env] {name}: unknown key `{key}` (an entry takes `command` and `if_exists`)"
                )));
            }
            let command = t
                .get("command")
                .and_then(toml::Value::as_str)
                .filter(|c| !c.trim().is_empty())
                .ok_or_else(blank_command)?;
            let if_exists = match t.get("if_exists") {
                None => None,
                Some(v) => {
                    let path = v.as_str().filter(|p| !p.trim().is_empty()).ok_or_else(|| {
                        DevError::Config(format!(
                            "[cargo_env] {name}: `if_exists` must be a non-blank path string"
                        ))
                    })?;
                    let path = std::path::PathBuf::from(path);
                    if path.is_absolute() {
                        return Err(DevError::Config(format!(
                            "[cargo_env] {name}: `if_exists` must be relative - it names a path in the tree \
                             cargo runs in, which a --commit build moves to a worktree"
                        )));
                    }
                    Some(path)
                }
            };
            Ok(crate::cargo_env::Entry {
                command: command.to_owned(),
                if_exists,
            })
        }
        _ => Err(DevError::Config(format!(
            "[cargo_env] {name}: the value must be a command string or a table {{ command = \"...\", if_exists = \"path\" }}"
        ))),
    }
}

/// Parse the optional `[bin]` section. Absent -> `None`.
fn parse_bin(table: &toml::map::Map<String, toml::Value>) -> Result<Option<BinConfig>, DevError> {
    let Some(value) = table.get("bin") else {
        return Ok(None);
    };
    let cfg: BinConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[bin]: {e}")))?;
    if cfg.default.as_deref().is_some_and(|d| d.trim().is_empty()) {
        return Err(DevError::Config(
            "[bin] default is blank - name a bin or example target.".into(),
        ));
    }
    for pkg in &cfg.install {
        if pkg.trim().is_empty() {
            return Err(DevError::Config(
                "[bin] install has a blank entry - list package names.".into(),
            ));
        }
    }
    // The gate checks the install set, so a knob with no set is a config
    // that looks armed and can never fire - refused rather than ignored.
    if cfg.install_feature_check.is_some() && cfg.install.is_empty() {
        return Err(DevError::Config(
            "[bin] install_feature_check without [bin] install - the gate \
             compiles the install packages, so list them."
                .into(),
        ));
    }
    Ok(Some(cfg))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProgramRaw {
    bin: Option<String>,
    profile: Option<crate::build::RustProfile>,
    with: Option<Vec<String>>,
    command: Option<ProgramCommandRaw>,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ProgramCommandRaw {
    Argv(Vec<String>),
    Subcommands(BTreeMap<String, ProgramBuild>),
}

fn parse_programs(table: &toml::Table) -> Result<BTreeMap<String, Program>, DevError> {
    let Some(value) = table
        .get("program")
        .filter(|value| !is_host_key("program", value))
    else {
        return Ok(BTreeMap::new());
    };
    let entries = value.as_table().ok_or_else(|| {
        DevError::Config("[program] must be a table keyed by program name".into())
    })?;
    entries
        .iter()
        .map(|(name, entry)| {
            let at = format!("[program.{name}]");
            if !program_word(name) || name.starts_with('-') {
                return Err(DevError::Config(format!(
                    "[program] name {name:?} must be a nonempty word without a leading hyphen"
                )));
            }
            let raw: ProgramRaw = entry
                .clone()
                .try_into()
                .map_err(|e: toml::de::Error| DevError::Config(format!("{at}: {e}")))?;
            if raw.args.iter().any(|arg| arg.contains('\0')) {
                return Err(DevError::Config(format!(
                    "{at} args cannot contain NUL bytes"
                )));
            }
            let kind = parse_program_kind(
                &at,
                raw.bin,
                raw.command,
                ProgramBuild {
                    profile: raw.profile,
                    with: raw.with,
                },
            )?;
            Ok((
                name.clone(),
                Program {
                    args: raw.args,
                    kind,
                },
            ))
        })
        .collect()
}

fn parse_program_kind(
    at: &str,
    bin: Option<String>,
    command: Option<ProgramCommandRaw>,
    build: ProgramBuild,
) -> Result<ProgramKind, DevError> {
    match (bin, command) {
        (None, Some(ProgramCommandRaw::Argv(argv))) => {
            if build.profile.is_some() || build.with.is_some() {
                return Err(DevError::Config(format!(
                    "{at} profile and with require a bin"
                )));
            }
            if argv.first().is_none_or(|exe| exe.trim().is_empty())
                || argv.iter().any(|arg| arg.contains('\0'))
            {
                return Err(DevError::Config(format!(
                    "{at} command must be an argv list with a nonblank executable and no NUL bytes"
                )));
            }
            Ok(ProgramKind::Command(argv))
        }
        (Some(bin), command) => {
            let commands = match command {
                None => BTreeMap::new(),
                Some(ProgramCommandRaw::Subcommands(commands)) => commands,
                Some(ProgramCommandRaw::Argv(_)) => {
                    return Err(DevError::Config(format!(
                        "{at} set either bin or a command argv list"
                    )));
                }
            };
            if !program_word(&bin) || bin.starts_with('-') {
                return Err(DevError::Config(format!("{at} invalid bin name {bin:?}")));
            }
            validate_program_peers(at, &build)?;
            for (sub, settings) in &commands {
                let at = format!("{at}.command.{sub}");
                if sub.is_empty() || sub.contains('\0') {
                    return Err(DevError::Config(format!(
                        "{at} invalid command name {sub:?}"
                    )));
                }
                validate_program_peers(&at, settings)?;
            }
            Ok(ProgramKind::Cargo {
                bin,
                build,
                commands,
            })
        }
        (None, _) => Err(DevError::Config(format!(
            "{at} set bin or a command argv list"
        ))),
    }
}

fn program_word(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn validate_program_peers(at: &str, build: &ProgramBuild) -> Result<(), DevError> {
    let mut seen = std::collections::BTreeSet::new();
    for peer in build.with.iter().flatten() {
        if !program_word(peer) || peer.starts_with('-') || !seen.insert(peer) {
            return Err(DevError::Config(format!(
                "{at} invalid or repeated with target {peer:?}"
            )));
        }
    }
    Ok(())
}

/// Parse the optional `[member_check]` table.
///
/// Without one, `[bin] install` keeps the meaning it has always had for
/// `brokkr check`: its packages' bins compiled under their own resolve, at
/// `install_feature_check`'s cadence ([`MemberCheckConfig::implied_by_install`]).
/// A table supersedes that, so `install_feature_check` beside one is a
/// conflict - two cadences for one phase.
fn parse_member_check(
    table: &toml::map::Map<String, toml::Value>,
    bin: Option<&BinConfig>,
) -> Result<Option<MemberCheckConfig>, DevError> {
    let Some(value) = table.get("member_check") else {
        return Ok(bin
            .filter(|b| !b.install.is_empty())
            .map(MemberCheckConfig::implied_by_install));
    };
    if bin.is_some_and(|b| b.install_feature_check.is_some()) {
        return Err(DevError::Config(
            "[bin] install_feature_check and [member_check] both set when the \
             member check runs - [member_check] supersedes the install gate, so \
             use its `when` and drop install_feature_check."
                .into(),
        ));
    }
    let cfg: MemberCheckConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[member_check]: {e}")))?;
    if cfg.targets.is_empty() {
        return Err(DevError::Config(
            "[member_check] targets is empty - name \"lib\", \"bins\" or both.".into(),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for t in &cfg.targets {
        if !seen.insert(*t) {
            return Err(DevError::Config(format!(
                "[member_check] targets lists {t:?} twice."
            )));
        }
    }
    let mut skipped = std::collections::BTreeSet::new();
    for s in &cfg.skip {
        if s.package.trim().is_empty() {
            return Err(DevError::Config(
                "[member_check] skip has a blank package.".into(),
            ));
        }
        if s.reason.trim().is_empty() {
            return Err(DevError::Config(format!(
                "[member_check] skip {}: the reason is blank - say why the member is left out.",
                s.package
            )));
        }
        if !skipped.insert(s.package.as_str()) {
            return Err(DevError::Config(format!(
                "[member_check] skip names {} twice.",
                s.package
            )));
        }
    }
    Ok(Some(cfg))
}

/// Parse the `[[fixture_lint]]` array. Shape rules only; everything that
/// needs the filesystem or cargo (the fixture's workspace, the gitignored
/// lock, the manifest) is checked when the phase runs.
fn parse_fixture_lints(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<FixtureLint>, DevError> {
    // Keep gate cadence valid in shared configs that also reach projects
    // without a complete profile. Reachability belongs to the check audit.
    let Some(value) = table.get("fixture_lint") else {
        return Ok(Vec::new());
    };
    let entries: Vec<FixtureLint> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[fixture_lint]]: {e}")))?;
    let mut names = std::collections::BTreeSet::new();
    for e in &entries {
        let at = format!("[[fixture_lint]] {:?}", e.name);
        // The name becomes one plain target-dir component
        // (`crate::target_namespace::fixture_leaf`). Names differing only in
        // case stay accepted: refusing them would break a loading config, and
        // the leaf hashes a mixed-case name so the two never share a
        // directory on a case-folding store.
        if e.name.is_empty()
            || !e
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(DevError::Config(format!(
                "[[fixture_lint]] name {:?}: use letters, digits, `-` and `_` only.",
                e.name
            )));
        }
        if !names.insert(e.name.as_str()) {
            return Err(DevError::Config(format!("{at}: the name is used twice.")));
        }
        for (key, p) in [("path", &e.path), ("manifest", &e.manifest)] {
            if p.as_os_str().is_empty() || p.is_absolute() {
                return Err(DevError::Config(format!(
                    "{at}: `{key}` must be a non-empty path relative to the project root."
                )));
            }
        }
        if e.variants.is_empty() {
            return Err(DevError::Config(format!(
                "{at}: declare at least one [[fixture_lint.variant]] - the lint runs once per variant."
            )));
        }
        let mut variant_names = std::collections::BTreeSet::new();
        for v in &e.variants {
            if v.name.trim().is_empty() || !variant_names.insert(v.name.as_str()) {
                return Err(DevError::Config(format!(
                    "{at}: variant names must be non-blank and unique."
                )));
            }
            if let Some(both) = v.unset.iter().find(|n| v.env.contains_key(*n)) {
                return Err(DevError::Config(format!(
                    "{at} variant {:?}: {both} is both set and unset.",
                    v.name
                )));
            }
            // PATH and CARGO_HOME are also used to choose intentional variant
            // toolchains and wrappers. Only reserve brokkr's launch plumbing.
            if let Some(bad) = v.env.keys().chain(&v.unset).find(|n| {
                n.starts_with(crate::child_env::BROKKR_PREFIX) || n.as_str() == "CARGO_TARGET_DIR"
            }) {
                return Err(DevError::Config(format!(
                    "{at} variant {:?}: {bad} is brokkr's own plumbing and cannot be varied.",
                    v.name
                )));
            }
        }
        for arg in &e.lint_args {
            if arg.starts_with("-D")
                || arg.starts_with("--deny")
                || arg.starts_with("-F")
                || arg.starts_with("--forbid")
            {
                return Err(DevError::Config(format!(
                    "{at}: lint_args {arg:?} turns a lint into an error, but the phase requires the \
                     fixture to compile (a completed compile is its proof the whole crate was \
                     analysed) - use -W, so expected diagnostics arrive as warnings."
                )));
            }
        }
    }
    Ok(entries)
}

/// Parse the optional `[lints]` section and its `[clippy]` alias, unioned.
/// Neither present -> `None`.
///
/// The alias is a true alias, not a fallback: a project part-way through the
/// rename must not have one section silently shadow the other, so both are
/// parsed and their lists concatenated.
///
/// Entries must be bare lint names: a leading `-` or embedded whitespace means
/// the user is trying to smuggle arbitrary flags through what is a lint list.
/// That guard matters more now than it did when this fed clippy's argv alone -
/// the same names are assembled into a cargo `--config` rustflags expression
/// for the test phase.
fn parse_lints(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<LintsConfig>, DevError> {
    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields, default)]
    struct RawLintsConfig {
        allow: Vec<String>,
        allow_exact: Vec<SitedAllow>,
    }

    let mut merged: Option<LintsConfig> = None;
    for key in ["lints", "clippy"] {
        let Some(value) = table.get(key) else {
            continue;
        };
        let raw: RawLintsConfig = value
            .clone()
            .try_into()
            .map_err(|e: toml::de::Error| DevError::Config(format!("[{key}]: {e}")))?;
        let mut cfg = LintsConfig {
            allow: Vec::with_capacity(raw.allow.len()),
            allow_exact: raw.allow_exact,
        };
        for lint in raw.allow {
            if lint.trim().is_empty() {
                return Err(DevError::Config(format!(
                    "[{key}] allow has a blank entry - name a lint (e.g. \
                     \"clippy::unused_async\")."
                )));
            }
            if lint.starts_with('-') || lint.chars().any(char::is_whitespace) {
                return Err(DevError::Config(format!(
                    "[{key}] allow entry '{lint}' is not a bare lint name - list \
                     lint names only (e.g. \"clippy::unused_async\"), not flags."
                )));
            }
            cfg.allow.push(check::LintName::parse(&lint));
        }
        match &mut merged {
            Some(acc) => acc.merge(cfg),
            None => merged = Some(cfg),
        }
    }
    Ok(merged)
}

/// Parse the optional `[rustdoc]` section. Absent -> `None`.
fn parse_rustdoc(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<RustdocConfig>, DevError> {
    let Some(value) = table.get("rustdoc") else {
        return Ok(None);
    };
    value
        .clone()
        .try_into()
        .map(Some)
        .map_err(|e: toml::de::Error| DevError::Config(format!("[rustdoc]: {e}")))
}

/// Parse the optional `[manifest]` section. Validate even inactive selectors.
fn parse_manifest(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<ManifestConfig>, DevError> {
    let Some(value) = table.get("manifest") else {
        return Ok(None);
    };
    let cfg: ManifestConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[manifest]: {e}")))?;
    crate::manifest::validate_config(&cfg)?;
    if let Some(ag) = &cfg.adapter_group {
        // The engine's `labelled_group_keys` finds the group whose header
        // comment `contains(marker)`, and `contains("")` is always true - a
        // blank marker binds to the *first* comment-labelled group in the
        // manifest rather than the intended one. Reject it here.
        if ag.marker.trim().is_empty() {
            return Err(DevError::Config(
                "[manifest.adapter_group] has an empty `marker` - it would match \
                 the first comment-labelled dependency group rather than the \
                 intended one. Name a substring of the group's header comment."
                    .into(),
            ));
        }
        // With an empty `forbidden_in`, `check_adapter_group` skips every
        // manifest (`forbidden_in.iter().any(...)` is always false), so the
        // whole check is a guaranteed no-op. Reject it as pointless config.
        if ag.forbidden_in.is_empty() {
            return Err(DevError::Config(
                "[manifest.adapter_group] has an empty `forbidden_in` - the check \
                 would never flag anything. List the package names that must not \
                 depend on the adapter group."
                    .into(),
            ));
        }
        for pkg in &ag.forbidden_in {
            if pkg.trim().is_empty() {
                return Err(DevError::Config(
                    "[manifest.adapter_group] has a blank string in `forbidden_in`.".into(),
                ));
            }
        }
    }
    Ok(Some(cfg))
}

/// Parse the optional `[deps]` section. Absent -> `None`.
fn parse_deps(table: &toml::map::Map<String, toml::Value>) -> Result<Option<DepsConfig>, DevError> {
    let Some(value) = table.get("deps") else {
        return Ok(None);
    };
    let cfg: DepsConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[deps]: {e}")))?;
    Ok(Some(cfg))
}

/// Parse the optional `[header]` section. Absent -> `None`. Requires a
/// non-empty `paths` list and `pattern`.
fn parse_header(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<HeaderConfig>, DevError> {
    let Some(value) = table.get("header") else {
        return Ok(None);
    };
    let cfg: HeaderConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[header]: {e}")))?;
    if cfg.paths.is_empty() {
        return Err(DevError::Config(
            "[header] requires a non-empty `paths` list".into(),
        ));
    }
    if cfg.pattern.trim().is_empty() {
        return Err(DevError::Config(
            "[header] requires a non-empty `pattern`".into(),
        ));
    }
    crate::header::selection(&cfg)?;
    Ok(Some(cfg))
}

/// `skip_test` is the legacy spelling of `test_code`: the two keys are one
/// scalar slot. The other spelling of `key`, if it has one.
fn textlint_alias(key: &str) -> Option<&'static str> {
    match key {
        "skip_test" => Some("test_code"),
        "test_code" => Some("skip_test"),
        _ => None,
    }
}

/// Whether `table` already fills `key`'s slot, under either spelling.
fn textlint_slot_taken(table: &toml::value::Table, key: &str) -> bool {
    table.contains_key(key) || textlint_alias(key).is_some_and(|a| table.contains_key(a))
}

/// One authored table - a rule or a preset - may spell the `test_code` slot
/// only one way.
fn reject_both_spellings(body: &toml::value::Table, label: &str) -> Result<(), DevError> {
    if body.contains_key("skip_test") && body.contains_key("test_code") {
        return Err(DevError::Config(format!(
            "{label} sets both `skip_test` and `test_code`; keep `test_code`"
        )));
    }
    Ok(())
}

/// Read a legacy `skip_test` left in a fully merged rule as `test_code`:
/// `true` is `"skip"`, `false` is `"include"`. Runs after presets merge, so a
/// malformed value a nearer table overrides never reaches it, as before.
fn normalize_skip_test(body: &mut toml::value::Table, label: &str) -> Result<(), DevError> {
    let Some(value) = body.remove("skip_test") else {
        return Ok(());
    };
    let skip = value
        .as_bool()
        .ok_or_else(|| DevError::Config(format!("{label}: `skip_test` must be a boolean")))?;
    let scope = if skip { "skip" } else { "include" };
    body.insert(
        "test_code".to_owned(),
        toml::Value::String(scope.to_owned()),
    );
    Ok(())
}

/// Parse the optional `[textlint_preset.<name>]` blocks into raw TOML tables,
/// keyed by name. They are merged into rules by [`apply_textlint_preset`]
/// *before* deserialization, so a rule that explicitly sets a field back to its
/// default (`join_wrapped_use = false`) still overrides the preset - something
/// a post-deserialization merge cannot see.
fn parse_textlint_presets(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<HashMap<String, toml::value::Table>, DevError> {
    let Some(value) = table.get("textlint_preset") else {
        return Ok(HashMap::new());
    };
    let map = value.as_table().ok_or_else(|| {
        DevError::Config(
            "[textlint_preset] must be a table of named blocks, e.g. \
             `[textlint_preset.dst-scope]`"
                .into(),
        )
    })?;
    let mut out = HashMap::new();
    for (name, body) in map {
        let body = body
            .as_table()
            .ok_or_else(|| DevError::Config(format!("[textlint_preset.{name}] must be a table")))?;
        for key in body.keys() {
            if textlint_preset_field(key) == Some(TextlintPresetField::Identity) {
                return Err(DevError::Config(format!(
                    "[textlint_preset.{name}] may not set `{key}` - it identifies a \
                     single rule, not a shared scope"
                )));
            }
            if textlint_preset_field(key).is_none() {
                return Err(DevError::Config(format!(
                    "[textlint_preset.{name}] has unknown field `{key}`"
                )));
            }
        }
        reject_both_spellings(body, &format!("[textlint_preset.{name}]"))?;
        out.insert(name.clone(), body.clone());
    }
    Ok(out)
}

/// Fold one preset into the running *combined* preset a multi-preset rule
/// resolves against, in declaration order. Scalars: the first preset to set a
/// key wins (an earlier-listed preset is never overridden by a later one), so
/// precedence follows declaration order. Lists concatenate in declaration order
/// (`preset = ["a", "b"]` -> `a`'s entries then `b`'s). The combined table is
/// then layered under the rule by [`apply_textlint_preset`], which keeps every
/// preset entry ahead of the rule's own - so the final list is
/// `a ++ b ++ rule`, matching the first-listed-wins order scalars already use.
fn merge_preset_into_combined(combined: &mut toml::value::Table, preset: &toml::value::Table) {
    for (key, preset_value) in preset {
        if textlint_preset_field(key) == Some(TextlintPresetField::List) {
            // Preserve the established fallback for malformed lists: an
            // array already accumulated ignores a non-array, and an array
            // can replace an earlier malformed value.
            if let Some(toml::Value::Array(existing)) = combined.get_mut(key) {
                if let Some(add) = preset_value.as_array() {
                    existing.extend(add.iter().cloned());
                }
            } else {
                combined.insert(key.clone(), preset_value.clone());
            }
        } else if !textlint_slot_taken(combined, key) {
            // First-listed preset wins for scalars.
            combined.insert(key.clone(), preset_value.clone());
        }
    }
}

/// Layer `preset` underneath `rule`: nearest value wins, so a key the rule sets
/// itself is left alone. The string-list fields are the exception and
/// concatenate preset-first. `preset` is the already-combined table when a rule
/// names several (see [`merge_preset_into_combined`]).
fn apply_textlint_preset(rule: &mut toml::value::Table, preset: &toml::value::Table) {
    for (key, preset_value) in preset {
        let Some(rule_value) = rule.get(key) else {
            if !textlint_slot_taken(rule, key) {
                rule.insert(key.clone(), preset_value.clone());
            }
            continue;
        };
        if textlint_preset_field(key) != Some(TextlintPresetField::List) {
            continue;
        }
        if let (Some(from_preset), Some(from_rule)) =
            (preset_value.as_array(), rule_value.as_array())
        {
            let mut merged = from_preset.clone();
            merged.extend(from_rule.iter().cloned());
            rule.insert(key.clone(), toml::Value::Array(merged));
        }
    }
}

/// Pull the `preset` key off a raw rule table, accepting either a single name
/// or a list of them. Removing it keeps the authored rule's `deny_unknown_fields`
/// intact - the merged table it eventually sees has no `preset` field.
fn take_textlint_presets(
    body: &mut toml::value::Table,
    label: &str,
) -> Result<Vec<String>, DevError> {
    let Some(value) = body.remove("preset") else {
        return Ok(Vec::new());
    };
    match value {
        toml::Value::String(s) => Ok(vec![s]),
        toml::Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_owned).ok_or_else(|| {
                    DevError::Config(format!(
                        "[[textlint]] {label}: `preset` list entries must be strings"
                    ))
                })
            })
            .collect(),
        _ => Err(DevError::Config(format!(
            "[[textlint]] {label}: `preset` must be a preset name or a list of them"
        ))),
    }
}

/// Error for a `[textlint_preset.<name>]` block that no rule references. Dead
/// config that loads clean is exactly what this parser rejects everywhere else,
/// so an unused preset is a load-time error too.
fn unreferenced_preset_err(name: &str) -> DevError {
    DevError::Config(format!(
        "[textlint_preset.{name}] is defined but no `[[textlint]]` rule \
         references it (via `preset = \"{name}\"`). Reference it from a rule or \
         delete the block."
    ))
}

/// Parse the optional `[[textlint]]` array of rules. Absent -> empty. Each rule
/// needs a `name`, `pattern`, and non-empty `paths`. A rule may name one or
/// more `[textlint_preset.<name>]` blocks via `preset`; those are combined in
/// declaration order (see [`merge_preset_into_combined`]) and layered under the
/// rule (see [`apply_textlint_preset`]), so `paths` may come from the preset.
/// A remaining preset that no rule references is rejected. Composition drops
/// unreferenced user-only preset tables before parsing to preserve load behavior.
pub(crate) fn parse_textlint(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<TextlintRule>, DevError> {
    let presets = parse_textlint_presets(table)?;
    // Presets referenced by at least one rule; anything left over is dead.
    let mut referenced: HashSet<String> = HashSet::new();
    let Some(value) = table.get("textlint") else {
        // No rules at all, so any defined preset is unreferenced.
        if let Some(name) = presets.keys().next() {
            return Err(unreferenced_preset_err(name));
        }
        return Ok(Vec::new());
    };
    if value.is_table() {
        return Err(DevError::Config(
            "[textlint] (table form) is not supported. Use one or more \
             `[[textlint]]` array-of-table entries."
                .into(),
        ));
    }
    let entries = value.as_array().ok_or_else(|| {
        DevError::Config("[[textlint]] must be a sequence of array-of-table entries".into())
    })?;
    let mut rules: Vec<AuthoredTextlintRule> = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut body = entry
            .as_table()
            .cloned()
            .ok_or_else(|| DevError::Config("[[textlint]] entry is not a table".into()))?;
        let label = body
            .get("name")
            .and_then(|v| v.as_str())
            .map_or_else(|| "<unnamed>".to_owned(), |n| format!("{n:?}"));
        reject_both_spellings(&body, &format!("[[textlint]] {label}"))?;
        // Combine the named presets in declaration order into one table, then
        // layer that under the rule - so a later preset never reorders an
        // earlier one's list entries ahead of it.
        let mut combined = toml::value::Table::new();
        for name in take_textlint_presets(&mut body, &label)? {
            let preset = presets.get(&name).ok_or_else(|| {
                DevError::Config(format!(
                    "[[textlint]] {label} references unknown preset {name:?}; \
                     define it as [textlint_preset.{name}]"
                ))
            })?;
            merge_preset_into_combined(&mut combined, preset);
            referenced.insert(name);
        }
        apply_textlint_preset(&mut body, &combined);
        normalize_skip_test(&mut body, &format!("[[textlint]] {label}"))?;
        let rule: AuthoredTextlintRule = toml::Value::Table(body)
            .try_into()
            .map_err(|e: toml::de::Error| DevError::Config(format!("[[textlint]] {label}: {e}")))?;
        rules.push(rule);
    }
    for rule in &rules {
        if rule.name.trim().is_empty() {
            return Err(DevError::Config(
                "[[textlint]] entry has empty `name`".into(),
            ));
        }
        if rule.pattern.is_empty() {
            return Err(DevError::Config(format!(
                "[[textlint]] {:?} has empty `pattern`",
                rule.name
            )));
        }
        if rule.paths.is_empty() {
            return Err(DevError::Config(format!(
                "[[textlint]] {:?} has empty `paths`",
                rule.name
            )));
        }
    }
    // Every defined preset must have been drawn on by a rule above.
    for name in presets.keys() {
        if !referenced.contains(name) {
            return Err(unreferenced_preset_err(name));
        }
    }
    rules.into_iter().map(TextlintRule::new).collect()
}

/// Parse the optional `[[script_check]]` array of gates. Absent -> empty. Each
/// entry needs a non-empty `name`, `command`, and `expect`.
fn parse_script_checks(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<ScriptCheck>, DevError> {
    let Some(value) = table.get("script_check") else {
        return Ok(Vec::new());
    };
    if value.is_table() {
        return Err(DevError::Config(
            "[script_check] (table form) is not supported. Use one or more \
             `[[script_check]]` array-of-table entries."
                .into(),
        ));
    }
    let checks: Vec<ScriptCheck> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[script_check]]: {e}")))?;
    for check in &checks {
        if check.name.trim().is_empty() {
            return Err(DevError::Config(
                "[[script_check]] entry has empty `name`".into(),
            ));
        }
        if check.command.trim().is_empty() {
            return Err(DevError::Config(format!(
                "[[script_check]] {:?} has empty `command`",
                check.name
            )));
        }
        // Preserve whitespace-only sentinels, including the empty-output
        // match they represent in exact mode after trimming.
        if check.expect.is_empty() {
            return Err(DevError::Config(format!(
                "[[script_check]] {:?} has empty `expect`",
                check.name
            )));
        }
        if let Some(note) = &check.note
            && (note.trim().is_empty() || note.contains(['\n', '\r']))
        {
            return Err(DevError::Config(format!(
                "[[script_check]] {:?} has a blank or multi-line `note` prefix",
                check.name
            )));
        }
    }
    Ok(checks)
}

/// Refuse a project-contributed `[[script_check]]` with `when = "gate"` in a
/// config where no `[test.profiles.*]` declares `certifies = "complete"`.
/// Only a complete claim runs such an entry, so with no complete profile it
/// would never run in any `brokkr check` and nothing would say so; `when =
/// "off"` plus `check --script NAME` is the spelling for an on-demand check.
///
/// `user_owned` names the entries the user-wide layer contributed. They are
/// exempt: that file reaches every project, gate or not, and trees with no
/// `brokkr.toml`, and a project cannot edit it - such an entry just does not
/// run where there is no gate. An include is part of the project's own
/// composition, so its entries are held to the rule like `brokkr.toml`'s.
fn refuse_gate_scripts_without_gate(
    config: &DevConfig,
    user_owned: Option<&BTreeSet<String>>,
) -> Result<(), DevError> {
    let complete_declared = config.test.as_ref().is_some_and(|t| {
        t.profiles
            .values()
            .any(|p| p.certifies == Some(Certifies::Complete))
    });
    if complete_declared {
        return Ok(());
    }
    let stranded: Vec<&str> = config
        .script_checks
        .iter()
        .filter(|c| c.when == Cadence::Gate)
        .filter(|c| user_owned.is_none_or(|names| !names.contains(&c.name)))
        .map(|c| c.name.as_str())
        .collect();
    let Some(first) = stranded.first() else {
        return Ok(());
    };
    Err(DevError::Config(format!(
        "[[script_check]] {first:?} has when = \"gate\", but no [test.profiles.*] declares \
         certifies = \"complete\", so it would never run{}. Add a complete profile, or set \
         when = \"off\" on the entry and run it on demand with `brokkr check --script \
         {first}` (an included entry is overridden by repeating it in full under its name).",
        if stranded.len() > 1 {
            format!(" (nor would {})", stranded[1..].join(", "))
        } else {
            String::new()
        }
    )))
}

/// Parse the optional top-level `disable_toolchain = true`. Absent is `false`.
fn parse_disable_toolchain(table: &toml::map::Map<String, toml::Value>) -> Result<bool, DevError> {
    match table.get("disable_toolchain") {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| DevError::Config("disable_toolchain must be a boolean".into())),
    }
}

/// Parse the optional top-level `fmt_check = true`, which adds check's `fmt`
/// phase. Absent means off. A `[fmt_check]` *table* is not this key but a
/// hostname section ([`VALUE_KEYS`]).
fn parse_fmt_check(table: &toml::map::Map<String, toml::Value>) -> Result<bool, DevError> {
    match table.get("fmt_check").filter(|value| !value.is_table()) {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| DevError::Config("fmt_check must be a boolean".into())),
    }
}

/// Parse the optional top-level `strip_rustflags = [...]`: flags removed from
/// the tree's own cargo config for the locked window. Each entry is validated
/// here, and two entries naming the same units (`-Cx` and `-C x`) are refused
/// as duplicates. A `[strip_rustflags]` *table* is not this key but a
/// hostname section, as it always was ([`VALUE_KEYS`]).
fn parse_strip_rustflags(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<crate::cargo_config_strip::StripSpec>, DevError> {
    let Some(value) = table
        .get("strip_rustflags")
        .filter(|value| !value.is_table())
    else {
        return Ok(Vec::new());
    };
    let entries = value
        .as_array()
        .ok_or_else(|| DevError::Config("strip_rustflags must be an array".into()))?;
    let mut specs: Vec<crate::cargo_config_strip::StripSpec> = Vec::with_capacity(entries.len());
    for entry in entries {
        let spec = crate::cargo_config_strip::StripSpec::parse(entry)?;
        if let Some(earlier) = specs.iter().find(|earlier| earlier.same_as(&spec)) {
            return Err(DevError::Config(format!(
                "strip_rustflags lists {:?} and {:?}, which name the same flag",
                earlier.raw(),
                spec.raw()
            )));
        }
        specs.push(spec);
    }
    Ok(specs)
}

/// Parse the optional top-level `capture_env = ["PBFHOGG*", "MALLOC_CONF"]`
/// list. Each entry is either an exact env var name or a `PREFIX*` glob;
/// `*` is only supported as the final character.
///
/// Validated eagerly to catch three footguns before they silently do
/// the wrong thing: bare `"*"` (would match *every* env var, including
/// PATH, SSH_AUTH_SOCK, and any API tokens - those would then land in
/// the results DB); empty strings; and patterns with `*` anywhere
/// other than the tail (like `"FOO*BAR"`, which today is treated as an
/// exact name and silently matches nothing).
fn parse_capture_env(table: &toml::map::Map<String, toml::Value>) -> Result<Vec<String>, DevError> {
    let Some(value) = table.get("capture_env") else {
        return Ok(Vec::new());
    };
    let arr = value
        .as_array()
        .ok_or_else(|| DevError::Config("capture_env must be an array of strings".into()))?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let raw = entry.as_str().ok_or_else(|| {
            DevError::Config(format!("capture_env entries must be strings (got {entry})"))
        })?;
        let s = raw.trim();
        if s.is_empty() {
            return Err(DevError::Config(
                "capture_env contains an empty string".into(),
            ));
        }
        if s == "*" {
            return Err(DevError::Config(
                "capture_env pattern '*' would capture every env var \
                 (PATH, credentials, …) into results.db - refusing. \
                 List the specific prefixes you want."
                    .into(),
            ));
        }
        // `*` is only legal as the last character. `FOO*BAR` and `*FOO`
        // are rejected rather than silently treated as exact names that
        // never match.
        let star_count = s.matches('*').count();
        if star_count > 0 && !s.ends_with('*') {
            return Err(DevError::Config(format!(
                "capture_env pattern {s:?}: '*' is only supported as the \
                 trailing character (got '*' elsewhere)"
            )));
        }
        if star_count > 1 {
            return Err(DevError::Config(format!(
                "capture_env pattern {s:?}: only a single trailing '*' \
                 is supported"
            )));
        }
        out.push(s.to_owned());
    }
    Ok(out)
}

/// Top-level keys owned by brokkr rather than hostnames. Composition consumes
/// `include` before this parser sees the merged table; it stays here so the
/// parser and the config reference share one key universe. Project-owned
/// sections are reserved too; their names live with their acceptance rule in
/// `project_config::PROJECT_SECTIONS`.
pub(crate) const SECTIONS: &[&str] = &[
    "project",
    "include",
    "host",
    "dependency_rule",
    "check",
    "test",
    "quarantine",
    "capture_env",
    "gremlins",
    "header",
    "textlint",
    "textlint_preset",
    "script_check",
    "manifest",
    "rustdoc",
    "deps",
    "clippy",
    "lints",
    "bin",
    "member_check",
    "fixture_lint",
    "disable_toolchain",
    "cargo_env",
    "bench",
    "bench_params",
    "data",
];

/// Top-level keys brokkr claims only when their value is not a table. A
/// non-table top-level value has never loaded, so claiming one breaks no
/// config, while a table under the same name stays the hostname section it
/// always was - the kernel accepts any bytes as a hostname. An array of tables
/// is not a table, so `[[lint_sweep]]` is claimed while a `[lint_sweep]`
/// hostname section keeps loading.
pub(crate) const VALUE_KEYS: &[&str] = &[
    "strip_rustflags",
    "lint_sweep",
    "install",
    "bench_lib",
    "bench_scripts",
    "bench_scripts_exempt",
    "bench_tests",
    "fmt_check",
];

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

/// Whether the top-level `key`, holding `value`, is a `[<hostname>]` section
/// (or, not being a table, a misplaced one): neither a reserved section, nor
/// a value key brokkr claims. The explicit `[host]` namespace is a reserved
/// section. A script bench's resolved view (`crate::bench::view`) drops
/// exactly these.
pub(crate) fn is_host_key(key: &str, value: &toml::Value) -> bool {
    // A legacy host called `program` can use any of the accepted host fields,
    // including opaque tilegen tables. Give that existing shape precedence.
    if key == "program" {
        return parse_host_config(key, value).is_ok();
    }
    if SECTIONS.contains(&key)
        || project_config::PROJECT_SECTIONS
            .iter()
            .any(|section| section.key == key)
    {
        return false;
    }
    value.is_table() || !VALUE_KEYS.contains(&key)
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

/// The `[gremlins]` section exactly as it appears in TOML, before `allow`/`ban`
/// codepoint strings are parsed into char sets.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GremlinsRaw {
    #[serde(default)]
    disable: bool,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    ban: Vec<String>,
}

/// Parse the optional `[gremlins]` section from the root table.
///
/// Validates each `exclude` entry (no empty strings - a blank prefix would
/// match every path and silently disable the whole scan - and no absolute
/// paths), compiles the `include` globs, and parses `allow`/`ban` `U+XXXX`
/// codepoints into char sets. A codepoint listed in both is allowed - `allow`
/// wins at scan time, so allow-listing exceptions to a banned range is the
/// intended usage.
fn parse_gremlins(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<GremlinsConfig>, DevError> {
    let Some(value) = table.get("gremlins") else {
        return Ok(None);
    };
    let raw: GremlinsRaw = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("gremlins: {e}")))?;
    for entry in &raw.exclude {
        if entry.trim().is_empty() {
            return Err(DevError::Config(
                "[gremlins].exclude contains an empty string - a blank prefix \
                 would skip every file. List the directories to exclude."
                    .into(),
            ));
        }
        if Path::new(entry).is_absolute() {
            return Err(DevError::Config(format!(
                "[gremlins].exclude entry {entry:?} is absolute; exclusions are \
                 project-root-relative directories."
            )));
        }
        // `.` / `./` (any path whose only components are the current-dir marker)
        // passes the empty/absolute gates but matches nothing at scan time:
        // `is_excluded` compares `rel.starts_with(".")`, false for every real
        // path. Reject it rather than let it silently exclude the whole tree of
        // nothing.
        let all_curdir = Path::new(entry)
            .components()
            .all(|c| c == std::path::Component::CurDir);
        if all_curdir {
            return Err(DevError::Config(format!(
                "[gremlins].exclude entry {entry:?} normalizes to the current \
                 directory and would exclude nothing. List the directories to \
                 exclude (relative to the project root)."
            )));
        }
    }

    // Compiled here, after composition, so an invalid glob is a load error
    // naming the key, as `[header]` paths are.
    let include_set = crate::globs::build_set(&raw.include, "[gremlins].include")?;
    let allow = parse_codepoint_set("allow", &raw.allow)?;
    let ban = parse_codepoint_set("ban", &raw.ban)?;
    // A codepoint appearing in both `allow` and `ban` is NOT an error: the
    // classifier resolves `allow` before `ban` (allow wins over
    // everything), so `ban = ["U+2000..U+206F"]` + `allow = ["U+2011"]` - ban a
    // block, keep one character - is the canonical, semantically-valid form.
    // Rejecting the overlap here would be stricter than the runtime it guards.

    Ok(Some(GremlinsConfig {
        disable: raw.disable,
        exclude: raw.exclude,
        include: raw.include,
        include_set,
        allow,
        ban,
    }))
}

/// Parse a `[gremlins]` `allow`/`ban` list into a [`CodepointSet`]. Each entry
/// is either a `U+XXXX` singleton or a `U+AAAA..U+BBBB` range (both ends
/// inclusive; `..=` is also accepted).
fn parse_codepoint_set(field: &str, entries: &[String]) -> Result<CodepointSet, DevError> {
    let mut out = CodepointSet::default();
    for entry in entries {
        if entry.contains("..") {
            let range = parse_codepoint_range(entry)
                .map_err(|msg| DevError::Config(format!("[gremlins].{field}: {msg}")))?;
            out.ranges.push(range);
        } else {
            let c = parse_codepoint(entry)
                .map_err(|msg| DevError::Config(format!("[gremlins].{field}: {msg}")))?;
            out.singles.insert(c);
        }
    }
    Ok(out)
}

/// Parse a `U+AAAA..U+BBBB` (or `..=`) codepoint range. Both ends inclusive;
/// the low end must not exceed the high end.
fn parse_codepoint_range(s: &str) -> Result<std::ops::RangeInclusive<u32>, String> {
    let t = s.trim();
    let (lo_s, hi_s) = t
        .split_once("..=")
        .or_else(|| t.split_once(".."))
        .ok_or_else(|| format!("{t:?}: malformed range, expected U+AAAA..U+BBBB"))?;
    let lo = parse_codepoint(lo_s)? as u32;
    let hi = parse_codepoint(hi_s)? as u32;
    if lo > hi {
        return Err(format!(
            "{t:?}: range start U+{lo:04X} is greater than end U+{hi:04X}"
        ));
    }
    Ok(lo..=hi)
}

/// Parse one `U+XXXX` token into a `char`. Accepts a case-insensitive `U+`
/// prefix followed by 1-6 hex digits. Rejects anything else so the config
/// itself stays ASCII (no literal, possibly-invisible gremlin characters in
/// `brokkr.toml`).
fn parse_codepoint(s: &str) -> Result<char, String> {
    let t = s.trim();
    let hex = t
        .strip_prefix("U+")
        .or_else(|| t.strip_prefix("u+"))
        .ok_or_else(|| format!("{t:?} must be a codepoint in U+XXXX form, e.g. \"U+2011\""))?;
    if hex.is_empty() || hex.len() > 6 {
        return Err(format!("{t:?}: expected 1-6 hex digits after `U+`"));
    }
    let cp =
        u32::from_str_radix(hex, 16).map_err(|_| format!("{t:?}: {hex:?} is not hexadecimal"))?;
    char::from_u32(cp)
        .ok_or_else(|| format!("{t:?}: U+{cp:04X} is not a valid Unicode scalar value"))
}

/// Parse the optional `[[dependency_rule]]` array of tables.
fn parse_dependency_rules(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<DependencyRule>, DevError> {
    let Some(value) = table.get("dependency_rule") else {
        return Ok(Vec::new());
    };
    if value.is_table() {
        return Err(DevError::Config(
            "[dependency_rule] (table form) is not supported. Use one or \
             more `[[dependency_rule]]` array-of-table entries with `from` \
             and `forbid` or `allow`."
                .into(),
        ));
    }

    let rules: Vec<DependencyRule> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[dependency_rule]]: {e}")))?;

    for (idx, rule) in rules.iter().enumerate() {
        let label = crate::dependency_rules::rule_label(rule, idx);
        if rule
            .name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err(DevError::Config(format!(
                "[[dependency_rule]] {label} has empty `name`"
            )));
        }
        if rule.from.is_empty() {
            return Err(DevError::Config(format!(
                "[[dependency_rule]] {label} has empty `from` list"
            )));
        }
        if rule.from.iter().any(|value| value.trim().is_empty()) {
            return Err(DevError::Config(format!(
                "[[dependency_rule]] {label} has blank string in `from`"
            )));
        }
        crate::dependency_rules::RulePolarity::from_config(rule, &label)?;
    }

    Ok(rules)
}

crate::policy::declare! {
    CONFIG_PARSER_POLICIES in "src/config_parts/parser.rs" {
        /// Shortest test-name substring a `skip` / `only` filter may carry.
        ///
        /// A very short substring is a substring of nearly every test name, so it
        /// excludes (or selects) tests nobody chose while satisfying the coverage
        /// phase's alive-check vacuously - it always matches something. The floor is
        /// the cheap half of the same principle: the alive-check catches a filter that
        /// matches too little, this catches one that matches too much.
        ///
        /// Enforced at LOAD rather than in the coverage phase, deliberately. The
        /// coverage phase runs only under `certifies = "complete"`, so a floor living
        /// there would never see a filter on any other profile - and a degenerate
        /// filter is degenerate wherever it is declared. Loading is also where the
        /// config location is known exactly, without carrying provenance forward.
        ///
        /// The escape hatch for a genuinely broad filter is a longer substring, not an
        /// opt-in flag: no case has needed one, and a `broad = true` marker is config
        /// surface that would be copied more often than it is earned.
        const MIN_FILTER_LEN: Bytes(usize) = 4;
        "Minimum config filter length";
    }
}

/// Validate `exclude_tests` entries: target names or globs over the characters
/// a cargo target name and a glob use. The names are also interpolated into a
/// nextest filterset for the nextest lane, so anything else is refused rather
/// than escaped - a wrongly escaped exclusion silently changes what runs.
fn validate_exclude_tests(names: &[String], at: &str) -> Result<(), DevError> {
    for name in names {
        let ok = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '*' | '?'));
        if !ok {
            return Err(DevError::Config(format!(
                "{at} has `exclude_tests` entry {name:?}; an entry is a test target name, or a \
                 glob over one using `*` and `?` (letters, digits, `_`, `-`)."
            )));
        }
    }
    Ok(())
}

/// Reject a degenerate `skip` / `only` substring. `at` names the config block.
fn validate_filter_floor(kind: &str, pattern: &str, at: &str) -> Result<(), DevError> {
    let trimmed = pattern.trim();
    if trimmed.chars().count() >= MIN_FILTER_LEN {
        return Ok(());
    }
    Err(DevError::Config(format!(
        "{at} has `{kind}` filter \"{pattern}\", shorter than {MIN_FILTER_LEN} \
         characters. A substring that short matches nearly every test name, so \
         it suppresses (or selects) tests nobody chose while still matching \
         something - which is exactly what the coverage phase's alive-check \
         cannot detect. Write the longer substring you meant."
    )))
}

/// Parse the optional `[[check]]` array of tables.
///
/// Rejects:
/// - the legacy `[check]` singular table form (with `consumer_features`),
///   pointing the user at the migration path;
/// - duplicate `name` values across entries;
/// - empty `name` strings.
///
/// Returns an empty `Vec` when no `[[check]]` arrays are configured;
/// callers fall back to today's single `--all-features` sweep in that
/// case.
fn parse_check(table: &toml::map::Map<String, toml::Value>) -> Result<Vec<CheckEntry>, DevError> {
    let Some(value) = table.get("check") else {
        return Ok(Vec::new());
    };

    // [check] (singular table) is the old shape; reject loudly so a
    // stale brokkr.toml doesn't silently fall through to "no [[check]]
    // configured" behaviour and start running the wrong sweeps.
    if value.is_table() {
        return Err(DevError::Config(
            "[check] (table form) is no longer supported. Migrate to \
             one or more `[[check]]` array-of-table entries with \
             `name`, `features`, optional `no_default_features`, and \
             optional `build_packages`. See CLAUDE.md for examples."
                .into(),
        ));
    }

    let entries: Vec<CheckEntry> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[check]]: {e}")))?;

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for entry in &entries {
        if !seen.insert(entry.name.as_str()) && !entry.name.trim().is_empty() {
            return Err(DevError::Config(format!(
                "[[check]] has duplicate name '{}' - each entry must have a unique name.",
                entry.name
            )));
        }
        validate_check_entry(entry, "[[check]]")?;
    }
    Ok(entries)
}

/// The raw shape of one `[[install]]` entry, before the one-action rule.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInstallStep {
    name: String,
    copy: Option<RawInstallCopy>,
    run: Option<RawInstallRun>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInstallCopy {
    from: String,
    to: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInstallRun {
    command: String,
}

/// Parse the optional `[[install]]` array. Absent -> empty, and so is an
/// `[install]` table: like `lint_sweep`, the key is claimed only when its value
/// is not a table ([`VALUE_KEYS`]), so a hostname section of that name loads
/// as it always did.
///
/// Refused: a blank or repeated name; an entry with no action key or more
/// than one; a blank `command`; a `from` that is not a plain relative path
/// inside the project root; and a `to` that is not absolute or `~/`-relative.
/// Neither path may hold an empty, `.` or `..` component (a trailing slash
/// included): the destination is a path brokkr may replace wholesale and
/// must mean exactly one place, and the source must stay in the project.
fn parse_install_steps(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<InstallStep>, DevError> {
    let Some(value) = table.get("install").filter(|value| !value.is_table()) else {
        return Ok(Vec::new());
    };
    let raw: Vec<RawInstallStep> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[install]]: {e}")))?;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut steps = Vec::with_capacity(raw.len());
    for entry in raw {
        let name = entry.name;
        if name.trim().is_empty() {
            return Err(DevError::Config("[[install]] has a blank name.".into()));
        }
        if !seen.insert(name.clone()) {
            return Err(DevError::Config(format!(
                "[[install]] has duplicate name '{name}' - each step must have a unique name."
            )));
        }
        let action = match (entry.copy, entry.run) {
            (Some(copy), None) => {
                let plain = |path: &str| {
                    path.split('/')
                        .all(|c| !c.is_empty() && c != "." && c != "..")
                };
                if copy.from.trim().is_empty() || !plain(&copy.from) {
                    return Err(DevError::Config(format!(
                        "[[install]] '{name}': copy.from {:?} must name a file or directory inside \
                         the project root, as a relative path with no empty, . or .. component.",
                        copy.from
                    )));
                }
                validate_install_destination(&name, &copy.to)?;
                InstallAction::Copy {
                    from: copy.from,
                    to: copy.to,
                }
            }
            (None, Some(run)) => {
                if run.command.trim().is_empty() {
                    return Err(DevError::Config(format!(
                        "[[install]] '{name}': run.command is blank."
                    )));
                }
                InstallAction::Run {
                    command: run.command,
                }
            }
            (None, None) => {
                return Err(DevError::Config(format!(
                    "[[install]] '{name}' has no action - give it copy = {{ from, to }} or \
                     run = {{ command }}."
                )));
            }
            (Some(_), Some(_)) => {
                return Err(DevError::Config(format!(
                    "[[install]] '{name}' has both copy and run - one action per step; \
                     split it into two steps."
                )));
            }
        };
        steps.push(InstallStep { name, action });
    }
    Ok(steps)
}

/// The lexical rules for an `[[install]]` `copy.to`. Resolution against the
/// filesystem happens at install time ([`crate::install_step`]).
fn validate_install_destination(name: &str, to: &str) -> Result<(), DevError> {
    let rest = if let Some(rest) = to.strip_prefix("~/") {
        rest
    } else if let Some(rest) = to.strip_prefix('/') {
        rest
    } else {
        return Err(DevError::Config(format!(
            "[[install]] '{name}': copy.to {to:?} must be an absolute path or start with ~/."
        )));
    };
    if rest
        .split('/')
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err(DevError::Config(format!(
            "[[install]] '{name}': copy.to {to:?} has an empty, . or .. component - spell \
             the destination as one plain path, with no trailing slash."
        )));
    }
    Ok(())
}

/// Parse the optional `[[lint_sweep]]` array. Absent -> empty, and so is a
/// `[lint_sweep]` table: that key is claimed only when its value is not a
/// table ([`VALUE_KEYS`]), so a hostname section of that name loads as it
/// always did. Each entry is validated as the test-free `[[check]]` entry of
/// its shape ([`LintSweep::as_check_entry`]).
///
/// Refused: a name used twice, or also used by a `[[check]]` entry (the two
/// share the run's sweep labels and `brokkr clippy --sweep`); a name holding
/// `/`, the separator of a lanes profile's `lane/entry` labels; and a `when =
/// "gate"` entry where no `[test.profiles.*]` declares `certifies =
/// "complete"`, since only a complete claim runs it.
fn parse_lint_sweeps(
    table: &toml::map::Map<String, toml::Value>,
    check: &[CheckEntry],
    test: Option<&TestConfig>,
) -> Result<Vec<LintSweep>, DevError> {
    let Some(value) = table.get("lint_sweep").filter(|value| !value.is_table()) else {
        return Ok(Vec::new());
    };
    let entries: Vec<LintSweep> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[lint_sweep]]: {e}")))?;
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for entry in &entries {
        validate_check_entry(&entry.as_check_entry(), "[[lint_sweep]]")?;
        if !seen.insert(entry.name.as_str()) {
            return Err(DevError::Config(format!(
                "[[lint_sweep]] has duplicate name '{}' - each entry must have a unique name.",
                entry.name
            )));
        }
        if check.iter().any(|c| c.name == entry.name) {
            return Err(DevError::Config(format!(
                "[[lint_sweep]] '{0}' has the name of a [[check]] entry; the two share the run's \
                 sweep labels and `brokkr clippy --sweep {0}`, so rename one.",
                entry.name
            )));
        }
        if entry.name.contains('/') {
            return Err(DevError::Config(format!(
                "[[lint_sweep]] '{}' has a `/` in its name, the separator of a lanes profile's \
                 `lane/entry` sweep labels; pick a name without one.",
                entry.name
            )));
        }
    }
    let complete_declared = test.is_some_and(|t| {
        t.profiles
            .values()
            .any(|p| p.certifies == Some(Certifies::Complete))
    });
    if let Some(stranded) = entries
        .iter()
        .find(|e| e.when == Cadence::Gate && !complete_declared)
    {
        return Err(DevError::Config(format!(
            "[[lint_sweep]] '{0}' has when = \"gate\", but no [test.profiles.*] declares \
             certifies = \"complete\", so it would never run. Add a complete profile, or set \
             when = \"off\" and lint it on demand with `brokkr clippy --sweep {0}` (clippy only - \
             rustdoc has no on-demand runner for a lint sweep).",
            stranded.name
        )));
    }
    Ok(entries)
}

/// Reject any [`crate::child_env::RESERVED_SWEEP_ENV`] key in an env map that feeds a
/// sweep, **unconditionally** - not gated on `rustflags` being present, because
/// the hazard is the hand-set key itself: it defeats the per-sweep isolation
/// brokkr owns these keys for. cargo would build into one `CARGO_TARGET_DIR`
/// while `BROKKR_TEST_BIN_DIR` still points at another (a silent wrong-binary),
/// or a set `RUSTFLAGS` would drop the composed `--cfg` and a sim gate would
/// report green without its cfg. `at` labels the offending block.
fn reject_reserved_sweep_env(env: &BTreeMap<String, String>, at: &str) -> Result<(), DevError> {
    for &banned in crate::child_env::RESERVED_SWEEP_ENV {
        if env.contains_key(banned) {
            return Err(DevError::Config(format!(
                "{at} sets `env.{banned}`, a key brokkr composes itself (the \
                 sweep's target-dir / RUSTFLAGS isolation, or its own child \
                 protocol). A hand-set value either silently replaces the \
                 composed one (a wrong-binary BROKKR_TEST_BIN_DIR, or a dropped \
                 `--cfg`) or never takes effect. Remove it; pass extra rustc \
                 flags through a `[[check]]` entry's `rustflags` field, which \
                 auto-isolates the target dir."
            )));
        }
    }
    Ok(())
}

/// Validate one `[[check]]` entry's fields (name, package lists, env, and the
/// rustflags/filter fields). Split out of `parse_check` to keep that function
/// under the line ceiling; duplicate-name detection stays in the caller since
/// it is cross-entry. `section` names the table in messages: a `[[lint_sweep]]`
/// is validated as the test-free `[[check]]` entry of its shape.
fn validate_check_entry(entry: &CheckEntry, section: &str) -> Result<(), DevError> {
    if entry.name.trim().is_empty() {
        return Err(DevError::Config(format!(
            "{section} entry has empty `name` - every entry needs a label \
             used by output and by name references."
        )));
    }
    let at = format!("{section} entry '{}'", entry.name);
    for (field, values) in [
        ("packages", &entry.packages),
        ("test_exclude_packages", &entry.test_exclude_packages),
        ("build_packages", &entry.build_packages),
        ("rustflags", &entry.rustflags),
        ("tests", &entry.tests),
        ("exclude_tests", &entry.exclude_tests),
        ("skip", &entry.skip),
        ("only", &entry.only),
    ] {
        for v in values {
            if v.trim().is_empty() {
                return Err(DevError::Config(format!(
                    "{at} has a blank string in `{field}`."
                )));
            }
        }
    }
    validate_exclude_tests(&entry.exclude_tests, &at)?;
    for s in &entry.skip {
        validate_filter_floor("skip", s, &at)?;
    }
    for o in &entry.only {
        validate_filter_floor("only", o, &at)?;
    }
    // A budget of zero would run nothing while reading as "parallel on".
    // There is no "unlimited" spelling on purpose: the whole point of the key
    // is that the in-flight count is bounded by a number the project chose,
    // and an unbounded lane is the 56-concurrent-tests mistake the budget
    // exists to make unspellable. `"cores"` is bounded too: by the host's
    // physical cores, never its logical CPUs.
    if let Some(p) = &entry.parallel
        && p.budget == Some(BudgetSpec::Count(0))
    {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `parallel.budget = 0`; the budget is a \
             count of tests allowed in flight and must be at least 1.",
            entry.name
        )));
    }
    if !entry.packages.is_empty() && !entry.test_exclude_packages.is_empty() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets both `packages` (-p scoping) and \
             `test_exclude_packages` (--workspace --exclude); they are \
             mutually exclusive test-selection modes.",
            entry.name
        )));
    }
    // Package mode resolves ONE cargo invocation per selected package, so it
    // needs an explicit positive package set to enumerate. It is also what
    // keeps this pin and the parallel lane's workspace promotion from ever
    // being live at once: promotion requires an empty `packages`, so a
    // non-empty one makes the two mutually exclusive by construction rather
    // than by a runtime check that could be forgotten.
    if entry.feature_unification == FeatureUnification::Package && entry.packages.is_empty() {
        return Err(DevError::Config(format!(
            "{at} sets `feature_unification = \"package\"` with no `packages`. \
             Package mode resolves each selected package on its own, so it needs an explicit \
             package list to resolve - name the package(s) whose install-shape you are checking."
        )));
    }
    // Contradictory selection models: package mode names packages positively
    // and resolves each alone, while `test_exclude_packages` is a
    // `--workspace --exclude` subtraction. The `packages` refusal above
    // already makes this unreachable, but the diagnostic is worth having
    // explicitly - the two keys read as compatible and are not.
    if entry.feature_unification == FeatureUnification::Package
        && !entry.test_exclude_packages.is_empty()
    {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `feature_unification = \"package\"` with \
             `test_exclude_packages`. Package mode selects packages positively and resolves each \
             one separately; `--workspace --exclude` is the opposite model. Use `packages`.",
            entry.name
        )));
    }
    validate_check_entry_harness(entry)?;
    validate_check_entry_doc_only(entry)?;
    for key in entry.env.keys() {
        if key.trim().is_empty() {
            return Err(DevError::Config(format!("{at} has a blank `env` key.")));
        }
    }
    reject_reserved_sweep_env(&entry.env, &at)?;
    validate_check_entry_target(entry, &at)?;
    if entry.profile_required && entry.profile.is_none() {
        return Err(DevError::Config(format!(
            "{at} sets `profile_required = true` with no `profile`. The key says the sweep runs \
             only under its pinned profile - name it with `profile = \"dev\"` or \
             `profile = \"release\"`, or drop `profile_required`."
        )));
    }
    if entry.curated
        && entry.tests.is_empty()
        && !entry.lib_tests
        && entry.exclude_tests.is_empty()
        && entry.skip.is_empty()
        && entry.only.is_empty()
    {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `curated = true` but carries no \
             `tests`/`lib_tests`/`exclude_tests`/`skip`/`only` filters of its own. Curated means \"this \
             shape exists to run a hand-picked subset\"; an unfiltered entry \
             is a full sweep and must stay in the coverage universe - drop \
             `curated` or add the filters that define the subset.",
            entry.name
        )));
    }
    Ok(())
}

/// The `target` key on one `[[check]]` entry: a bare triple name, and the one
/// source of the sweep's build target.
fn validate_check_entry_target(entry: &CheckEntry, at: &str) -> Result<(), DevError> {
    let Some(target) = &entry.target else {
        return Ok(());
    };
    // Spelling only: what a `{host_arch}` template names depends on the host,
    // and config load must not.
    if crate::target_platform::TargetSpec::parse(target).is_none() {
        return Err(DevError::Config(format!(
            "{at} sets `target = {target:?}`; it must be a bare target triple \
             such as \"x86_64-unknown-linux-musl\", or one opening with `{}` for the \
             host's architecture (\"{}-unknown-linux-musl\"). Custom .json target specs \
             are not supported.",
            crate::target_platform::HOST_ARCH,
            crate::target_platform::HOST_ARCH,
        )));
    }
    if entry.env.contains_key("CARGO_BUILD_TARGET") {
        return Err(DevError::Config(format!(
            "{at} sets both `target` and `env.CARGO_BUILD_TARGET`; `target` is \
             the sweep's build target. Drop the env key."
        )));
    }
    Ok(())
}

/// The `doc_only = true` composition rules on one `[[check]]` entry.
fn validate_check_entry_doc_only(entry: &CheckEntry) -> Result<(), DevError> {
    if !entry.doc_only {
        return Ok(());
    }
    // Doctests live in the `--doc` pseudo-target: no binaries to fan out
    // over, and nextest never executes them.
    if entry.parallel.is_some() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets both `doc_only` and `parallel`; doctests have no test \
             binaries to fan out over. Drop one.",
            entry.name
        )));
    }
    if entry.harness == Harness::Nextest {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets both `doc_only` and `harness = \"nextest\"`; nextest \
             never executes doctests. Drop one.",
            entry.name
        )));
    }
    // `--doc` is exclusive in cargo: it cannot combine with any other target
    // selector, so a doc-only entry owns target selection outright.
    if !entry.tests.is_empty() || entry.lib_tests || !entry.exclude_tests.is_empty() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `doc_only` with `tests`/`lib_tests`/`exclude_tests`; \
             cargo's `--doc` cannot combine with other target selectors, and a doc-only run \
             has no test binaries to exclude. Scope with `packages` or features instead.",
            entry.name
        )));
    }
    // Doctests cannot be enumerated (rustdoc has no stable listing contract),
    // so a filter on a doc-only entry could never be audited for liveness -
    // a dead one would silently widen or narrow the doctest run forever.
    if !entry.skip.is_empty() || !entry.only.is_empty() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `doc_only` with `skip`/`only` filters; doctests cannot \
             be enumerated, so these filters could never be checked for liveness. Scope with \
             `packages` or features instead.",
            entry.name
        )));
    }
    Ok(())
}

/// The `harness = "nextest"` composition rules on one `[[check]]` entry.
fn validate_check_entry_harness(entry: &CheckEntry) -> Result<(), DevError> {
    if entry.harness != Harness::Nextest {
        return Ok(());
    }
    // Two execution owners cannot share one sweep: nextest schedules its own
    // process-per-test concurrency, so brokkr's binary fan-out has nothing to
    // add and the two would fight over the machine.
    if entry.parallel.is_some() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets both `harness = \"nextest\"` and `parallel`; nextest \
             already runs tests concurrently (process-per-test, `.config/nextest.toml` \
             test-threads). Drop one.",
            entry.name
        )));
    }
    // Package mode plans one cargo resolution per package; the nextest lane
    // hands the whole build to one nextest invocation and has no per-package
    // plan. Refused rather than approximated.
    if entry.feature_unification == FeatureUnification::Package {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' combines `harness = \"nextest\"` with \
             `feature_unification = \"package\"`; the nextest lane runs one build per sweep and \
             cannot deliver per-package resolutions. Use a libtest entry for the package-mode \
             shape.",
            entry.name
        )));
    }
    Ok(())
}

/// Parse the optional `[test]` section from the root table.
///
/// Also detects the previous `[test.sweeps.*]` shape, now represented by
/// `[[check]]` entries referenced from `[test.profiles.*].sweeps`.
fn parse_test(table: &toml::map::Map<String, toml::Value>) -> Result<Option<TestConfig>, DevError> {
    let Some(value) = table.get("test") else {
        return Ok(None);
    };
    if let Some(t) = value.as_table()
        && t.contains_key("sweeps")
    {
        return Err(DevError::Config(
            "[test.sweeps] is no longer supported. Sweeps are now declared \
             as `[[check]]` array-of-table entries that profiles reference \
             by name in `[test.profiles.<name>].sweeps`."
                .into(),
        ));
    }
    let mut config: TestConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("test: {e}")))?;
    // The member-check phase was once `install_feature`; a profile written
    // against that name keeps skipping the same phase.
    for def in config.profiles.values_mut() {
        for phase in def.skip_phases.iter_mut().flatten() {
            if phase == "install_feature" {
                "member_check".clone_into(phase);
            }
        }
    }
    Ok(Some(config))
}

/// Cross-check that every sweep name referenced by a profile resolves
/// to a `[[check]]` entry. Catches typos at parse time instead of at
/// `brokkr check --profile` time.
/// Parse the `[[quarantine]]` array (absent -> empty). Shape rules are
/// enforced here so a malformed ledger never reaches the coverage phase:
/// exactly one of `pattern`/`category`, non-empty `issue` and `reason`,
/// and `"doctests"` as the only category.
fn parse_quarantine(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<QuarantineEntry>, DevError> {
    let Some(value) = table.get("quarantine") else {
        return Ok(Vec::new());
    };
    let entries: Vec<QuarantineEntry> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[quarantine]]: {e}")))?;
    for (i, q) in entries.iter().enumerate() {
        let label = q.issue.trim();

        if q.pattern.is_some() == q.category.is_some() {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: set exactly one of `pattern` (a test-name \
                 substring) or `category`."
            )));
        }
        if q.pattern.as_deref().is_some_and(|p| p.trim().is_empty()) {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: `pattern` is empty - it would match every test."
            )));
        }
        if let Some(cat) = &q.category
            && cat != "doctests"
        {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: unknown category '{cat}'. The only \
                 category is \"doctests\"."
            )));
        }

        if q.package.is_some() && q.pattern.is_none() {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: `package` only qualifies a `pattern` \
                 entry."
            )));
        }
        if q.package.as_deref().is_some_and(|p| p.trim().is_empty()) {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: `package` is empty."
            )));
        }
        if label.is_empty() || q.reason.trim().is_empty() {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: `issue` and `reason` are required - an \
                 unjustified quarantine is a graveyard with good manners."
            )));
        }
    }
    Ok(entries)
}

/// Validate a profile's `skip_phases`: it is a permission the `partial` claim
/// grants (a profile without `certifies = "partial"` may not skip phases), and
/// every named phase must be real AND skippable. `prepare` and `coverage` are
/// real (valid `failed_phase`s) but not skippable - they run only under a
/// complete claim, the opposite of the partial one `skip_phases` requires, so
/// skipping either is a guaranteed no-op and is rejected loudly rather than
/// announced.
fn validate_skip_phases(profile_name: &str, def: &ProfileDef) -> Result<(), DevError> {
    let Some(phases) = &def.skip_phases else {
        return Ok(());
    };
    if !Claim::new(def.certifies).allows_skipping_phases() {
        return Err(DevError::Config(format!(
            "[test.profiles.{profile_name}] sets `skip_phases` without \
             `certifies = \"partial\"`. Skipping phases is a permission \
             the partial claim grants; a complete or unclaimed profile \
             may not skip phases."
        )));
    }
    // Both universes come from the check phase type, so a renamed phase
    // cannot drift a second hard-coded list out of sync.
    let skippable = skippable_phase_names;
    for p in phases {
        if phase_names().any(|n| n == p.as_str()) && !skippable().any(|n| n == p.as_str()) {
            return Err(DevError::Config(format!(
                "[test.profiles.{profile_name}] skip_phases entry '{p}' \
                 cannot be skipped: it runs only under `certifies = \
                 \"complete\"`, while skip_phases requires `certifies = \
                 \"partial\"` - skipping it would do nothing. Remove it."
            )));
        }
        if !skippable().any(|n| n == p.as_str()) {
            return Err(DevError::Config(format!(
                "[test.profiles.{profile_name}] skip_phases entry '{p}' \
                 is not a skippable check phase. Valid phases: {}.",
                skippable().collect::<Vec<_>>().join(", ")
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn validate_check_against_test(
    check: &[CheckEntry],
    test: Option<&TestConfig>,
) -> Result<(), DevError> {
    let Some(t) = test else {
        return Ok(());
    };
    // A `parallel` sweep fans out over test BINARIES, and doctests have none -
    // they live in cargo's `--doc` pseudo-target. So doctests need at least
    // one entry without `parallel` to run under.
    //
    // The condition is "NOWHERE to run them", not "any parallel entry
    // exists". An earlier version tested the latter while its message told
    // the reader to add a serial sibling - so the remedy it named did not
    // clear it, and the only way out was `doctests = false` plus a
    // quarantine, which the complete-profile gate then correctly calls an
    // unaudited gap. A config that offers an escape must honour it; the
    // check and its message have to be the same check.
    if t.doctests
        && !check.is_empty()
        && check
            .iter()
            .all(|e| e.parallel.is_some() || e.harness == Harness::Nextest)
    {
        return Err(DevError::Config(
            "[test] doctests = true, but every [[check]] entry sets \
             `parallel` or `harness = \"nextest\"`. A parallel sweep fans out \
             over test binaries and doctests have none, and nextest never \
             executes doctests - so there is nowhere for them to run outside a \
             complete claim. Add a plain libtest [[check]] entry, or set doctests = \
             false: a `certifies = \"complete\"` profile runs every tested build's \
             doctests either way, in the doctest carriers it derives."
                .into(),
        ));
    }
    // `default_profile` must name an existing profile - catch a typo at load
    // time instead of at `brokkr check` time. (Checked even when `profiles` is
    // empty: a `default_profile` set with no profiles defined is always wrong.)
    if let Some(default) = &t.default_profile
        && !t.profiles.contains_key(default.as_str())
    {
        return Err(DevError::Config(format!(
            "[test].default_profile = '{default}' names no `[test.profiles.*]` entry."
        )));
    }
    // `gate_profile` must name an existing profile, and that profile must
    // certify "complete": `--gate` exists to be the invocation whose green
    // may be treated as a gate result, so a gate resolving to a partial
    // (or unaccounted legacy) profile is rejected at load time.
    if let Some(gate) = &t.gate_profile {
        let Some(def) = t.profiles.get(gate.as_str()) else {
            return Err(DevError::Config(format!(
                "[test].gate_profile = '{gate}' names no `[test.profiles.*]` entry."
            )));
        };
        if !Claim::new(def.certifies).enumerates_universe() {
            return Err(DevError::Config(format!(
                "[test].gate_profile = '{gate}' must name a profile with \
                 `certifies = \"complete\"` - the gate invocation is exactly \
                 the run whose green is allowed to mean \"ready\"."
            )));
        }
    }
    // A doctests quarantine is a complete claim's: it suppresses the doctest
    // carriers the claim derives, whatever `[test] doctests` says (that flag
    // governs inline doctests outside a complete claim only), so neither
    // combination of the two is stale at load.
    if t.profiles.is_empty() {
        return Ok(());
    }
    let names: BTreeSet<&str> = check.iter().map(|e| e.name.as_str()).collect();
    for (profile_name, def) in &t.profiles {
        let claim = Claim::new(def.certifies);
        // A profile's `env` reaches the sweep too (`build_resolved_sweep`
        // merges it into `sweep.env`, which then wins over the composed
        // isolation in `merged_env`), so the same reserved keys are rejected
        // here as on a `[[check]]` entry - a profile-set CARGO_TARGET_DIR or
        // RUSTFLAGS would silently redirect the build past the isolation.
        if let Some(env) = &def.env {
            reject_reserved_sweep_env(env, &format!("[test.profiles.{profile_name}]"))?;
        }
        // A profile's `extends` target must itself be a defined profile.
        if let Some(parent) = &def.extends
            && !t.profiles.contains_key(parent.as_str())
        {
            return Err(DevError::Config(format!(
                "[test.profiles.{profile_name}] extends '{parent}', \
                 but no `[test.profiles.*]` entry with that name exists."
            )));
        }
        validate_skip_phases(profile_name, def)?;
        let at = format!("[test.profiles.{profile_name}]");
        validate_exclude_tests(def.exclude_tests.as_deref().unwrap_or_default(), &at)?;
        for o in def.only.iter().flatten() {
            validate_filter_floor("only", o, &at)?;
        }
        for spec in def.skip.iter().flatten() {
            match spec {
                SkipSpec::Name(s) => validate_filter_floor("skip", s, &at)?,
                // The package half is an exact name, not a substring; only
                // the pattern half can be degenerate.
                SkipSpec::Qualified(q) => validate_filter_floor("skip", &q.pattern, &at)?,
            }
        }
        // A `lanes` profile is a list of runs, not a merged run: it carries
        // no run-shaping fields of its own, its lanes exist, don't nest,
        // and don't declare claims of their own.
        if let Some(lanes) = &def.lanes {
            validate_lanes_profile(profile_name, def, lanes, t)?;
        }
        // A "complete" profile's load-time rules; the finer-grained
        // narrowing (`skip`/`only`) is audited at run time by the coverage
        // phase against `[[quarantine]]`. A lanes profile was already
        // checked per-lane above.
        if claim.enumerates_universe() && def.lanes.is_none() {
            validate_complete_profile(profile_name, def)?;
        }
        // The universe of a complete profile is every `[[check]]` entry, not
        // its own sweep list - checked once at the certifying-profile level
        // (a single lane referencing a subset is correct; the composed
        // profile's union must be total).
        if claim.enumerates_universe() {
            validate_complete_universe(profile_name, t, check)?;
        }
        let Some(sweeps) = &def.sweeps else {
            continue;
        };
        for sweep in sweeps {
            if !names.contains(sweep.as_str()) {
                return Err(DevError::Config(format!(
                    "[test.profiles.{profile_name}] references sweep '{sweep}', \
                     but no `[[check]]` entry with that name exists."
                )));
            }
        }
    }
    let resolved_profiles = crate::profile::resolve_profiles_for_validation(t, check)?;
    validate_complete_test_threads(t, &resolved_profiles)?;
    Ok(())
}

/// A complete claim cannot attribute a plain libtest sweep run with cargo-
/// mediated parallelism (`test_threads` other than 1): every test shares one
/// output stream. Preparation refuses such a lane too, but only after clippy
/// and every build - and then nothing runs. Decided here from the config
/// alone, naming the profile and entry to change. Parallel-binaries, nextest
/// and doc-only entries carry their own concurrency and are not affected
/// (a count over a parallel entry is refused for every profile, in
/// `LaneExec::resolve`, before this runs).
fn validate_complete_test_threads(
    t: &TestConfig,
    resolved_profiles: &BTreeMap<String, Vec<crate::profile::SweepDecl>>,
) -> Result<(), DevError> {
    for (claim, def) in &t.profiles {
        if !Claim::new(def.certifies).requires_attribution() {
            continue;
        }
        let mut runs: BTreeSet<String> = BTreeSet::new();
        collect_run_profiles(&t.profiles, claim, &mut BTreeSet::new(), &mut runs);
        for run in &runs {
            let mut serial = BTreeSet::new();
            let mut configured_threads = None;
            for sweep in resolved_profiles.get(run).into_iter().flatten() {
                if let crate::profile::LaneExec::Serial { threads } = sweep.lane_exec()
                    && threads.is_cargo_mediated()
                {
                    configured_threads = threads.configured_count();
                    serial.insert(sweep.entry_name.clone());
                }
            }
            if serial.is_empty() {
                continue;
            }
            return Err(DevError::Config(format!(
                "[test.profiles.{run}] sets `test_threads = {}` and runs the libtest \
                 [[check]] entr{} {}, which [test.profiles.{claim}] certifies \"complete\". \
                 Cargo-mediated parallelism shares one output stream across tests and \
                 harnesses, so those executions cannot be attributed. Either drop \
                 `test_threads` from [test.profiles.{run}] or move {} to a profile without \
                 it; then `parallel = {{ budget = N }}` on {} is the concurrency the claim \
                 can attribute (a profile carrying `test_threads` may not reference a \
                 parallel entry). Either way the claim still runs the entry's doctests, in \
                 the doctest carrier it derives for a tested build no `doc_only` entry \
                 carries.",
                configured_threads.unwrap_or_default(),
                if serial.len() == 1 { "y" } else { "ies" },
                serial
                    .iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(", "),
                if serial.len() == 1 { "it" } else { "them" },
                if serial.len() == 1 {
                    "the entry"
                } else {
                    "each entry"
                },
            )));
        }
    }
    Ok(())
}

/// The non-lanes profiles `name` runs: itself, or its lanes, recursively.
fn collect_run_profiles(
    profiles: &BTreeMap<String, ProfileDef>,
    name: &str,
    visited: &mut BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    if !visited.insert(name.to_owned()) {
        return;
    }
    match profiles.get(name).and_then(|d| d.lanes.as_ref()) {
        Some(lanes) => {
            for lane in lanes {
                collect_run_profiles(profiles, lane, visited, out);
            }
        }
        None => {
            out.insert(name.to_owned());
        }
    }
}

/// Composition rules for a `lanes` profile,
/// fixed at load time so implementation details never decide them: no
/// run-shaping fields beside `lanes`, every lane exists, lanes don't nest,
/// and a lane never declares `certifies` (the claim belongs to the
/// composing profile). Under a `complete` claim, every lane must
/// individually satisfy the interim no-narrowing rule.
fn validate_lanes_profile(
    name: &str,
    def: &ProfileDef,
    lanes: &[String],
    t: &TestConfig,
) -> Result<(), DevError> {
    if lanes.is_empty() {
        return Err(DevError::Config(format!(
            "[test.profiles.{name}] declares `lanes = []` - list at least one \
             profile to compose."
        )));
    }
    if def.sweeps.is_some()
        || def.tests.is_some()
        || def.lib_tests.is_some()
        || def.exclude_tests.is_some()
        || def.only.is_some()
        || def.skip.is_some()
        || def.include_ignored.is_some()
        || def.test_threads.is_some()
        || def.isolation.is_some()
        || def.env.is_some()
        || def.extends.is_some()
    {
        return Err(DevError::Config(format!(
            "[test.profiles.{name}] combines `lanes` with run-shaping fields. \
             A lanes profile is a list of runs, not a merged run: it may carry \
             only `lanes`, `certifies`, `skip_phases`, and `description` - \
             put sweeps/filters/env on the lane profiles themselves."
        )));
    }
    for lane in lanes {
        let Some(lane_def) = t.profiles.get(lane.as_str()) else {
            return Err(DevError::Config(format!(
                "[test.profiles.{name}] references lane '{lane}', but no \
                 `[test.profiles.*]` entry with that name exists."
            )));
        };
        if lane_def.certifies.is_some() {
            return Err(DevError::Config(format!(
                "[test.profiles.{name}] lane '{lane}' declares `certifies`. \
                 Certification belongs to the composing profile; a lane is a \
                 run, not a claim."
            )));
        }
        if lane_def.lanes.is_some() {
            return Err(DevError::Config(format!(
                "[test.profiles.{name}] lane '{lane}' has lanes of its own - \
                 lanes do not nest."
            )));
        }
        if Claim::new(def.certifies).enumerates_universe() {
            validate_complete_profile(lane, lane_def).map_err(|e| match e {
                DevError::Config(msg) => DevError::Config(format!(
                    "[test.profiles.{name}] certifies \"complete\" via lanes: {msg}"
                )),
                other => other,
            })?;
        }
    }
    Ok(())
}

/// A `certifies = "complete"` profile's load-time rules. Libtest-level
/// narrowing (`skip` / `only` / `tests` / `include_ignored`) is legal and audited
/// at run time by the coverage phase - every non-run (sweep, test) pair
/// must be quarantined or the check fails as orphaned. What remains
/// structural: no `extends` (an inherited filter set defeats an explicit
/// claim). Doctests need no load-time rule here: a complete run derives a
/// carrier for every tested build no `doc_only` entry carries (or a
/// `[[quarantine]] category = "doctests"` entry suppresses them), and which
/// builds reach a doctested library is a cargo metadata fact, known only
/// when the run plans.
fn validate_complete_profile(name: &str, def: &ProfileDef) -> Result<(), DevError> {
    if def.extends.is_some() {
        return Err(DevError::Config(format!(
            "[test.profiles.{name}] cannot back a \"complete\" claim: uses `extends` (an \
             inherited filter set defeats an explicit claim)."
        )));
    }
    Ok(())
}

/// The `[[check]]` entry names a profile's runs reference, following
/// `lanes` (union across every lane) and `extends` (the closest `sweeps`
/// in the chain wins, matching resolution). A visited set guards against a
/// `lanes` cycle, and the inner walk against an `extends` cycle, so a
/// malformed config cannot spin here ahead of the resolver's own checks.
/// `brokkr check --audit` unions it over every profile.
pub(crate) fn referenced_check_entries(
    profiles: &BTreeMap<String, ProfileDef>,
    name: &str,
    visited: &mut BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    if !visited.insert(name.to_owned()) {
        return;
    }
    let Some(def) = profiles.get(name) else {
        return;
    };
    if let Some(lanes) = &def.lanes {
        for lane in lanes {
            referenced_check_entries(profiles, lane, visited, out);
        }
        return;
    }
    // Non-lanes: the effective sweep list is the closest `sweeps` up the
    // `extends` chain (child replaces parent), so walk until one is found.
    let mut cur = Some(name);
    let mut chain_seen: BTreeSet<&str> = BTreeSet::new();
    while let Some(n) = cur {
        if !chain_seen.insert(n) {
            break;
        }
        let Some(d) = profiles.get(n) else {
            break;
        };
        if let Some(sweeps) = &d.sweeps {
            for s in sweeps {
                out.insert(s.clone());
            }
            break;
        }
        cur = d.extends.as_deref();
    }
}

/// The universe of a `complete` profile is every `[[check]]` entry, not its
/// own sweep list. If the universe were the
/// sweeps a lane happens to reference, an entry no lane names would be
/// enumerated nowhere and the coverage audit would print `0 orphaned` over
/// tests that never ran - the exact hole the audit exists to close. Every
/// `[[check]]` entry is unconditional, so a complete profile must reference
/// every one. An omission is a resolve-time error. `curated = true` entries
/// are exempt: a curated
/// entry's non-run pairs are outside the universe by declaration, so an
/// unreferenced one certifies nothing without running it - which is what
/// lets a curated subset live in its own deliberately-run profile while a
/// complete gate exists.
fn validate_complete_universe(
    name: &str,
    t: &TestConfig,
    check: &[CheckEntry],
) -> Result<(), DevError> {
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    referenced_check_entries(&t.profiles, name, &mut visited, &mut referenced);
    let unreferenced: Vec<&str> = check
        .iter()
        .filter(|e| !e.curated)
        .map(|e| e.name.as_str())
        .filter(|n| !referenced.contains(*n))
        .collect();
    if !unreferenced.is_empty() {
        let (entry_word, it_word) = if unreferenced.len() == 1 {
            ("entry", "it")
        } else {
            ("entries", "them")
        };
        return Err(DevError::Config(format!(
            "[test.profiles.{name}] cannot back a \"complete\" claim: [[check]] \
             {entry_word} {} referenced by no sweep or lane. The universe of a \
             complete profile is every [[check]] entry - an unreferenced entry \
             is enumerated nowhere, so its tests would be certified without \
             running. Reference {it_word} from a lane, mark {it_word} \
             `curated = true` (a filtered hand-picked subset, outside the \
             universe), or delete the entry.",
            unreferenced.join(", "),
        )));
    }
    Ok(())
}

/// Give a migration remedy at the fields where a dataset takes a pin.
/// Dataset, snapshot and file-entry map keys are names, so inspect their
/// values for the retired field and let serde validate the rest.
fn refuse_retired_sha256(table: &toml::Table) -> Result<(), DevError> {
    fn refuse_pin(entry: &toml::Value, at: &str, pin: &str) -> Result<(), DevError> {
        if entry.get("sha256").is_some() {
            return Err(DevError::Config(format!(
                "{at}.sha256: the `sha256` key is retired. If the value is already a 32-hex \
                 XXH128 digest, rename the key to `{pin}`. Otherwise delete it, run `brokkr env`, \
                 and use the computed XXH128 digest as `{pin}`."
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

#[cfg(test)]
mod retired_dataset_pin_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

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
        let cfg = parse_dev_config(&table, &ConfigSources::default()).unwrap();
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
            let error = parse_dev_config(&table, &ConfigSources::default())
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("{section}.sha256")), "{error}");
            assert!(
                error.contains(&format!("rename the key to `{pin}`")),
                "{error}"
            );
        }
    }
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

// ---------------------------------------------------------------------------
// Host features
// ---------------------------------------------------------------------------

/// The variables `capture_env` selects from brokkr's own environment, by
/// name, unredacted: a script-bench run's captured environment, which the
/// caller redacts before storing it.
pub fn captured_env_map(config: &DevConfig) -> std::collections::BTreeMap<String, String> {
    let vars = crate::startup::environment()
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()));
    capture_env_entries(vars, &config.capture_env)
}

fn capture_env_entries(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    patterns: &[String],
) -> std::collections::BTreeMap<String, String> {
    vars.into_iter()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            if matches_capture(&name, patterns) {
                // Captures store text. Skip binary values without substituting bytes.
                Some((name, value.into_string().ok()?))
            } else {
                None
            }
        })
        .collect()
}

fn matches_capture(name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| {
        if let Some(prefix) = p.strip_suffix('*') {
            name.starts_with(prefix)
        } else {
            name == p
        }
    })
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

/// Collect every dataset key configured across every host section. The
/// results DB is shared across hosts, so the `brokkr results` view
/// should recognize dataset names from rows that originated on a
/// different machine too. Keys are returned deduped.
pub fn all_dataset_keys(config: &DevConfig) -> Vec<String> {
    use std::collections::BTreeSet;
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for host in config.hosts.values() {
        for key in host.datasets.keys() {
            keys.insert(key.clone());
        }
    }
    keys.into_iter().collect()
}

#[cfg(test)]
mod universe_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn captures_only_selected_utf8_environment_entries() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let invalid = OsString::from_vec(b"SELECT_\xff".to_vec());
        let vars = [
            ("SELECT_EMPTY".into(), "".into()),
            ("SELECT_TEXT".into(), "kept".into()),
            ("SELECT_BINARY".into(), invalid.clone()),
            ("UNRELATED".into(), invalid.clone()),
            (invalid, "also skipped".into()),
        ];
        assert_eq!(
            capture_env_entries(vars, &["SELECT_*".into()]),
            std::collections::BTreeMap::from([
                ("SELECT_EMPTY".to_owned(), String::new()),
                ("SELECT_TEXT".to_owned(), "kept".to_owned()),
            ]),
        );
    }

    fn check_entries(names: &[&str]) -> Vec<CheckEntry> {
        names
            .iter()
            .map(|n| CheckEntry {
                name: (*n).into(),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn complete_lanes_profile_must_reference_every_check_entry() {
        // A complete profile whose lanes name only
        // default+ffi leaves live+sim enumerated nowhere, so the audit would
        // print `0 orphaned` over tests that never ran.
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
lanes = ["tier1"]
[profiles.tier1]
sweeps = ["default", "ffi"]
"#,
        )
        .unwrap();
        let check = check_entries(&["default", "ffi", "live", "sim"]);
        let err = validate_check_against_test(&check, Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(err.contains("live"), "got: {err}");
        assert!(err.contains("sim"), "got: {err}");
        assert!(err.contains("referenced by no sweep or lane"), "got: {err}");
    }

    #[test]
    fn complete_single_profile_must_reference_every_check_entry() {
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
sweeps = ["default"]
"#,
        )
        .unwrap();
        let check = check_entries(&["default", "ffi"]);
        let err = validate_check_against_test(&check, Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(err.contains("ffi"), "got: {err}");
        assert!(
            err.contains("cannot back a \"complete\" claim"),
            "got: {err}"
        );
    }

    #[test]
    fn complete_profile_covering_every_entry_across_lanes_passes() {
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
lanes = ["a", "b"]
[profiles.a]
sweeps = ["default", "ffi"]
[profiles.b]
sweeps = ["live", "sim"]
"#,
        )
        .unwrap();
        let check = check_entries(&["default", "ffi", "live", "sim"]);
        validate_check_against_test(&check, Some(&cfg)).unwrap();
    }

    #[test]
    fn curated_entry_may_go_unreferenced_by_the_complete_profile() {
        // The sim shape: curated entries live in their own deliberately-run
        // profile while the gate exists. Their non-run pairs are outside the
        // universe by declaration, so an unreferenced curated entry certifies
        // nothing without running - not a hole, not an error. The uncurated
        // sibling still triggers.
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
sweeps = ["default"]
[profiles.sim]
sweeps = ["sim-live"]
"#,
        )
        .unwrap();
        let mut check = check_entries(&["default", "sim-live"]);
        check[1].curated = true;
        check[1].only = vec!["targeted".into()];
        validate_check_against_test(&check, Some(&cfg)).unwrap();

        check[1].curated = false;
        let err = validate_check_against_test(&check, Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(err.contains("sim-live"), "got: {err}");
    }

    #[test]
    fn partial_profile_may_reference_a_subset() {
        // The universe rule is complete-only: a partial profile is allowed
        // to narrow, and legitimately references a subset of entries.
        let cfg: TestConfig = toml::from_str(
            r#"
[profiles.edit]
certifies = "partial"
sweeps = ["default"]
"#,
        )
        .unwrap();
        let check = check_entries(&["default", "ffi", "live"]);
        validate_check_against_test(&check, Some(&cfg)).unwrap();
    }

    /// A lane profile with `test_threads = 8` over plain libtest entries,
    /// composed into the gate beside a parallel lane that carries no count.
    /// The libtest entries cannot be attributed, so the config is refused at
    /// load, naming the lane and the entries - not minutes later in
    /// preparation - and the parallel entry is not among them.
    #[test]
    fn complete_claim_refuses_cargo_threaded_libtest_entry() {
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
lanes = ["fanned", "threaded", "serial"]
[profiles.fanned]
sweeps = ["default"]
[profiles.threaded]
sweeps = ["telemetry", "replay"]
test_threads = 8
[profiles.serial]
sweeps = ["doc-carrier"]
"#,
        )
        .unwrap();
        let mut check = check_entries(&["default", "telemetry", "replay", "doc-carrier"]);
        check[0].parallel = Some(ParallelBinaries {
            budget: Some(BudgetSpec::Count(8)),
        });
        let err = validate_check_against_test(&check, Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(err.contains("[test.profiles.threaded]"), "got: {err}");
        assert!(err.contains("'replay', 'telemetry'"), "got: {err}");
        assert!(!err.contains("'default'"), "got: {err}");
        assert!(err.contains("drop `test_threads`"), "got: {err}");

        // Without the count, the libtest entries run serial: attributable.
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
lanes = ["fanned", "threaded", "serial"]
[profiles.fanned]
sweeps = ["default"]
[profiles.threaded]
sweeps = ["telemetry", "replay"]
[profiles.serial]
sweeps = ["doc-carrier"]
"#,
        )
        .unwrap();
        validate_check_against_test(&check, Some(&cfg)).unwrap();
    }

    /// Load-time, not only at invocation, and with no claim in play: a
    /// profile whose `test_threads` meets a `parallel` entry - set on it or
    /// inherited through `extends`, any value - fails the config load.
    #[test]
    fn test_threads_over_parallel_entry_fails_load() {
        for (fixture, named, remedy) in [
            (
                "[profiles.serial]\nsweeps = [\"all\"]\ntest_threads = 1\n",
                "[test.profiles.serial]:",
                "non-parallel twin of 'all'",
            ),
            (
                "[profiles.base]\ntest_threads = 1\n\
                 [profiles.child]\nextends = \"base\"\nsweeps = [\"all\"]\n",
                "[test.profiles.child]:",
                "non-parallel twin of 'all'",
            ),
            (
                "[profiles.fast]\nsweeps = [\"all\"]\ntest_threads = 16\n",
                "[test.profiles.fast]:",
                "Drop the key",
            ),
        ] {
            let cfg: TestConfig = toml::from_str(fixture).unwrap();
            let mut check = check_entries(&["all"]);
            validate_check_against_test(&check, Some(&cfg)).unwrap();
            check[0].parallel = Some(ParallelBinaries { budget: None });
            let err = validate_check_against_test(&check, Some(&cfg))
                .unwrap_err()
                .to_string();
            assert!(err.contains(named), "got: {err}");
            assert!(err.contains(remedy), "got: {err}");
        }
    }

    #[test]
    fn partial_claim_may_thread_libtest_entries() {
        let cfg: TestConfig = toml::from_str(
            r#"
[profiles.edit]
sweeps = ["default"]
test_threads = 8
"#,
        )
        .unwrap();
        validate_check_against_test(&check_entries(&["default"]), Some(&cfg)).unwrap();
    }
}
