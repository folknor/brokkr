//! List benches, describe one bench and preview a dry run.

use super::{BenchArgs, PreparedBench, build_features, profile_of, recipe};
use crate::bench::{params, view};
use crate::config::bench::{Bench, BenchScript, BuildRecipe, Domain};
use crate::error::DevError;
use crate::output;
use crate::output::ConsoleSession;
use crate::project::Detection;
use brokkr_bench_store as store;
use std::collections::BTreeMap;

/// `brokkr bench NAME --dry-run`, once every arm bound and validated: the
/// commit resolved, every bound file's shape checked and a pinned one held
/// to its pin, each arm and what it would build named. A dry run leaves
/// the inputs unreserved so it can run alongside other commands without
/// writing a lease. It skips preflight because preflight may launch programs.
pub(super) fn dry_run(
    console: &ConsoleSession,
    args: &BenchArgs,
    measurement: store::Measurement,
    entry: &PreparedBench<'_>,
    selected: recipe::Selected<'_>,
    detection: &Detection,
    commit: &crate::git::Commit,
) -> Result<(), DevError> {
    let PreparedBench {
        bench,
        frozen,
        arms,
        labels,
        trims,
        ..
    } = entry;
    let name = &bench.name;
    let profile = profile_of(console, detection, selected.recipe);
    let features = build_features(&detection.config, selected.recipe, measurement);
    console.dry_run_msg(&format!(
        "bench {name}: would build {} ({profile}, features [{}]{}){} at {}{}, {} of {}",
        selected.recipe.target.as_deref().unwrap_or("[bin] default"),
        features.join(", "),
        if selected.recipe.default_features {
            ""
        } else {
            ", no default features"
        },
        selected.origin(),
        crate::uuid::short_uuid(commit.as_str()),
        if args.commit().is_some() {
            " in a worktree"
        } else {
            ""
        },
        output::count(
            usize::try_from(args.iteration_count(bench)).unwrap_or(usize::MAX),
            "iteration"
        ),
        output::count(arms.len(), "arm"),
    ));
    if frozen.script.has_preflight() {
        console.dry_run_msg("preflight not run: it may launch programs, so the run makes it");
    }
    if frozen.script.has_validate_built() {
        console
            .dry_run_msg("validate_built not run: it runs the build, which a dry run never makes");
    }
    for (index, arm) in arms.iter().enumerate() {
        let shown: Vec<String> = arm
            .document()
            .into_iter()
            .map(|(param, bound)| {
                let keys: Vec<String> = bound.values.into_iter().map(|v| v.key).collect();
                // An unsplit param's commas are its values' own, so each
                // value is its own flag.
                if !keys.is_empty() && bench.params.get(param.as_str()).is_some_and(|p| !p.split) {
                    keys.iter()
                        .map(|key| format!("--{param} {key}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    format!("--{param} {}", keys.join(","))
                }
            })
            .collect();
        let label = match labels.get(index).map(String::as_str) {
            None | Some("") => String::new(),
            Some(label) => format!(" ({label})"),
        };
        let mut flags = arm
            .resolved_flags
            .as_ref()
            .map_or_else(String::new, |flags| {
                format!(", rustflags [{}]", flags.join(" "))
            });
        if trims.get(index).copied().unwrap_or(false) {
            flags.push_str(", trims scratch before each iteration");
        }
        console.dry_run_msg(&format!(
            "arm {}/{}{label}: {}{flags}",
            index + 1,
            arms.len(),
            if shown.is_empty() {
                "no params".to_owned()
            } else {
                shown.join(" ")
            }
        ));
    }
    console.dry_run_msg("ok");
    Ok(())
}

/// The bare index: every bench, its target and where its script lives.
///
/// Bare is the listing's one spelling: a `--list` option was weighed and
/// declined, being this index under a second name with nothing new to show.
pub(super) fn list(console: &ConsoleSession, benches: &BTreeMap<String, Bench>) {
    if benches.is_empty() {
        console.bench_msg("this project's brokkr.toml declares no [bench.*] tables");
        return;
    }
    let mut lines = vec![format!(
        "{} declared:",
        output::count(benches.len(), "bench")
    )];
    for bench in benches.values() {
        let notes = &bench.annotations;
        let version = notes
            .version
            .value()
            .map_or_else(String::new, |v| format!(" v{v}"));
        let description = notes.description.value().map_or_else(String::new, |d| {
            format!(": {}", crate::config::bench_annotations::first_line(d))
        });
        lines.push(format!(
            "  {}{version} (target {}{}, {}){description}",
            bench.name,
            bench.recipe.target.as_deref().unwrap_or("[bin] default"),
            match bench.before.len() {
                0 => String::new(),
                n => format!(" and {}", output::count(n, "older recipe")),
            },
            script_origin(bench)
        ));
    }
    lines.push(
        "run one with `brokkr bench <name>`; `brokkr bench <name> --help` describes it".into(),
    );
    console.bench_msg(&lines.join("\n"));
}

/// `brokkr bench NAME --help`: the bench's build settings and its params,
/// each `from` param with the keys it takes on this host, its parents chosen
/// from the command line, else their defaults.
pub(super) fn describe(
    console: &ConsoleSession,
    bench: &Bench,
    detection: &Detection,
    given: &params::Given,
    view: &view::View,
) {
    let mut lines = vec![format!("bench {}: {}", bench.name, script_origin(bench))];
    // The devs' notes under the bench's name, before its build settings.
    lines.extend(bench.annotations.help_lines());
    describe_recipe(console, detection, "  ", &bench.recipe, &mut lines);
    for before in &bench.before {
        lines.push(format!(
            "  a commit without {} builds instead:",
            before.commit
        ));
        describe_recipe(console, detection, "    ", &before.recipe, &mut lines);
    }
    if bench.params.is_empty() {
        lines.push("  no params".into());
    }
    for (name, param) in &bench.params {
        let mut line = format!("  --{name}");
        match &param.domain {
            Domain::From(from) => line.push_str(&format!(" (a key under {})", from.as_str())),
            Domain::Choices(choices) => line.push_str(&format!(" ({})", choices.join(" | "))),
            Domain::Validated => line.push_str(" (checked by the script's validate())"),
            Domain::Free => line.push_str(" (any value)"),
            Domain::Integer(int) => {
                line.push_str(&format!(
                    " (an integer {}..{}, {})",
                    int.min, int.max, int.width
                ));
            }
            Domain::Number { min, max } => line.push_str(&match (min, max) {
                (None, None) => " (a finite number)".to_owned(),
                _ => format!(
                    " (a finite number {})",
                    crate::config::bench::number_range(*min, *max)
                ),
            }),
            Domain::Bbox => line.push_str(" (a bbox lon_min,lat_min,lon_max,lat_max)"),
        }
        if let Some(default) = &param.default {
            line.push_str(&format!(" [default {default}]"));
        }
        if param.default_only {
            line.push_str(" [default the only key]");
        }
        if param.required {
            line.push_str(" (required)");
        }
        if param.many {
            line.push_str(" (a collection)");
        }
        if !param.split {
            line.push_str(" (one value per flag, commas included)");
        }
        if let Some(help) = &param.help {
            line.push_str(&format!(": {help}"));
        }
        lines.push(line);
        if let Some(paths) = params::values_for(bench, given, view, name) {
            let several = paths.len() > 1;
            for listing in paths {
                match listing {
                    Err(why) => lines.push(format!("      keys unknown: {why}")),
                    Ok(listed) => {
                        let under = if several {
                            format!(" under {}", listed.path)
                        } else {
                            String::new()
                        };
                        lines.push(match (listed.keys.is_empty(), &listed.host) {
                            (true, Some(host)) => format!("      no keys{under} on {host}"),
                            (true, None) => format!("      no keys{under}"),
                            (false, _) => format!("      keys{under}: {}", listed.keys.join(", ")),
                        });
                    }
                }
            }
        }
    }
    console.bench_msg(&lines.join("\n"));
}

/// One recipe's lines in `--help`, each led by `indent`.
fn describe_recipe(
    console: &ConsoleSession,
    detection: &Detection,
    indent: &str,
    recipe: &BuildRecipe,
    lines: &mut Vec<String>,
) {
    lines.push(format!(
        "{indent}target {}, profile {}, features [{}]{}",
        recipe.target.as_deref().unwrap_or("[bin] default"),
        profile_of(console, detection, recipe),
        crate::command_args::resolve_features(&detection.config, &recipe.features).join(", "),
        if recipe.default_features {
            ""
        } else {
            ", no default features"
        }
    ));
    if !recipe.hotpath_features.is_empty() {
        lines.push(format!(
            "{indent}profiled with --hotpath: features [{}] added",
            recipe.hotpath_features.join(", ")
        ));
    }
    if !recipe.alloc_features.is_empty() {
        lines.push(format!(
            "{indent}profiled with --alloc: features [{}] added",
            recipe.alloc_features.join(", ")
        ));
    }
}

fn script_origin(bench: &Bench) -> String {
    match &bench.script {
        BenchScript::Inline { declared_in, .. } => {
            format!("inline script in {}", output::path(declared_in))
        }
        BenchScript::File { path, .. } => format!("script {}", output::path(path)),
    }
}
