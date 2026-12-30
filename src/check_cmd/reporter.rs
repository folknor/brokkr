//! How a sweep is presented to the operator: the output policy of the shared
//! diagnostics pipeline (`Check { commands }` for `brokkr check`, `Clippy`
//! for `brokkr clippy`), the phase-and-sweep tag, the one-line shape a
//! sweep is logged and reprinted under ([`describe_sweep`]), and the run-log
//! note of the feature tokens a narrowed run drops, which `brokkr test` says
//! directly and the planner says through its narrator.

use super::phase_type::Phase;
use super::report::announce_sweep;
use super::selection::{PhaseSelection, Selection, feature_drop_lines};
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;

/// The audience and output policy for the shared diagnostic pipeline.
#[derive(Debug, Clone, Copy)]
pub(super) enum Reporter {
    Check { commands: bool },
    Clippy,
}

impl Reporter {
    pub(super) fn config_note(self, console: &ConsoleSession, line: &str) {
        match self {
            Self::Check { .. } => console.detail(line),
            Self::Clippy => console.run_msg(line),
        }
    }

    pub(super) fn diagnostic_invocation(
        self,
        console: &ConsoleSession,
        shape: &str,
        command: &str,
    ) {
        match self {
            Self::Check { commands } => announce_sweep(console, shape, Some(command), commands),
            Self::Clippy => console.status(shape),
        }
    }

    pub(super) fn allow_notice(
        self,
        console: &ConsoleSession,
        blanket: &[crate::config::lints::LintName],
        exact_summary: Option<&str>,
    ) {
        if !blanket.is_empty() {
            let names: Vec<&str> = blanket
                .iter()
                .map(crate::config::lints::LintName::as_str)
                .collect();
            let line = format!("clippy: allowing {} ([lints] allow)", names.join(", "));
            match self {
                Self::Check { commands: true } => console.run_msg(&line),
                Self::Check { commands: false } | Self::Clippy => console.detail(&line),
            }
        }
        if let Some(summary) = exact_summary {
            let line = format!("clippy: allowing {summary} ([lints] allow_exact)");
            match self {
                Self::Check { commands: true } | Self::Clippy => console.run_msg(&line),
                Self::Check { commands: false } => console.detail(&line),
            }
        }
    }

    pub(super) fn green_line(self, console: &ConsoleSession, line: &str) {
        if matches!(self, Self::Check { .. }) {
            console.run_msg(line);
        }
    }

    pub(super) fn completed_command(self, console: &ConsoleSession, command: &str) {
        if matches!(self, Self::Clippy) {
            console.run_msg(command);
        }
    }
}

/// `phase sweep-label`, or just `phase` when the sweep is labelled after it:
/// `brokkr clippy`'s ad-hoc sweep is labelled "clippy", and `clippy clippy:`
/// says the one fact twice.
pub(super) fn phase_sweep_tag(phase: Phase, label: &str) -> String {
    if label == phase.as_str() {
        phase.as_str().to_owned()
    } else {
        format!("{} {label}", phase.as_str())
    }
}

/// The longest list a failure's one-line shape spells out.
const BRIEF_LIST: usize = 3;

/// The feature-shape fragment of [`describe_sweep`], read back out of the
/// feature argv a request hands cargo (its projection, not the configured
/// list) so it can never drift from what cargo is actually handed.
fn describe_features(args: &[String], most: usize) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    // One argument holds the whole comma-separated list.
    let tokens = |list: &str| {
        let tokens: Vec<String> = list.split(',').map(str::to_owned).collect();
        format!("+{}", listed(&tokens, ",", "feature", most))
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--all-features" => parts.push("all-features".into()),
            "--no-default-features" => parts.push("no-default".into()),
            "--features" => {
                if let Some(list) = it.next() {
                    parts.push(tokens(list));
                }
            }
            other => {
                if let Some(list) = other.strip_prefix("--features=") {
                    parts.push(tokens(list));
                }
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// One-line human shape of a sweep: what distinguishes it from its siblings -
/// package scope, feature shape, rustflags - plus the test-phase-only bits
/// (libtest filters, thread policy) when `for_test`.
///
/// A green run never prints it: the shape is config plus invocation,
/// identical run to run. It goes to the run log and the status line, and a
/// failing sweep prints it beside its failing command. The full cargo command
/// is ~90% profile boilerplate repeated identically across every sweep (a
/// 14-entry `--skip` list dwarfs the `-p`/`--features` part that actually
/// varies), so the shape is the readable form of it. `rustflags` is always
/// surfaced here even though it is a single config field: it silently
/// redirects the sweep to an isolated target dir, and the log is where an
/// unexplained full recompile gets explained.
///
/// `selection` is what this run of the sweep selects (the phase's selection,
/// or one resolution of it), so the shape says what actually runs, not what
/// the config declares: an override names its packages, a single entry
/// appears as written, a bare selection is cargo's default one - not
/// a claim about the workspace. `features` is the matching feature argv: one
/// request's projection, or for a lane-level line the tokens some run of the
/// lane carries ([`super::selection::Attempt::described_features`]).
pub(crate) fn describe_sweep(
    sweep: &PlannedSweep,
    for_test: bool,
    selection: &Selection,
    features: &[String],
) -> String {
    describe(sweep, for_test, selection, features, usize::MAX)
}

/// [`describe_sweep`] for the screen beside a failure: a list longer than
/// [`BRIEF_LIST`] is a count, so a sweep over fifty features stays one short
/// line. The run log has the whole shape.
pub(super) fn describe_sweep_briefly(
    sweep: &PlannedSweep,
    for_test: bool,
    selection: &Selection,
    features: &[String],
) -> String {
    describe(sweep, for_test, selection, features, BRIEF_LIST)
}

/// The items joined, or their count when there are more than `most`.
fn listed(items: &[String], join: &str, noun: &str, most: usize) -> String {
    if items.len() > most {
        output::count(items.len(), noun)
    } else {
        items.join(join)
    }
}

fn describe(
    sweep: &PlannedSweep,
    for_test: bool,
    selection: &Selection,
    features: &[String],
    most: usize,
) -> String {
    let mut parts: Vec<String> = vec![match selection {
        Selection::Override { packages, .. } => {
            let flags: Vec<String> = packages.iter().map(|pkg| format!("-p {pkg}")).collect();
            listed(&flags, " ", "package", most)
        }
        Selection::Explicit(packages) => match packages.as_slice() {
            [one] => format!("-p {one}"),
            _ => output::count(packages.len(), "package entry"),
        },
        Selection::WorkspaceExcluding(excluded) => {
            format!(
                "workspace -{}",
                output::count(excluded.len(), "package entry")
            )
        }
        Selection::Bare => "default selection".into(),
    }];

    // Suppress a feature fragment that just restates the label: the legacy
    // no-`[[check]]` path synthesizes a sweep literally named `all-features`,
    // and `clippy all-features: default selection, all-features` is noise.
    parts.extend(describe_features(features, most).filter(|feat| *feat != sweep.label));

    if !sweep.rustflags.is_empty() {
        let flags = listed(&sweep.rustflags, " ", "flag", most);
        parts.push(format!("rustflags {flags} (isolated target)"));
    }

    // Surfaced for the same reason as `rustflags` below it: a pinned
    // resolution changes which features are on, so it compiles different code
    // - and package mode also sends the sweep to its own target dir. An
    // unexplained full rebuild is exactly what a collapsed log must not hide,
    // and the mode is the single most load-bearing fact about such a lane.
    // `auto` prints nothing: it is the status quo, and naming it on every
    // line of every ordinary run would be noise.
    if let Some(mode) = sweep.effective_unification().describe() {
        let isolated = if sweep.effective_unification().is_per_package() {
            " (isolated target)"
        } else {
            ""
        };
        parts.push(format!("unification {mode}{isolated}"));
    }

    // Surfaced for the same reason as `rustflags`: a non-default profile
    // sends the sweep to a different `target/` subdirectory and compiles it
    // from scratch there, and an unexplained full rebuild is exactly what a
    // collapsed log must not hide. Only when set - an unset profile is the
    // command's default and says nothing.
    if let Some(p) = sweep.profile() {
        parts.push(format!("profile {}", p.target_subdir()));
    }
    // Same reason: a target sweep compiles everything again under
    // `target/<triple>/`.
    if let Some(triple) = sweep.target() {
        parts.push(format!("target {triple}"));
    }

    if for_test {
        let filters = sweep.lane_filters();
        let execution = sweep.lane_exec();
        let skips = filters.skips().filter(|f| f.package.is_none()).count();
        if skips > 0 {
            parts.push(format!("{skips} skips"));
        }
        if filters.include_ignored {
            parts.push("include-ignored".into());
        }
        let targets: Vec<String> = filters
            .targets
            .iter()
            .map(crate::profile::TargetSelector::describe)
            .collect();
        let excluded: Vec<String> = filters
            .exclude
            .iter()
            .map(|excluded| format!("exclude {}", excluded.as_str()))
            .collect();
        let only: Vec<String> = filters
            .only()
            .map(|filter| format!("filter {}", filter.pattern))
            .collect();
        for (items, noun) in [
            (targets, "target"),
            (excluded, "excluded target"),
            (only, "name filter"),
        ] {
            if !items.is_empty() {
                parts.push(listed(&items, ", ", noun, most));
            }
        }
        parts.push(
            if matches!(execution, crate::profile::LaneExec::DocOnly { .. }) {
                // Serial by construction, and the lane's whole identity: an
                // unexplained `--doc` invocation is the one thing a collapsed
                // log must not hide.
                "doc-only"
            } else if matches!(execution, crate::profile::LaneExec::Parallel { .. })
                || matches!(
                    execution,
                    crate::profile::LaneExec::Serial { threads } if threads.is_cargo_mediated()
                )
                || matches!(
                    execution,
                    crate::profile::LaneExec::Nextest { threads, .. } if threads != Some(1)
                )
            {
                "parallel"
            } else {
                "serial"
            }
            .into(),
        );

        if matches!(execution, crate::profile::LaneExec::Isolated) {
            parts.push("process-isolated".into());
        }

        let package_skips = filters.skips().filter(|f| f.package.is_some()).count();
        if package_skips > 0 {
            parts.push(format!("{package_skips} pkg-skips"));
        }
    }

    parts.join(", ")
}

/// Say once per lane which configured feature tokens a narrowed run does not
/// carry, and which members route them - a `-p` run, a package-mode
/// resolution or a support build compiles fewer features than the sweep
/// declares. Run log only: a drop is the expected consequence of narrowing,
/// so on the console it repeated on every `-p` run; the log and
/// `check --audit` keep it, and the shape line and a failing command render
/// the projected features anyway. Silent when nothing was dropped.
pub(crate) fn announce_feature_drops(
    console: &ConsoleSession,
    phases: &[(&[PlannedSweep], &PhaseSelection)],
) {
    for line in feature_drop_lines(phases) {
        console.detail(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::{Phase, phase_sweep_tag};

    /// A sweep labelled after its phase names the phase once.
    #[test]
    fn a_sweep_labelled_after_its_phase_does_not_stutter() {
        assert_eq!(phase_sweep_tag(Phase::Clippy, "clippy"), "clippy");
        assert_eq!(phase_sweep_tag(Phase::Clippy, "default"), "clippy default");
    }
}

#[cfg(test)]
mod describe_sweep_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use super::super::*;
    use super::*;

    fn s(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_string()).collect()
    }

    fn release_sweep() -> PlannedSweep {
        crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            label: "timing".into(),
            profile_pin: crate::config::ProfilePin::Pinned(crate::config::SweepProfile::Release),
            ..crate::profile::SweepDecl::default()
        })
    }

    fn sweep(label: &str) -> PlannedSweep {
        crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            label: label.into(),
            ..crate::profile::SweepDecl::default()
        })
    }

    /// [`describe_sweep`] with the sweep's configured features - what a run
    /// over the sweep's own selection carries.
    fn describe(sweep: &PlannedSweep, for_test: bool, selection: &Selection) -> String {
        describe_sweep(sweep, for_test, selection, &sweep.features.configured_key())
    }

    fn override_of(packages: &[&str]) -> Selection {
        Selection::Override {
            packages: s(packages),
            provenance: crate::check_cmd::selection::Provenance::Cli,
        }
    }

    #[test]
    fn the_shape_line_names_a_pinned_profile() {
        // Same reason `rustflags` is surfaced: it redirects the sweep to
        // another target subdirectory and buys a full recompile there, and an
        // unexplained rebuild is what the collapsed log must not hide.
        let line = describe(&release_sweep(), true, &Selection::Bare);
        assert!(line.contains("profile release"), "got: {line}");
        // An unpinned sweep says nothing - it is the command's default.
        assert!(
            !describe(
                &crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default()),
                true,
                &Selection::Bare
            )
            .contains("profile")
        );
    }

    #[test]
    fn describe_sweep_reports_package_scope() {
        // No package flags: cargo's default selection, never called the
        // workspace.
        assert_eq!(
            describe(&sweep("default"), false, &Selection::Bare),
            "default selection"
        );

        // The sweep's own `packages` list; a single entry is printed as written.
        let scoped = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            packages: s(&["nautilus-*", "nautilus-model"]),
            ..sweep("ffi").declaration().clone()
        });
        let own = Selection::configured(&scoped, SelectionPhase::Clippy);
        assert_eq!(describe(&scoped, false, &own), "2 package entries");
        assert_eq!(
            describe(&scoped, false, &Selection::Explicit(s(&["nautilus-*"]))),
            "-p nautilus-*"
        );

        // `--workspace --exclude` is a test-phase-only shape; the clippy line
        // describes the clippy selection, matching what actually runs.
        let excluded = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            test_exclude_packages: s(&["nautilus-pyo3", "nautilus-cli"]),
            ..sweep("default").declaration().clone()
        });
        let clippy = Selection::configured(&excluded, SelectionPhase::Clippy);
        assert_eq!(describe(&excluded, false, &clippy), "default selection");
        assert_eq!(
            describe(
                &excluded,
                true,
                &Selection::WorkspaceExcluding(s(&["nautilus-*"]))
            ),
            "workspace -1 package entry, serial"
        );
        let test = Selection::configured(&excluded, SelectionPhase::Test);
        assert_eq!(
            describe(&excluded, true, &test),
            "workspace -2 package entries, serial"
        );
    }

    #[test]
    fn describe_sweep_reads_features_back_out_of_argv() {
        let all = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            features: crate::profile::FeatureConfig {
                all_features: true,
                ..Default::default()
            },
            ..sweep("all").declaration().clone()
        });
        assert_eq!(
            describe(&all, false, &Selection::Bare),
            "default selection, all-features"
        );

        let consumer = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            features: crate::profile::FeatureConfig {
                tokens: s(&["commands"]),
                no_default_features: true,
                ..Default::default()
            },
            ..sweep("consumer").declaration().clone()
        });
        assert_eq!(
            describe(&consumer, false, &Selection::Bare),
            "default selection, no-default +commands"
        );

        // The `--features=x,y` spelling is equivalent.
        assert_eq!(
            describe_features(&s(&["--features=ffi,live"]), usize::MAX).as_deref(),
            Some("+ffi,live")
        );
    }

    /// Long lists become counts, and what tells two builds with the same
    /// counts apart stays.
    #[test]
    fn the_brief_shape_counts_long_lists_and_keeps_the_feature_mode() {
        let brief = |features: &[&str], packages: &[&str]| {
            describe_sweep_briefly(&sweep("all"), false, &override_of(packages), &s(features))
        };
        assert_eq!(
            brief(&["--no-default-features", "--features", "a,b,c,d"], &["x"]),
            "-p x, no-default +4 features"
        );
        assert_eq!(
            brief(&["--all-features"], &["v", "x", "y", "z"]),
            "4 packages, all-features"
        );
        assert_eq!(brief(&["--features", "a,b,c"], &["x"]), "-p x, +a,b,c");
    }

    /// The line renders the features a run carries, not the configured list:
    /// a `-p` run that dropped a token does not claim to have built it.
    #[test]
    fn describe_sweep_renders_the_projected_features() {
        let s0 = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            features: crate::profile::FeatureConfig {
                tokens: s(&["a/x", "b/y"]),
                ..Default::default()
            },
            ..sweep("two").declaration().clone()
        });
        assert_eq!(
            describe_sweep(&s0, false, &override_of(&["a"]), &s(&["--features", "a/x"])),
            "-p a, +a/x"
        );
    }

    #[test]
    fn describe_sweep_does_not_restate_the_label() {
        // The legacy no-`[[check]]` path names its synthesized sweep after the
        // feature shape, which would otherwise print twice on one line.
        let legacy = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            features: crate::profile::FeatureConfig {
                all_features: true,
                ..Default::default()
            },
            ..sweep("all-features").declaration().clone()
        });
        assert_eq!(
            describe(&legacy, false, &Selection::Bare),
            "default selection"
        );
    }

    #[test]
    fn describe_sweep_surfaces_rustflags_and_isolation() {
        // rustflags silently redirect the sweep to its own target dir; the
        // collapsed form must not hide the cause of a full recompile.
        let sim = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            rustflags: s(&["--cfg", "madsim"]),
            ..sweep("sim").declaration().clone()
        });
        assert!(describe(&sim, false, &Selection::Bare).contains("rustflags --cfg madsim"));
        assert!(describe(&sim, false, &Selection::Bare).contains("isolated target"));
    }

    #[test]
    fn describe_sweep_summarises_libtest_filters_by_count() {
        // The 14-skip list is the bulk of nautilus's command line and is
        // identical across its three sweeps - a count is the whole signal.
        let skips = ["a", "b", "c"]
            .into_iter()
            .map(|name| crate::profile::Filter {
                kind: crate::profile::FilterKind::Skip,
                pattern: name.to_owned(),
                package: None,
                origin: crate::profile::FilterOrigin::Profile("tier1".into()),
            })
            .collect();
        let tier = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            filters: crate::profile::LaneFilters {
                filters: skips,
                targets: Vec::new(),
                exclude: Vec::new(),
                include_ignored: true,
            },
            lane_exec: crate::profile::LaneExec::Serial {
                threads: crate::profile::Threads::CargoDefault,
            },
            ..sweep("tier1").declaration().clone()
        });
        assert_eq!(
            describe(&tier, true, &Selection::Bare),
            "default selection, 3 skips, include-ignored, parallel"
        );
        // Clippy never takes libtest filters, so its line omits them.
        assert_eq!(
            describe(&tier, false, &Selection::Bare),
            "default selection"
        );
    }

    #[test]
    fn describe_sweep_joins_test_filter_pairs() {
        // Cargo renders a target selector as the pair `--test cli_sort`; the
        // shape must show each target as one item, not `--test` and the bare
        // name as two comma-separated fragments.
        let targets = |names: &[&str]| crate::profile::LaneFilters {
            targets: names
                .iter()
                .map(|n| crate::profile::TargetSelector::Test(crate::profile::TargetName::new(*n)))
                .collect(),
            ..Default::default()
        };
        let one = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            filters: targets(&["cli_sort"]),
            ..sweep("sort").declaration().clone()
        });
        assert_eq!(
            describe(&one, true, &Selection::Bare),
            "default selection, --test cli_sort, serial"
        );

        // Two filters stay two distinct items, each self-contained.
        let two = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            filters: targets(&["cli_sort", "cli_env"]),
            ..sweep("sort").declaration().clone()
        });
        assert_eq!(
            describe(&two, true, &Selection::Bare),
            "default selection, --test cli_sort, --test cli_env, serial"
        );

        // Clippy never takes cargo test filters, so its line omits them.
        assert_eq!(describe(&one, false, &Selection::Bare), "default selection");
    }

    #[test]
    fn describe_sweep_thread_policy_tracks_watchdog_lane() {
        // The watchdogged serial lane (`test_threads` unset or 1) says serial;
        // libtest-mediated threads (`test_threads` 0 or above 1) say parallel.
        let serial = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            lane_exec: crate::profile::LaneExec::Serial {
                threads: crate::profile::Threads::Watchdogged,
            },
            ..sweep("serial").declaration().clone()
        });
        assert_eq!(
            describe(&serial, true, &Selection::Bare),
            "default selection, serial"
        );
        let four = std::num::NonZeroU32::new(4).unwrap();
        for threads in [
            crate::profile::Threads::CargoDefault,
            crate::profile::Threads::Cargo(four),
        ] {
            let parallel = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
                lane_exec: crate::profile::LaneExec::Serial { threads },
                ..sweep("par").declaration().clone()
            });
            assert_eq!(
                describe(&parallel, true, &Selection::Bare),
                "default selection, parallel"
            );
        }
    }

    #[test]
    fn describe_sweep_reports_cli_package_scope() {
        // The nautilus bug shape: an exclude-carrying sweep under CLI `-p`
        // must say `-p x`, not `workspace -2 package entries` - the shape describes
        // what runs, and the CLI scope replaced the sweep's selection.
        let excluded = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            test_exclude_packages: s(&["a", "b"]),
            ..sweep("default").declaration().clone()
        });
        assert_eq!(
            describe(&excluded, true, &override_of(&["x"])),
            "-p x, serial"
        );
        assert_eq!(describe(&excluded, false, &override_of(&["x"])), "-p x");
        assert_eq!(
            describe(&excluded, false, &override_of(&["x", "y"])),
            "-p x -p y"
        );
    }
}
