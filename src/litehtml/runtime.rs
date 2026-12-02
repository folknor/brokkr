//! The bundled litehtml Node runtime. The command hold is the cache lease:
//! setup, use, recovery and clean all share it, including across projects.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::DevError;
use crate::lockfile::LockGuard;
use crate::maintenance::ScanErrors;
use crate::output::{self, ConsoleSession, child};
use crate::process::spawn::lookup_executable;
use crate::visual::failure::check_child;

pub(crate) const NODE: &str = "node";
pub(crate) const PNPM: &str = "pnpm";

pub(crate) const CAPTURE_POLICY: &str = include_str!("capture-policy.json");
pub(crate) const PREPARE_POLICY: &str =
    include_str!("../../scripts/litehtml-prepare/prepare-policy.json");
const BUNDLE: &[(&str, &str)] = &[
    (
        "package.json",
        include_str!("../../scripts/litehtml-prepare/package.json"),
    ),
    (
        "pnpm-workspace.yaml",
        include_str!("../../scripts/litehtml-prepare/pnpm-workspace.yaml"),
    ),
    (
        "pnpm-lock.yaml",
        include_str!("../../scripts/litehtml-prepare/pnpm-lock.yaml"),
    ),
    (
        "prepare.js",
        include_str!("../../scripts/litehtml-prepare/prepare.js"),
    ),
    ("prepare-policy.json", PREPARE_POLICY),
    ("capture.js", include_str!("capture.js")),
    ("capture-policy.json", CAPTURE_POLICY),
    // Stop Puppeteer looking for a browser override in an ancestor config.
    (".puppeteerrc.json", "{}\n"),
    ("runtime.js", include_str!("runtime.js")),
];
const BROWSER_CACHE_ENV: &str = "PUPPETEER_CACHE_DIR";
const ACTIVE_RUNTIME: &str = ".active-runtime";
const READY: &[u8] = b"ready\n";

brokkr_policy::declare! {
    pub(crate) LITEHTML_RUNTIME_POLICIES in "src/litehtml/runtime.rs" {
        const PNPM_INSTALL_DEADLINE: Seconds = 600;
        "Litehtml package install deadline";
        const CHROME_INSTALL_DEADLINE: Seconds = 600;
        "Litehtml browser install deadline";
        const PROBE_DEADLINE: Seconds = 15;
        "Litehtml runtime probe deadline";
    }
}

struct Toolchain {
    node: PathBuf,
    pnpm: PathBuf,
    path: OsString,
}

impl Toolchain {
    fn resolve(project_root: &Path) -> Result<Self, DevError> {
        let path = crate::startup::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
        let lookup =
            |name| lookup_executable(name, project_root, Some(&path)).map_err(DevError::Config);
        let node = lookup(NODE)?;
        let pnpm = lookup(PNPM)?;
        // Pin PATH-based Node shebangs to the same selection as direct launches.
        let entries = node
            .parent()
            .into_iter()
            .map(Path::to_path_buf)
            .chain(std::env::split_paths(&path).map(|entry| project_root.join(entry)));
        let path = std::env::join_paths(entries)
            .map_err(|error| DevError::Config(format!("litehtml runtime PATH: {error}")))?;
        Ok(Self { node, pnpm, path })
    }

    fn run(
        &self,
        console: &ConsoleSession,
        program: &Path,
        args: &[&str],
        cwd: &Path,
        managed_env: Option<(&str, &OsStr)>,
        deadline: Duration,
    ) -> Result<child::CapturedOutput, DevError> {
        let mut env = vec![("PATH", self.path.as_os_str())];
        env.extend(managed_env);
        let unset: Vec<&str> = crate::startup::environment()
            .keys()
            .filter_map(|key| key.to_str())
            .filter(|key| {
                matches!(*key, "NODE_OPTIONS" | "NODE_PATH")
                    || (key.starts_with("PUPPETEER_")
                        && managed_env.is_none_or(|(name, _)| *key != name))
            })
            .collect();
        child::run_captured_in_group_unsetting(
            console,
            program,
            args,
            cwd,
            (&env, &unset),
            deadline,
            child::ChildOptions {
                cleanup_group_on_exit: true,
                ..child::ChildOptions::DEFAULT
            },
        )
    }

    fn identity(
        &self,
        console: &ConsoleSession,
        cwd: &Path,
        pnpm_env: (&str, &OsStr),
    ) -> Result<String, DevError> {
        let node = self.run(console, &self.node, &[
            "-p", "JSON.stringify([process.version, process.platform, process.arch, process.versions.modules, process.execPath])",
        ], cwd, None, PROBE_DEADLINE)?;
        check(&node, "Node runtime probe")?;
        let pnpm = self.run(
            console,
            &self.pnpm,
            &["--version"],
            cwd,
            Some(pnpm_env),
            PROBE_DEADLINE,
        )?;
        check(&pnpm, "pnpm runtime probe")?;
        let executable = |path: &Path| -> io::Result<_> {
            let target = path.canonicalize()?;
            let meta = fs::metadata(&target)?;
            Ok((
                target,
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
            ))
        };
        Ok(format!(
            "{:?}",
            (
                executable(&self.node)?,
                executable(&self.pnpm)?,
                node.stdout,
                pnpm.stdout
            )
        ))
    }
}

pub(super) struct Runtime<'a> {
    _lease: &'a LockGuard,
    tools: Toolchain,
    dir: PathBuf,
}

impl<'a> Runtime<'a> {
    pub(super) fn prepare(
        console: &ConsoleSession,
        lease: &'a LockGuard,
        project_root: &Path,
    ) -> Result<Self, DevError> {
        let tools = Toolchain::resolve(project_root)?;
        let root = cache_root()?;
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent)?;
        }
        ensure_dir(&root)?;
        let bundle = root.join(bundle_key());
        ensure_dir(&bundle)?;
        // pnpm stores its operation locks under XDG_RUNTIME_DIR, separate
        // from the content store. Scope the two to the same cache owner.
        let locks = root.join("pnpm-runtime");
        brokkr_lock::PrivateDir::create(&locks)?;
        let pnpm_env = ("XDG_RUNTIME_DIR", locks.as_os_str());
        let identity = tools.identity(console, &bundle, pnpm_env)?;
        let key = digest(identity.as_bytes());
        let dir = bundle.join(&key);
        ensure_dir(&dir)?;
        let runtime = Self {
            _lease: lease,
            tools,
            dir,
        };
        runtime.ensure_packages(console, &root.join("pnpm-store"), pnpm_env)?;
        write_cached_file(console, &bundle.join(ACTIVE_RUNTIME), key.as_bytes())?;
        Ok(runtime)
    }

    pub(super) fn script(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub(super) fn run(
        &self,
        console: &ConsoleSession,
        args: &[&str],
        deadline: Duration,
    ) -> Result<child::CapturedOutput, DevError> {
        self.tools
            .run(console, &self.tools.node, args, &self.dir, None, deadline)
    }

    fn ensure_packages(
        &self,
        console: &ConsoleSession,
        store: &Path,
        pnpm_env: (&str, &OsStr),
    ) -> Result<(), DevError> {
        for &(name, source) in BUNDLE {
            write_cached_file(console, &self.script(name), source.as_bytes())?;
        }
        let ready = self.dir.join(".packages-ready");
        let modules = self.dir.join("node_modules");
        if ready_marker(&ready)?
            && real_cache_dir(&modules).is_ok()
            && self.probe(console, "packages", None)?.success()
        {
            return Ok(());
        }

        remove_file(&ready)?;
        remove_tree(&modules)?;
        ensure_dir(store)?;
        console.litehtml_msg("installing litehtml script dependencies...");
        let install = (|| {
            let child = self.tools.run(
                console,
                &self.tools.pnpm,
                &[
                    "install",
                    "--frozen-lockfile",
                    "--ignore-scripts",
                    "--config.manage-package-manager-versions=false",
                    "--config.engine-strict=true",
                    "--store-dir",
                    super::cmd::child_path(store)?,
                ],
                &self.dir,
                Some(pnpm_env),
                PNPM_INSTALL_DEADLINE,
            )?;
            check(&child, "pnpm install for litehtml")?;
            real_cache_dir(&modules)?;
            check(
                &self.probe(console, "packages", None)?,
                "litehtml package verification",
            )?;
            write_cached_file(console, &ready, READY)?;
            Ok(())
        })();
        if install.is_err()
            && let Err(error) = remove_tree(&modules)
        {
            console.warn(&format!("cannot clear {}: {error}", output::path(&modules)));
        }
        install
    }

    /// Re-resolve the pinned revision on each runtime acquisition. The probe
    /// sees only the owned cache, so deleting Chrome triggers a fresh install.
    pub(super) fn browser(&self, console: &ConsoleSession) -> Result<PathBuf, DevError> {
        let cache = self.dir.join("puppeteer");
        ensure_dir(&cache)?;
        let ready = cache.join(".browser-ready");
        if ready_marker(&ready)?
            && let Some(browser) = self.find_browser(console, &cache)?
        {
            return Ok(browser);
        }
        remove_tree(&cache)?;
        ensure_dir(&cache)?;
        console.litehtml_msg("installing Puppeteer's pinned Chrome build...");
        let install = (|| {
            let install = self.probe(console, "install-browser", Some(&cache))?;
            check(&install, "Puppeteer's Chrome install")?;
            // An idle Node process can exit before an awaited extraction
            // finishes. Only a resolved install emits this receipt.
            let reported: PathBuf = serde_json::from_slice(&install.stdout).map_err(|error| {
                DevError::Verify(format!("Chrome install returned no valid receipt: {error}"))
            })?;
            let Some(browser) = self.find_browser(console, &cache)? else {
                return Err(DevError::Verify(
                    "Puppeteer's install did not produce a runnable Chrome".into(),
                ));
            };
            if reported.canonicalize()? != browser {
                return Err(DevError::Verify(
                    "installed Chrome differs from the pinned executable".into(),
                ));
            }
            write_cached_file(console, &ready, READY)?;
            Ok(browser)
        })();
        if install.is_err()
            && let Err(error) = remove_tree(&cache)
        {
            console.warn(&format!("cannot clear {}: {error}", output::path(&cache)));
        }
        install
    }

    fn find_browser(
        &self,
        console: &ConsoleSession,
        cache: &Path,
    ) -> Result<Option<PathBuf>, DevError> {
        let probe = self.probe(console, "browser", Some(cache))?;
        check(&probe, "Puppeteer executable probe")?;
        let browser: Option<PathBuf> = serde_json::from_slice(&probe.stdout).map_err(|error| {
            DevError::Verify(format!("invalid Puppeteer executable report: {error}"))
        })?;
        let Some(browser) = browser else {
            return Ok(None);
        };
        let browser = browser.canonicalize()?;
        if !browser.starts_with(cache.canonicalize()?) {
            return Err(DevError::Verify(
                "Puppeteer resolved Chrome outside its runtime cache".into(),
            ));
        }
        let version = match self.tools.run(
            console,
            &browser,
            &["--version"],
            &self.dir,
            None,
            PROBE_DEADLINE,
        ) {
            Ok(version) => version,
            Err(DevError::Spawn { error, .. })
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::EACCES | libc::ENOEXEC)
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if version.ending.is_deadline() {
            check(&version, "Chrome version probe")?;
        }
        Ok(version.success().then_some(browser))
    }

    fn probe(
        &self,
        console: &ConsoleSession,
        mode: &str,
        cache: Option<&Path>,
    ) -> Result<child::CapturedOutput, DevError> {
        let script = self.script("runtime.js");
        let deadline = if mode == "install-browser" {
            CHROME_INSTALL_DEADLINE
        } else {
            PROBE_DEADLINE
        };
        let env = cache.map(|path| (BROWSER_CACHE_ENV, path.as_os_str()));
        self.tools.run(
            console,
            &self.tools.node,
            &[super::cmd::child_path(&script)?, mode],
            &self.dir,
            env,
            deadline,
        )
    }
}

fn check(child: &child::CapturedOutput, label: &str) -> Result<(), DevError> {
    check_child(&child.ending, label, &child.stderr, &child.stdout)
}

fn ready_marker(path: &Path) -> io::Result<bool> {
    match crate::fs_probe::read_regular(
        path,
        crate::fs_probe::LeafSymlinks::Reject,
        READY.len() as u64,
    ) {
        Ok(bytes) => Ok(bytes.as_deref() == Some(READY)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn write_cached_file(console: &ConsoleSession, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let old = crate::fs_probe::read_regular(
        path,
        crate::fs_probe::LeafSymlinks::Reject,
        bytes.len() as u64,
    );
    if old.is_ok_and(|old| old.as_deref() == Some(bytes)) {
        return Ok(());
    }
    crate::atomic_write::replace_no_follow(console, path, bytes, None)
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        result => return result,
    }
    real_cache_dir(path)
}

fn remove_file(path: &Path) -> io::Result<()> {
    ignore_absent(fs::remove_file(path))
}

fn remove_tree(path: &Path) -> io::Result<()> {
    ignore_absent(fs::remove_dir_all(path))
}

fn ignore_absent(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn cache_root() -> Result<PathBuf, DevError> {
    // The XDG resolver falls back to HOME only after startup validates it.
    // Every child and cleanup operation therefore sees an absolute path.
    crate::user_dirs::litehtml_scripts_dir().ok_or_else(|| {
        DevError::Config("cannot resolve an XDG cache directory for litehtml scripts".into())
    })
}

fn digest(bytes: &[u8]) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes))
}

fn bundle_key() -> String {
    let mut material = Vec::new();
    for &(name, source) in BUNDLE {
        material.extend_from_slice(name.as_bytes());
        material.push(0);
        material.extend_from_slice(source.as_bytes());
        material.push(0);
    }
    format!("bundle-{}", digest(&material))
}

/// A clean can identify superseded runtimes without executing Node or pnpm.
/// Keep the current bundle's last verified runtime and the shared store.
pub(crate) fn stale_cache_dirs(scan: &mut ScanErrors) -> Vec<PathBuf> {
    let Ok(root) = cache_root() else {
        return Vec::new();
    };
    if !check_cache_dir(scan, &root) {
        return Vec::new();
    }
    let current = bundle_key();
    let mut stale = scan_dirs(scan, &root, |name| {
        name != current && is_key(name.strip_prefix("bundle-").unwrap_or(name))
    });

    let bundle = root.join(current);
    // Check the directory before reading its active marker.
    if !check_cache_dir(scan, &bundle) {
        return stale;
    }
    let active = bundle.join(ACTIVE_RUNTIME);
    match crate::fs_probe::read_regular(&active, crate::fs_probe::LeafSymlinks::Reject, 32) {
        Ok(Some(bytes)) => match std::str::from_utf8(&bytes) {
            Ok(key) if is_key(key) => {
                stale.extend(scan_dirs(scan, &bundle, |name| name != key && is_key(name)));
            }
            _ => scan.entry(
                &active,
                io::Error::other("invalid active litehtml runtime key"),
            ),
        },
        Ok(None) => scan.entry(
            &active,
            io::Error::other("invalid active litehtml runtime marker"),
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => scan.entry(&active, error),
    }
    stale
}

fn is_key(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn real_cache_dir(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::other("expected a real litehtml cache directory"))
    }
}

fn check_cache_dir(scan: &mut ScanErrors, path: &Path) -> bool {
    match real_cache_dir(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            scan.entry(path, error);
            false
        }
    }
}

fn scan_dirs(scan: &mut ScanErrors, root: &Path, eligible: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Some(entries) = scan.read_dir(root, root) else {
        return Vec::new();
    };
    let mut stale = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                scan.entry(root, error);
                continue;
            }
        };
        if OsStr::to_str(&entry.file_name()).is_some_and(&eligible) {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() || kind.is_symlink() => stale.push(entry.path()),
                Ok(_) => {}
                Err(error) => scan.entry(&entry.path(), error),
            }
        }
    }
    stale
}
