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
    command
        .mut_subcommand("run", |run| run.after_help(help.clone()))
        .mut_subcommand("serve", |serve| serve.after_help(help))
}

/// Insert clap's argument separator after a configured name, leaving even a
/// user-supplied separator in the literal tail. The ordinary run parse then
/// validates the prefix. Serve already takes its arguments after `--`, so it
/// only gets the relaxed peer requirements. Peer requirements for either form
/// are checked after program resolution, when the configured peers are known.
pub(crate) fn prepare(
    command: clap::Command,
    argv: &[String],
    programs: &BTreeMap<String, Program>,
) -> (clap::Command, Option<Vec<String>>) {
    if names_served_program(argv, programs) {
        return (relax_peer_requirements(command, "serve"), None);
    }
    let Some(boundary) = argument_boundary(argv, programs) else {
        return (command, None);
    };
    let mut prepared = argv.to_vec();
    prepared.insert(boundary, "--".into());
    (relax_peer_requirements(command, "run"), Some(prepared))
}

/// A configured program can declare its peer, so the peer flags need no `--with`.
fn relax_peer_requirements(command: clap::Command, subcommand: &str) -> clap::Command {
    command.mut_subcommand(subcommand, |sub| {
        sub.mut_args(|arg| match arg.get_id().as_str() {
            "with_commit" | "with_features" | "with_all_features" | "with_no_default_features" => {
                arg.requires(clap::builder::Resettable::Reset)
            }
            _ => arg,
        })
    })
}

/// Whether a serve invocation names a configured program before its `--`.
/// A false positive only defers the peer check to program resolution.
fn names_served_program(argv: &[String], programs: &BTreeMap<String, Program>) -> bool {
    let [_, command, args @ ..] = argv else {
        return false;
    };
    command == "serve"
        && args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| programs.contains_key(arg))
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
    fn a_served_program_takes_peer_flags_without_with() -> Result<(), Box<dyn std::error::Error>>
    {
        let argv = [
            "brokkr",
            "serve",
            "--with-features",
            "x",
            "verify",
            "--",
            "verify",
        ]
        .map(str::to_owned);
        let (command, prepared) = prepare(Cli::command(), &argv, &programs());
        assert!(prepared.is_none());
        let parsed = Cli::from_arg_matches(&command.try_get_matches_from(argv)?)?;
        let Command::Serve(serve) = parsed.command else {
            return Err("invocation must parse as serve".into());
        };
        assert_eq!(serve.target.as_deref(), Some("verify"));
        assert_eq!(serve.program.with_features, ["x"]);
        assert_eq!(serve.args, ["verify"]);

        let plain = ["brokkr", "serve", "--with-features", "x", "other"].map(str::to_owned);
        let (command, _) = prepare(Cli::command(), &plain, &programs());
        assert!(command.try_get_matches_from(plain).is_err());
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
