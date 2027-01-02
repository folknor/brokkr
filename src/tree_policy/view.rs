//! The checkout as it is without this process's tree policy edits.
//!
//! The convention scans judge the project's files, and the gremlin repair
//! rewrites them, while Cargo and rustup need the edited ones on disk. So the
//! scans resolve names through a [`View`]: a moved toolchain pin and a
//! filtered Cargo config stand under their own names with their own contents,
//! and brokkr's sidecars do not exist. Cargo, script checks and everything
//! else outside this process see the edited files.
//!
//! A view knows the edits its holds recorded and where each stands on disk
//! at the lookup. It is keyed by the reserved directories' identity, not
//! their path, so an alias of an edited file resolves like the file, and
//! another directory put at a reserved path is not mistaken for it. Scanning
//! before the edits are applied would need no view, but planning queries
//! Cargo before the first scan, and background script checks can run Cargo
//! beside all of them.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::cargo_config_strip::Directory;
use crate::cargo_config_strip::transaction::{Names, is_sidecar_of};
use crate::error::DevError;
use crate::toolchain;

/// As many links as Linux follows in one lookup.
const MAX_LINKS: usize = 40;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pin,
    Config,
}

/// One edit a hold made: `name` in `dir` is stored at `aside`.
struct Held {
    kind: Kind,
    dir: Arc<Directory>,
    id: (u64, u64),
    name: &'static str,
    aside: PathBuf,
}

impl Held {
    fn new(kind: Kind, dir: &Arc<Directory>, name: &'static str) -> io::Result<Self> {
        Ok(Self {
            kind,
            dir: Arc::clone(dir),
            id: dir.identity()?,
            name,
            aside: match kind {
                Kind::Pin => toolchain::aside_name(name),
                Kind::Config => Names::new(Path::new(""), name).original,
            },
        })
    }

    fn hides(&self, leaf: &OsStr) -> bool {
        match self.kind {
            Kind::Pin => leaf == self.aside.as_os_str(),
            Kind::Config => is_sidecar_of(self.name, leaf),
        }
    }

    /// Whether the project's file is at `aside` now. A pin recreated during
    /// the hold is the project's, as it is when the hold ends. A changed
    /// Cargo config is a conflict then, and until that is settled the
    /// original stays the input.
    fn is_aside(&self) -> io::Result<bool> {
        let exists = |name: &Path| Ok::<_, io::Error>(self.dir.stat(name, false)?.is_some());
        if self.kind == Kind::Pin && exists(Path::new(self.name))? {
            return Ok(false);
        }
        exists(&self.aside)
    }
}

/// One edit in force, by its directory's path now.
pub(crate) enum Edit {
    /// The pin `name` in `dir`, moved to `aside`.
    Pin {
        dir: PathBuf,
        name: &'static str,
        aside: PathBuf,
    },
    /// The Cargo config `base` in `dir`, with a filtered copy in its place.
    Config { dir: PathBuf, base: &'static str },
}

impl Edit {
    /// The name the project knows the file by, and the one it was moved to.
    pub(crate) fn names(&self) -> (PathBuf, PathBuf) {
        match self {
            Self::Pin { dir, name, aside } => (dir.join(name), dir.join(aside)),
            Self::Config { dir, base } => {
                let names = Names::new(dir, base);
                (names.live, names.original)
            }
        }
    }
}

/// See the module docs. Without an edit it is the plain filesystem.
pub(crate) struct View {
    held: Vec<Held>,
}

impl View {
    /// The view through every edit this process holds now.
    pub(crate) fn current() -> Result<Self, DevError> {
        let mut held = Vec::new();
        for entry in super::table().iter() {
            for name in &entry.pins {
                held.push(Held::new(Kind::Pin, &entry.checkout, name)?);
            }
            if let (Some(dir), Some(base)) = (&entry.cargo, entry.config) {
                held.push(Held::new(Kind::Config, dir, base)?);
            }
        }
        Ok(Self { held })
    }

    pub(crate) fn is_plain(&self) -> bool {
        self.held.is_empty()
    }

    /// Open `path` for its name and metadata alone, following links as the
    /// unedited checkout would.
    pub(crate) fn open(&self, path: &Path) -> io::Result<File> {
        let plain = |path: &Path| {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open(path)
        };
        if self.is_plain() {
            return plain(path);
        }
        let mut path = path.to_owned();
        for _ in 0..=MAX_LINKS {
            // `file/` and `file/.` name a directory or nothing, so no edited
            // file, and splitting off the last component would lose that.
            let bytes = path.as_os_str().as_bytes();
            if bytes.ends_with(b"/") || bytes.ends_with(b"/.") {
                return plain(&path);
            }
            let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
                return plain(&path);
            };
            let parent = Directory::open(parent)?;
            let leaf = PathBuf::from(self.stored(&parent, leaf)?);
            let file = parent.open_file(&leaf, libc::O_PATH | libc::O_NOFOLLOW)?;
            if !file.metadata()?.is_symlink() {
                return Ok(file);
            }
            let target = std::fs::read_link(parent.pinned_entry(&leaf)?)?;
            path = parent.current_path()?.join(target);
        }
        Err(io::Error::from_raw_os_error(libc::ELOOP))
    }

    /// Whether `path` is a sidecar of an edit in force.
    pub(crate) fn hides(&self, path: &Path) -> io::Result<bool> {
        let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
            return Ok(false);
        };
        if !self.held.iter().any(|held| held.hides(leaf)) {
            return Ok(false);
        }
        let id = match Directory::open(parent) {
            Ok(parent) => parent.identity()?,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        Ok(self
            .held
            .iter()
            .any(|held| held.id == id && held.hides(leaf)))
    }

    /// The edits whose files are still where the hold put them.
    pub(crate) fn edits(&self) -> io::Result<Vec<Edit>> {
        let mut edits = Vec::new();
        for held in &self.held {
            if held.dir.stat(&held.aside, false)?.is_none() {
                continue;
            }
            let dir = held.dir.current_path()?;
            edits.push(match held.kind {
                Kind::Pin => Edit::Pin {
                    dir,
                    name: held.name,
                    aside: held.aside.clone(),
                },
                Kind::Config => Edit::Config {
                    dir,
                    base: held.name,
                },
            });
        }
        Ok(edits)
    }

    /// The entry holding what the project calls `leaf` in `parent`.
    fn stored(&self, parent: &Directory, leaf: &OsStr) -> io::Result<OsString> {
        let id = parent.identity()?;
        for held in self.held.iter().filter(|held| held.id == id) {
            if held.hides(leaf) {
                return Err(io::ErrorKind::NotFound.into());
            }
            if leaf == OsStr::new(held.name) && held.is_aside()? {
                return Ok(held.aside.clone().into_os_string());
            }
        }
        Ok(leaf.to_owned())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::cargo_config_strip::StripSpec;
    use crate::lockfile::LockGuard;
    use crate::output::ConsoleSession;
    use crate::scope::{Dirt, TreeSnapshot, test_git_tree};
    use crate::tree_policy::TreePolicy;
    use std::fs;
    use std::os::unix::fs::{MetadataExt as _, symlink};

    const CONFIG: &str = "\
# the project\u{2019}s flags
[build]
rustflags = [\"-Dwarnings\", \"-Copt-level=2\"]
";
    const PIN: &str = "[toolchain] # don\u{2019}t bump\nchannel = \"1.90\"\n";

    fn hold(console: &ConsoleSession) -> LockGuard {
        let (project, build) = crate::project::detect_roots().unwrap();
        crate::lockfile::test_hold(console, &project, &build)
    }

    fn policy() -> TreePolicy {
        TreePolicy {
            disable_toolchain: true,
            strip_rustflags: vec![
                StripSpec::parse(&toml::Value::String("-Copt-level=2".into())).unwrap(),
            ],
        }
    }

    fn git(console: &ConsoleSession, root: &Path, args: &[&str]) {
        let identity = [
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@example.invalid",
        ];
        crate::git::run(console, root, args[0], identity.iter().chain(args)).unwrap();
    }

    fn commit(console: &ConsoleSession, root: &Path) {
        git(console, root, &["add", "--all"]);
        git(
            console,
            root,
            &["commit", "--quiet", "--no-gpg-sign", "-m", "fixture"],
        );
    }

    /// A committed checkout with both edited files and a page of prose.
    fn project(console: &ConsoleSession, name: &str) -> PathBuf {
        let root = test_git_tree(console, "tree_policy_view", name);
        git(
            console,
            &root,
            &["config", "core.excludesFile", "/dev/null"],
        );
        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(root.join(".cargo/config.toml"), CONFIG).unwrap();
        fs::write(root.join("rust-toolchain.toml"), PIN).unwrap();
        fs::write(root.join("guide.md"), "guide\n").unwrap();
        commit(console, &root);
        root
    }

    fn read(tree: &TreeSnapshot, rel: &str) -> String {
        let bytes = tree.read_file(Path::new(rel)).unwrap().unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn fix(tree: &TreeSnapshot) -> (Vec<PathBuf>, Result<(), DevError>) {
        let mut fixed = Vec::new();
        let result = crate::gremlins::fix(tree, None, &mut fixed, None);
        (fixed.into_iter().map(|file| file.path).collect(), result)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn sorted(tree: &TreeSnapshot) -> Vec<PathBuf> {
        let mut files = tree.files().to_vec();
        files.sort();
        files
    }

    #[test]
    fn a_repair_lands_in_the_project_and_reaches_cargo() {
        let console = &ConsoleSession::new();
        let root = project(console, "repair");
        let config = root.join(".cargo/config.toml");
        let pin = root.join("rust-toolchain.toml");
        let aliases = crate::test_scratch::SCRATCH.dir("tree_policy_view", "repair_aliases");
        fs::hard_link(&config, aliases.join("config")).unwrap();
        fs::hard_link(&pin, aliases.join("pin")).unwrap();
        let before = names(&root);

        let lock = hold(console);
        let edit = lock.edit_tree(console, &root, &policy()).unwrap();
        assert!(!pin.exists());
        assert!(!fs::read_to_string(&config).unwrap().contains("opt-level"));

        let tree = TreeSnapshot::load(console, &root).unwrap();
        assert_eq!(
            sorted(&tree),
            [".cargo/config.toml", "guide.md", "rust-toolchain.toml"].map(PathBuf::from)
        );
        // The gates judge the project's text, on the project's lines.
        assert_eq!(read(&tree, ".cargo/config.toml"), CONFIG);
        assert_eq!(read(&tree, "rust-toolchain.toml"), PIN);
        let found = crate::gremlins::scan(&tree, None).unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|found| found.line == 1));

        let (mut fixed, result) = fix(&tree);
        result.unwrap();
        fixed.sort();
        assert_eq!(
            fixed,
            [".cargo/config.toml", "rust-toolchain.toml"].map(PathBuf::from)
        );
        assert!(crate::gremlins::scan(&tree, None).unwrap().is_empty());
        // Cargo reads the repaired text, still filtered, and rustup no pin.
        let live = fs::read_to_string(&config).unwrap();
        assert!(live.contains("# the project's flags"), "{live}");
        assert!(live.contains("-Dwarnings") && !live.contains("opt-level"));
        assert!(!pin.exists());

        drop(edit);
        assert_eq!(names(&root), before);
        assert_eq!(names(&root.join(".cargo")), ["config.toml"]);
        let repaired = |text: &str| text.replace('\u{2019}', "'");
        for (path, alias, text) in [(&config, "config", CONFIG), (&pin, "pin", PIN)] {
            assert_eq!(fs::read_to_string(path).unwrap(), repaired(text));
            assert_eq!(
                fs::metadata(path).unwrap().ino(),
                fs::metadata(aliases.join(alias)).unwrap().ino()
            );
        }

        // The next command starts and ends as usual.
        drop(lock);
        let lock = hold(console);
        drop(lock.edit_tree(console, &root, &policy()).unwrap());
        assert_eq!(names(&root), before);
        assert_eq!(fs::read_to_string(&config).unwrap(), repaired(CONFIG));
    }

    #[test]
    fn aliases_and_a_linked_cargo_directory_reach_the_same_files() {
        let console = &ConsoleSession::new();
        let root = project(console, "aliases");
        fs::create_dir(root.join("shared")).unwrap();
        fs::rename(root.join(".cargo"), root.join("shared/cargo")).unwrap();
        symlink("shared/cargo", root.join(".cargo")).unwrap();
        // Listed ahead of the config, so the repair goes through the alias.
        symlink(".cargo/config.toml", root.join("a.toml")).unwrap();
        symlink("rust-toolchain.toml", root.join("b.toml")).unwrap();
        symlink(
            ".cargo/config.toml.brokkr-original",
            root.join("dangling.toml"),
        )
        .unwrap();
        commit(console, &root);

        let lock = hold(console);
        let edit = lock.edit_tree(console, &root, &policy()).unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        assert_eq!(tree.dirt(), Dirt::Clean);
        assert_eq!(read(&tree, "a.toml"), CONFIG);
        assert_eq!(read(&tree, "shared/cargo/config.toml"), CONFIG);
        assert_eq!(read(&tree, "b.toml"), PIN);
        assert!(!tree.presence(Path::new("dangling.toml")).unwrap());
        fix(&tree).1.unwrap();
        drop(edit);
        for name in ["a.toml", "b.toml"] {
            let text = fs::read_to_string(root.join(name)).unwrap();
            assert!(!text.contains('\u{2019}'), "{text}");
        }
        assert_eq!(names(&root.join("shared/cargo")), ["config.toml"]);
        drop(lock.edit_tree(console, &root, &policy()).unwrap());
    }

    #[test]
    fn a_repair_that_would_strand_the_config_is_refused_unchanged() {
        let console = &ConsoleSession::new();
        let lock = hold(console);
        let stripped = "[build]\nrustflags = ['-Copt-level=2']\n";
        for (name, text, why) in [
            (
                "marker",
                format!("# brokkr strip_rust\u{200b}flags v1 example\n{stripped}"),
                "would read as brokkr's own",
            ),
            (
                "marker_v2",
                format!("# brokkr strip_rust\u{200b}flags v2 example\n{stripped}"),
                "would read as brokkr's own",
            ),
            (
                "broken",
                format!("note = 'don\u{2019}t'\n{stripped}"),
                "cannot filter the result",
            ),
            (
                "appears",
                "[build]\nrustflags = ['-Copt\u{200b}-level=2']\n".to_owned(),
                "only the next command",
            ),
        ] {
            let root = project(console, name);
            let config = root.join(".cargo/config.toml");
            fs::write(&config, &text).unwrap();
            let edit = lock.edit_tree(console, &root, &policy()).unwrap();
            let tree = TreeSnapshot::load(console, &root).unwrap();
            let (fixed, result) = fix(&tree);
            let error = result.unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
            assert!(!fixed.contains(&PathBuf::from(".cargo/config.toml")));
            drop(edit);
            assert_eq!(fs::read_to_string(&config).unwrap(), text);
            assert_eq!(names(&root.join(".cargo")), ["config.toml"]);
            drop(lock.edit_tree(console, &root, &policy()).unwrap());
        }
    }

    #[test]
    fn an_installed_copy_reached_by_a_hard_link_is_not_repaired() {
        let console = &ConsoleSession::new();
        let root = project(console, "copy_alias");
        let config = root.join(".cargo/config.toml");
        let lock = hold(console);
        let edit = lock.edit_tree(console, &root, &policy()).unwrap();
        fs::hard_link(&config, root.join("a.toml")).unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        let alias = Path::new("a.toml");
        let source = tree.read_for_edit(alias).unwrap().unwrap();
        let error = tree
            .write_edit(alias, source, b"x = 1\n".to_vec())
            .unwrap_err();
        assert!(error.to_string().contains("filtered copy"), "{error}");
        drop(edit);
        assert_eq!(fs::read_to_string(config).unwrap(), CONFIG);
    }

    type Change = fn(&ConsoleSession, &Path);

    /// Make each change in a checkout of its own, and require the verdict,
    /// the priority set and the inventory to be the same under both edits as
    /// without them.
    fn assert_same_dirt(cases: &[(&str, Dirt, &[&str], Change)]) {
        let console = &ConsoleSession::new();
        let lock = hold(console);
        for (name, dirt, unstaged, change) in cases {
            let root = project(console, &format!("dirt_{name}"));
            change(console, &root);
            let native = TreeSnapshot::load(console, &root).unwrap();
            let _edit = lock.edit_tree(console, &root, &policy()).unwrap();
            let held = TreeSnapshot::load(console, &root).unwrap();
            let expected = unstaged.iter().map(PathBuf::from).collect();
            for tree in [&native, &held] {
                assert_eq!(tree.dirt(), *dirt, "{name}");
                assert_eq!(tree.unstaged_files(), Some(&expected), "{name}");
            }
            assert_eq!(held.files(), native.files(), "{name}");
        }
    }

    #[test]
    fn dirt_is_the_projects_own() {
        assert_same_dirt(&[
            ("clean", Dirt::Clean, &[], |_, _| {}),
            ("prose", Dirt::ProseOnly, &["guide.md"], |_, root| {
                fs::write(root.join("guide.md"), "edited\n").unwrap();
            }),
            (
                "pin_edited",
                Dirt::Code,
                &["guide.md", "rust-toolchain.toml"],
                |_, root| {
                    fs::write(root.join("guide.md"), "edited\n").unwrap();
                    fs::write(root.join("rust-toolchain.toml"), "[toolchain]\n").unwrap();
                },
            ),
            (
                "config_edited",
                Dirt::Code,
                &[".cargo/config.toml"],
                |_, root| {
                    let edited = format!("{CONFIG}# edited\n");
                    fs::write(root.join(".cargo/config.toml"), edited).unwrap();
                },
            ),
        ]);
    }

    #[test]
    fn staged_ignored_and_untracked_changes_count_as_they_are() {
        assert_same_dirt(&[
            // The move leaves an untracked pin no record at all.
            (
                "pin_hidden",
                Dirt::Code,
                &["rust-toolchain"],
                |console, root| {
                    fs::write(root.join(".gitignore"), "*.brokkr-disabled\n").unwrap();
                    commit(console, root);
                    fs::write(root.join("rust-toolchain"), "stable\n").unwrap();
                },
            ),
            ("pin_ignored", Dirt::Clean, &[], |console, root| {
                fs::write(root.join(".gitignore"), "/rust-toolchain\n").unwrap();
                commit(console, root);
                fs::write(root.join("rust-toolchain"), "stable\n").unwrap();
            }),
            // An ignored file at the name does not hide the staged deletion.
            ("pin_unstaged", Dirt::Code, &[], |console, root| {
                fs::write(root.join(".gitignore"), "/rust-toolchain.toml\n").unwrap();
                commit(console, root);
                git(
                    console,
                    root,
                    &["rm", "--quiet", "--cached", "rust-toolchain.toml"],
                );
            }),
            ("pin_staged", Dirt::Code, &[], |console, root| {
                fs::write(root.join("rust-toolchain.toml"), "[toolchain]\n").unwrap();
                git(console, root, &["add", "--all"]);
            }),
            ("config_staged", Dirt::Code, &[], |console, root| {
                fs::write(
                    root.join(".cargo/config.toml"),
                    format!("{CONFIG}# edited\n"),
                )
                .unwrap();
                git(console, root, &["add", "--all"]);
            }),
            // Git stores a link's target and cannot store a pipe.
            ("link_staged", Dirt::Code, &[], |console, root| {
                symlink("elsewhere", root.join("rust-toolchain")).unwrap();
                commit(console, root);
                fs::remove_file(root.join("rust-toolchain")).unwrap();
                symlink("guide.md", root.join("rust-toolchain")).unwrap();
                git(console, root, &["add", "--all"]);
            }),
            (
                "link_to_a_pipe",
                Dirt::Code,
                &["rust-toolchain"],
                |_, root| {
                    let pipe = root.join(".git/pipe");
                    let pipe = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
                    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
                    symlink(".git/pipe", root.join("rust-toolchain")).unwrap();
                },
            ),
            (
                "pin_untracked",
                Dirt::Code,
                &["aaa.md", "rust-toolchain", "zzz.md"],
                |_, root| {
                    for name in ["aaa.md", "rust-toolchain", "zzz.md"] {
                        fs::write(root.join(name), "new\n").unwrap();
                    }
                },
            ),
        ]);
    }

    /// A shape like brokkr's own is excused only where this hold made it.
    #[test]
    fn a_move_this_hold_did_not_make_is_a_change() {
        let console = &ConsoleSession::new();
        let aside = "rust-toolchain.toml.brokkr-disabled";
        let lock = hold(console);
        for above in [false, true] {
            let root = project(console, &format!("lookalike_{above}"));
            let member = root.join("member");
            fs::create_dir(&member).unwrap();
            fs::write(member.join("page.md"), "page\n").unwrap();
            commit(console, &root);
            // Above the held directory, or in it with disabling off.
            let (dir, policy) = if above {
                (&member, policy())
            } else {
                (&root, TreePolicy::default())
            };
            let _edit = lock.edit_tree(console, dir, &policy).unwrap();
            fs::write(member.join("page.md"), "edited\n").unwrap();
            let tree = TreeSnapshot::load(console, dir).unwrap();
            assert_eq!(tree.dirt(), Dirt::ProseOnly);
            tree.verify_prose(console).unwrap();

            fs::rename(root.join("rust-toolchain.toml"), root.join(aside)).unwrap();
            assert!(tree.verify_prose(console).is_err());
            let tree = TreeSnapshot::load(console, dir).unwrap();
            assert_eq!(tree.dirt(), Dirt::Code);
            if !above {
                assert!(tree.files().contains(&PathBuf::from(aside)));
                assert!(!tree.presence(Path::new("rust-toolchain.toml")).unwrap());
            }
        }
    }

    #[test]
    fn a_shortened_run_verifies_the_project_under_both_edits() {
        let console = &ConsoleSession::new();
        let root = project(console, "verify");
        fs::write(root.join("guide.md"), "edited\n").unwrap();
        let lock = hold(console);
        let _edit = lock.edit_tree(console, &root, &policy()).unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        read(&tree, "rust-toolchain.toml");
        read(&tree, ".cargo/config.toml");
        tree.verify_prose(console).unwrap();
        // A pin recreated during the hold is the project's from then on.
        fs::write(root.join("rust-toolchain.toml"), "[toolchain]\n").unwrap();
        assert!(tree.verify_prose(console).is_err());
        let tree = TreeSnapshot::load(console, &root).unwrap();
        assert_eq!(read(&tree, "rust-toolchain.toml"), "[toolchain]\n");
        assert_eq!(tree.dirt(), Dirt::Code);
        let unstaged = ["guide.md", "rust-toolchain.toml"].map(PathBuf::from);
        assert_eq!(tree.unstaged_files(), Some(&unstaged.into_iter().collect()));
    }

    /// Nor does a sidecar-shaped file make a repair think a copy is there.
    #[test]
    fn a_repair_ignores_a_sidecar_this_hold_did_not_make() {
        let console = &ConsoleSession::new();
        let root = project(console, "sidecar");
        let config = root.join(".cargo/config.toml");
        let lock = hold(console);
        let _edit = lock
            .edit_tree(console, &root, &TreePolicy::default())
            .unwrap();
        fs::write(root.join(".cargo/config.toml.brokkr-original"), "x = 1\n").unwrap();
        fix(&TreeSnapshot::load(console, &root).unwrap()).1.unwrap();
        assert_eq!(
            fs::read_to_string(config).unwrap(),
            CONFIG.replace('\u{2019}', "'")
        );
    }

    #[test]
    fn a_link_that_needs_a_directory_does_not_reach_a_file() {
        let console = &ConsoleSession::new();
        let root = project(console, "slash");
        let text = "don\u{2019}t\n";
        fs::write(root.join("notes.txt"), text).unwrap();
        symlink("notes.txt/", root.join("a.md")).unwrap();
        symlink("notes.txt/.", root.join("b.md")).unwrap();
        let lock = hold(console);
        let _edit = lock.edit_tree(console, &root, &policy()).unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        for name in ["a.md", "b.md"] {
            assert!(!tree.presence(Path::new(name)).unwrap(), "{name}");
        }
        fix(&tree).1.unwrap();
        assert_eq!(fs::read_to_string(root.join("notes.txt")).unwrap(), text);
    }

    /// One file can be the config of two held directories.
    #[test]
    fn a_shared_config_is_repaired_only_if_every_copy_can_be_replaced() {
        let console = &ConsoleSession::new();
        let lock = hold(console);
        for saved in [false, true] {
            let one = project(console, &format!("shared_one_{saved}"));
            let two = project(console, &format!("shared_two_{saved}"));
            let config = Path::new(".cargo/config.toml");
            fs::remove_file(two.join(config)).unwrap();
            fs::hard_link(one.join(config), two.join(config)).unwrap();
            let other = TreePolicy {
                strip_rustflags: vec![
                    StripSpec::parse(&toml::Value::String("-Dwarnings".into())).unwrap(),
                ],
                ..TreePolicy::default()
            };
            let first = lock.edit_tree(console, &one, &policy()).unwrap();
            let second = lock.edit_tree(console, &two, &other).unwrap();
            let before = fs::read_to_string(one.join(config)).unwrap();
            if saved {
                fs::write(two.join(config), "saved = true\n").unwrap();
            }
            let tree = TreeSnapshot::load(console, &one).unwrap();
            let (_, result) = fix(&tree);
            assert_eq!(result.is_err(), saved);
            let copy = |root: &Path| fs::read_to_string(root.join(config)).unwrap();
            if saved {
                assert_eq!(copy(&one), before);
            } else {
                for (root, kept, stripped) in [
                    (&one, "-Dwarnings", "opt-level"),
                    (&two, "opt-level", "-Dwarnings"),
                ] {
                    let copy = copy(root);
                    assert!(copy.contains("project's") && copy.contains(kept), "{copy}");
                    assert!(!copy.contains(stripped), "{copy}");
                }
            }
            drop(second);
            drop(first);
            let text = if saved {
                CONFIG.to_owned()
            } else {
                CONFIG.replace('\u{2019}', "'")
            };
            assert_eq!(copy(&one), text);
            let kept = if saved { "saved = true\n" } else { &text };
            assert_eq!(copy(&two), kept);
        }
    }

    /// A legacy config that appears during the hold becomes Cargo's choice,
    /// and the copy installed at the other name is still filtered.
    #[test]
    fn a_copy_keeps_its_filter_when_cargo_selects_another_name() {
        let console = &ConsoleSession::new();
        let root = project(console, "selection");
        let lock = hold(console);
        let _edit = lock.edit_tree(console, &root, &policy()).unwrap();
        fs::write(root.join(".cargo/config"), "[build]\n").unwrap();
        fix(&TreeSnapshot::load(console, &root).unwrap()).1.unwrap();
        let live = fs::read_to_string(root.join(".cargo/config.toml")).unwrap();
        assert!(
            live.contains("project's") && !live.contains("opt-level"),
            "{live}"
        );
    }
}
