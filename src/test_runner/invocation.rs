//! The runner's typed libtest selection (`LibtestArgs`, `TestThreads`) and
//! launch rendering. The runner sets the JSON format and supplies the
//! unstable-options switch when the caller omits it.
use super::Launch;
use crate::error::DevError;

const UNSTABLE_OPTIONS: [&str; 2] = ["-Z", "unstable-options"];
const JSON_FORMAT: [&str; 2] = ["--format", "json"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TestThreads {
    #[default]
    Default,
    One,
    Count(u32),
}

/// The harness selection and the caller's non-format options.
#[derive(Clone, Debug, Default)]
pub(crate) struct LibtestArgs {
    cargo: Vec<String>,
    filters: Vec<String>,
    exact: bool,
    include_ignored: bool,
    nocapture: bool,
    threads: TestThreads,
    passthrough: Vec<String>,
    after_separator: Option<Vec<String>>,
}

#[derive(Clone, Copy)]
enum LibtestArg<'a> {
    Filter(&'a str),
    Option(&'a str, Option<&'a str>),
    Separator,
}

impl<'a> LibtestArg<'a> {
    /// The option name and argument, allowing both long-option spellings.
    fn option(self) -> Option<(&'a str, Option<&'a str>)> {
        let Self::Option(token, operand) = self else {
            return None;
        };
        Some(
            token
                .split_once('=')
                .map_or((token, operand), |(head, value)| (head, Some(value))),
        )
    }

    fn ignored_mode(self) -> bool {
        matches!(self, Self::Option("--ignored" | "--include-ignored", _))
    }

    fn enables_unstable(self) -> bool {
        let Self::Option(token, operand) = self else {
            return false;
        };
        let value = match short_unstable_value(token) {
            Some("") => operand,
            Some(value) => Some(value),
            None => self
                .option()
                .filter(|(name, _)| *name == "--Z")
                .and_then(|(_, value)| value),
        };
        value == Some(UNSTABLE_OPTIONS[1])
    }

    fn tokens(self) -> impl Iterator<Item = &'a str> {
        match self {
            Self::Filter(token) => [Some(token), None],
            Self::Option(token, operand) => [Some(token), operand],
            Self::Separator => [Some("--"), None],
        }
        .into_iter()
        .flatten()
    }
}

/// Group the operands of libtest's value-taking options before interpreting
/// flags or filters. Keep unknown option tokens for the harness to diagnose.
fn libtest_args<'a>(
    args: impl IntoIterator<Item = &'a str>,
) -> impl Iterator<Item = LibtestArg<'a>> {
    let mut args = args.into_iter();
    let mut after_separator = false;
    std::iter::from_fn(move || {
        let token = args.next()?;
        if after_separator || token == "-" || !token.starts_with('-') {
            return Some(LibtestArg::Filter(token));
        }
        if token == "--" {
            after_separator = true;
            return Some(LibtestArg::Separator);
        }
        let operand = if takes_separate_operand(token) {
            args.next()
        } else {
            None
        };
        Some(LibtestArg::Option(token, operand))
    })
}

fn takes_separate_operand(token: &str) -> bool {
    // Libtest uses getopts. A required operand can look like a flag.
    matches!(
        token,
        "--skip"
            | "--color"
            | "--logfile"
            | "--shuffle-seed"
            | "--format"
            | "--test-threads"
            | "--Z"
    ) || short_unstable_value(token) == Some("")
}

/// Getopts takes the rest of a short-option cluster as the value of `-Z`.
/// The preceding short options can be `-h` and `-q`.
fn short_unstable_value(token: &str) -> Option<&str> {
    let (prefix, value) = token.strip_prefix('-')?.split_once('Z')?;
    prefix
        .chars()
        .all(|ch| matches!(ch, 'h' | 'q'))
        .then_some(value)
}

impl LibtestArgs {
    pub(crate) fn from_argv(launch: Launch<'_>, args: &[&str]) -> Result<Self, DevError> {
        let mut invocation = Self::default();
        let libtest = if launch == Launch::Cargo {
            let split = args.iter().position(|a| *a == "--").unwrap_or(args.len());
            invocation.cargo = args[..split].iter().map(|a| (*a).to_owned()).collect();
            args.get(split + 1..).unwrap_or_default()
        } else {
            args
        };
        for arg in libtest_args(libtest.iter().copied()) {
            match arg {
                LibtestArg::Filter(name) => invocation
                    .after_separator
                    .as_mut()
                    .unwrap_or(&mut invocation.filters)
                    .push(name.into()),
                LibtestArg::Separator => invocation.after_separator = Some(Vec::new()),
                LibtestArg::Option("--exact", _) => invocation.exact = true,
                LibtestArg::Option("--include-ignored", _) => invocation.include_ignored = true,
                LibtestArg::Option("--nocapture", _) => invocation.nocapture = true,
                LibtestArg::Option(token, operand) => match arg.option() {
                    Some(("--format", _)) => return Err(Self::reserved(token)),
                    Some(("--test-threads", value)) => {
                        invocation.set_threads(value.ok_or_else(|| Self::reserved(token))?)?;
                    }
                    _ => {
                        if operand.is_none() && takes_separate_operand(token) {
                            return Err(DevError::Config(format!("{token} requires a value")));
                        }
                        invocation
                            .passthrough
                            .extend(arg.tokens().map(str::to_owned));
                    }
                },
            }
        }
        Ok(invocation)
    }

    /// Raw user passthrough cannot change runner-owned framing or scheduling.
    pub(crate) fn validate_passthrough(args: &[String]) -> Result<(), DevError> {
        libtest_args(args.iter().map(String::as_str)).try_for_each(Self::validate_option)
    }

    fn validate_option(arg: LibtestArg<'_>) -> Result<(), DevError> {
        if let LibtestArg::Option(token, _) = arg
            && matches!(arg.option(), Some(("--format" | "--test-threads", _)))
        {
            return Err(Self::reserved(token));
        }
        Ok(())
    }

    pub(crate) fn runs_ignored<'a>(args: impl IntoIterator<Item = &'a str>) -> bool {
        libtest_args(args).any(LibtestArg::ignored_mode)
    }

    /// Whether libtest given `args` would run a test called `name`, as far as
    /// the arguments alone say: the positional filters union, a `--skip` wins
    /// over them, and `--exact` makes both whole-name. An `#[ignore]`
    /// attribute is not known here. `--ignored` without `--include-ignored`
    /// runs only the tests a plain run leaves out, so it reads as running
    /// none of a plain run's.
    pub(crate) fn admits(args: &[String], name: &str) -> bool {
        let mut exact = false;
        let mut ignored_only = false;
        let mut lifts_ignore = false;
        let mut filters = Vec::new();
        let mut skips = Vec::new();
        for arg in libtest_args(args.iter().map(String::as_str)) {
            match arg {
                LibtestArg::Filter(filter) => filters.push(filter),
                LibtestArg::Separator => {}
                LibtestArg::Option("--exact", _) => exact = true,
                LibtestArg::Option("--ignored", _) => ignored_only = true,
                LibtestArg::Option("--include-ignored", _) => lifts_ignore = true,
                LibtestArg::Option(..) => {
                    if let Some(("--skip", Some(value))) = arg.option() {
                        skips.push(value);
                    }
                }
            }
        }
        let matches = |pattern: &&str| {
            if exact {
                name == *pattern
            } else {
                name.contains(*pattern)
            }
        };
        (filters.is_empty() || filters.iter().any(matches))
            && !skips.iter().any(matches)
            && (!ignored_only || lifts_ignore)
    }

    /// Whether a literal filter must follow libtest's separator to avoid
    /// being read as an option. Other names lead the options, the position a
    /// custom harness without separator support also accepts.
    pub(crate) fn needs_separator(filter: &str) -> bool {
        filter.starts_with('-')
    }

    /// The prepared test name replaces the positional filters for an exact
    /// isolated run. Keep whole options, including their original operands.
    pub(crate) fn isolated_options(args: &[String]) -> Result<(Vec<&str>, bool), DevError> {
        let mut options = Vec::new();
        let mut runs_ignored = false;
        for arg in libtest_args(args.iter().map(String::as_str)) {
            if matches!(arg, LibtestArg::Option(..)) {
                Self::validate_option(arg)?;
                runs_ignored |= arg.ignored_mode();
                options.extend(arg.tokens());
            }
        }
        Ok((options, runs_ignored))
    }

    /// Replace the ignore mode for the auxiliary listing. A flag-shaped
    /// operand such as `--skip --ignored` stays part of its option.
    pub(crate) fn ignored_listing_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
        Self::with_flag(
            libtest_args(args.iter().copied()).filter(|arg| !arg.ignored_mode()),
            &["--ignored"],
        )
    }

    pub(crate) fn listing_args<'a>(args: &[&'a str], json: bool) -> Vec<&'a str> {
        let mut flags = vec!["--list"];
        if json {
            if !libtest_args(args.iter().copied()).any(LibtestArg::enables_unstable) {
                flags.extend(UNSTABLE_OPTIONS);
            }
            flags.extend(JSON_FORMAT);
        }
        Self::with_flag(libtest_args(args.iter().copied()), &flags)
    }

    fn with_flag<'a>(
        mut args: impl Iterator<Item = LibtestArg<'a>>,
        flags: &[&'a str],
    ) -> Vec<&'a str> {
        let mut out = Vec::new();
        while let Some(arg) = args.next() {
            // Insert before the option boundary or a dangling option. The
            // harness must diagnose a missing operand itself.
            if matches!(arg, LibtestArg::Separator)
                || matches!(arg, LibtestArg::Option(token, None) if takes_separate_operand(token))
            {
                out.extend(flags);
                out.extend(arg.tokens());
                out.extend(args.flat_map(LibtestArg::tokens));
                return out;
            }
            out.extend(arg.tokens());
        }
        out.extend(flags);
        out
    }

    fn reserved(arg: &str) -> DevError {
        DevError::Config(format!(
            "libtest protocol flag {arg:?} is owned by the runner"
        ))
    }

    fn set_threads(&mut self, value: &str) -> Result<(), DevError> {
        let count = parse_thread_count(value)?;
        self.threads = if count == 1 {
            TestThreads::One
        } else {
            TestThreads::Count(count)
        };
        Ok(())
    }

    pub(crate) fn render(&self, launch: Launch<'_>) -> Vec<String> {
        let mut args = self.cargo.clone();
        if launch == Launch::Cargo {
            args.push("--".into());
        }
        args.extend(self.filters.iter().cloned());
        if self.exact {
            args.push("--exact".into());
        }
        if self.include_ignored {
            args.push("--include-ignored".into());
        }
        if self.nocapture {
            args.push("--nocapture".into());
        }
        args.extend(self.passthrough.iter().cloned());
        match self.threads {
            TestThreads::Default => {}
            TestThreads::One => args.push("--test-threads=1".into()),
            TestThreads::Count(count) => args.push(format!("--test-threads={count}")),
        }
        // Libtest only accepts one -Z. Preserve an explicit enabling option,
        // including any short flags it was grouped with.
        if !libtest_args(self.passthrough.iter().map(String::as_str))
            .any(LibtestArg::enables_unstable)
        {
            args.extend(UNSTABLE_OPTIONS.map(str::to_owned));
        }
        args.extend(JSON_FORMAT.map(str::to_owned));
        if let Some(filters) = &self.after_separator {
            args.push("--".into());
            args.extend(filters.iter().cloned());
        }
        args
    }
}

fn parse_thread_count(value: &str) -> Result<u32, DevError> {
    // Keep the explicit argv count distinct from the configured zero
    // sentinel (which omits the flag). Leave count validation to libtest
    // after preserving the runner's established last-option behavior.
    value.parse::<u32>().map_err(|_| {
        DevError::Config(format!(
            "--test-threads requires a numeric value, got {value:?}"
        ))
    })
}

pub(super) fn effective_test_threads(args: &[String]) -> Result<Option<u32>, DevError> {
    let mut current = None;
    for (flag, value) in
        libtest_args(args.iter().map(String::as_str)).filter_map(LibtestArg::option)
    {
        if flag == "--test-threads" {
            let value = value.ok_or_else(|| {
                DevError::Config("--test-threads requires a numeric value".into())
            })?;
            current = Some(parse_thread_count(value)?);
        }
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn protocol_is_last_and_both_format_spellings_are_refused() {
        let launch = Launch::Direct { program: "test" };
        let args = LibtestArgs::from_argv(
            launch,
            &["name", "--exact", "--test-threads", "3", "--skip", "other"],
        )
        .unwrap();
        let rendered = args.render(launch);
        assert_eq!(
            &rendered[rendered.len() - 5..],
            [
                "--test-threads=3",
                "-Z",
                "unstable-options",
                "--format",
                "json"
            ]
        );
        for argv in [vec!["--format", "pretty"], vec!["--format=json"]] {
            assert!(LibtestArgs::from_argv(launch, &argv).is_err());
        }
        for flag in [
            "--format",
            "--format=json",
            "--test-threads",
            "--test-threads=2",
        ] {
            assert!(LibtestArgs::validate_passthrough(&[flag.into()]).is_err());
        }
    }
    #[test]
    fn admission_follows_libtest_over_the_arguments_alone() {
        let admits = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            LibtestArgs::admits(&args, "vm::tests::exact_name")
        };
        for args in [
            &[][..],
            &["other", "tests::exact"],
            &["--exact", "vm::tests::exact_name"],
            &["--exact", "--skip", "exact_name"],
            &["--skip", "--ignored", "--nocapture"],
            &["--include-ignored"],
            &["--test-threads", "1"],
        ] {
            assert!(admits(args), "{args:?}");
        }
        for args in [
            &["other"][..],
            &["--exact", "tests::exact_name"],
            &["exact_name", "--skip", "vm::"],
            &["--skip=vm::"],
            &["--ignored"],
            &["--", "--ignored"],
        ] {
            assert!(!admits(args), "{args:?}");
        }
    }
    #[test]
    fn cargo_flags_are_not_interpreted_as_libtest_flags() {
        let args = LibtestArgs::from_argv(Launch::Cargo, &["test", "--test", "cli", "--", "name"])
            .unwrap();
        assert_eq!(
            &args.render(Launch::Cargo)[..5],
            ["test", "--test", "cli", "--", "name"]
        );
    }
}

#[cfg(test)]
mod format_override_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use crate::test_runner;

    #[test]
    fn format_override_is_refused_before_runner_rendering() {
        let launch = test_runner::Launch::Direct { program: "test" };
        // Protocol flags are generated by the runner, never accepted from a
        // caller, even when the caller asks for JSON itself.
        for argv in [
            vec!["--format", "json"],
            vec!["--format", "json", "--format", "pretty"],
            vec!["--format", "json", "--format=pretty"],
            vec!["--format=pretty"],
        ] {
            assert!(test_runner::LibtestArgs::from_argv(launch, &argv).is_err());
        }
        let invocation =
            test_runner::LibtestArgs::from_argv(launch, &["--nocapture", "--test-threads=1"])
                .unwrap();
        let argv = invocation.render(launch);
        assert_eq!(
            &argv[argv.len() - 4..],
            ["-Z", "unstable-options", "--format", "json"]
        );
    }
}
