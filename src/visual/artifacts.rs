//! Directory capabilities for generated visual artifacts and baseline access.
//! Walk the configured subtree without following directory symlinks. Children
//! use the open directory through procfs, so a checkout rename cannot redirect
//! their output. The renderer and browser still run as trusted local programs.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};

use crate::clean::layout::{ProjectState, VisualProject};
use crate::output::{self, ConsoleSession};

pub(crate) fn item_path(root: &Path, project: VisualProject, run: &str, id: &str) -> PathBuf {
    ProjectState::new(root)
        .visual_runs(project)
        .join(run)
        .join(id)
}

pub(crate) struct Directory {
    _file: File,
    access: PathBuf,
    path: PathBuf,
}

impl Directory {
    fn pin(path: &Path, display: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(path)?;
        let access = PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            file.as_raw_fd()
        ));
        Ok(Self {
            _file: file,
            access,
            path: display,
        })
    }

    fn walk(root: &Path, path: &Path, create: bool) -> io::Result<Self> {
        let suffix = path.strip_prefix(root).map_err(io::Error::other)?;
        let mut directory = Self::pin(root, root.to_path_buf())?;
        for name in suffix.components() {
            let Component::Normal(name) = name else {
                return Err(io::Error::other(
                    "expected a normal visual directory component",
                ));
            };
            let lookup = directory.access.join(name);
            let display = directory.path.join(name);
            if create {
                match fs::create_dir(&lookup) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
            }
            directory = Self::pin(&lookup, display)?;
        }
        Ok(directory)
    }

    pub(crate) fn create(root: &Path, path: &Path) -> io::Result<Self> {
        Self::walk(root, path, true)
    }

    /// Claim a fresh item directory. Two IDs that the filesystem folds to
    /// one name must never share renderer output in the same generation.
    pub(crate) fn create_new(root: &Path, path: &Path) -> io::Result<Self> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::other("visual artifact directory has no name"));
        };
        let parent = Self::create(root, parent)?;
        let lookup = parent.access.join(name);
        fs::create_dir(&lookup)?;
        Self::pin(&lookup, path.to_path_buf())
    }

    pub(crate) fn existing(root: &Path, path: &Path) -> io::Result<Option<Self>> {
        match Self::walk(root, path, false) {
            Ok(dir) => Ok(Some(dir)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn access(&self) -> &Path {
        &self.access
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn with_stage<T, E: From<io::Error>>(
        &self,
        console: &ConsoleSession,
        name: &str,
        work: impl FnOnce(&Path) -> Result<T, E>,
    ) -> Result<T, E> {
        let path = self.access.join(name);
        fs::create_dir(&path)?;
        let result = work(&path);
        if let Err(error) = fs::remove_dir_all(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            console.warn(&format!(
                "cannot clear {}: {error}",
                output::path(&self.path.join(name))
            ));
        }
        result
    }
}

/// Report missing outputs, wrong file types and inspection errors distinctly.
pub(crate) fn require_regular(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_file() {
        Ok(())
    } else {
        Err(io::Error::other("expected a regular visual artifact"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_replaced_directory_name_cannot_redirect_artifacts() -> io::Result<()> {
        let root = crate::test_scratch::SCRATCH.dir("visual_artifacts", "directory_replaced");
        let original = root.join("original");
        let moved = root.join("moved");
        let outside = root.join("outside");
        fs::create_dir(&outside)?;
        let directory = Directory::create_new(&root, &original)?;
        assert_eq!(
            Directory::create_new(&root, &original)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::AlreadyExists)
        );
        fs::rename(&original, &moved)?;
        symlink(&outside, &original)?;
        assert!(Directory::create(&root, &original.join("item")).is_err());
        assert!(Directory::existing(&root, &original).is_err());
        fs::write(directory.access().join("output"), b"pixels")?;
        assert_eq!(fs::read(moved.join("output"))?, b"pixels");
        assert!(!outside.join("output").try_exists()?);
        Ok(())
    }
}
