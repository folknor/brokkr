//! Recognize a configured program name as the boundary of brokkr's options.

use std::collections::BTreeMap;

use clap::Args as _;

use super::{ProgramArgs, RunCmd};
use crate::config::{Program, ProgramKind};

pub(crate) fn add_help(
    command: clap::Command,
    programs: &BTreeMap<String, Program>,
) -> clap::Command {
    let mut help = String::from("Configured programs:");
    for (name, program) in programs {
        let launcher = match &program.kind {
            ProgramKind::Cargo { bin, .. } => bin,
            ProgramKind::Command(argv) => &argv[0],
        };
        help.push_str(&format!("\n  {name} -> {launcher}"));
    }
    command.mut_subcommand("run", |run| run.after_help(help))
}

/// Insert clap's argument separator after a configured name, leaving even a
/// user-supplied separator in the literal tail. The ordinary run parse then
/// validates the prefix. Peer requirements for this form are checked after
/// program resolution, when the configured peers are known.
pub(crate) fn prepare(
    command: clap::Command,
    argv: &[String],
    programs: &BTreeMap<String, Program>,
) -> (clap::Command, Option<Vec<String>>) {
    let Some(boundary) = argument_boundary(argv, programs) else {
        return (command, None);
    };
    let mut prepared = argv.to_vec();
    prepared.insert(boundary, "--".into());
    let command = command.mut_subcommand("run", |run| {
        run.mut_args(|arg| match arg.get_id().as_str() {
            "with_commit" | "with_features" | "with_all_features" | "with_no_default_features" => {
                arg.requires(clap::builder::Resettable::Reset)
            }
            _ => arg,
        })
    });
    (command, Some(prepared))
}

fn argument_boundary(argv: &[String], programs: &BTreeMap<String, Program>) -> Option<usize> {
    let [_, command, args @ ..] = argv else {
        return None;
    };
    if command != "run" || !args.iter().any(|arg| programs.contains_key(arg)) {
        return None;
    }

    // Clap consumes option values before treating the first positional as
    // an external subcommand. Its raw arguments give the untouched suffix.
    let schema = RunCmd::augment_args(clap::Command::new("run"));
    let bin = schema.get_arguments().find(|arg| arg.get_id() == "bin")?;
    let probe = ProgramArgs::augment_args(
        clap::Command::new("run")
            .arg(bin.clone().conflicts_with(clap::builder::Resettable::Reset))
            .allow_external_subcommands(true)
            .ignore_errors(true),
    );
    let matches = probe.try_get_matches_from(&argv[1..]).ok()?;
    let (name, tail) = matches.subcommand()?;
    if matches.contains_id("bin") || !programs.contains_key(name) {
        return None;
    }
    let tail_len = tail.get_raw("").map_or(0, |args| args.len());
    let boundary = argv.len() - tail_len;
    if argv[2..boundary - 1].iter().any(|arg| arg == "--") {
        return None;
    }
    Some(boundary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::{CommandFactory as _, FromArgMatches as _};

    fn programs() -> BTreeMap<String, Program> {
        BTreeMap::from([(
            "verify".into(),
            Program {
                args: vec!["--fixed".into()],
                kind: ProgramKind::Command(vec!["node".into()]),
            },
        )])
    }

    #[test]
    fn program_keeps_its_name_and_forwards_the_literal_tail()
    -> Result<(), Box<dyn std::error::Error>> {
        let argv = [
            "brokkr",
            "run",
            "--with-features",
            "verify",
            "verify",
            "--",
            "--help",
            "--with",
            "--debug",
            "",
            "CHECK",
            "--dataset",
            "NAME",
        ]
        .map(str::to_owned);
        let (command, prepared) = prepare(Cli::command(), &argv, &programs());
        let prepared = prepared.ok_or("verify did not get an argument boundary")?;
        let parsed = Cli::from_arg_matches(&command.try_get_matches_from(prepared)?)?;
        let Command::Run(run) = parsed.command else {
            return Err("invocation must parse as run".into());
        };
        assert_eq!(run.name.as_deref(), Some("verify"));
        assert!(run.program.with.is_none());
        assert_eq!(run.program.with_features, ["verify"]);
        assert!(!run.program.debug);
        assert_eq!(
            run.args,
            [
                "--",
                "--help",
                "--with",
                "--debug",
                "",
                "CHECK",
                "--dataset",
                "NAME"
            ]
        );
        Ok(())
    }

    #[test]
    fn option_values_raw_targets_and_bare_arguments_stay_literal() {
        let programs = programs();
        for args in [
            &["run", "--features", "verify"][..],
            &["run", "--", "verify"],
            &["run", "--bin", "verify", "--", "verify"],
            &["run", "--bin=verify", "--", "verify"],
            &["run", "pbfhogg-verify", "--", "verify"],
            &["run", "--help", "verify"],
            &["build", "verify"],
        ] {
            let argv: Vec<String> = ["brokkr"]
                .into_iter()
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect();
            assert!(argument_boundary(&argv, &programs).is_none(), "{argv:?}");
        }
    }
}
