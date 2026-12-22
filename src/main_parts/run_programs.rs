//! Resolve a run invocation and validate the selected program's options.

use std::borrow::Cow;

use super::bootstrap::WithTarget;
use crate::build::RustProfile;
use crate::cli::{ProgramArgs, RunCmd};
use crate::command_args::profile_choice;
use crate::config::SelectedKind;
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::project::Detection;
use crate::runnables::{self, BuildArgs, TargetName};

pub(super) enum RunRequest<'a> {
    Cargo(CargoRun<'a>),
    Command {
        name: &'a str,
        argv: &'a [String],
        args: Cow<'a, [String]>,
    },
}

pub(super) struct CargoRun<'a> {
    pub(super) alias: Option<&'a str>,
    pub(super) target: TargetName<'a>,
    pub(super) profile: Option<RustProfile>,
    pub(super) build: BuildArgs,
    pub(super) commit: Option<&'a str>,
    pub(super) peers: Vec<WithTarget<'a>>,
    pub(super) args: Cow<'a, [String]>,
}

impl<'a> RunRequest<'a> {
    pub(super) fn resolve(
        console: &ConsoleSession,
        run: &'a RunCmd,
        detection: Option<&'a Detection>,
    ) -> Result<Self, DevError> {
        Self::resolve_parts(
            console,
            run.name.as_deref(),
            run.bin.as_deref(),
            &run.program,
            &run.args,
            detection,
        )
    }

    /// Resolve NAME as a configured program when one is declared, else as a
    /// bin or example target. `run` and `serve` share this resolution.
    pub(super) fn resolve_parts(
        console: &ConsoleSession,
        name: Option<&'a str>,
        bin: Option<&'a str>,
        flags: &'a ProgramArgs,
        user_args: &'a [String],
        detection: Option<&'a Detection>,
    ) -> Result<Self, DevError> {
        let mut cargo = CargoRun {
            alias: None,
            target: bin.map_or(TargetName::Named(name), TargetName::Bin),
            profile: profile_choice(flags.debug, flags.release, flags.profile.as_ref()),
            build: program_features(flags),
            commit: flags.commit.as_deref(),
            peers: flags
                .with
                .as_deref()
                .map(|name| WithTarget::new(name, flags))
                .into_iter()
                .collect(),
            args: Cow::Borrowed(user_args),
        };
        let Some((name, declared, config)) = name.and_then(|name| {
            let config = &detection?.config;
            Some((name, config.programs.get(name)?, config))
        }) else {
            // Clap enforces this for plain targets unless a program name in
            // the invocation relaxed it.
            if cargo.peers.is_empty()
                && let Some(flag) = peer_flag(flags)
            {
                return Err(DevError::Usage(format!("{flag} requires --with")));
            }
            return Ok(Self::Cargo(cargo));
        };
        let selection = declared.select(user_args);
        let args = Cow::Owned(selection.args);
        let (bin, profile, peers, features, rustflags) = match selection.kind {
            SelectedKind::Cargo {
                bin,
                profile,
                peers,
                features,
                rustflags,
            } => (bin, profile, peers, features, rustflags),
            SelectedKind::Command { argv } => {
                validate_command_flags(name, flags)?;
                return Ok(Self::Command { name, argv, args });
            }
        };

        let profile = runnables::build_profile(console, config.bin.as_ref(), profile.cloned());
        if let Some(wanted) = &cargo.profile
            && wanted != &profile
        {
            return Err(DevError::Refused(format!(
                "program '{name}' uses profile '{profile}'; requested '{wanted}'"
            )));
        }

        if let Some(peers) = peers {
            if let Some(wanted) = flags.with.as_ref()
                && peers != std::slice::from_ref(wanted)
            {
                return Err(DevError::Refused(format!(
                    "program '{name}' declares with = {peers:?}; requested --with {wanted}"
                )));
            }
            cargo.peers = peers
                .iter()
                .map(|peer| WithTarget::new(peer, flags))
                .collect();
        }
        if cargo.peers.is_empty()
            && let Some(flag) = peer_flag(flags)
        {
            return Err(DevError::Usage(format!(
                "{flag} requires a with target for program '{name}'"
            )));
        }

        if !features.is_empty() && flags.all_features {
            return Err(DevError::Refused(format!(
                "program '{name}' declares features = {features:?}, incompatible with --all-features"
            )));
        }
        cargo.build.features.splice(..0, features.iter().cloned());
        cargo.build.rustflags = rustflags.to_vec();
        if !features.is_empty() || !rustflags.is_empty() {
            cargo.build.announce(console, name);
        }
        cargo.alias = Some(name);
        cargo.target = TargetName::Named(Some(bin));
        cargo.profile = Some(profile);
        cargo.args = args;
        Ok(Self::Cargo(cargo))
    }

    pub(super) fn uses_worktree_only(&self) -> bool {
        matches!(self, Self::Cargo(cargo) if
            cargo.commit.is_some() && cargo.peers.iter().all(|peer| peer.commit.is_some()))
    }
}

fn validate_command_flags(name: &str, flags: &ProgramArgs) -> Result<(), DevError> {
    let explicit = [
        (flags.commit.is_some(), "--commit"),
        (flags.with_commit.is_some(), "--with-commit"),
        (flags.with.is_some(), "--with"),
        (flags.profile.is_some(), "--profile"),
        (flags.debug, "--debug"),
        (flags.release, "--release"),
        (!flags.features.is_empty(), "--features"),
        (flags.all_features, "--all-features"),
        (flags.no_default_features, "--no-default-features"),
    ];
    if let Some(flag) = explicit
        .into_iter()
        .find_map(|(set, flag)| set.then_some(flag))
        .or_else(|| peer_flag(flags))
    {
        return Err(DevError::Refused(format!(
            "program '{name}' runs a command and does not accept {flag}"
        )));
    }
    Ok(())
}

fn peer_flag(flags: &ProgramArgs) -> Option<&'static str> {
    [
        (flags.with_commit.is_some(), "--with-commit"),
        (!flags.with_features.is_empty(), "--with-features"),
        (flags.with_all_features, "--with-all-features"),
        (flags.with_no_default_features, "--with-no-default-features"),
    ]
    .into_iter()
    .find_map(|(set, flag)| set.then_some(flag))
}

fn program_features(program: &ProgramArgs) -> BuildArgs {
    BuildArgs {
        features: program.features.clone(),
        rustflags: Vec::new(),
        all: program.all_features,
        no_default: program.no_default_features,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::RunRequest;
    use crate::build::RustProfile;
    use crate::cli::{ProgramArgs, RunCmd};
    use crate::error::DevError;
    use crate::output::ConsoleSession;
    use crate::project::Detection;

    /// A project whose corpus program owns the `corpus` profile for `run`
    /// and its harness peer, under a `[bin] debug` default that would
    /// otherwise build dev.
    fn corpus_project(name: &str) -> Detection {
        let root = crate::test_scratch::SCRATCH.dir("run_programs", name);
        std::fs::write(
            root.join("brokkr.toml"),
            "project = \"corpus\"\n\
             [bin]\ndebug = true\n\
             [program.corpus]\nbin = \"corpus\"\nargs = [\"run\"]\n\
             [program.corpus.command.run]\nprofile = \"corpus\"\nwith = [\"corpus-harness\"]\n",
        )
        .unwrap();
        Detection::load(&ConsoleSession::new(), root.clone(), root).unwrap()
    }

    fn run_cmd(program: ProgramArgs) -> RunCmd {
        RunCmd {
            name: Some("corpus".into()),
            bin: None,
            program,
            args: Vec::new(),
        }
    }

    #[test]
    fn program_build_settings_apply_only_to_the_outer_build() {
        let root = crate::test_scratch::SCRATCH.dir("run_programs", "build_settings");
        std::fs::write(
            root.join("brokkr.toml"),
            r#"
project = "corpus"
[program.corpus]
bin = "corpus"
features = ["harness/view-audit"]
rustflags = ["-Ctarget-cpu=x86-64-v3"]
with = ["harness"]
[program.corpus.command.plain]
features = []
[program.corpus.command.other]
rustflags = ["-Copt-level=1"]
"#,
        )
        .unwrap();
        let console = &ConsoleSession::new();
        let detection = Detection::load(console, root.clone(), root).unwrap();
        let mut run = run_cmd(ProgramArgs {
            features: vec!["a,b".into(), "c".into()],
            no_default_features: true,
            with_features: vec!["peer".into()],
            ..Default::default()
        });
        for (arg, flag) in [
            ("run", "-Ctarget-cpu=x86-64-v3"),
            ("other", "-Copt-level=1"),
        ] {
            run.args = vec![arg.into()];
            let RunRequest::Cargo(cargo) =
                RunRequest::resolve(console, &run, Some(&detection)).unwrap()
            else {
                panic!("expected Cargo program")
            };
            assert_eq!(cargo.build.features, ["harness/view-audit", "a,b", "c"]);
            assert!(cargo.build.no_default);
            assert_eq!(cargo.build.rustflags, [flag]);
            assert_eq!(cargo.peers[0].feat.features, ["peer"]);
            assert!(cargo.peers[0].feat.rustflags.is_empty());
        }
        run.program = ProgramArgs {
            all_features: true,
            ..Default::default()
        };
        assert!(
            matches!(RunRequest::resolve(console, &run, Some(&detection)), Err(DevError::Refused(message)) if message.contains("--all-features"))
        );
        run.args = vec!["plain".into()];
        let RunRequest::Cargo(cargo) =
            RunRequest::resolve(console, &run, Some(&detection)).unwrap()
        else {
            panic!("expected Cargo program")
        };
        assert!(cargo.build.all && cargo.build.features.is_empty());
        assert_eq!(cargo.build.rustflags, ["-Ctarget-cpu=x86-64-v3"]);
    }

    #[test]
    fn a_program_fixes_its_profile_for_itself_and_its_peers() {
        let detection = corpus_project("fixed_profile");
        let console = &ConsoleSession::new();
        let corpus = RustProfile::parse("corpus").unwrap();
        for program in [
            ProgramArgs::default(),
            ProgramArgs {
                profile: Some(corpus.clone()),
                ..ProgramArgs::default()
            },
        ] {
            let run = run_cmd(program);
            let Ok(RunRequest::Cargo(cargo)) = RunRequest::resolve(console, &run, Some(&detection))
            else {
                panic!("the corpus program resolves to a Cargo run");
            };
            assert_eq!(cargo.profile.as_ref(), Some(&corpus));
            let peers: Vec<_> = cargo.peers.iter().map(|peer| peer.name).collect();
            assert_eq!(peers, ["corpus-harness"]);
        }
    }

    #[test]
    fn a_program_refuses_a_conflicting_profile_selection() {
        let detection = corpus_project("conflicting_profile");
        let console = &ConsoleSession::new();
        for program in [
            ProgramArgs {
                debug: true,
                ..ProgramArgs::default()
            },
            ProgramArgs {
                release: true,
                ..ProgramArgs::default()
            },
            ProgramArgs {
                profile: Some(RustProfile::parse("dev").unwrap()),
                ..ProgramArgs::default()
            },
        ] {
            let run = run_cmd(program);
            assert!(matches!(
                RunRequest::resolve(console, &run, Some(&detection)),
                Err(DevError::Refused(_))
            ));
        }
    }
}
