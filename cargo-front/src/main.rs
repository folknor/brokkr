//! `brokkr-cargo`: brokkr's own cargo front end.
//!
//! It links cargo as a library for the two things cargo's command line can't
//! do: compile part of a resolved graph without changing the graph, and say
//! which directories each unit uses before a build that may fail. Cargo still
//! resolves, decides what is stale and runs the compilers.
//!
//! `brokkr-cargo REQUEST` does the one build the request file describes.
//! `brokkr_build_plan` has the request, and the plan and outcome written back.
//! Everything goes through [`build::run`]:
//!
//! - `environment` gives cargo what its own program and rustup would have set.
//! - `domain` turns the request into cargo's options and drops the roots that
//!   weren't selected from the resolved graph.
//! - `plan` asks cargo where each unit goes. `lto` is its copy of a private
//!   cargo module.
//! - `watch` stands between cargo and each compiler: it refuses a unit that
//!   isn't in the plan and gives each unit its own incremental directory.
//! - `launch` says how to start the built programs and doctests.
//!
//! The caller holds the global lock. The front end locks the request
//! directory for recovery, including the gap between Cargo locks. Exit statuses:
//! 0 done, 101 cargo or a compiler failed, 2 a usage error or a file the front
//! end can't read or write.

mod build;
mod docs;
mod domain;
mod environment;
mod freshness;
mod launch;
mod lto;
mod plan;
mod publish;
mod watch;

use std::io::{self, Write as _};
use std::path::Path;
use std::process::ExitCode;

use brokkr_build_plan::Request;

// `.cargo/config.toml` sets this for cargo's build and for this one alike, so
// a front end built where that file isn't read stops here and not in a target
// directory it shares with the real cargo.
const _: () = assert!(
    matches!(option_env!("CFG_RELEASE_CHANNEL"), Some(channel) if is_nightly(channel)),
    "build brokkr-cargo from the workspace: CFG_RELEASE_CHANNEL must be nightly"
);

const fn is_nightly(channel: &str) -> bool {
    matches!(channel.as_bytes(), b"nightly")
}

// Resolving a fresh Cargo graph for each request allocates and frees many
// small objects. Keep this allocator local to the front end.
#[global_allocator]
static ALLOCATOR: snmalloc_rs::SnMalloc = snmalloc_rs::SnMalloc;

const USAGE: u8 = 2;
const FAILED: u8 = 101;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [request] = args.as_slice() else {
        complain("usage: brokkr-cargo REQUEST. brokkr writes the request file");
        return ExitCode::from(USAGE);
    };
    if request == "--publish" {
        return match publish::install() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                complain(&format!("cannot publish compatible front end: {error}"));
                ExitCode::FAILURE
            }
        };
    }
    let request = Path::new(request);
    // Take this before reading the request. Recovery can withdraw it if
    // the caller died before we started. File::open sets close-on-exec.
    let directory = request
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let _attempt = match std::fs::File::open(directory).and_then(|file| {
        file.try_lock_shared()?;
        Ok(file)
    }) {
        Ok(file) => file,
        Err(error) => {
            complain(&format!(
                "cannot lock request directory {}: {error}",
                directory.display()
            ));
            return ExitCode::from(USAGE);
        }
    };
    let request: Request = match brokkr_build_plan::read(request) {
        Ok(request) => request,
        Err(error) => {
            complain(&error.to_string());
            return ExitCode::from(USAGE);
        }
    };
    match build::run(&request) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(FAILED),
        Err(error) => {
            complain(&format!("{error:#}"));
            ExitCode::from(USAGE)
        }
    }
}

/// Say what stopped the front end itself. Cargo prints its own errors.
fn complain(message: &str) {
    writeln!(io::stderr().lock(), "brokkr-cargo: {message}").ok();
}
