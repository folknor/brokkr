//! A script's source, compiled: what it declares and where its lines are.

use crate::bench::script_lines::LineMap;
use std::sync::Arc;

/// Why a script did not compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompileError {
    /// 1-based line of the failure, in the config file when the script
    /// carries a line map, else in the script; 0 when unknown.
    pub(crate) line: u32,
    /// What dellingr reported, without the chunk-name and line prefix.
    pub(crate) message: String,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line == 0 {
            f.write_str(&self.message)
        } else {
            write!(f, "line {}: {}", self.line, self.message)
        }
    }
}

/// A compiled script, run unchanged in every iteration of a run, with the
/// map of its lines into the config file that holds it, for an inline one.
#[derive(Clone)]
pub(crate) struct Script {
    pub(super) program: ::dellingr::Program,
    pub(super) lines: Option<Arc<LineMap>>,
    /// Whether the script declares a preflight: a bare global assignment of
    /// `preflight` anywhere in it, as dellingr records one while compiling.
    /// Decided here, once, from the source: never from what a run leaves.
    preflight: bool,
    /// Whether the script declares `validate`, decided as `preflight` is.
    pub(super) validate: bool,
    /// Whether the script declares `fstrim`, decided as `preflight` is.
    fstrim: bool,
    /// Whether the script declares `validate_built`, decided as `preflight`
    /// is.
    validate_built: bool,
    /// The modules `require` loads, frozen with the script.
    pub(super) library: Option<Arc<crate::bench::library::Library>>,
}

impl Script {
    /// Whether the script declares `preflight`, so the runner calls it for
    /// every arm before anything is built.
    pub(crate) fn has_preflight(&self) -> bool {
        self.preflight
    }

    /// Whether the script declares `validate`, so the runner calls it for
    /// every arm as soon as the params bind.
    pub(crate) fn has_validate(&self) -> bool {
        self.validate
    }

    /// Whether the script declares `fstrim`, so the runner asks it for every
    /// arm, beside `validate`, whether that arm's iterations trim first.
    pub(crate) fn has_fstrim(&self) -> bool {
        self.fstrim
    }

    /// Whether the script declares `validate_built`, so the runner calls it
    /// for every planned arm once every build is made, before anything is
    /// measured or stored.
    pub(crate) fn has_validate_built(&self) -> bool {
        self.validate_built
    }

    /// The script with the library its `require` loads from.
    pub(crate) fn with_library(mut self, library: Arc<crate::bench::library::Library>) -> Self {
        self.library = Some(library);
        self
    }

    /// The chunk name the script compiled under: the one chunk its line map
    /// applies to.
    pub(super) fn chunk(&self) -> Option<&[u8]> {
        self.program.source_name()
    }
}

/// The source limit dellingr applies to each compilation.
pub(in crate::bench) const MAX_SOURCE_BYTES: usize = ::dellingr::limits::MAX_SOURCE_BYTES;

/// Bound the allocation at the reader, including for a file that grows
/// during the read. Return only complete source suitable for evidence.
pub(in crate::bench) fn read_source(reader: impl std::io::Read) -> std::io::Result<Vec<u8>> {
    use std::io::{self, Read as _};
    let limit = u64::try_from(MAX_SOURCE_BYTES + 1)
        .map_err(|e| io::Error::other(format!("the source size limit does not fit in u64: {e}")))?;
    let mut bytes = Vec::new();
    reader.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("Lua source exceeds dellingr's {MAX_SOURCE_BYTES}-byte limit"),
        ));
    }
    Ok(bytes)
}

/// Compile `source` under `chunk`, the name errors and tracebacks give it.
pub(crate) fn load_script(
    source: &[u8],
    chunk: Option<&str>,
    lines: Option<LineMap>,
) -> Result<Script, CompileError> {
    let lines = lines.map(Arc::new);
    ::dellingr::Program::compile(source, chunk.map(str::as_bytes))
        .map(|program| Script {
            preflight: assigns(&program, b"preflight"),
            validate: assigns(&program, b"validate"),
            fstrim: assigns(&program, b"fstrim"),
            validate_built: assigns(&program, b"validate_built"),
            program,
            lines: lines.clone(),
            library: None,
        })
        .map_err(|error| CompileError {
            line: mapped(lines.as_deref(), error.line_num()),
            message: error.kind().to_string(),
        })
}

/// Whether `program` makes a bare global assignment of `name` anywhere: how
/// a script declares its hooks.
fn assigns(program: &::dellingr::Program, name: &[u8]) -> bool {
    program
        .globals()
        .iter()
        .any(|a| a.kind == ::dellingr::AccessKind::Write && &*a.name == name)
}

/// `line` in the config file, or as it is without a map (0 stays 0).
pub(super) fn mapped(lines: Option<&LineMap>, line: u32) -> u32 {
    lines.and_then(|m| m.file_line(line)).unwrap_or(line)
}
