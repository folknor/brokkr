//! rustdoc's lint-only mode for `check`'s rustdoc phase.
//!
//! The phase wants rustdoc's diagnostics, not its output, yet a plain
//! `cargo doc` renders the whole HTML site - pages, search index, static
//! files - and that rendering is most of the phase's wall time. Nightly rustdoc
//! has `-Z unstable-options --check`, which runs the same analysis and lints
//! and writes nothing. Measured on a probe file carrying one each of
//! `broken_intra_doc_links`, `private_intra_doc_links`, `invalid_html_tags`,
//! `bare_urls`, `invalid_codeblock_attributes` and `redundant_explicit_links`:
//! the two modes report the identical six warnings.
//!
//! The phase adds the unstable flags when the once-per-process probe lists
//! `--check` in the output of `-Z unstable-options --help`. A stable
//! toolchain rejects `-Z`, so the phase uses regular documentation.
//!
//! The flags reach rustdoc through cargo's rustdocflags, placed by the same
//! decision that places brokkr's rustflags (`rustflags::place` with
//! `FlagKind::Rustdoc`), beside the sweep's own `--cfg` flags: a set env
//! source is appended to, never replaced, so a project's own rustdoc flags
//! survive; otherwise the flags go in as `--config` at whichever of
//! `target."cfg(all())".rustdocflags` and `build.rustdocflags` is live,
//! merged after the project's entries. When the layer is a guess and a target
//! table does outrank it, the injection is inert and the phase renders as
//! before - slower, never wrong.
//!
//! The probe runs under the rustdoc phase's deadline.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use crate::output::{self, CapturedOutput};
use brokkr_child_env::RUSTDOC_ENV;

const UNSTABLE_OPTIONS: &str = "-Zunstable-options";
const CHECK: &str = "--check";

/// The flags that turn rustdoc's rendering off.
pub(crate) const FLAGS: [&str; 2] = [UNSTABLE_OPTIONS, CHECK];

#[derive(Debug, PartialEq, Eq)]
enum Capability {
    Supported,
    AbsentFromHelp,
    Failed(String),
}

impl Capability {
    fn from_output(out: &CapturedOutput) -> Self {
        if !out.success() {
            return Self::Failed(match out.code() {
                Some(code) => format!("exit {code}"),
                None => format!("{:?}", out.ending),
            });
        }
        if help_lists_check(&String::from_utf8_lossy(&out.stdout)) {
            Self::Supported
        } else {
            Self::AbsentFromHelp
        }
    }
}

/// Whether the first probe listed `--check`. `env` supplies that probe's
/// explicit `RUSTDOC`, ahead of the process's own.
pub fn supported(console: &ConsoleSession, project_root: &Path, env: &[(String, String)]) -> bool {
    // Cargo also resolves CARGO_BUILD_RUSTDOC and build.rustdoc. Keep the
    // first answer from this lookup for compatibility: probing Cargo's tool
    // can enable --check where it was previously off, invoking flag placement
    // that refuses a string-valued build.rustdocflags. A change to tool
    // selection and caching would need an explicit opt-in.
    static CACHE: OnceLock<Capability> = OnceLock::new();
    let capability = CACHE.get_or_init(|| {
        let program = env
            .iter()
            .find(|(k, _)| k == RUSTDOC_ENV)
            .map(|(_, v)| v.clone())
            .or_else(|| crate::startup::var(RUSTDOC_ENV))
            .unwrap_or_else(|| "rustdoc".into());
        // Preserve the probe's two-argument spelling for rustdoc wrappers.
        let (option, value) = UNSTABLE_OPTIONS.split_at(2);
        let capability =
            match output::run_captured(console, &program, &[option, value, "--help"], project_root)
            {
                Ok(out) => Capability::from_output(&out),
                Err(error) => Capability::Failed(error.to_string()),
            };
        match &capability {
            Capability::Supported => {}
            Capability::AbsentFromHelp => {
                console.detail(
                    "rustdoc probe help did not list --check. Using regular documentation.",
                );
            }
            Capability::Failed(reason) => {
                console.detail(&format!(
                    "rustdoc probe failed ({reason}). Using regular documentation."
                ));
            }
        }
        capability
    });
    matches!(capability, Capability::Supported)
}

/// Whether rustdoc's help text lists the `--check` option itself - not
/// `--check-cfg` or `--check-theme`.
fn help_lists_check(help: &str) -> bool {
    help.lines()
        .filter_map(|line| line.trim_start().strip_prefix(CHECK))
        .any(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// Make each doc unit the run just documented look up to date to cargo.
///
/// Cargo judges a doc unit fresh by its fingerprint plus its output,
/// `target/doc/<crate>/index.html`: a missing output is dirty ("couldn't read
/// metadata for file"), and so is one older than the package's newest source.
/// `--check` writes no output, so without this every run re-documents every
/// member, changed or not - on a large workspace, slower than rendering.
///
/// A stamp sets the mtime to `started`, the moment before cargo launched, so
/// a source edited during the run stays newer and triggers another pass.
/// A plain `cargo doc` carries different rustdocflags, so its fingerprint
/// differs and it renders over the placeholder.
///
/// Cargo reports the artifact of a doc unit without its effective rustdoc
/// mode and lists only outputs already on disk. If the artifact lists an
/// `index.html` below the target root, refresh only a page containing the
/// exact placeholder. With `--target`, a host proc-macro doc unit runs
/// without rustdocflags and writes to the host doc directory. A unit whose
/// injected flags were shadowed can render too. The empty-list fallback
/// preserves the contents of a rendered page it finds and can set its mtime.
/// Keep the shared target to reuse the sweep's builds under the phase deadline.
/// Cargo would need to report each unit's lint-only mode and output path,
/// or own freshness for lint-only doc units, to give us exact evidence.
///
/// For a doc artifact with `"filenames": []`, infer
/// `<doc_dir>/<crate>/index.html` using the target name with `-` as `_`.
/// Use the triple subdirectory for an explicit `[[check]] target` sweep.
/// Host units and ambient `build.target` can put the real output elsewhere.
/// Such a guess can leave a stray placeholder or touch another page of the
/// same name, and does not make the intended unit fresh.
pub fn stamp_outputs(
    console: &ConsoleSession,
    stdout: &str,
    target_dir: &Path,
    triple: Option<&str>,
    started: SystemTime,
) {
    let mut outputs = documented_outputs(stdout).peekable();
    if outputs.peek().is_none() {
        return;
    }
    let shown = target_dir.join(triple.unwrap_or("")).join("doc");
    // Honor a configured target root on a symlink. Pin that root and
    // refuse symlinks in the output paths below it.
    let root = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(target_dir)
    {
        Ok(root) => root,
        Err(error) => {
            warn_stamp(console, target_dir, &error);
            return;
        }
    };
    let resolved_root = fs::read_link(descriptor_path(&root)).ok();
    // Open the inferred doc directory only when an empty list needs it.
    let mut docs = None;
    for output in outputs {
        match output {
            DocOutput::Inferred(name) => {
                let dir = docs.get_or_insert_with(|| {
                    let result = match triple {
                        Some(triple) => open_child_dir(&root, triple)
                            .and_then(|target| open_child_dir(&target, "doc")),
                        None => open_child_dir(&root, "doc"),
                    };
                    match result {
                        Ok(dir) => Some(dir),
                        Err(error) => {
                            warn_stamp(console, &shown, &error);
                            None
                        }
                    }
                });
                let Some(dir) = dir else {
                    continue;
                };
                let crate_dir = name.replace('-', "_");
                let result =
                    open_child_dir(dir, &crate_dir).and_then(|dir| stamp_index(&dir, started));
                if let Err(error) = result {
                    warn_stamp(console, &shown.join(crate_dir).join("index.html"), &error);
                }
            }
            DocOutput::Reported(path) => {
                let relative = path
                    .strip_prefix(target_dir)
                    .ok()
                    .or_else(|| path.strip_prefix(resolved_root.as_deref()?).ok());
                if let Some(relative) = relative
                    && let Err(error) = refresh_placeholder(&root, relative, started)
                {
                    warn_stamp(console, &path, &error);
                }
            }
        }
    }
}

fn warn_stamp(console: &ConsoleSession, path: &Path, error: &io::Error) {
    console.warn(&format!(
        "could not stamp rustdoc output at {} ({error})",
        output::path(path)
    ));
}

/// Open one name below a pinned descriptor. Create the directory only when
/// missing, then apply the same no-follow check even if another writer won.
fn open_child_dir(parent: &File, name: &str) -> io::Result<File> {
    if Path::new(name).file_name() != Some(OsStr::new(name)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a single directory name",
        ));
    }
    let path = descriptor_path(parent).join(name);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW);
    match options.open(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::create_dir(&path) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
            options.open(&path)
        }
        result => result,
    }
}

fn descriptor_path(dir: &File) -> PathBuf {
    format!("/proc/self/fd/{}", dir.as_raw_fd()).into()
}

fn refresh_placeholder(root: &File, relative: &Path, started: SystemTime) -> io::Result<()> {
    // A reported index may be a rendered page. Only regular, single-link
    // files with the complete marker are eligible, and inspection must not
    // create paths or follow symlinks. The descriptor pins the inspected
    // inode. An independent in-place writer can still race the mtime update.
    let open = || -> io::Result<File> {
        let mut dir = root.try_clone()?;
        let parent = relative.parent().ok_or(io::ErrorKind::InvalidInput)?;
        for component in parent.components() {
            let Component::Normal(name) = component else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            dir = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(descriptor_path(&dir).join(name))?;
        }
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(descriptor_path(&dir).join("index.html"))
    };
    let is_placeholder = |mut file: &File| -> io::Result<bool> {
        let metadata = file.metadata()?;
        let modified = metadata.modified()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.len() != PLACEHOLDER.len() as u64
            || modified > started
        {
            return Ok(false);
        }
        let mut bytes = [0; PLACEHOLDER.len()];
        file.read_exact(&mut bytes)?;
        if bytes.as_slice() != PLACEHOLDER.as_bytes() || file.read(&mut [0])? != 0 {
            return Ok(false);
        }
        let current = file.metadata()?;
        Ok(current.nlink() == 1 && current.modified()? == modified)
    };
    let file = match open() {
        Ok(file) => file,
        // What refusing to follow a symlink reports: ineligible, not failed.
        Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    if is_placeholder(&file)? {
        file.set_modified(started)?;
    }
    Ok(())
}

fn stamp_index(dir: &File, started: SystemTime) -> io::Result<()> {
    let path = descriptor_path(dir).join("index.html");
    let mut options = OpenOptions::new();
    options
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut file = match options.create_new(true).open(&path) {
                Ok(file) => file,
                // A concurrent renderer can publish a page in this interval.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
                Err(error) => return Err(error),
            };
            file.write_all(PLACEHOLDER.as_bytes())?;
            file
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file with one link",
        ));
    }
    file.set_modified(started)
}

const PLACEHOLDER: &str = "<!-- placeholder written by brokkr's rustdoc lint run (rustdoc --check \
renders nothing); run cargo doc to render this crate's documentation -->\n";

enum DocOutput {
    Inferred(String),
    Reported(PathBuf),
}

/// The index candidates of doc units that ran under `cargo doc --no-deps`.
fn documented_outputs(stdout: &str) -> impl Iterator<Item = DocOutput> + '_ {
    use crate::cargo_json::{CargoEvent, cargo_lines};

    cargo_lines(stdout).filter_map(|line| {
        // A stamp writes to disk. Keep the original JSON whitespace rule
        // even though diagnostic ingestion accepts other leading whitespace.
        if !line
            .text
            .trim_start_matches([' ', '\t', '\r'])
            .starts_with('{')
        {
            return None;
        }
        let CargoEvent::CompilerArtifact(record) = line.event else {
            return None;
        };
        if record.get("fresh").and_then(serde_json::Value::as_bool) != Some(false) {
            return None;
        }
        let target = record.get("target")?;
        if target.get("doc")?.as_bool() != Some(true) {
            return None;
        }
        let name = target.get("name")?.as_str()?;
        let files = record.get("filenames")?.as_array()?;
        if files.is_empty() {
            return Some(DocOutput::Inferred(name.to_owned()));
        }
        let crate_dir = name.replace('-', "_");
        if Path::new(&crate_dir).file_name() != Some(OsStr::new(&crate_dir)) {
            return None;
        }
        let suffix = Path::new("doc").join(crate_dir).join("index.html");
        files
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(Path::new)
            .find(|path| path.ends_with(&suffix))
            .map(|path| DocOutput::Reported(path.to_path_buf()))
    })
}

#[cfg(test)]
fn documented_targets(stdout: &str) -> Vec<String> {
    documented_outputs(stdout)
        .filter_map(|output| match output {
            DocOutput::Inferred(name) => Some(name),
            DocOutput::Reported(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    const DOC_ARTIFACT: &str = r#"{"reason":"compiler-artifact","target":{"name":"sample-doc","doc":true},"filenames":[],"fresh":false}"#;

    #[test]
    fn help_matches_check_but_not_its_prefixed_siblings() {
        assert!(help_lists_check("        --check\n"));
        assert!(help_lists_check(
            "        --check         Run rustdoc checks\n"
        ));
        assert!(!help_lists_check(
            "        --check-cfg     pass a --check-cfg to rustc\n"
        ));
        assert!(!help_lists_check("        --check-theme FILES\n"));
    }

    #[test]
    fn only_successful_help_that_lists_check_selects_lint_only_mode() {
        for (code, help, capability) in [
            (0, "  --check  Run checks", Capability::Supported),
            (0, "  --check-theme FILES", Capability::AbsentFromHelp),
            (
                1,
                "  --check  Run checks",
                Capability::Failed("exit 1".into()),
            ),
        ] {
            let captured = CapturedOutput {
                ending: output::Ending::Exited(code),
                stdout: help.as_bytes().to_vec(),
                stderr: Vec::new(),
                elapsed: Duration::ZERO,
            };
            assert_eq!(Capability::from_output(&captured), capability);
        }
    }

    #[test]
    fn documented_targets_takes_only_doc_artifacts_with_explicitly_empty_outputs() {
        // The doc-unit shape is cargo's own (`"filenames": []`), captured
        // from a real `cargo doc --message-format=json` run.
        let stdout = concat!(
            r#"{"reason":"compiler-artifact","target":{"name":"brokkr-rustc-guard","doc":true},"filenames":[],"fresh":false}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"fresh-one","doc":true},"filenames":[],"fresh":true}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"libc","doc":true},"filenames":["/t/debug/libc.rmeta"],"fresh":false}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"nodoc","doc":false},"filenames":[],"fresh":false}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"incomplete","doc":true},"fresh":false}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"bad-outputs","doc":true},"filenames":null,"fresh":false}"#,
            "\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
            "not json\n",
        );
        assert_eq!(
            documented_targets(stdout),
            vec!["brokkr-rustc-guard".to_owned()]
        );
    }

    #[test]
    fn reported_page_inspection_distinguishes_missing_and_rendered_pages() {
        let dir = crate::test_scratch::SCRATCH.dir("rustdoc_check", "reported_page");
        let root = File::open(&dir).expect("open fixture");
        let page = Path::new("index.html");
        let started = SystemTime::now();
        let error = refresh_placeholder(&root, page, started).expect_err("missing page");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        fs::write(dir.join(page), "rendered").expect("write page");
        refresh_placeholder(&root, page, started).expect("skip rendered page");
        fs::remove_file(dir.join(page)).expect("remove page");
        std::os::unix::fs::symlink("elsewhere", dir.join(page)).expect("link page");
        refresh_placeholder(&root, page, started).expect("skip symlink");
    }

    #[test]
    fn inferred_and_reported_pages_use_the_lane_root() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("rustdoc_check", "lane_root");
        let ambient = root.join("ambient/doc/sample_doc/index.html");
        let lane = root.join("lane");
        let page = lane.join("doc/sample_doc/index.html");
        fs::create_dir_all(ambient.parent().expect("lane stamp fixture"))
            .expect("lane stamp fixture");
        fs::create_dir_all(lane.join("doc")).expect("lane stamp fixture");
        fs::write(&ambient, PLACEHOLDER).expect("lane stamp fixture");
        let before = fs::metadata(&ambient)
            .expect("lane stamp fixture")
            .modified()
            .expect("lane stamp fixture");
        let started = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        stamp_outputs(console, DOC_ARTIFACT, &lane, None, started);
        assert_eq!(
            fs::read_to_string(&page).expect("lane stamp fixture"),
            PLACEHOLDER
        );
        let later = started + Duration::from_secs(30);
        let reported = DOC_ARTIFACT.replace("[]", &serde_json::json!([page, ambient]).to_string());
        stamp_outputs(console, &reported, &lane, None, later);
        assert_eq!(
            fs::metadata(&page)
                .expect("lane stamp fixture")
                .modified()
                .expect("lane stamp fixture"),
            later
        );
        assert_eq!(
            fs::metadata(&ambient)
                .expect("lane stamp fixture")
                .modified()
                .expect("lane stamp fixture"),
            before
        );
    }

    #[test]
    fn a_stamp_creates_a_missing_page_and_preserves_an_existing_page() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("rustdoc_check", "stamp_page");
        let target = root.join("target");
        std::os::unix::fs::symlink(&root, &target).expect("link to configured target root");
        let triple = "x86_64-unknown-linux-gnu";
        let page = root.join(triple).join("doc/sample_doc/index.html");
        let started = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        stamp_outputs(console, DOC_ARTIFACT, &target, Some(triple), started);
        assert_eq!(fs::read_to_string(&page).expect("placeholder"), PLACEHOLDER);
        assert_eq!(
            fs::metadata(&page)
                .and_then(|m| m.modified())
                .expect("mtime"),
            started
        );

        fs::write(&page, "rendered page").expect("replace placeholder with a rendered page");
        let later = started + Duration::from_secs(10);
        stamp_outputs(console, DOC_ARTIFACT, &target, Some(triple), later);
        assert_eq!(fs::read_to_string(&page).expect("page"), "rendered page");
        assert_eq!(
            fs::metadata(&page)
                .and_then(|m| m.modified())
                .expect("mtime"),
            later
        );
    }

    #[test]
    fn a_stamp_keeps_writes_below_the_pinned_doc_directory() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("rustdoc_check", "stamp_directory");
        let foreign = root.join("foreign");
        fs::create_dir(&foreign).expect("foreign directory");
        std::os::unix::fs::symlink(&foreign, root.join("doc")).expect("link at doc directory");
        let started = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        stamp_outputs(console, DOC_ARTIFACT, &root, None, started);
        assert!(!foreign.join("sample_doc").exists());

        let parent = File::open(&root).expect("target directory");
        for name in [
            "",
            ".",
            "..",
            "../foreign",
            "nested/foreign",
            "/foreign",
            "foreign/",
        ] {
            assert_eq!(
                open_child_dir(&parent, name)
                    .expect_err("nonlocal name")
                    .kind(),
                io::ErrorKind::InvalidInput,
                "{name:?}",
            );
        }
    }

    #[test]
    fn a_stamp_preserves_link_targets_and_their_mtimes() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("rustdoc_check", "stamp_link");
        let dir = root.join("doc/sample_doc");
        fs::create_dir_all(&dir).expect("crate doc directory");
        let outside = root.join("outside.html");
        let page = dir.join("index.html");
        let started = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let outside_time = started + Duration::from_secs(100);
        let mut outside_file = File::create(&outside).expect("link target");
        outside_file
            .write_all(b"outside page")
            .expect("write link target");
        outside_file
            .set_modified(outside_time)
            .expect("set link target mtime");

        std::os::unix::fs::symlink(&outside, &page).expect("page symlink");
        stamp_outputs(console, DOC_ARTIFACT, &root, None, started);
        assert!(
            fs::symlink_metadata(&page)
                .expect("page symlink")
                .is_symlink()
        );
        assert_eq!(
            outside_file
                .metadata()
                .and_then(|m| m.modified())
                .expect("mtime"),
            outside_time
        );

        fs::remove_file(&page).expect("remove only the symlink");
        fs::hard_link(&outside, &page).expect("page hard link");
        stamp_outputs(console, DOC_ARTIFACT, &root, None, started);
        assert_eq!(
            outside_file
                .metadata()
                .and_then(|m| m.modified())
                .expect("mtime"),
            outside_time
        );
        assert_eq!(
            fs::read_to_string(&outside).expect("link target"),
            "outside page"
        );
    }
}
