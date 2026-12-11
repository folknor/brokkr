//! Command-line schema, value validation and project visibility.
// The doc comments here are clap's `--help` text, rendered verbatim, not rustdoc
// prose: `<dataset>` is a placeholder, not HTML. Project prefixes are supplied
// by the command specification when the clap command tree is constructed.
#![allow(rustdoc::broken_intra_doc_links, rustdoc::invalid_html_tags)]

pub(crate) mod run_programs;
mod schema;
pub(crate) use schema::CLI_DEFAULT_POLICIES;
mod validation;
pub(crate) use schema::*;
mod visibility;
pub(crate) use visibility::*;

#[cfg(test)]
mod visibility_tests {
    #![allow(clippy::unwrap_used)]
    use super::{COMMANDS, Cli, CommandId, visible_to};
    use crate::project::Project;
    use clap::CommandFactory;

    fn visible_in(name: &str, project: &Project) -> bool {
        CommandId::from_name(name).is_some_and(|id| visible_to(&id.spec().applies, project))
    }

    fn command() -> clap::Command {
        Cli::command()
    }

    /// Every top-level subcommand must appear in the visibility table.
    ///
    /// The table is the one place that knows which commands belong to which
    /// project, and it is maintained by hand. A new subcommand added to
    /// `Command` without a table entry would fall through to the fail-open
    /// default and stay visible everywhere - safe, but quietly wrong. This
    /// test makes the table's completeness an obligation rather than a good
    /// intention.
    #[test]
    fn table_covers_every_subcommand() {
        let cmd = command();
        let missing: Vec<String> = cmd
            .get_subcommands()
            .map(|s| s.get_name().to_owned())
            .filter(|name| CommandId::from_name(name).is_none())
            .collect();
        assert!(
            missing.is_empty(),
            "subcommands absent from TABLE: {missing:?}"
        );
    }

    /// And nothing in the table may name a subcommand that no longer exists -
    /// a stale entry hides nothing and misleads the next reader.
    #[test]
    fn table_has_no_stale_entries() {
        let cmd = command();
        let names: Vec<&str> = cmd.get_subcommands().map(clap::Command::get_name).collect();
        let stale: Vec<&str> = COMMANDS
            .iter()
            .map(|id| id.spec().name)
            .filter(|n| !names.contains(n))
            .collect();
        assert!(
            stale.is_empty(),
            "TABLE names no longer in Command: {stale:?}"
        );
    }

    /// The project-agnostic commands must survive in every project, including
    /// an unrecognised one - that is the whole contract of `Visibility::Any`.
    #[test]
    fn shared_commands_visible_everywhere() {
        for project in Project::ALL
            .iter()
            .map(|(_, project)| project.clone())
            .chain([Project::Other("some-foreign-repo".into())])
        {
            for name in ["check", "env", "history", "clean"] {
                assert!(visible_in(name, &project), "`{name}` hidden in {project}");
            }
        }
    }

    /// The run query commands read script-bench runs, which every project,
    /// an `Other(_)` tree included, can store.
    #[test]
    fn run_queries_are_everywhere() {
        for name in ["results", "sidecar"] {
            for project in Project::ALL
                .iter()
                .map(|(_, project)| project.clone())
                .chain([Project::Other("some-foreign-repo".into())])
            {
                assert!(visible_in(name, &project), "`{name}` hidden in {project}");
            }
        }
    }

    /// `Other("litehtml")` is a foreign repo that happens to call itself
    /// litehtml in its own brokkr.toml - it is NOT `Project::Litehtml` and
    /// must not be handed litehtml's project-specific commands.
    #[test]
    fn other_does_not_impersonate_a_builtin() {
        assert!(visible_in("prepare", &Project::Litehtml));
        assert!(!visible_in("prepare", &Project::Other("litehtml".into())));
    }
}
