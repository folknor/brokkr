//! Startup and command dispatch boundaries.

mod bootstrap;
mod check;
mod dispatch;
mod run_programs;

pub(crate) use bootstrap::main;
