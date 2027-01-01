//! `brokkr man [TOPIC]` - the bundled documentation.
//!
//! The `docs/**.md` files are compiled into the binary with `include_str!` and
//! rendered to the terminal through the markdown->ANSI renderer in [`render`].
//! With no topic, list what is available; with a topic, render it (colour
//! auto-disabled when stdout is not a TTY or `NO_COLOR` is set).
//!
//! A long doc is addressed one section at a time: `brokkr man conventions
//! script_check` renders that `##` section alone, and bare `brokkr man
//! <topic>` on a doc past [`INDEX_MIN_SECTIONS`] lists its sections instead of
//! dumping the whole file (`--full` forces the dump). Slugs come from the
//! headings themselves - see [`sections`].
//!
//! The listing is filtered by the detected project, the same way `--help`
//! filters subcommands: a pbfhogg tree has no use for the litehtml reference.
//! The project-agnostic topics - the ones about `check`, `deps`, `clippy`,
//! measurement and config - are always listed, because they describe machinery
//! that runs everywhere. A topic opens by name in any tree: shared pages link
//! to project pages, and a reader who types a name has already chosen it.
//!
//! CLAUDE.md carries a parallel list of these files annotated "**read when**
//! ...". That list is prose and nothing verifies it; [`TOPICS`] is the executable
//! version, and `include_str!` means a renamed or deleted doc breaks the build
//! rather than rotting silently.

use crate::output::ConsoleSession;
mod render;
mod sections;

use crate::cli::{CommandId, Visibility};
use crate::project::Project;

/// One bundled doc: the name typed on the command line, a one-line summary for
/// the listing, the compiled-in markdown, and which projects list it.
struct Topic {
    name: &'static str,
    summary: &'static str,
    content: &'static str,
    scope: Scope,
}

enum Scope {
    Command(CommandId),
    Project(Visibility),
}

impl Topic {
    /// Whether a bare `brokkr man` in `project` lists this topic.
    fn listed(&self, project: Option<&Project>) -> bool {
        let visibility = match &self.scope {
            Scope::Command(id) => &id.spec().applies,
            Scope::Project(visibility) => visibility,
        };
        visible_to_project(visibility, project)
    }
}

/// Every bundled doc, in listing order: the project-agnostic ones first, then
/// the project-scoped ones.
///
/// `include_str!` paths are relative to this file (`src/`), so they climb one
/// level to the repo root.
const TOPICS: &[Topic] = &[
    Topic {
        name: "config",
        summary: "brokkr.toml: location, include, host sections, [lints], [bin], [stack]",
        content: include_str!("../docs/brokkr.toml.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "conventions",
        summary: "brokkr.toml convention gates: gremlins, textlint, script_check, manifest",
        content: include_str!("../docs/brokkr.toml.conventions.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "sweeps",
        summary: "brokkr.toml [[check]] sweeps, parallel, [test] profiles, quarantine",
        content: include_str!("../docs/brokkr.toml.sweeps.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "bench-config",
        summary: "brokkr.toml script benches: [bench.*], params, [bench_params], [data]",
        content: include_str!("../docs/brokkr.toml.bench.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "check",
        summary: "the check/test validation pipeline, sweeps, profiles, the gate",
        content: include_str!("../docs/commands/check.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "profiling",
        summary: "compiler outputs exposed by a package or target change",
        content: include_str!("../docs/commands/profiling.md"),
        scope: Scope::Command(CommandId::Profiling),
    },
    Topic {
        name: "test-lanes",
        summary: "check's test phase: lanes, nextest, coverage, continuation",
        content: include_str!("../docs/commands/check.test-lanes.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "test",
        summary: "brokkr test: run the tests matching one name",
        content: include_str!("../docs/commands/test.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "hygiene",
        summary: "time ceilings, the per-test cap, lock status, kill's scope, strays, the rustc guard",
        content: include_str!("../docs/commands/check.hygiene.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "clippy",
        summary: "the investigative single-phase clippy runner",
        content: include_str!("../docs/commands/clippy.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "deps",
        summary: "the dependency audit: duplicate versions, git/path deps, staleness",
        content: include_str!("../docs/commands/deps.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "bench",
        summary: "brokkr bench: running a script bench, its builtins, what a run stores",
        content: include_str!("../docs/commands/bench.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "crit",
        summary: "the criterion runner: baselines, the environment gate, --compare",
        content: include_str!("../docs/commands/crit.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "run",
        summary: "run + build + install: target discovery, the bare index, [bin], snapshots",
        content: include_str!("../docs/commands/run.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "serve",
        summary: "serve: background dev servers without the lock, the bench-lock, stopping",
        content: include_str!("../docs/commands/serve.md"),
        scope: Scope::Command(CommandId::Serve),
    },
    Topic {
        name: "stack",
        summary: "stack: a project's development stack up, restarted and down in one command",
        content: include_str!("../docs/commands/stack.md"),
        scope: Scope::Command(CommandId::Stack),
    },
    Topic {
        name: "lock-run",
        summary: "lock run: any command under the global lock, its exit statuses and stopping it",
        content: include_str!("../docs/commands/lock-run.md"),
        scope: Scope::Command(CommandId::Lock),
    },
    Topic {
        name: "fstrim",
        summary: "fstrim: sync and trim under the lock, the brokkr-fstrim helper and its install",
        content: include_str!("../docs/commands/fstrim.md"),
        scope: Scope::Command(CommandId::Fstrim),
    },
    Topic {
        name: "clean",
        summary: "what clean removes, what is permanently out of scope",
        content: include_str!("../docs/commands/clean.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "results",
        summary: "query script-bench runs: filters, --grep, --compare pairing, marks",
        content: include_str!("../docs/commands/results.md"),
        scope: Scope::Command(CommandId::Results),
    },
    Topic {
        name: "results-server",
        summary: "brokkr-results-server: the bench store over HTTP, running and deploying it",
        content: include_str!("../docs/results-server.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "measure",
        summary: "the sidecar profiler, marker FIFOs, sidecar queries",
        content: include_str!("../docs/commands/measure.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "output-channels",
        summary: "where a run's output goes: stores, console, output streams, FIFO markers",
        content: include_str!("../docs/commands/output-channels.md"),
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "datasets",
        summary: "[<host>.datasets.*] pbf/osc/pmtiles entries and variant selection",
        content: include_str!("../docs/brokkr.toml.datasets.md"),
        // Dataset tables are read by `brokkr env` and the script-bench
        // resolved view in every project, so the topic is everyone's.
        scope: Scope::Command(CommandId::Env),
    },
    Topic {
        name: "pbfhogg",
        summary: "pbfhogg script benches and generic commands",
        content: include_str!("../docs/projects/pbfhogg.md"),
        scope: Scope::Project(Visibility::Only(&[Project::Pbfhogg])),
    },
    Topic {
        name: "visual",
        summary: "visual reference testing: visual, list, approve, report, prepare",
        content: include_str!("../docs/commands/visual.md"),
        scope: Scope::Command(CommandId::Visual),
    },
    Topic {
        name: "litehtml",
        summary: "litehtml config: the visual store, fixtures, Node runtime, test runner",
        content: include_str!("../docs/projects/litehtml.md"),
        scope: Scope::Project(Visibility::Only(&[Project::Litehtml])),
    },
    Topic {
        name: "sluggrs",
        summary: "sluggrs config, snapshot outputs and the snapshot store",
        content: include_str!("../docs/projects/sluggrs.md"),
        scope: Scope::Project(Visibility::Only(&[Project::Sluggrs])),
    },
];

/// The topics listed in `project`, in table order.
fn visible(project: Option<&Project>) -> Vec<&'static Topic> {
    TOPICS
        .iter()
        .filter(|topic| topic.listed(project))
        .collect()
}

/// The topic `name` names, whichever projects list it.
fn lookup(name: &str) -> Result<&'static Topic, crate::error::DevError> {
    TOPICS.iter().find(|t| t.name == name).ok_or_else(|| {
        crate::error::DevError::Config(format!(
            "unknown man topic '{name}'. Run `brokkr man` to list this \
             project's topics."
        ))
    })
}

fn visible_to_project(visibility: &crate::cli::Visibility, project: Option<&Project>) -> bool {
    match project {
        Some(project) => crate::cli::visible_to(visibility, project),
        None => match visibility {
            crate::cli::Visibility::Any => true,
            crate::cli::Visibility::Only(_) => false,
        },
    }
}

/// Colour is on only when stdout is a real terminal and `NO_COLOR` is unset.
fn no_color() -> bool {
    crate::startup::var_os("NO_COLOR").is_some() || !crate::output::stdout_is_terminal()
}

brokkr_policy::declare! {
    pub(crate) MAN_POLICIES in "src/man.rs" {
        /// A doc with at least this many `##` sections is indexed rather than dumped
        /// when no section is named. Below it, the whole doc is short enough to be its
        /// own index and an extra hop would just be in the way.
        const INDEX_MIN_SECTIONS: Count(usize) = 8;
        "Man page section index threshold";
    }
}

/// Render `topic` (or one `section` of it) to the terminal, or list the
/// available topics when `None`.
///
/// An unknown topic is an error rather than a silent listing. `project` only
/// filters the listing.
pub fn run(
    console: &ConsoleSession,
    topic: Option<&str>,
    queries: &[String],
    full: bool,
    project: Option<Project>,
) -> Result<(), crate::error::DevError> {
    let Some(name) = topic else {
        write_stdout(console, &list_topics(project))?;
        return Ok(());
    };

    let found = lookup(name)?;
    let secs = sections::sections(found.content);

    if !queries.is_empty() {
        // Every query must resolve before anything prints: a run that rendered
        // two of three sections and then failed would leave the reader to work
        // out which one is missing from a screenful of prose.
        let mut hits = Vec::with_capacity(queries.len());
        for query in queries {
            hits.push(sections::find(&secs, query).map_err(|e| {
                crate::error::DevError::Config(format!(
                    "{e} in `brokkr man {name}`. Run `brokkr man {name}` to \
                     list its sections."
                ))
            })?);
        }
        for hit in sections::merge(hits) {
            if !write_stdout(
                console,
                &render::render(&found.content[hit.start..hit.end], no_color()),
            )? {
                break;
            }
        }
        return Ok(());
    }

    let tops = secs.iter().filter(|s| s.level == 2).count();
    if full || tops < INDEX_MIN_SECTIONS {
        write_stdout(console, &render::render(found.content, no_color()))?;
    } else {
        write_stdout(console, &list_sections(found, &secs))?;
    }
    Ok(())
}

/// The bare-`brokkr man <topic>` index for a long doc: its `##` sections, each
/// with its `###` children indented under it.
fn list_sections(topic: &Topic, secs: &[sections::Section]) -> String {
    let mut out = format!(
        "{summary}\n\nRun `brokkr man {name} <section>` to read one, or \
         `brokkr man {name} --full` for the whole doc.\n\n",
        summary = topic.summary,
        name = topic.name
    );
    for section in secs {
        let indent = if section.level == 2 { "  " } else { "    " };
        out.push_str(&format!("{indent}{}\n", section.slug));
    }
    out
}

/// A pager may quit as soon as the reader has seen enough of the manual.
/// False means it closed the pipe and there is no reason to render more.
fn write_stdout(console: &ConsoleSession, text: &str) -> Result<bool, crate::error::DevError> {
    match console.write_stdout(text) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The bare-`brokkr man` listing: each topic name padded to a common width
/// followed by its one-line summary.
fn list_topics(project: Option<Project>) -> String {
    let topics = visible(project.as_ref());
    let width = topics.iter().map(|t| t.name.len()).max().unwrap_or(0);
    let mut out = if let Some(project) = project {
        format!("Bundled docs for {project}. Run `brokkr man <topic>` to read one.\n\n")
    } else {
        "Bundled docs. Run `brokkr man <topic>` to read one.\n\n".to_string()
    };
    for topic in topics {
        out.push_str(&format!(
            "  {name:width$}  {summary}\n",
            name = topic.name,
            summary = topic.summary
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::{TOPICS, list_topics, lookup, visible};
    use crate::project::Project;

    /// Topic names are what the user types; a duplicate would make one of them
    /// unreachable, since lookup takes the first match.
    #[test]
    fn topic_names_are_unique() {
        let mut names: Vec<&str> = TOPICS.iter().map(|t| t.name).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(before, names.len(), "duplicate topic name");
    }

    /// The project-agnostic docs describe machinery that runs in every tree, so
    /// they must survive the filter everywhere - including an unrecognised
    /// project, which is exactly where someone is most likely to need them.
    #[test]
    fn generic_topics_survive_every_project() {
        for project in Project::ALL
            .iter()
            .map(|(_, project)| project.clone())
            .chain([Project::Other("some-foreign-repo".into())])
        {
            let names: Vec<&str> = visible(Some(&project)).iter().map(|t| t.name).collect();
            for expected in ["check", "clippy", "deps", "config", "measure", "run"] {
                assert!(
                    names.contains(&expected),
                    "`{expected}` missing in {project}"
                );
            }
        }
    }

    /// A topic the listing leaves out still opens when named.
    #[test]
    fn every_topic_opens_by_name() {
        for topic in TOPICS {
            assert_eq!(lookup(topic.name).unwrap().name, topic.name);
        }
        assert!(lookup("no-such-topic").is_err());
    }

    /// And the project-scoped ones are listed only in their project.
    #[test]
    fn scoped_topics_are_listed_only_in_their_project() {
        let unknown = Project::Other("foreign".into());
        for project in Project::ALL
            .iter()
            .map(|(_, project)| Some(project))
            .chain([Some(&unknown), None])
        {
            let topics: Vec<_> = visible(project)
                .into_iter()
                .filter(|topic| matches!(topic.name, "visual" | "pbfhogg" | "litehtml" | "sluggrs"))
                .map(|topic| topic.name)
                .collect();
            let expected: &[&str] = match project {
                Some(Project::Litehtml) => &["visual", "litehtml"],
                Some(Project::Sluggrs) => &["visual", "sluggrs"],
                Some(Project::Pbfhogg) => &["pbfhogg"],
                _ => &[],
            };
            assert_eq!(topics, expected, "{project:?}");
        }
    }

    /// An unrecognised project still gets a usable listing rather than an empty
    /// one - the generic topics are the whole point of the `Any` arm.
    #[test]
    fn other_project_listing_is_not_empty() {
        let out = list_topics(Some(Project::Other("some-foreign-repo".into())));
        assert!(out.contains("check"), "{out}");
        assert!(!out.contains("corpus"), "{out}");
    }

    /// Slugs shorten (a trailing shape word and a parenthesised tail are
    /// dropped), so two headings that differ only in that scaffolding would
    /// collide and make one of them unreachable - `find` takes the first
    /// match. Nothing about writing a heading warns you; this does.
    #[test]
    fn section_slugs_are_unique_within_each_doc() {
        for topic in TOPICS {
            let secs = super::sections::sections(topic.content);
            let mut slugs: Vec<&str> = secs.iter().map(|s| s.slug.as_str()).collect();
            slugs.sort_unstable();
            let before = slugs.len();
            slugs.dedup();
            assert_eq!(
                before,
                slugs.len(),
                "duplicate section slug in `{}`",
                topic.name
            );
        }
    }

    #[test]
    fn every_markdown_doc_is_bundled() {
        fn visit(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, files);
                } else if path.extension().is_some_and(|extension| extension == "md") {
                    files.push(path);
                }
            }
        }

        let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
        let mut files = Vec::new();
        visit(&docs, &mut files);
        for path in files {
            let content = std::fs::read_to_string(&path).unwrap();
            assert!(
                TOPICS.iter().any(|topic| topic.content == content),
                "{} is not included in the manual topic catalog",
                path.display()
            );
        }
    }

    /// Without detection there is no project name to put in the listing.
    #[test]
    fn no_project_header_has_no_dangling_space() {
        let out = list_topics(None);
        assert!(
            out.starts_with("Bundled docs. Run `brokkr man <topic>`"),
            "clean header without a stray space: {out:?}"
        );
        assert!(!out.contains(" for . "), "no empty 'for X' clause: {out:?}");
        assert!(out.contains("check"), "generic topics still listed: {out}");
    }
}
