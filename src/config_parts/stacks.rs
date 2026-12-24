//! `[stack.NAME.MEMBER]`: a project's declared development stack, a graph
//! of members that each run a `[program.NAME]` entry, either as a serve or
//! as a once step.
//!
//! This module owns everything a load can judge from the composed config
//! alone: the member schema and which keys apply to which kind, the member
//! and stack name grammar, references to programs and to other members, the
//! acyclic graph, the `{peer:TARGET}` grammar and its binding to the
//! member's own peers, and the reserved environment namespace. What needs
//! the machine (cargo metadata, executables, live serves) is judged when an
//! operation prepares, and `crate::stack` resolves the plan an operation
//! compares and launches.
//!
//! `[stack]` is a reserved section. Unlike `[program]`, it never falls back
//! to a hostname section: no host bears the name.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;

use super::programs::{Program, SelectedKind};
use crate::error::DevError;

/// One declared stack: its members and an order that starts every member
/// after its prerequisites.
#[derive(Debug, Clone)]
pub struct Stack {
    pub members: BTreeMap<String, Member>,
    /// Every member once, each after all of its prerequisites; ties broken
    /// by name, since the composed table does not keep declaration order.
    pub order: Vec<String>,
}

/// One `[stack.NAME.MEMBER]` entry. The member name is the serve identity
/// of a serve member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// The `[program.NAME]` it runs; a member never redefines one.
    pub program: String,
    /// Appended to the program's fixed args. May hold `{peer:TARGET}`.
    pub args: Vec<String>,
    /// Added to the launch environment. Values may hold `{peer:TARGET}`.
    pub env: BTreeMap<String, String>,
    /// Inherited variables only this member and its peers may receive: every
    /// other member of the stack launches without them, and no stack serve's
    /// supervisor carries them. One owner per name across the stack.
    pub env_private: BTreeSet<String>,
    /// Members that must be up before this one starts, as declared.
    pub after: BTreeSet<String>,
    pub kind: MemberKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberKind {
    /// Runs to completion; a successor waits for it to succeed.
    Once,
    Serve {
        /// The text that marks it ready, when it declares one.
        ready: Option<Readiness>,
        /// SIGTERM grace before its group is SIGKILLed, default applied.
        grace: Duration,
        /// Where a stop's first SIGTERM goes.
        kill_mode: crate::serve::KillMode,
        /// Serve members whose restart restarts this one. Each also orders
        /// this one's startup.
        restarts_with: BTreeSet<String>,
        /// Off until `brokkr stack start` turns it on: a startup reserves
        /// its name but neither builds nor launches it, and a heal leaves
        /// it alone. No member names an optional one in `after` or
        /// `restarts_with`, and it has no `restarts_with` of its own, so no
        /// restart closure reaches it from a default member or leaves it.
        optional: bool,
    },
}

impl MemberKind {
    /// Whether this is a serve that only `brokkr stack start` launches.
    pub fn is_optional(&self) -> bool {
        matches!(self, Self::Serve { optional: true, .. })
    }
}

/// A serve member's ready text and how long a start waits for it, default
/// applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub text: String,
    pub timeout: Duration,
}

impl Member {
    /// The members this one starts after: `after` and `restarts_with`
    /// together, so an `after` that repeats a restart edge says nothing new.
    pub fn prerequisites(&self) -> BTreeSet<&str> {
        let restarts = match &self.kind {
            MemberKind::Serve { restarts_with, .. } => Some(restarts_with),
            MemberKind::Once => None,
        };
        self.after
            .iter()
            .chain(restarts.into_iter().flatten())
            .map(String::as_str)
            .collect()
    }

    /// The members whose restart restarts this one; empty for a once step.
    pub fn restarts_with(&self) -> Option<&BTreeSet<String>> {
        match &self.kind {
            MemberKind::Serve { restarts_with, .. } => Some(restarts_with),
            MemberKind::Once => None,
        }
    }
}

/// One piece of a member argument or env value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment<'a> {
    Text(&'a str),
    /// `{peer:TARGET}`: the artifact snapshot path of the member's own peer
    /// TARGET, never another member's, since that path dies with its
    /// generation.
    Peer(&'a str),
}

const PEER_OPEN: &str = "{peer:";

/// Split `value` into text and `{peer:TARGET}` references. Every `{peer:`
/// must close with `}` around a nonempty target holding no brace; there is
/// no escape for a literal `{peer:`. Other braces are plain text.
pub fn peer_template(value: &str) -> Result<Vec<Segment<'_>>, String> {
    let mut out = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find(PEER_OPEN) {
        if start > 0 {
            out.push(Segment::Text(&rest[..start]));
        }
        let after = &rest[start + PEER_OPEN.len()..];
        let Some(end) = after.find('}') else {
            return Err(format!("{value:?} opens {PEER_OPEN} without a closing }}"));
        };
        let target = &after[..end];
        if target.is_empty() || target.contains('{') {
            return Err(format!(
                "{value:?} has a malformed {PEER_OPEN}...}} reference: name one with target"
            ));
        }
        out.push(Segment::Peer(target));
        rest = &after[end + 1..];
    }
    if !rest.is_empty() {
        out.push(Segment::Text(rest));
    }
    Ok(out)
}

/// A stack or member name: the serve name grammar (it names a directory and
/// is typed back to the CLI), minus a leading hyphen, which would read as a
/// flag.
fn valid_name(name: &str) -> bool {
    crate::serve::valid_name(name) && !name.starts_with('-')
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum KindRaw {
    Serve,
    Once,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberRaw {
    program: String,
    kind: KindRaw,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    env_private: Vec<String>,
    #[serde(default)]
    after: Vec<String>,
    ready: Option<String>,
    ready_timeout: Option<u64>,
    grace: Option<u64>,
    kill_mode: Option<crate::serve::KillMode>,
    #[serde(default)]
    restarts_with: Vec<String>,
    #[serde(default)]
    optional: bool,
}

/// Decode and validate `[stack]` against the decoded programs.
pub(super) fn parse(
    table: &toml::Table,
    programs: &BTreeMap<String, Program>,
) -> Result<BTreeMap<String, Stack>, DevError> {
    let Some(value) = table.get("stack") else {
        return Ok(BTreeMap::new());
    };
    let stacks = value
        .as_table()
        .ok_or_else(|| DevError::Config("[stack] must be a table keyed by stack name".into()))?;
    stacks
        .iter()
        .map(|(name, members)| Ok((name.clone(), parse_stack(name, members, programs)?)))
        .collect()
}

fn parse_stack(
    name: &str,
    value: &toml::Value,
    programs: &BTreeMap<String, Program>,
) -> Result<Stack, DevError> {
    let at = format!("[stack.{name}]");
    if !valid_name(name) {
        return Err(DevError::Config(format!(
            "{at}: a stack name must be 1 to 64 ASCII letters, digits, '-' or '_', \
             not starting with '-'"
        )));
    }
    let entries = value
        .as_table()
        .filter(|entries| !entries.is_empty())
        .ok_or_else(|| {
            DevError::Config(format!(
                "{at} must be a nonempty table keyed by member name"
            ))
        })?;
    let members = entries
        .iter()
        .map(|(member, entry)| {
            let at = format!("[stack.{name}.{member}]");
            Ok((member.clone(), parse_member(&at, member, entry, programs)?))
        })
        .collect::<Result<BTreeMap<_, _>, DevError>>()?;
    for (member, declared) in &members {
        let at = format!("[stack.{name}.{member}]");
        for (key, refs) in [
            ("after", Some(&declared.after)),
            ("restarts_with", declared.restarts_with()),
        ] {
            for other in refs.into_iter().flatten() {
                let Some(target) = members.get(other) else {
                    return Err(DevError::Config(format!(
                        "{at} {key} names {other:?}, which is not a member of stack {name}"
                    )));
                };
                if other == member {
                    return Err(DevError::Config(format!("{at} {key} names itself")));
                }
                if key == "restarts_with" && target.kind == MemberKind::Once {
                    return Err(DevError::Config(format!(
                        "{at} restarts_with names {other:?}, a once step; \
                         only a serve restarts"
                    )));
                }
                if target.kind.is_optional() {
                    return Err(DevError::Config(format!(
                        "{at} {key} names {other:?}, an optional member; nothing may \
                         start after or restart with a member that is off until started"
                    )));
                }
            }
        }
    }
    // A private variable has one owner, and no other member may assign it:
    // either would hand it to a member the claim keeps it from.
    let mut owners: BTreeMap<&str, &str> = BTreeMap::new();
    for (member, declared) in &members {
        for var in &declared.env_private {
            if let Some(first) = owners.insert(var, member) {
                return Err(DevError::Config(format!(
                    "[stack.{name}] members {first} and {member} both name {var} in \
                     env_private; a private variable has one owner"
                )));
            }
        }
    }
    for (member, declared) in &members {
        for var in declared.env.keys() {
            if let Some(owner) = owners.get(var.as_str()).filter(|owner| **owner != member) {
                return Err(DevError::Config(format!(
                    "[stack.{name}.{member}] env sets {var}, which member {owner} holds \
                     private"
                )));
            }
        }
    }
    let order = startup_order(name, &members)?;
    Ok(Stack { members, order })
}

impl Stack {
    /// The variables member `member` launches without: every other member's
    /// `env_private`.
    pub fn private_to_others(&self, member: &str) -> BTreeSet<String> {
        self.members
            .iter()
            .filter(|(name, _)| *name != member)
            .flat_map(|(_, declared)| declared.env_private.iter().cloned())
            .collect()
    }
}

fn parse_member(
    at: &str,
    name: &str,
    value: &toml::Value,
    programs: &BTreeMap<String, Program>,
) -> Result<Member, DevError> {
    if !valid_name(name) {
        return Err(DevError::Config(format!(
            "{at}: a member name must be 1 to 64 ASCII letters, digits, '-' or '_', \
             not starting with '-'"
        )));
    }
    let raw: MemberRaw = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("{at}: {e}")))?;
    let refuse = |msg: String| DevError::Config(format!("{at} {msg}"));
    let Some(program) = programs.get(&raw.program) else {
        return Err(refuse(format!(
            "program {:?} names no [program.NAME] entry",
            raw.program
        )));
    };
    check_launch_inputs(at, &raw, program)?;
    let after = unique(at, "after", raw.after)?;
    let restarts_with = unique(at, "restarts_with", raw.restarts_with)?;
    let kind = match raw.kind {
        KindRaw::Once => {
            for (set, key) in [
                (raw.ready.is_some(), "ready"),
                (raw.ready_timeout.is_some(), "ready_timeout"),
                (raw.grace.is_some(), "grace"),
                (raw.kill_mode.is_some(), "kill_mode"),
                (!restarts_with.is_empty(), "restarts_with"),
                (raw.optional, "optional"),
            ] {
                if set {
                    return Err(refuse(format!(
                        "sets {key}, which only a serve member takes"
                    )));
                }
            }
            MemberKind::Once
        }
        KindRaw::Serve => {
            if raw.ready_timeout.is_some() && raw.ready.is_none() {
                return Err(refuse("sets ready_timeout without ready".into()));
            }
            if raw.ready.as_deref().is_some_and(str::is_empty) {
                return Err(refuse("ready is empty".into()));
            }
            if raw.optional && !restarts_with.is_empty() {
                return Err(refuse(
                    "is optional and sets restarts_with; an optional member restarts only \
                     on its own"
                        .into(),
                ));
            }
            let grace = match raw.grace {
                None => crate::serve::DEFAULT_GRACE,
                Some(secs) if secs <= crate::serve::MAX_GRACE_SECS => Duration::from_secs(secs),
                Some(_) => {
                    return Err(refuse(format!(
                        "grace exceeds {} seconds",
                        crate::serve::MAX_GRACE_SECS
                    )));
                }
            };
            MemberKind::Serve {
                ready: raw.ready.map(|text| Readiness {
                    text,
                    timeout: raw
                        .ready_timeout
                        .map_or(crate::serve::DEFAULT_READY_TIMEOUT, Duration::from_secs),
                }),
                grace,
                kill_mode: raw.kill_mode.unwrap_or_default(),
                restarts_with,
                optional: raw.optional,
            }
        }
    };
    let env_private = private_names(at, raw.env_private)?;
    Ok(Member {
        program: raw.program,
        args: raw.args,
        env: raw.env,
        env_private,
        after,
        kind,
    })
}

/// The member's args and env: their shape, the reserved env namespace, and
/// each `{peer:TARGET}` bound to a peer this member's own selection builds -
/// the `command.SUB` its arguments pick, chosen on the arguments as written,
/// before any expansion.
fn check_launch_inputs(at: &str, raw: &MemberRaw, program: &Program) -> Result<(), DevError> {
    let refuse = |msg: String| DevError::Config(format!("{at} {msg}"));
    if raw.args.iter().any(|arg| arg.contains('\0')) {
        return Err(refuse("args cannot contain NUL bytes".into()));
    }
    for (key, value) in &raw.env {
        if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
            return Err(refuse(format!(
                "env {key:?}: a key is nonempty without '=' or NUL, a value without NUL"
            )));
        }
        if key.starts_with(brokkr_child_env::BROKKR_PREFIX) {
            return Err(refuse(format!(
                "env {key:?}: {} keys are brokkr's own and cannot be set",
                brokkr_child_env::BROKKR_PREFIX
            )));
        }
    }
    let selection = program.select(&raw.args);
    let peers: &[String] = match selection.kind {
        SelectedKind::Cargo { peers, .. } => peers.unwrap_or(&[]),
        SelectedKind::Command { .. } => &[],
    };
    for value in raw.args.iter().chain(raw.env.values()) {
        for segment in peer_template(value).map_err(refuse)? {
            if let Segment::Peer(target) = segment
                && !peers.iter().any(|peer| peer == target)
            {
                return Err(refuse(format!(
                    "{{peer:{target}}} names no with target of program {:?} as this \
                     member selects it (with = {peers:?})",
                    raw.program
                )));
            }
        }
    }
    Ok(())
}

/// A member's `env_private`: distinct variable names, none of them brokkr's
/// or a jobserver variable.
fn private_names(at: &str, names: Vec<String>) -> Result<BTreeSet<String>, DevError> {
    let names = unique(at, "env_private", names)?;
    for name in &names {
        let why = if name.is_empty() || name.contains(['=', '\0']) {
            "is not a variable name"
        } else if name.starts_with(brokkr_child_env::BROKKR_PREFIX) {
            "is one of brokkr's own variables"
        } else if brokkr_child_env::JOBSERVER_KEYS.contains(&name.as_str()) {
            // A once step gets these back from the live environment after
            // any filtering, so a claim on them could not hold.
            "is a jobserver variable brokkr manages itself"
        } else {
            continue;
        };
        return Err(DevError::Config(format!(
            "{at} env_private names {name:?}, which {why}"
        )));
    }
    Ok(names)
}

fn unique(at: &str, key: &str, names: Vec<String>) -> Result<BTreeSet<String>, DevError> {
    let mut out = BTreeSet::new();
    for name in names {
        if !out.insert(name.clone()) {
            return Err(DevError::Config(format!("{at} {key} names {name:?} twice")));
        }
    }
    Ok(out)
}

/// Kahn's order over the prerequisite graph, ready members taken by name. A
/// cycle is refused by naming one.
fn startup_order(stack: &str, members: &BTreeMap<String, Member>) -> Result<Vec<String>, DevError> {
    let mut waiting: BTreeMap<&str, BTreeSet<&str>> = members
        .iter()
        .map(|(name, member)| (name.as_str(), member.prerequisites()))
        .collect();
    let mut order = Vec::with_capacity(members.len());
    loop {
        let ready: Vec<&str> = waiting
            .iter()
            .filter(|(_, prereqs)| prereqs.is_empty())
            .map(|(name, _)| *name)
            .collect();
        let Some(&next) = ready.first() else {
            break;
        };
        waiting.remove(next);
        for prereqs in waiting.values_mut() {
            prereqs.remove(next);
        }
        order.push(next.to_owned());
    }
    if waiting.is_empty() {
        return Ok(order);
    }
    // Every member left waits on another left, so walking prerequisites
    // from any of them must revisit one: that revisit closes a cycle.
    let mut path: Vec<&str> = Vec::new();
    let mut at = waiting.keys().next().copied().unwrap_or_default();
    while !path.contains(&at) {
        path.push(at);
        at = waiting
            .get(at)
            .and_then(|prereqs| prereqs.iter().next().copied())
            .unwrap_or(at);
    }
    let start = path.iter().position(|name| *name == at).unwrap_or(0);
    let mut cycle: Vec<&str> = path[start..].to_vec();
    cycle.push(at);
    Err(DevError::Config(format!(
        "[stack.{stack}] after and restarts_with form a cycle: {} (each waits on the next)",
        cycle.join(" -> ")
    )))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn stacks(body: &str) -> Result<BTreeMap<String, Stack>, DevError> {
        let programs = "[program.app]\nbin = \"app\"\nwith = [\"helper\"]\n\
                        [program.app.command.bare]\nwith = []\n\
                        [program.tool]\ncommand = [\"tool\"]\n";
        let table: toml::Table = toml::from_str(&format!("{programs}{body}"))
            .map_err(|e| DevError::Config(e.to_string()))?;
        let programs = super::super::programs::parse_programs(&table)?;
        parse(&table, &programs)
    }

    fn refusal(body: &str) -> String {
        stacks(body).unwrap_err().to_string()
    }

    #[test]
    fn a_stack_orders_members_after_their_prerequisites() {
        let parsed = stacks(
            "[stack.dev.layout]\nprogram = \"tool\"\nkind = \"once\"\nargs = [\"dev\"]\n\
             [stack.dev.mock]\nprogram = \"tool\"\nkind = \"serve\"\nafter = [\"layout\"]\n\
             ready = \"up\"\n\
             [stack.dev.daemon]\nprogram = \"app\"\nkind = \"serve\"\n\
             restarts_with = [\"mock\"]\nenv = { HELPER = \"{peer:helper}/x\" }\n\
             [stack.dev.backfill]\nprogram = \"tool\"\nkind = \"once\"\nafter = [\"daemon\"]\n",
        )
        .unwrap();
        let dev = &parsed["dev"];
        assert_eq!(dev.order, ["layout", "mock", "daemon", "backfill"]);
        let daemon = &dev.members["daemon"];
        assert_eq!(daemon.prerequisites(), BTreeSet::from(["mock"]));
        let MemberKind::Serve { ready, grace, .. } = &dev.members["mock"].kind else {
            panic!("mock is a serve");
        };
        assert_eq!(grace, &crate::serve::DEFAULT_GRACE);
        assert_eq!(
            ready.as_ref().unwrap().timeout,
            crate::serve::DEFAULT_READY_TIMEOUT
        );
    }

    #[test]
    fn a_stack_refuses_what_a_load_can_judge() {
        // A top-level value, which the helper's leading program tables
        // would otherwise swallow.
        let scalar: toml::Table = toml::from_str("stack = 1\n").unwrap();
        let message = parse(&scalar, &BTreeMap::new()).unwrap_err().to_string();
        assert!(message.contains("must be a table"), "{message}");
        let serve =
            |extra: &str| format!("[stack.dev.a]\nprogram = \"tool\"\nkind = \"serve\"\n{extra}\n");
        let once =
            |extra: &str| format!("[stack.dev.a]\nprogram = \"tool\"\nkind = \"once\"\n{extra}\n");
        let b = "[stack.dev.b]\nprogram = \"tool\"\nkind = \"serve\"\n";
        for (body, needle) in [
            ("[stack.dev]\n".to_owned(), "nonempty table"),
            (
                "[stack.-dev.a]\nprogram = \"tool\"\nkind = \"once\"\n".to_owned(),
                "stack name",
            ),
            (
                "[stack.dev.\"a b\"]\nprogram = \"tool\"\nkind = \"once\"\n".to_owned(),
                "member name",
            ),
            (
                "[stack.dev.a]\nprogram = \"nope\"\nkind = \"once\"\n".to_owned(),
                "names no [program",
            ),
            (
                "[stack.dev.a]\nprogram = \"tool\"\nkind = \"daemon\"\n".to_owned(),
                "unknown variant",
            ),
            (serve("bogus = 1"), "unknown field"),
            (once("ready = \"x\""), "only a serve"),
            (once("grace = 1"), "only a serve"),
            (serve("ready_timeout = 3"), "without ready"),
            (serve("ready = \"\""), "ready is empty"),
            (serve("after = [\"b\", \"b\"]") + b, "twice"),
            (serve("after = [\"zz\"]"), "not a member"),
            (serve("after = [\"a\"]"), "itself"),
            (
                serve("restarts_with = [\"b\"]")
                    + "[stack.dev.b]\nprogram = \"tool\"\nkind = \"once\"\n",
                "once step",
            ),
            (
                serve("after = [\"b\"]") + b + "restarts_with = [\"a\"]\n",
                "cycle: a -> b -> a",
            ),
            (once("optional = true"), "only a serve"),
            (
                serve("optional = true\nrestarts_with = [\"b\"]") + b,
                "restarts only on its own",
            ),
            (
                serve("after = [\"b\"]") + b + "optional = true\n",
                "an optional member",
            ),
            (
                serve("restarts_with = [\"b\"]") + b + "optional = true\n",
                "an optional member",
            ),
            (serve("env = { BROKKR_SERVE = \"1\" }"), "brokkr's own"),
            (once("kill_mode = \"mixed\""), "only a serve"),
            (serve("kill_mode = \"all\""), "unknown variant"),
            (serve("env_private = [\"T\", \"T\"]"), "twice"),
            (serve("env_private = [\"\"]"), "not a variable name"),
            (serve("env_private = [\"A=B\"]"), "not a variable name"),
            (
                serve("env_private = [\"BROKKR_X\"]"),
                "brokkr's own variables",
            ),
            (serve("env_private = [\"MAKEFLAGS\"]"), "jobserver"),
            (
                serve("env_private = [\"T\"]") + b + "env_private = [\"T\"]\n",
                "a private variable has one owner",
            ),
            (
                serve("env_private = [\"T\"]") + b + "env = { T = \"1\" }\n",
                "which member a holds private",
            ),
            (serve("env = { \"A=B\" = \"1\" }"), "nonempty without"),
            (serve("args = [\"{peer:helper}\"]"), "names no with target"),
            (
                "[stack.dev.a]\nprogram = \"app\"\nkind = \"serve\"\nargs = [\"{peer:helper\"]\n"
                    .to_owned(),
                "without a closing",
            ),
            (
                "[stack.dev.a]\nprogram = \"app\"\nkind = \"serve\"\nargs = [\"{peer:}\"]\n"
                    .to_owned(),
                "malformed",
            ),
            // command.bare clears the program's peers, so the template
            // binds nothing.
            (
                "[stack.dev.a]\nprogram = \"app\"\nkind = \"serve\"\n\
                 args = [\"bare\", \"{peer:helper}\"]\n"
                    .to_owned(),
                "names no with target",
            ),
        ] {
            let message = refusal(&body);
            assert!(message.contains(needle), "{body}: {message}");
        }
    }

    #[test]
    fn an_optional_serve_starts_after_defaults_and_nothing_names_it() {
        let parsed = stacks(
            "[stack.dev.daemon]\nprogram = \"tool\"\nkind = \"serve\"\n\
             [stack.dev.watcher]\nprogram = \"tool\"\nkind = \"serve\"\n\
             after = [\"daemon\"]\noptional = true\n",
        )
        .unwrap();
        let dev = &parsed["dev"];
        assert_eq!(dev.order, ["daemon", "watcher"]);
        assert!(dev.members["watcher"].kind.is_optional());
        assert!(!dev.members["daemon"].kind.is_optional());
        // `optional = false` is the default spelled out.
        let explicit =
            stacks("[stack.dev.daemon]\nprogram = \"tool\"\nkind = \"serve\"\noptional = false\n")
                .unwrap();
        assert!(!explicit["dev"].members["daemon"].kind.is_optional());
    }

    #[test]
    fn peer_templates_split_into_text_and_references() {
        assert_eq!(
            peer_template("--svg={peer:svg}/bin {x}").unwrap(),
            [
                Segment::Text("--svg="),
                Segment::Peer("svg"),
                Segment::Text("/bin {x}")
            ]
        );
        assert_eq!(peer_template("").unwrap(), []);
    }
}
