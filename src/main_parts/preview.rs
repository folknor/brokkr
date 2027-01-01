//! Compare this installation with an unbuilt checkout. Only declarations
//! are evidence here. The upgrade test measures actual compiler work.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use brokkr_build_store::{Compatibility, Generation};
use serde::Serialize;

use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks::Reject, read_regular};
use crate::output::{ConsoleSession, format_duration};
use crate::{build_store, check_cmd, config, git, project, startup, user_dirs};

fn candidate(console: &ConsoleSession, root: &Path, commit: Option<&str>) -> Option<Compatibility> {
    const FILE: &str = "compatibility.toml";
    const LIMIT: u64 = 4096;
    let bytes = if let Some(id) = commit {
        let id = id.parse::<git::Commit>().ok()?;
        let deadline = git::ReadDeadline::after(Duration::from_secs(2));
        let read = |args: &[&str]| {
            git::run_read(
                console,
                root,
                "read compatibility declaration",
                args,
                &[
                    ("GIT_NO_LAZY_FETCH", "1"),
                    ("GIT_ALLOW_PROTOCOL", ""),
                    ("GIT_NO_REPLACE_OBJECTS", "1"),
                ],
                deadline,
            )
            .ok()
        };
        // A symlink is a blob too. Check the mode and size before reading.
        let commit = format!("{}^{{commit}}", id.as_str());
        let entry = read(&["ls-tree", "-l", &commit, "--", FILE])?;
        let fields: Vec<_> = std::str::from_utf8(&entry)
            .ok()?
            .split_whitespace()
            .collect();
        let ["100644" | "100755", "blob", blob, size, FILE] = fields[..] else {
            return None;
        };
        if size.parse::<u64>().ok()? > LIMIT {
            return None;
        }
        read(&["cat-file", "blob", blob])?
    } else {
        read_regular(&root.join(FILE), Reject, LIMIT).ok()??
    };
    Compatibility::parse(&bytes)
}

#[derive(Default, Serialize)]
struct Preview {
    builds_kept: Option<bool>,
    install_while_busy: Option<bool>,
    reasons: Vec<String>,
    cold_check_us: BTreeMap<PathBuf, Option<u64>>,
}

impl Preview {
    fn compare(&mut self, name: &str, old: &Generation, new: &Generation) -> Option<bool> {
        use std::cmp::Ordering;
        let (from, to) = (old.generation, new.generation);
        match to.cmp(&from) {
            Ordering::Equal => Some(true),
            Ordering::Greater => {
                self.reasons
                    .push(format!("{name} generation {from} to {to}: {}", new.reason));
                Some(false)
            }
            Ordering::Less => {
                self.reasons
                    .push(format!("older {name} generation {to}, installed {from}"));
                None
            }
        }
    }

    fn costs(&mut self) {
        let Some(targets) =
            user_dirs::build_stores().and_then(|list| build_store::preview_targets(&list))
        else {
            self.reasons.push("project list unknown".into());
            return;
        };
        let host = config::hostname().ok();
        let start = std::time::Instant::now();
        for target in targets {
            if start.elapsed() >= Duration::from_secs(1) {
                self.reasons.push("project costs incomplete".into());
                break;
            }
            if !target.is_absolute() || !target.join(brokkr_build_store::CONTAINER).is_dir() {
                continue;
            }
            let Some(parent) = target.parent() else {
                continue;
            };
            let root = project::find_config_dir(parent).unwrap_or_else(|| parent.to_owned());
            self.cold_check_us.entry(root.clone()).or_insert_with(|| {
                host.as_ref().and_then(|h| {
                    check_cmd::runtime_budget::last_cold(&root, h)
                        .ok()
                        .flatten()
                })
            });
        }
        if self.cold_check_us.is_empty() {
            self.reasons.push("no known project costs".into());
        }
    }

    fn print(&self, console: &ConsoleSession, json: bool) -> Result<(), DevError> {
        if json {
            return Ok(console.try_data_stdout(&serde_json::to_string(self)?)?);
        }
        console.try_data_stdout(match self.builds_kept {
            Some(true) => "builds kept",
            Some(false) => "builds will be rebuilt",
            None => "build reuse unknown",
        })?;
        console.try_data_stdout(match self.install_while_busy {
            Some(true) => "can install while commands run or wait",
            Some(false) => "wait until no commands run or wait",
            None => "compatibility unknown, wait until no commands run or wait",
        })?;
        for reason in &self.reasons {
            console.try_data_stdout(reason)?;
        }
        for (root, us) in &self.cold_check_us {
            let wall = us.map_or_else(
                || "unknown".into(),
                |us| format_duration(Duration::from_micros(us)),
            );
            console.try_data_stdout(&format!(
                "{}: last cold check {wall}",
                crate::output::path(root)
            ))?;
        }
        Ok(())
    }
}

// A development binary can't speak for a different installed executable.
// Never probe --version: it can contact a results server.
fn running_installation(root: &Path) -> Option<bool> {
    use crate::build_info::{InstallRoot, install_root};
    let env = crate::rustflags::EffectiveEnv::new(&[]);
    let dir = match install_root(root, root, env).ok()? {
        InstallRoot::Default(dir) | InstallRoot::Environment(dir) => dir,
        InstallRoot::Overridden(_) => return None,
    };
    let bin = crate::rustflags::lexical_normalize(&dir.join("bin"));
    let installed = bin.join("brokkr").metadata().ok()?;
    let running = std::fs::metadata(brokkr_build_stamp::RUNNING_EXE).ok()?;
    Some((installed.dev(), installed.ino()) == (running.dev(), running.ino()))
}

pub(super) fn run(
    console: &ConsoleSession,
    json: bool,
    commit: Option<&str>,
) -> Result<(), DevError> {
    let root = startup::cwd()?;
    let mut preview = Preview::default();
    if !super::own_manifests(root) {
        return Err(DevError::Refused(
            "run install --preview in brokkr's checkout root".into(),
        ));
    }
    if running_installation(root) != Some(true) {
        preview.reasons.push(
            "installed version unknown, run the installed brokkr with install --preview".into(),
        );
    } else if let (Some(old), Some(new)) =
        (Compatibility::compiled(), candidate(console, root, commit))
    {
        preview.builds_kept = preview.compare("build", &old.build, &new.build);
        preview.install_while_busy =
            preview.compare("coexistence", &old.coexistence, &new.coexistence);
        if preview.builds_kept == Some(false) {
            preview.costs();
        }
    } else {
        preview
            .reasons
            .push("compatibility declaration unknown".into());
    }
    preview.print(console, json)
}

#[test]
fn shared_formats_require_a_coexistence_decision() {
    use crate::{lockfile, visual::db};
    use brokkr_bench_store as bench;
    use brokkr_build_store as builds;
    let declared = Compatibility::compiled().expect("valid compatibility.toml");
    let layout = brokkr_lock::LockLayout::home(Path::new("home"));
    let home = crate::clean::layout::ProjectState::new(Path::new("home"));
    let state = home.root();
    let front: toml::Table =
        toml::from_str(include_str!("../../cargo-front/Cargo.toml")).expect("front manifest");
    macro_rules! check {
        ($($actual:expr => $expected:expr),* $(,)?) => {
            $(assert_eq!($actual, $expected,
                "{} changed. Can old commands continue? If not, advance coexistence.generation \
                 in compatibility.toml with a reason. If builds are lost, advance build.generation \
                 too. Then update this expectation.", stringify!($actual));)*
        };
    }
    check! {
        declared.coexistence.generation => 1,
        declared.build.generation => 0,
        builds::CONTAINER => ".brokkr-build",
        builds::SCHEMA_VERSION => 6,
        brokkr_build_plan::FORMAT => 6,
        front["dependencies"]["cargo"]["git"].as_str() => Some("https://github.com/rust-lang/cargo"),
        front["dependencies"]["cargo"]["rev"].as_str() => Some("02e765c49a633093da82bc47b357e958fe0e7137"),
        brokkr_lock::protocol::GUARD_PROTOCOL => 5,
        layout.lock_path() => state.join("brokkr.lock"),
        layout.compile_path() => state.join("compile.lock"),
        layout.queue_name() => "queue",
        lockfile::HOLDER_FILES => [".holder", ".snapshot"],
        crate::lock_service::CONTROL => ["held", "status", "stop", "ok", "accepted", "gone", "busy", "signal_error="],
        lockfile::schema::AUTH => "auth",
        lockfile::schema::RECORD_VERSION => "1",
        lockfile::report::VERSION_KEY => "x1",
        lockfile::STREAM_VERSION => 1,
        lockfile::queue::LAYOUT => ["queued", "cancel", "order", "first", "admit.lock", "joined_ms"],
        crate::pending_lock::PENDING_EXT => "pending",
        lockfile::share::TRANSCRIPT => ("out", "share", "confinement", [1,2,3,4], b"BRKSHEND"),
        crate::install_step::FORMATS => (1, b"brokkr install tree v1\0".as_slice()),
        crate::bench::OUTBOX_FORMAT => "brokkr-bench-outbox-v1",
        bench::SCHEMA_VERSION => 19,
        bench::DOCUMENT_FORMAT => 1,
        bench::wire::PROTOCOL_VERSION => 20,
        db::LITEHTML_SCHEMA_VERSION => 8,
        db::SLUGGRS_SCHEMA_VERSION => 7,
        crate::history::SCHEMA_VERSION => 3,
        check_cmd::runtime_budget::SCHEMA_VERSION => 1,
        crate::reservations::LEASE_VERSIONS => (2,3),
        crate::stack::state::VERSION => 1,
        // The unversioned serve records have examples in serve_coexistence.
    }
}
