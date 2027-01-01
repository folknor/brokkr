//! From a request to cargo's options, and from the resolved domain to the part
//! of it that was selected.

use std::collections::{BTreeSet, HashSet};

use anyhow::bail;
use brokkr_build_plan::{
    Action, Domain, Members, Messages, Names, Operation, Request, Select, TargetKind, Targets,
};
use cargo::GlobalContext;
use cargo::compiler::{BuildConfig, BuildContext, MessageFormat, Unit, UserIntent};
use cargo::context::{ConfigValue, FeatureUnification, JobsConfig};
use cargo::ops::{CompileFilter, CompileOptions, FilterRule, LibRule, Packages};
use cargo::resolver::features::CliFeatures;
use cargo::util::CargoResult;
use cargo::workspace::{PackageId, Workspace, profiles};

/// Load cargo's config as `cargo` does, with the request's flags on top.
pub fn configure(gctx: &mut GlobalContext, request: &Request) -> CargoResult<()> {
    gctx.configure(
        0,
        false,
        None,
        false,
        request.locked,
        request.offline,
        &Some(request.target_dir.clone()),
        &request.unstable,
        &request.config,
    )?;
    // `build.build-dir` would send the intermediate files elsewhere. Setting
    // it to the target directory instead isn't possible for a path with
    // braces, which cargo reads as a template with no way to escape them.
    if let Some(ConfigValue::Table(build, _)) = gctx.config_mut()?.values_mut().get_mut("build") {
        build.remove("build-dir");
    }
    if gctx.cli_unstable().shared_object_storage {
        bail!("-Zshared-object-storage keeps build output in cargo's home, outside the target");
    }
    if gctx.cli_unstable().rustdoc_mergeable_info {
        bail!("-Zrustdoc-mergeable-info needs a merge step that brokkr-cargo doesn't have");
    }
    Ok(())
}

pub fn workspace<'gctx>(
    gctx: &'gctx GlobalContext,
    request: &Request,
) -> CargoResult<Workspace<'gctx>> {
    let mut ws = Workspace::new(&gctx.cwd().join(&request.manifest_path), gctx)?;
    if request.action == Action::Inspect {
        // Cargo knows the effective path, including resolver.lockfile-path.
        // Reuse the private resolution across requests in a graph walk.
        let original = ws.lock_root().as_path_unlocked().join("Cargo.lock");
        let dir = request
            .target_dir
            .join("locks")
            .join(cargo::util::hex::short_hash(&original));
        let copy = dir.join("Cargo.lock");
        if !copy.try_exists()? {
            std::fs::create_dir_all(&dir)?;
            match std::fs::read(&original) {
                Ok(bytes) => std::fs::write(&copy, bytes)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        ws.set_requested_lockfile_path(Some(copy));
    }
    // The request says which members are resolved together. A mode from cargo
    // config must not override it.
    ws.set_resolve_feature_unification(FeatureUnification::Selected);
    Ok(ws)
}

/// The options `cargo` would build from the flags the request stands for.
pub fn options(gctx: &GlobalContext, request: &Request) -> CargoResult<CompileOptions> {
    let domain = &request.domain;
    let (intent, private_items) = match &request.operation {
        Operation::Build => (UserIntent::Build, false),
        Operation::Test => (UserIntent::Test, false),
        // Cargo checks with the test harness under this profile name.
        Operation::Check | Operation::Clippy { .. } => (
            UserIntent::Check {
                test: domain.profile.as_deref() == Some("test"),
            },
            false,
        ),
        Operation::Doc { private_items } => (
            UserIntent::Doc {
                deps: false,
                json: false,
            },
            *private_items,
        ),
        Operation::Doctest => (UserIntent::Doctest, false),
    };
    let mut build_config = BuildConfig::new(
        gctx,
        request.jobs.map(JobsConfig::Integer),
        request.keep_going,
        &domain.platforms,
        intent,
    )?;
    build_config.requested_profile = profile(gctx, request)?.as_str().into();
    if request.messages == Messages::Json {
        build_config.message_format = MessageFormat::Json {
            render_diagnostics: false,
            short: false,
            ansi: false,
        };
    }
    Ok(CompileOptions {
        build_config,
        cli_features: CliFeatures::from_command_line(
            &domain.features,
            domain.all_features,
            !domain.no_default_features,
        )?,
        spec: match &domain.members {
            Members::Workspace => Packages::All(Vec::new()),
            // Cargo reads an empty list as the default members.
            Members::Only(names) if names.is_empty() => bail!("the domain names no package"),
            Members::Only(names) => Packages::Packages(names.clone()),
        },
        filter: filter(request)?,
        target_rustdoc_args: None,
        target_rustc_args: None,
        target_rustc_crate_types: None,
        rustdoc_document_private_items: private_items,
        honor_rust_version: None,
    })
}

fn profile(gctx: &GlobalContext, request: &Request) -> CargoResult<String> {
    if let Some(profile) = &request.domain.profile {
        return Ok(profile.clone());
    }
    let configured = gctx.build_config()?.profile.as_ref();
    Ok(configured.map_or_else(
        || match request.operation {
            Operation::Test | Operation::Doctest => "test".to_owned(),
            _ => "dev".to_owned(),
        },
        ToString::to_string,
    ))
}

fn filter(request: &Request) -> CargoResult<CompileFilter> {
    let rule = |names: &Names| match names {
        Names::All => FilterRule::All,
        Names::Only(names) => FilterRule::Just(names.clone()),
    };
    if request.operation == Operation::Doctest {
        if request.targets != Targets::Default {
            bail!("doctests take no target selection");
        }
        return Ok(CompileFilter::lib_only());
    }
    Ok(match &request.targets {
        Targets::Default => CompileFilter::Default {
            required_features_filterable: true,
        },
        Targets::All => CompileFilter::new_all_targets(),
        Targets::Only {
            lib,
            bins,
            examples,
            tests,
            benches,
        } => {
            let filter = CompileFilter::new(
                if *lib { LibRule::True } else { LibRule::False },
                rule(bins),
                rule(tests),
                rule(examples),
                rule(benches),
            );
            // Cargo reads a filter without a rule as its default selection.
            if !filter.is_specific() {
                bail!("the request selects no kind of target");
            }
            filter
        }
    })
}

/// What [`select`] did to the domain.
pub struct Selection {
    pub domain_roots: usize,
    pub domain_units: usize,
    pub widened: bool,
    pub unmatched: Vec<Select>,
    /// The selected roots. `bcx.roots` can have more, see [`keep_primary`].
    pub roots: Vec<Unit>,
    /// Packages that are roots for cargo only because of `keep_primary`.
    pub borrowed: Vec<PackageId>,
}

/// Keep the selected roots and what they depend on. The units themselves stay
/// as the domain resolved them.
pub fn select(
    bcx: &mut BuildContext<'_, '_>,
    domain: &Domain,
    wanted: &[Select],
) -> CargoResult<Selection> {
    let mut selection = Selection {
        domain_roots: bcx.roots.len(),
        domain_units: bcx.unit_graph.len(),
        widened: false,
        unmatched: Vec::new(),
        roots: bcx.roots.clone(),
        borrowed: Vec::new(),
    };
    if wanted.is_empty() {
        return Ok(selection);
    }
    let ws = bcx.ws;
    let members: BTreeSet<&str> = match &domain.members {
        Members::Workspace => ws.members().map(|pkg| pkg.name().as_str()).collect(),
        Members::Only(names) => names.iter().map(String::as_str).collect(),
    };
    for select in wanted {
        if !members.contains(select.package.as_str()) {
            bail!("package `{}` is not in the domain", select.package);
        }
        if !bcx.roots.iter().any(|root| matches(select, root)) {
            selection.unmatched.push(select.clone());
        }
    }
    // Cargo works out from the roots what each dependency has to contain for
    // link-time optimization, and hashes it.
    selection.widened = bcx.roots.iter().any(|root| {
        !matches!(
            root.profile.lto,
            profiles::Lto::Off | profiles::Lto::Bool(false)
        )
    });
    if selection.widened {
        return Ok(selection);
    }
    selection
        .roots
        .retain(|root| wanted.iter().any(|select| matches(select, root)));
    // Cargo panics on a unit it can't reach from a root.
    let mut live: HashSet<Unit> = HashSet::new();
    let mut todo: Vec<Unit> = selection.roots.clone();
    while let Some(unit) = todo.pop() {
        if live.insert(unit.clone()) {
            todo.extend(bcx.unit_graph[&unit].iter().map(|dep| dep.unit.clone()));
        }
    }
    bcx.unit_graph.retain(|unit, _| live.contains(unit));
    bcx.scrape_units.retain(|unit| live.contains(unit));
    selection.borrowed = keep_primary(bcx, &live);
    Ok(selection)
}

/// Compile each package as the whole domain would. Cargo calls a package
/// primary when one of its units is a root, and tells its compiler so: with
/// `CARGO_PRIMARY_PACKAGE`, and by how it links a `dylib`. Neither is in the
/// unit's hash.
///
/// So a root of the domain that is built anyway stays a root. A package that
/// is needed but has no such root gets one of its needed units as a root. No
/// unit is added to the build. Returns the packages of that second kind.
fn keep_primary(bcx: &mut BuildContext<'_, '_>, live: &HashSet<Unit>) -> Vec<PackageId> {
    let primary: BTreeSet<PackageId> = bcx.roots.iter().map(|r| r.pkg.package_id()).collect();
    bcx.roots.retain(|root| live.contains(root));
    let kept: BTreeSet<PackageId> = bcx.roots.iter().map(|r| r.pkg.package_id()).collect();
    let mut borrowed = Vec::new();
    for &package in primary.difference(&kept) {
        let unit = live
            .iter()
            .filter(|unit| unit.pkg.package_id() == package)
            .min_by_key(|unit| (!unit.target.is_lib(), bcx.unit_to_index[*unit].0));
        if let Some(unit) = unit {
            bcx.roots.push(unit.clone());
            borrowed.push(package);
        }
    }
    borrowed
}

fn matches(select: &Select, root: &Unit) -> bool {
    root.pkg.name().as_str() == select.package
        && select.target.as_ref().is_none_or(|target| {
            kind(root) == target.kind
                && target
                    .name
                    .as_ref()
                    .is_none_or(|name| name == root.target.name())
        })
}

pub fn kind(unit: &Unit) -> TargetKind {
    use cargo::workspace::TargetKind as Cargo;
    match unit.target.kind() {
        Cargo::Lib(_) => TargetKind::Lib,
        Cargo::Bin => TargetKind::Bin,
        Cargo::Test => TargetKind::Test,
        Cargo::Bench => TargetKind::Bench,
        Cargo::ExampleLib(_) | Cargo::ExampleBin => TargetKind::Example,
        Cargo::CustomBuild => TargetKind::BuildScript,
    }
}
