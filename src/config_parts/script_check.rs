//! `[[script_check]]`: command gates matched against a sentinel, and two
//! load-time rules: a command may not run cargo or rustc, and a `gate` entry
//! needs a complete profile to run under.

use std::collections::BTreeSet;

use serde::Deserialize;

use super::DevConfig;
use super::check::{Cadence, complete_profile_declared};
use super::command_words::compiler_command;
use crate::error::DevError;

/// How a [`ScriptCheck`]'s captured output is compared to its `expect`
/// sentinel. See [`crate::script_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MatchMode {
    /// The whole captured stream (trimmed) must equal `expect` (trimmed).
    /// Suits quiet-on-success lints that print only the sentinel.
    Exact,
    /// The last non-empty line (trimmed) must equal `expect` (trimmed).
    /// The default - tolerates progress output above a final verdict line.
    #[default]
    LastLine,
    /// The captured stream must contain `expect` as a substring.
    Contains,
}

/// Which captured stream(s) a [`ScriptCheck`] matches against. See
/// [`crate::script_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stream {
    /// Match against stdout only (the default).
    #[default]
    Stdout,
    /// Match against stderr only.
    Stderr,
    /// Match against stdout and stderr concatenated (stdout, a newline, then
    /// stderr). For tools that split progress and results across the two.
    Both,
}

/// Where in the `brokkr check` pipeline a [`ScriptCheck`] runs. One value per
/// entry - an entry runs once, at the point it names. See
/// [`crate::script_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    /// With the other convention phases, before clippy builds anything (the
    /// default, and where every script-check ran before `stage` existed).
    /// Right for cheap source-level gates: they fail before the run has spent
    /// any time compiling.
    #[default]
    PreClippy,
    /// After clippy, before the test phase. For gates that want a
    /// clippy-clean tree but shouldn't wait on the test suite.
    PreTest,
    /// After the test phase and the coverage audit. Skipped entirely when the
    /// test phase failed - the tests fail fast, so a post-test gate would be
    /// judging a half-run tree.
    PostTest,
    /// Started after any gremlin repairs and run alongside convention scans,
    /// clippy, rustdoc and the prepare phase's builds, and with every other
    /// background entry; joined before any test binary is listed or run. For a
    /// slow gate that reads nothing the run writes and writes nothing the run
    /// reads - the project's word, since brokkr cannot tell from a command.
    Background,
}

/// The shape a [`ScriptCheck`]'s output is declared to have, which decides how
/// a failure is rendered. Declared, never sniffed: guessing wrong hides the one
/// line that mattered, and a bespoke analyser is free to print the word `error`
/// in prose. See [`crate::script_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Diagnostics {
    /// Unstructured output with no parseable levels (the default, and what
    /// every entry written before this key had). A failure prints the captured
    /// streams verbatim.
    #[default]
    Opaque,
    /// rustc-shaped output: `error:` / `warning:` blocks at column zero, each
    /// running until the next such line. A failure prints the `error` blocks
    /// alone, then a line counting the warnings it did not print.
    Rustc,
}

/// One `[[script_check]]` entry: run `command` (via `sh -c`) and pass iff its
/// output matches the `expect` sentinel per `match`/`stream`. A gate for
/// pre-commit checks that brokkr's native phases can't express. Asserting on a
/// success sentinel (not the exit code) catches a check silently stubbed to
/// exit 0. See [`crate::script_check`].
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptCheck {
    /// Human label surfaced in phase output.
    pub name: String,
    /// The command line, run as `sh -c "<command>"` with cwd = the code tree.
    pub command: String,
    /// The success sentinel the output must match.
    pub expect: String,
    /// How `expect` is matched against the output. Defaults to `last-line`.
    #[serde(rename = "match", default)]
    pub match_mode: MatchMode,
    /// Which captured stream(s) to match. Defaults to `stdout`.
    #[serde(default)]
    pub stream: Stream,
    /// Where in the check pipeline this entry runs. Defaults to `pre-clippy`.
    #[serde(default)]
    pub stage: Stage,
    /// The output shape a failure is rendered against. Defaults to `opaque`.
    #[serde(default)]
    pub diagnostics: Diagnostics,
    /// Which runs this entry is part of. Defaults to `always`; `gate` runs it
    /// only under a complete claim, `off` never in a plain check. `check
    /// --script NAME` runs it whatever this says.
    #[serde(default = "always")]
    pub when: Cadence,
    /// A line prefix marking the script's pass-time disclosures. When set, a
    /// passing entry's output lines that begin with it (after leading
    /// whitespace) are echoed under the script-check stage. Absent by default:
    /// a pass prints nothing of its own. Never changes the verdict.
    #[serde(default)]
    pub note: Option<String>,
    /// Whether the command may write files; `false` when absent. See
    /// [`ScriptCheck::may_write`]. It never permits `cargo` or `rustc`.
    #[serde(default)]
    pub writes: bool,
    /// Whether the command has to run under the brokkr lock. Its default
    /// depends on the entry: see [`ScriptCheck::runs_unlocked`].
    #[serde(default)]
    pub needs_lock: Option<bool>,
}

impl ScriptCheck {
    /// Whether the entry may write files. One that may not is run in a
    /// read-only view of every mount, which the kernel enforces
    /// ([`crate::script_check::run_one`]). So it is the only kind that can be
    /// run without the brokkr lock: it can't change a tree another command is
    /// reading, and a cargo build in it fails before it compiles. That says
    /// nothing about what the entry reads, which is what
    /// [`Self::runs_unlocked`] answers.
    pub fn may_write(&self) -> bool {
        self.writes
    }

    /// Whether the entry's verdict, pass or fail, is valid when it runs beside
    /// whatever holds the lock, without the entries before it, and twice. Only
    /// the project can know, since brokkr can't see what a command reads. A
    /// stage says where an entry belongs in a check, so on its own it promises
    /// nothing here. The one exception is a read-only `pre-clippy` entry,
    /// whose stage has always been documented as this promise.
    pub fn runs_unlocked(&self) -> bool {
        !self.writes && !self.needs_lock.unwrap_or(self.stage != Stage::PreClippy)
    }
}

/// The `when` default: every script check ran on every check before the key
/// existed.
const fn always() -> Cadence {
    Cadence::Always
}

/// Parse the optional `[[script_check]]` array of gates. Absent -> empty. Each
/// entry needs a non-empty `name`, `command`, and `expect`.
pub(super) fn parse(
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
        if check.writes && check.needs_lock == Some(false) {
            return Err(DevError::Config(format!(
                "[[script_check]] {:?} sets both `writes = true` and `needs_lock = false`. An \
                 entry that writes files always needs the lock: remove one of the two.",
                check.name
            )));
        }
        refuse_compiler_command(check)?;
    }
    Ok(checks)
}

/// Refuse an entry whose command runs `cargo` or `rustc`, with or without
/// `writes`. Script checks have to stay cheap, and what compiles has a phase
/// of its own, where brokkr reads the diagnostics, bounds the time and keeps
/// the build directories apart. A script file that compiles isn't seen here.
fn refuse_compiler_command(check: &ScriptCheck) -> Result<(), DevError> {
    let Some(found) = compiler_command(&check.command) else {
        return Ok(());
    };
    let subcommand = found.subcommand.as_deref();
    let instead = match (found.tool, subcommand) {
        (_, Some("doc" | "d" | "rustdoc")) => "The [rustdoc] table runs cargo doc as a phase",
        (_, Some("build" | "b" | "check" | "c" | "clippy" | "test" | "t" | "nextest")) => {
            "A [[check]] or [[lint_sweep]] entry builds, lints or tests it as a phase"
        }
        (_, Some("tree" | "metadata")) => "A [[dependency_rule]] judges the dependency graph",
        _ => "No check phase does this: run it by itself with `brokkr lock run -- COMMAND`",
    };
    let command = match subcommand {
        Some(subcommand) => format!("{} {subcommand}", found.tool),
        None => found.tool.to_owned(),
    };
    Err(DevError::Config(format!(
        "[[script_check]] {:?} runs `{command}`, and a script check may not run cargo or \
         rustc. {instead}. See `brokkr man conventions script_check-commands`.",
        check.name
    )))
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
pub(super) fn refuse_gate_scripts_without_gate(
    config: &DevConfig,
    user_owned: Option<&BTreeSet<String>>,
) -> Result<(), DevError> {
    if complete_profile_declared(config.test.as_ref()) {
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

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::needless_pass_by_value,
        clippy::useless_vec
    )]
    use super::*;
    use crate::config::test_support::*;

    #[test]
    fn script_check_stage_defaults_to_pre_clippy() {
        // An entry written before `stage` existed keeps running where it always
        // did - the key's absence must not move a gate.
        let checks = script_checks_of(
            r#"
[[script_check]]
name = "docs"
command = "bash check_docs.sh"
expect = "ok"
"#,
        )
        .unwrap();
        assert_eq!(checks[0].stage, Stage::PreClippy);
    }

    #[test]
    fn script_check_stage_parses_each_slot() {
        let checks = script_checks_of(
            r#"
[[script_check]]
name = "early"
command = "a"
expect = "ok"
stage = "pre-clippy"

[[script_check]]
name = "middle"
command = "b"
expect = "ok"
stage = "pre-test"

[[script_check]]
name = "late"
command = "c"
expect = "ok"
stage = "post-test"
"#,
        )
        .unwrap();
        let stages: Vec<Stage> = checks.iter().map(|c| c.stage).collect();
        assert_eq!(
            stages,
            vec![Stage::PreClippy, Stage::PreTest, Stage::PostTest]
        );
    }

    #[test]
    fn script_check_when_defaults_to_always() {
        // Every entry written before `when` existed ran on every check; the
        // key's absence must keep it there, unlike member_check's gate default.
        let checks = script_checks_of(GATE_AND_OFF_SCRIPTS).unwrap();
        let whens: Vec<Cadence> = checks.iter().map(|c| c.when).collect();
        assert_eq!(whens, vec![Cadence::Always, Cadence::Gate, Cadence::Off]);
        let typo = GATE_AND_OFF_SCRIPTS.replace("when = \"off\"", "when = \"never\"");
        assert!(script_checks_of(&typo).is_err());
    }

    fn one_check(name: &str, command: &str, rest: &str) -> Result<Vec<ScriptCheck>, DevError> {
        script_checks_of(&format!(
            "[[script_check]]\nname = \"{name}\"\ncommand = \"{command}\"\nexpect = \"ok\"\n{rest}"
        ))
    }

    #[test]
    fn script_check_refuses_cargo_and_rustc_and_names_the_phase() {
        for (command, phase) in [
            ("cargo doc --no-deps", "[rustdoc]"),
            ("true && cargo nextest run", "[[check]]"),
            ("cargo tree -p app", "[[dependency_rule]]"),
            ("cargo miri test", "brokkr lock run"),
            ("rustc --version", "brokkr lock run"),
        ] {
            for writes in ["", "writes = true\n"] {
                let message = one_check("gate", command, writes).unwrap_err().to_string();
                assert!(message.contains("\"gate\" runs `"), "{message}");
                assert!(message.contains(phase), "{message}");
            }
        }
        one_check("docs", "grep -rn cargo docs", "").unwrap();
    }

    #[test]
    fn script_check_writes_is_off_unless_set() {
        assert!(!one_check("a", "true", "").unwrap()[0].may_write());
        assert!(one_check("a", "true", "writes = true\n").unwrap()[0].may_write());
    }

    /// Without the key an entry is where it was before the key existed.
    #[test]
    fn script_check_runs_unlocked_by_its_key_or_as_a_read_only_pre_clippy_entry() {
        for (rest, unlocked) in [
            ("", true),
            ("stage = \"pre-test\"\n", false),
            ("stage = \"post-test\"\n", false),
            ("stage = \"background\"\n", false),
            ("writes = true\n", false),
            ("needs_lock = true\n", false),
            ("needs_lock = false\n", true),
            ("stage = \"background\"\nneeds_lock = false\n", true),
            ("writes = true\nneeds_lock = true\n", false),
        ] {
            let checks = one_check("a", "true", rest).unwrap();
            assert_eq!(checks[0].runs_unlocked(), unlocked, "{rest}");
        }
        let both = one_check("a", "true", "writes = true\nneeds_lock = false\n");
        assert!(both.unwrap_err().to_string().contains("needs_lock"));
    }

    #[test]
    fn script_check_rejects_unknown_stage() {
        // deny_unknown_fields covers typo'd keys; this covers a typo'd *value*,
        // which would otherwise silently fall back to the default slot.
        let err = script_checks_of(
            r#"
[[script_check]]
name = "late"
command = "c"
expect = "ok"
stage = "after-tests"
"#,
        )
        .unwrap_err();
        assert!(matches!(err, DevError::Config(_)), "unexpected: {err:?}");
    }
}
