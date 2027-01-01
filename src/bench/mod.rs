//! Script benches: `[bench.NAME]` tables holding the Lua that runs a bench.
//!
//! The schema is read at load (`crate::config::bench`). Here: the static check
//! `brokkr check`'s `bench` phase runs (every bench's script read and
//! compiled, nothing executed), the runner `brokkr bench NAME` drives
//! (`runner`), the dellingr seam its scripts run through (`lua`), brokkr's
//! adapter to the bench store (`evidence`; the store itself is the
//! `brokkr-bench-store` crate), `brokkr results`'
//! reading of that store (`results`), the resolved config a script sees
//! (`view`), the params bound against it (`params`), and the handles a
//! script's paths reach its children through (`resources`), and the external
//! programs a call may run in place of the built one (`external`). The store's wire contract
//! (`brokkr_bench_store::wire`) is served by the `brokkr-results-server` binary, and
//! `remote` is brokkr's client of it, used in place of the local store when
//! the user-wide config names a server; `publication` is the retry and
//! uncertainty latch both share, and `marking` appends the marks `brokkr
//! results`' flags make through it.

pub(crate) mod cache;
mod config_snapshot;
mod document_budget;
pub(crate) mod evidence;
#[cfg(test)]
mod evidence_tests;
mod external;
pub(crate) mod host_trace;
pub(crate) mod json;
pub(crate) use json::JSON_POLICIES;
mod library;
mod lua;
pub(crate) use lua::LUA_POLICIES;
pub(crate) mod marking;
mod outbox;
#[cfg(test)]
pub(crate) const OUTBOX_FORMAT: &str = outbox::FORMAT;
mod params;
mod policy;
mod publication;
pub(crate) use publication::PUBLICATION_POLICIES;
mod registry;
pub(crate) mod remote;
mod resources;
pub(crate) mod results;
pub(crate) mod run_ids;
pub(crate) mod runner;
pub(crate) mod script_lines;
mod view;

use crate::config::bench::{Bench, BenchScript};
use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::fs::{File, Metadata};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

/// What a static-check finding belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FindingOwner {
    /// One bench's script, by the bench's name.
    Bench(String),
    /// A `bench_lib` module, which belongs to no one bench.
    Library,
    /// A `.lua` entry under `bench_scripts` no bench names. A bench whose
    /// script is not under `bench_scripts` is the bench's finding.
    Registry,
    /// A contract-test file under `bench_tests`, or a case in one.
    Test,
}

/// Why a script, a module or a scripts-directory entry failed the static
/// check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScriptFinding {
    pub(crate) owner: FindingOwner,
    /// The file the reader should open: the `.lua` file, or the config file
    /// holding an inline script.
    pub(crate) file: PathBuf,
    pub(crate) problem: String,
}

impl std::fmt::Display for ScriptFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.owner {
            FindingOwner::Bench(bench) => write!(f, "[bench.{bench}] ")?,
            FindingOwner::Library => f.write_str("bench_lib ")?,
            FindingOwner::Registry => f.write_str("bench_scripts ")?,
            FindingOwner::Test => f.write_str("bench_tests ")?,
        }
        write!(f, "{}: {}", crate::output::path(&self.file), self.problem)
    }
}

/// Hold every bench to the `bench_scripts` directory: name each bench whose
/// script is inline or whose `script_file` lies outside it, then walk it and
/// name every `.lua` entry in it that no bench's `script_file` names, that
/// is not a module `bench_lib` loads, that is not one of the contract-test
/// files `tests`, and that no exemption covers (`registry`).
pub(crate) fn check_registry(
    registry: &crate::config::bench::Registry,
    benches: &std::collections::BTreeMap<String, Bench>,
    tests: &[PathBuf],
    library_modules: Option<&BTreeSet<PathBuf>>,
) -> Vec<ScriptFinding> {
    registry::check(registry, benches, tests, library_modules)
}

/// The script and module files a test must not execute as a suite. Compare
/// the held test descriptor with explicit scripts (which follow links) and
/// with regular files the module loader admits (which skips links).
/// Source identities reflect the probes made during the suite. The loader
/// still opens its sources on first use, so a concurrent replace can change
/// what that later open sees. Pinning the test keeps its own identity stable.
struct TestOverlaps<'a> {
    scripts: Vec<ScriptLocation<'a>>,
    libraries: BTreeSet<&'a Path>,
    library_roots: Vec<PathBuf>,
    module_identities: OnceCell<BTreeSet<(u64, u64)>>,
}

struct ScriptLocation<'a> {
    name: &'a str,
    path: PathBuf,
    identity: Option<(u64, u64)>,
}

impl<'a> TestOverlaps<'a> {
    fn new(
        benches: &'a std::collections::BTreeMap<String, Bench>,
        libraries: BTreeSet<&'a Path>,
    ) -> Self {
        let scripts = benches
            .values()
            .filter_map(|bench| match &bench.script {
                BenchScript::File { path, .. } => {
                    let identity = std::fs::metadata(path)
                        .ok()
                        .filter(Metadata::is_file)
                        .as_ref()
                        .map(file_identity);
                    Some(ScriptLocation {
                        name: &bench.name,
                        path: registry::location(path).path,
                        identity,
                    })
                }
                BenchScript::Inline { .. } => None,
            })
            .collect();
        let library_roots = libraries
            .iter()
            .filter_map(|dir| std::fs::canonicalize(dir).ok())
            .collect();
        Self {
            scripts,
            libraries,
            library_roots,
            module_identities: OnceCell::new(),
        }
    }

    fn findings(&self, test: &Path, held: &File) -> Vec<ScriptFinding> {
        let meta = match held.metadata() {
            Ok(meta) => meta,
            Err(error) => {
                return vec![ScriptFinding {
                    owner: FindingOwner::Test,
                    file: test.to_path_buf(),
                    problem: format!("cannot identify the inspected file: {error}"),
                }];
            }
        };
        let finding = |problem: String| ScriptFinding {
            owner: FindingOwner::Test,
            file: test.to_path_buf(),
            problem,
        };
        let mut findings = Vec::new();
        let by_path = self
            .scripts
            .iter()
            .find(|script| script.path.as_path() == test);
        let identity = file_identity(&meta);
        let matching_script = by_path.or_else(|| {
            self.scripts
                .iter()
                .find(|script| script.identity == Some(identity))
        });
        if let Some(script) = matching_script {
            let name = script.name;
            findings.push(finding(format!(
                "is [bench.{name}]'s script_file: a test file is never a bench script"
            )));
        }
        if self.is_module(test, &meta) {
            findings.push(finding(
                "is a bench_lib module: keep test files out of the library".into(),
            ));
        }
        findings
    }

    fn is_module(&self, test: &Path, meta: &Metadata) -> bool {
        let module_path = self.library_roots.iter().any(|lib| {
            test.strip_prefix(lib)
                .is_ok_and(|relative| library::module_name(relative).is_some())
        });
        if module_path || meta.nlink() <= 1 {
            return module_path;
        }
        self.module_identities
            .get_or_init(|| {
                let mut identities = BTreeSet::new();
                for lib in &self.libraries {
                    library::module_identities(lib, &mut identities);
                }
                identities
            })
            .contains(&file_identity(meta))
    }
}

fn file_identity(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

/// Read the `bench_lib` directory `dir` and check every module in it: it
/// compiles, defines no global, reads no `_G` and reads no name beyond the
/// builtins and dellingr's library. Runs none of it. The registry uses the
/// same module locations when it can, including modules with compile errors.
pub(crate) fn check_library(dir: &Path) -> (Option<BTreeSet<PathBuf>>, Vec<ScriptFinding>) {
    let finding = |file: &Path, problem: String| ScriptFinding {
        owner: FindingOwner::Library,
        file: file.to_path_buf(),
        problem,
    };
    let library = match library::Library::read(dir) {
        Ok(library) => library,
        Err(error) => return (None, vec![finding(dir, error.to_string())]),
    };
    let mut findings: Vec<_> = library
        .incomplete
        .iter()
        .map(|issue| finding(&issue.path, issue.problem.clone()))
        .collect();
    for module in library.modules.values() {
        let checked = match &module.compiled {
            Err(error) => Err(error.clone()),
            Ok(script) => lua::check_compiled_module(script),
        };
        match checked {
            Err(error) => findings.push(finding(&module.path, error.to_string())),
            Ok(problems) => findings.extend(
                problems
                    .iter()
                    .map(|problem| finding(&module.path, problem.to_string())),
            ),
        }
    }
    let root = match &library.location {
        Ok(root) => root,
        Err(e) => {
            findings.push(finding(
                dir,
                format!("cannot resolve the directory that was read: {e}"),
            ));
            return (None, findings);
        }
    };
    let modules = library
        .modules
        .values()
        .map(|module| module.path.as_path())
        .chain(
            library
                .incomplete
                .iter()
                .filter(|issue| issue.is_observed_module())
                .map(|issue| issue.path.as_path()),
        )
        .filter_map(|path| path.strip_prefix(dir).ok())
        .map(|relative| root.join(relative))
        .collect();
    (Some(modules), findings)
}

/// How an inline script's errors name it: by its config file and that file's
/// lines when they can be mapped (`script_lines`), else as the bench's
/// script, its lines counted from the string's first, with why not.
pub(crate) struct InlineLines {
    pub(crate) chunk: String,
    pub(crate) lines: Option<script_lines::LineMap>,
    why_not: Option<String>,
}

impl InlineLines {
    pub(crate) fn of(
        bench: &str,
        declared_in: &Path,
        lines: &Result<script_lines::LineMap, String>,
    ) -> Self {
        match lines {
            Ok(lines) => Self {
                chunk: crate::output::path(declared_in).to_string(),
                lines: Some(lines.clone()),
                why_not: None,
            },
            Err(why) => Self {
                chunk: format!("[bench.{bench}] script"),
                lines: None,
                why_not: Some(why.clone()),
            },
        }
    }

    /// Why the lines are the string's own, when they are.
    pub(crate) fn why_not(&self) -> Option<&str> {
        self.why_not.as_deref()
    }

    /// A compile error as a finding's problem, after the config file's name.
    pub(crate) fn problem(&self, error: &lua::CompileError) -> String {
        match &self.why_not {
            None => error.to_string(),
            Some(why) => {
                format!("inline script, {error} (lines count from the script string, since {why})")
            }
        }
    }
}

/// Read an explicit script through one open descriptor. The configured
/// path can be a symlink or supply Lua from a stream.
fn read_script_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    if file.metadata()?.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            "it names a directory",
        ));
    }
    lua::read_source(file)
}

/// What the static check found in one bench's script.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ScriptCheck {
    /// Every problem: a compile failure alone, or every unresolved name.
    pub(crate) findings: Vec<ScriptFinding>,
    /// Set when the script reads `_G`, so its names went unchecked: why, as
    /// a line for the operator.
    pub(crate) unchecked: Option<String>,
}

/// Read and compile one bench's script and resolve its global names
/// (`lua::check`). An inline script's line numbers are its config file's
/// when they can be mapped, else the string's own.
pub(crate) fn check_script(bench: &Bench) -> ScriptCheck {
    let finding = |file: &Path, problem: String| ScriptFinding {
        owner: FindingOwner::Bench(bench.name.clone()),
        file: file.to_path_buf(),
        problem,
    };
    let (file, checked, inline): (&Path, _, Option<InlineLines>) = match &bench.script {
        BenchScript::Inline {
            source,
            declared_in,
            lines,
        } => {
            let lines = InlineLines::of(&bench.name, declared_in, lines);
            let checked = lua::check(source.as_bytes(), lines.lines.as_ref());
            (declared_in, checked, Some(lines))
        }
        BenchScript::File { path, declared_in } => match read_script_file(path) {
            Ok(source) => (path, lua::check(&source, None), None),
            Err(e) => {
                return ScriptCheck {
                    findings: vec![finding(
                        path,
                        format!(
                            "script_file (set in {}) cannot be read: {e}",
                            crate::output::path(declared_in)
                        ),
                    )],
                    unchecked: None,
                };
            }
        },
    };
    let describe = |e: &lua::CompileError| match &inline {
        Some(lines) => lines.problem(e),
        None => e.to_string(),
    };
    match checked {
        Err(error) => ScriptCheck {
            findings: vec![finding(file, describe(&error))],
            unchecked: None,
        },
        Ok(names) => ScriptCheck {
            findings: names
                .problems
                .iter()
                .map(|problem| finding(file, describe(problem)))
                .chain(unvalidated(bench, names.validate).map(|problem| finding(file, problem)))
                .collect(),
            // Worded as a finding is, so an inline script's line says whose
            // it is the same way.
            unchecked: names.unchecked_at.map(|line| {
                let why = lua::CompileError {
                    line,
                    message: "reads _G, so its global names are not checked: a script \
                              holding the global table can define any name"
                        .to_owned(),
                };
                finding(file, describe(&why)).to_string()
            }),
        },
    }
}

/// The refusal of a bench whose params leave their checking to
/// `validate()` while its script declares none, naming them; `None` when the
/// script declares one or no param is `validated`.
pub(crate) fn unvalidated(bench: &Bench, declares_validate: bool) -> Option<String> {
    if declares_validate {
        return None;
    }
    let names: Vec<String> = bench
        .params
        .iter()
        .filter(|(_, p)| p.domain == crate::config::bench::Domain::Validated)
        .map(|(name, _)| format!("--{name}"))
        .collect();
    (!names.is_empty()).then(|| {
        format!(
            "{} {} validated = true, but the script declares no validate(): define function \
             validate(params, keys) at its top level to check {}",
            names.join(", "),
            if names.len() == 1 { "is" } else { "are" },
            if names.len() == 1 { "it" } else { "them" }
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::collections::BTreeMap;

    pub(super) fn bench(script: BenchScript) -> Bench {
        Bench {
            name: "cat".into(),
            script,
            recipe: crate::config::bench::BuildRecipe {
                target: None,
                profile: None,
                features: Vec::new(),
                default_features: true,
                hotpath_features: Vec::new(),
                alloc_features: Vec::new(),
            },
            before: Vec::new(),
            iterations: 3,
            deadline: None,
            rustflags: None,
            uses: Vec::new(),
            params: BTreeMap::new(),
            library: None,
            annotations: crate::config::bench_annotations::Annotations::NONE,
        }
    }

    /// The one finding a script that should fail exactly once produces.
    fn only(checked: ScriptCheck) -> ScriptFinding {
        assert_eq!(checked.findings.len(), 1, "{:?}", checked.findings);
        checked.findings.into_iter().next().unwrap()
    }

    fn inline(source: &str) -> ScriptCheck {
        check_script(&bench(BenchScript::Inline {
            source: source.into(),
            declared_in: PathBuf::from("brokkr.toml"),
            lines: Err("the declaring config has no saved line map".into()),
        }))
    }

    /// Every module of the library is checked, each finding naming the
    /// module's file under `bench_lib`, not a bench; a clean one adds none.
    #[test]
    fn the_library_check_names_each_modules_file() {
        let dir = crate::test_scratch::SCRATCH.dir("bench_check", "library");
        std::fs::write(dir.join("ok.lua"), "local M = {}\nreturn M\n").unwrap();
        std::fs::write(dir.join("leaky.lua"), "helper = 1\nreturn {}\n").unwrap();
        std::fs::write(dir.join("broken.lua"), "return (\n").unwrap();
        let (_, findings) = check_library(&dir);
        let shown: Vec<String> = findings.iter().map(ToString::to_string).collect();
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert!(
            shown[0].starts_with("bench_lib ") && shown[0].contains("broken.lua"),
            "{shown:?}"
        );
        assert!(
            shown[1].contains("leaky.lua: line 1: assigns the global helper"),
            "{shown:?}"
        );
        assert_eq!(check_library(&dir.join("absent")).1.len(), 1);
    }

    #[test]
    fn an_inline_failure_names_the_config_file_and_the_script_line() {
        let finding = only(inline("x = 1\nfunction bench(\n"));
        let shown = finding.to_string();
        assert!(
            shown.starts_with("[bench.cat] brokkr.toml: inline script, line "),
            "{shown}"
        );
    }

    /// The finding names the line in the config text that supplied the script.
    #[test]
    fn an_inline_failure_names_the_config_files_line_when_it_can() {
        let dir = crate::test_scratch::SCRATCH.dir("bench_check", "mapped");
        let file = dir.join("brokkr.toml");
        let source = "x = 1\nfunction bench(\n";
        let text = format!("project = \"x\"\n\n[bench.cat]\nscript = \"\"\"\n{source}\"\"\"\n");
        let table = toml::from_str(&text).unwrap();
        let mut maps = script_lines::map_layer(&text, &table);
        let inline = BenchScript::Inline {
            source: source.into(),
            declared_in: file.clone(),
            lines: maps.remove("cat").unwrap(),
        };
        std::fs::write(&file, "[bench.cat]\nscript = \"edited\"\n").unwrap();
        let shown = only(check_script(&bench(inline))).to_string();
        assert!(
            shown.starts_with(&format!(
                "[bench.cat] {}: line 7: ",
                crate::output::path(&file)
            )),
            "{shown}"
        );
    }

    #[test]
    fn a_missing_script_file_is_a_finding_naming_where_it_was_set() {
        let dir = crate::test_scratch::SCRATCH.dir("bench_check", "missing");
        let finding = only(check_script(&bench(BenchScript::File {
            path: dir.join("cat.lua"),
            declared_in: dir.join("benches.toml"),
        })));
        assert_eq!(finding.file, dir.join("cat.lua"));
        assert!(
            finding.problem.contains("benches.toml"),
            "{}",
            finding.problem
        );

        std::fs::write(dir.join("ok.lua"), "function bench() end\n").unwrap();
        let checked = check_script(&bench(BenchScript::File {
            path: dir.join("ok.lua"),
            declared_in: dir.join("benches.toml"),
        }));
        assert_eq!(checked, ScriptCheck::default());
    }

    #[test]
    fn every_unresolved_name_is_a_finding_at_its_first_read() {
        let checked = inline(
            "local n = 1\nfunction bench()\n  binray_with({}, \"x\")\n  helpr()\n  helpr()\nend\n",
        );
        let shown: Vec<String> = checked.findings.iter().map(|f| f.problem.clone()).collect();
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert!(
            shown[0].contains("line 3: binray_with is not defined"),
            "{shown:?}"
        );
        assert!(
            shown[1].contains("line 4: helpr is not defined"),
            "{shown:?}"
        );
    }

    #[test]
    fn builtins_library_globals_and_assigned_names_resolve() {
        let checked = inline(
            "helper = function() return 1 end\nfunction bench(params)\n  \
             local r = binary_with({}, \"x\")\n  print(tostring(error), json.encode({}), \
             string.rep(\"a\", 2), record, config, helper())\n  late()\nend\n\
             function late() end\n",
        );
        assert_eq!(checked, ScriptCheck::default());
    }

    #[test]
    fn a_script_that_never_assigns_bench_is_a_finding() {
        let finding = only(inline("local function bench() end\n"));
        assert!(
            finding.problem.contains("never assigns bench"),
            "{}",
            finding.problem
        );
    }

    #[test]
    fn reading_the_global_table_leaves_names_unchecked_and_says_so() {
        let checked = inline("_G[\"bench\"] = function() undefined() end\n");
        assert!(checked.findings.is_empty(), "{:?}", checked.findings);
        // This fixture has no saved map. The warning explains the line
        // numbers the same way as a finding.
        let why = checked.unchecked.unwrap();
        assert!(why.contains("inline script, line 1: reads _G"), "{why}");
        assert!(why.contains("lines count from the script string"), "{why}");
    }

    #[test]
    fn a_name_is_reported_at_its_first_line_in_the_source() {
        // The walk lists the main chunk's `local unused = typo` (line 4)
        // before bench's body (line 2).
        let checked = inline("function bench()\n  typo()\nend\nlocal unused = typo\n");
        let finding = only(checked);
        assert!(
            finding.problem.contains("line 2: typo"),
            "{}",
            finding.problem
        );
    }
}
