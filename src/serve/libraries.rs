//! The shared libraries of programs that start later than they are built.
//!
//! A stack builds several programs before it starts the first, and a serve
//! with a peer builds two. The later build may replace or overwrite a library
//! that the earlier program loads. So the libraries of each are captured as
//! soon as it has been probed, into a directory that lives as long as the
//! command. A server's generation takes its own copy from there.

use std::path::{Path, PathBuf};

use crate::clean::layout::ProjectState;
use crate::error::DevError;
use crate::launch::probed::FrozenEnv;
use crate::output::ConsoleSession;

const SEARCH: &str = "LD_LIBRARY_PATH";

/// Copy the libraries the loader would find in the target directory into
/// `dest`, and have `env` name the copies.
pub(super) fn pin(env: &mut FrozenEnv, dest: &Path) -> Result<(), DevError> {
    let Some(search) = env.get(SEARCH) else {
        return Ok(());
    };
    // The program's working directory may be another.
    let dest = std::path::absolute(dest)?;
    let pinned = brokkr_build_store::pin_libraries(search, &dest)
        .map_err(|error| DevError::Refused(format!("cannot copy its libraries: {error}")))?;
    if let Some(pinned) = pinned {
        env.set(SEARCH, pinned);
    }
    Ok(())
}

/// The captured libraries of one command, deleted with it.
pub(crate) struct Captured {
    console: ConsoleSession,
    dir: PathBuf,
    programs: usize,
}

impl Captured {
    /// Make room for the captures of a command that holds the lock. What a
    /// killed one left goes first.
    pub(crate) fn new(console: &ConsoleSession, state: &ProjectState) -> Result<Self, DevError> {
        let base = state.captured_libraries_dir();
        state
            .store_dir(&base)
            .map_err(|e| DevError::io_at("cannot create the directory", &base, e))?;
        for left in std::fs::read_dir(&base)?.flatten() {
            remove(console, &left.path());
        }
        let token = brokkr_lock::RunToken::try_mint()?;
        let dir = base.join(token.as_str());
        std::fs::create_dir(&dir)
            .map_err(|e| DevError::io_at("cannot create the directory", &dir, e))?;
        // It is how a generation knows that it has to copy them again.
        std::fs::write(
            dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n\
             # This file is a cache directory tag created by brokkr.\n",
        )?;
        Ok(Self {
            console: console.clone(),
            dir,
            programs: 0,
        })
    }

    /// Capture the libraries of a program that was built now, and have its
    /// environment name them.
    pub(crate) fn capture(&mut self, env: &mut FrozenEnv) -> Result<(), DevError> {
        self.programs += 1;
        pin(env, &self.dir.join(self.programs.to_string()))
    }
}

impl Drop for Captured {
    fn drop(&mut self) {
        remove(&self.console, &self.dir);
    }
}

fn remove(console: &ConsoleSession, path: &Path) {
    if let Err(error) = std::fs::remove_dir_all(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        console.warn(&format!(
            "could not remove captured libraries {}: {error}",
            crate::output::path(path)
        ));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn captured_libraries_are_copied_again_and_go_with_the_command() {
        let console = &ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("serve", "captured");
        let native = root.join("target/debug/build/x/1/out");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(
            root.join("target/CACHEDIR.TAG"),
            "# This file is a cache directory tag created by cargo.\n",
        )
        .unwrap();
        let library = native.join("libx.so");
        std::fs::write(&library, "built").unwrap();
        let state = ProjectState::new(&root);
        let left = state.captured_libraries_dir().join("left");
        std::fs::create_dir_all(&left).unwrap();

        let mut env = crate::launch::probed::test_env();
        env.set(SEARCH, native.as_os_str());
        let mut captured = Captured::new(console, &state).unwrap();
        assert!(!left.exists());
        captured.capture(&mut env).unwrap();
        // Another program is built before this one starts.
        std::fs::write(&library, "rebuilt").unwrap();
        let generation = root.join("generation");
        let mut served = env.clone();
        pin(&mut served, &generation).unwrap();
        let kept = generation.join("0/libx.so");
        assert_eq!(std::fs::read(&kept).unwrap(), b"built");
        assert_eq!(served.get(SEARCH), Some(generation.join("0").as_os_str()));

        let during = PathBuf::from(env.get(SEARCH).unwrap()).join("libx.so");
        assert!(during.exists());
        drop(captured);
        assert!(!during.exists() && kept.exists());
    }
}
