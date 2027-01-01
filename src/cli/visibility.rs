//! Exhaustive command policy shared by dispatch, help and the manual.
//!
//! Each `CommandSpec` records a command's applicability, config need, lock
//! policy, worktree selection, disk gate, stdout ownership, run log and tool
//! probes; `COMMANDS` lists every `CommandId` so registry checks can prove
//! the catalogue complete. Dispatch decides `reads_only` once per invocation
//! and feeds it to project state, lock, run-log and tree selection. A read-only
//! invocation skips the standard command hold and run log. An invocation
//! that queries Cargo may still need a hold to apply or recover tree edits.
//!
//! Applicability hides a command from `--help` but never from the parser: a
//! hidden subcommand still parses, and dispatch refuses it from the same
//! spec before its handler runs. Project prefixes and man topic visibility
//! read the same specs.

use crate::litehtml::runtime::{NODE, PNPM};
use crate::project::Project;
use crate::run_log::RunLogKind;

#[derive(Clone, Copy)]
pub(crate) enum Visibility {
    Any,
    Only(&'static [Project]),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigNeed {
    Required,
    Optional,
    None,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockPolicy {
    None,
    Blocking(QueuePlace),
}

/// Where a command that has to wait for the lock joins the queue.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueuePlace {
    Ordinary,
    /// Ahead of the ordinary waiters. The holder still finishes first.
    First,
}

macro_rules! lock_policy {
    (None) => {
        LockPolicy::None
    };
    (Blocking) => {
        LockPolicy::Blocking(QueuePlace::Ordinary)
    };
    (First) => {
        LockPolicy::Blocking(QueuePlace::First)
    };
}

#[derive(Clone, Copy)]
pub(crate) enum WorktreePolicy {
    None,
    Direct,
}

#[derive(Clone, Copy)]
pub(crate) enum StdoutPolicy {
    Console,
    Reserved,
    CheckGraph,
    InstallNames,
    DepsData,
    LockData,
}

macro_rules! worktree_policy {
    () => {
        WorktreePolicy::None
    };
    (Direct) => {
        WorktreePolicy::Direct
    };
}

pub(crate) struct CommandSpec {
    pub name: &'static str,
    pub applies: Visibility,
    pub config: ConfigNeed,
    pub lock: LockPolicy,
    pub disk_gate: bool,
    pub run_log: Option<RunLogKind>,
    pub tools: &'static [&'static str],
    pub stdout: StdoutPolicy,
    pub worktree: WorktreePolicy,
}

macro_rules! commands {
    ($($variant:ident => ($name:literal, $applies:expr, $config:ident, $lock:tt, $gate:literal, $log:expr, $tools:expr; $stdout:ident $(, $worktree:ident)?)),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum CommandId { $($variant),* }
        impl CommandId {
            pub(crate) fn spec(self) -> &'static CommandSpec {
                match self { $(Self::$variant => &CommandSpec {
                    name: $name, applies: $applies, config: ConfigNeed::$config,
                    lock: lock_policy!($lock), disk_gate: $gate,
                    run_log: $log, tools: $tools, stdout: StdoutPolicy::$stdout,
                    worktree: worktree_policy!($($worktree)?),
                }),* }
            }
            pub(crate) fn from_name(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$variant),)* _ => None }
            }
        }
        pub(crate) const COMMANDS: &[CommandId] = &[$(CommandId::$variant),*];
    }
}

commands! {
Check => ("check", Visibility::Any, Optional, Blocking, true, Some(RunLogKind::Check), &["cargo"]; CheckGraph),
Profiling => ("profiling", Visibility::Any, Optional, Blocking, false, None, &["cargo"]; Reserved),
CheckHistory => ("check-history", Visibility::Any, Optional, None, false, None, &[]; Reserved),
Clippy => ("clippy", Visibility::Any, Optional, Blocking, true, Some(RunLogKind::Shared), &["cargo"]; Console),
Fmt => ("fmt", Visibility::Any, Optional, None, true, Some(RunLogKind::Shared), &["cargo"]; Console),
Run => ("run", Visibility::Any, Optional, Blocking, true, Some(RunLogKind::Shared), &["cargo"]; Reserved, Direct),
Serve => ("serve", Visibility::Any, Optional, Blocking, true, Some(RunLogKind::Shared), &["cargo"]; Console, Direct),
Stack => ("stack", Visibility::Any, Optional, Blocking, true, Some(RunLogKind::Shared), &["cargo"]; Console),
Build => ("build", Visibility::Any, Optional, Blocking, true, Some(RunLogKind::Shared), &["cargo"]; Reserved, Direct),
Install => ("install", Visibility::Any, Optional, Blocking, true, Some(RunLogKind::Shared), &["cargo"]; InstallNames),
Wc => ("wc", Visibility::Any, Optional, None, true, None, &[]; Console),
Man => ("man", Visibility::Any, None, None, true, None, &[]; Reserved),
Crit => ("crit", Visibility::Any, Optional, None, true, Some(RunLogKind::Crit), &["cargo"]; Console, Direct),
Bench => ("bench", Visibility::Any, Required, Blocking, true, Some(RunLogKind::ScriptBench), &["cargo"]; Console, Direct),
Deps => ("deps", Visibility::Any, Optional, Blocking, true, Some(RunLogKind::Shared), &["cargo"]; DepsData),
Env => ("env", Visibility::Any, Optional, None, false, Some(RunLogKind::Shared), &["cargo"]; Reserved),
Results => ("results", Visibility::Any, Required, None, true, None, &[]; Reserved),
Sidecar => ("sidecar", Visibility::Any, Required, None, true, None, &[]; Reserved),
// First, since a full disk refuses the builds it would otherwise wait behind.
Clean => ("clean", Visibility::Any, Required, First, false, Some(RunLogKind::Shared), &["cargo"]; Console),
Lock => ("lock", Visibility::Any, None, None, true, None, &[]; LockData),
Strays => ("strays", Visibility::Any, None, None, true, None, &[]; Console),
Guard => ("guard", Visibility::Any, None, None, true, None, &[]; Console),
Fstrim => ("fstrim", Visibility::Any, Optional, Blocking, false, Some(RunLogKind::Shared), &[]; Console),
Kill => ("kill", Visibility::Any, None, None, true, None, &[]; Console),
History => ("history", Visibility::Any, None, None, true, None, &[]; Reserved),
Visual => ("visual", Visibility::Only(&[Project::Litehtml, Project::Sluggrs]), Required, Blocking, true, Some(RunLogKind::Shared), &["cargo"]; Console),
Test => ("test", Visibility::Any, Required, Blocking, true, Some(RunLogKind::Test), &["cargo"]; Console),
List => ("list", Visibility::Only(&[Project::Litehtml, Project::Sluggrs]), Required, None, true, None, &[]; Console),
Approve => ("approve", Visibility::Only(&[Project::Litehtml, Project::Sluggrs]), Required, Blocking, true, Some(RunLogKind::Shared), &["cargo"]; Console),
Report => ("report", Visibility::Only(&[Project::Litehtml, Project::Sluggrs]), Required, None, true, None, &[]; Console),
VisualStatus => ("visual-status", Visibility::Only(&[Project::Litehtml, Project::Sluggrs]), Required, None, true, None, &[]; Console),
Prepare => ("prepare", Visibility::Only(&[Project::Litehtml]), Required, Blocking, true, Some(RunLogKind::Shared), &["cargo", NODE, PNPM]; Console),
HtmlExtract => ("html-extract", Visibility::Only(&[Project::Litehtml]), Required, Blocking, true, None, &[]; Console),
Outline => ("outline", Visibility::Only(&[Project::Litehtml]), Required, Blocking, true, None, &[]; Reserved),}

static INVOCATION: std::sync::OnceLock<CommandId> = std::sync::OnceLock::new();
pub(crate) fn set_invocation(command: CommandId) {
    // The first installed command wins; a second install is a no-op.
    INVOCATION.set(command).ok();
}
pub(crate) fn invocation() -> Result<CommandId, crate::error::DevError> {
    INVOCATION.get().copied().ok_or_else(|| {
        crate::error::DevError::Internal("command policy is installed before dispatch".into())
    })
}

pub(crate) fn visible_to(vis: &Visibility, project: &Project) -> bool {
    match vis {
        Visibility::Any => true,
        Visibility::Only(projects) => projects
            .iter()
            .any(|p| std::mem::discriminant(p) == std::mem::discriminant(project)),
    }
}
impl CommandSpec {
    /// Reserve stdout for report data or an inherited child before narration.
    pub(crate) fn reserves_stdout(&self, command: &super::Command) -> bool {
        use super::Command;

        match self.stdout {
            StdoutPolicy::Console => false,
            StdoutPolicy::Reserved => true,
            StdoutPolicy::CheckGraph => matches!(command, Command::Check(check) if check.graph),
            StdoutPolicy::InstallNames => {
                matches!(
                    command,
                    Command::Install(install) if install.names || install.preview
                )
            }
            StdoutPolicy::DepsData => matches!(
                command,
                Command::Deps(deps) if deps.json || deps.metadata
            ),
            // The JSON object, the event lines, or the output of the command
            // `lock run` runs.
            StdoutPolicy::LockData => matches!(
                command,
                Command::Lock(lock) if lock.json || lock.live || lock.action.is_some()
            ),
        }
    }

    /// Whether dispatch sets up the project-local state directory. This
    /// policy is about creating the directory and its marker. Results marks
    /// use the bench store, visual queries read only existing project state,
    /// and outline uses a per-user runtime cache.
    pub(crate) fn initializes_project_state(
        &self,
        command: &super::Command,
        reads_only: bool,
    ) -> bool {
        use super::Command;

        !reads_only
            && self.config != ConfigNeed::None
            && !matches!(
                command,
                Command::Wc(_)
                    | Command::Results(_)
                    | Command::Sidecar(_)
                    | Command::List
                    | Command::Report(_)
                    | Command::VisualStatus
                    | Command::Outline(_)
                    | Command::Crit(super::CritCmd {
                        baselines: true,
                        ..
                    })
            )
    }

    /// Whether dispatch takes the standard command hold. Modes that only
    /// read config and inputs skip it. A
    /// `brokkr bench --dry-run` builds and stores nothing, so a queue of them
    /// can be checked while a bench holds the lock, and listing or describing
    /// the benches never waits behind a running check.
    pub(crate) fn lock_for(&self, reads_only: bool) -> LockPolicy {
        if reads_only {
            return LockPolicy::None;
        }
        self.lock
    }

    /// The log kind dispatch reserves for this invocation. Read-only modes
    /// skip the reservation, including Cargo queries that take a recovery hold.
    pub(crate) fn run_log_for(&self, reads_only: bool) -> Option<RunLogKind> {
        if reads_only {
            return None;
        }
        self.run_log
    }

    /// Whether a listing, preview or serve stop skips the standard hold.
    /// Bare `brokkr serve` and `serve --stop` list or signal a serve
    /// generation, which the serve registry's flocks govern, and build
    /// nothing; bare `brokkr stack`, `stack down` and `stack stop` likewise. A clean preview inventories candidates without a hold.
    /// Dispatch asks the parsed request for bench modes.
    pub(crate) fn reads_only(command: &super::Command) -> bool {
        match command {
            super::Command::CheckHistory(_) => true,
            super::Command::Clean(super::CleanCmd { dry_run: true, .. }) => true,
            super::Command::Env(super::EnvCmd { policies: true, .. }) => true,
            // Listing and stopping serves: the registry's own flocks govern
            // them, never the global lock (`crate::serve`).
            super::Command::Serve(super::ServeCmd { target, stop, .. }) => {
                target.is_none() || stop.is_some()
            }
            // Listing, down and member stop: the stack's own lock governs
            // them (`crate::stack::ops`), never the global one.
            super::Command::Stack(stack) => stack.reads_no_config(),
            // Listing install names has no build, post-install steps or run log.
            super::Command::Install(install) => install.names || install.preview,
            // Without its dependencies the workspace needs no resolve, so the
            // query neither downloads nor writes the lockfile.
            super::Command::Deps(super::DepsCmd { metadata: true, .. }) => true,
            _ => false,
        }
    }

    /// Cargo invocations outside the standard command hold that need a
    /// conditional hold for tree policy or recovery.
    pub(crate) fn uses_conditional_tree_lock(command: &super::Command) -> bool {
        // Fmt forwards Cargo's arguments verbatim. Source formatting by
        // itself takes no hold, and check mode can still need tree recovery.
        matches!(
            command,
            super::Command::Fmt(_)
                | super::Command::Env(super::EnvCmd {
                    policies: false,
                    ..
                })
                | super::Command::Install(super::InstallCmd { names: true, .. })
                | super::Command::Deps(super::DepsCmd { metadata: true, .. })
        )
    }

    /// Whether the command reports on the checkout's files as the project has
    /// them. It takes the hold, but dispatch neither edits the tree nor puts
    /// project state or a run log in it: either could show in the report.
    pub(crate) fn inspects_own_files(command: &super::Command) -> bool {
        matches!(
            command,
            super::Command::Deps(super::DepsCmd {
                package_list: true,
                ..
            })
        )
    }

    pub(crate) fn uses_worktree(
        &self,
        command: &super::Command,
    ) -> Result<bool, crate::error::DevError> {
        match self.worktree {
            WorktreePolicy::None => Ok(false),
            WorktreePolicy::Direct => match command {
                // Dispatch uses the resolved peers for run and serve starts.
                super::Command::Serve(super::ServeCmd { target: None, .. }) => Ok(false),
                super::Command::Build(super::BuildCmd { commit, .. })
                | super::Command::Crit(super::CritCmd { commit, .. }) => Ok(commit.is_some()),
                // Every build is a worktree's once one commit is given, the
                // `--rounds` competitors included.
                super::Command::Bench(super::BenchCmd { commit, .. }) => Ok(!commit.is_empty()),
                _ => Err(crate::error::DevError::Internal(
                    "command has direct worktree policy but carries no direct commit field".into(),
                )),
            },
        }
    }

    pub(crate) fn require(&self, project: &Project) -> Result<(), crate::error::DevError> {
        if visible_to(&self.applies, project) {
            return Ok(());
        }
        let expected = match self.applies {
            Visibility::Only(projects) => projects
                .iter()
                .map(Project::name)
                .collect::<Vec<_>>()
                .join(" and "),
            Visibility::Any => return Ok(()),
        };
        Err(crate::error::DevError::WrongProject {
            command: self.name.to_owned(),
            expected,
            current: project.to_string(),
        })
    }
    pub(crate) fn help_prefix(&self) -> String {
        match self.applies {
            Visibility::Only(projects) => format!(
                "[{}] ",
                projects
                    .iter()
                    .map(Project::name)
                    .collect::<Vec<_>>()
                    .join("/")
            ),
            Visibility::Any => String::new(),
        }
    }
}

/// Tool probes for an environment report follow the applicable commands.
pub(crate) fn tools_in(project: Option<&Project>) -> Vec<&'static str> {
    let mut tools: Vec<_> = COMMANDS
        .iter()
        .filter(|id| match project {
            Some(project) => visible_to(&id.spec().applies, project),
            None => id.spec().config != ConfigNeed::Required,
        })
        .flat_map(|id| id.spec().tools.iter().copied())
        .collect();
    tools.sort_unstable();
    tools.dedup();
    tools
}
