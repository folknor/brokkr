//! Startup and command dispatch boundaries.

mod bootstrap;
mod check;
mod dispatch;
mod preview;
mod run_programs;
mod self_install;
pub(crate) use self_install::own_manifests;

pub(crate) use bootstrap::main;
