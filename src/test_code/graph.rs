//! Reachability from Cargo target roots and the per-file verdict.
//!
//! The injected resolver supplies one observation per path to every walk.
//! Module alternatives, visit identity and lint offsets use that observation.
//! Shadowing is scoped to each target crate. Production masks intersect across
//! occurrences, and the test selection also accounts for test-dead spans.

use crate::output::ConsoleSession;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use crate::error::DevError;

use super::facts::{self, Context, Edge, Entry, Evidence, Facts, Target};

/// What `test_code = "skip"` may skip in one file, in file byte coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileMask {
    /// Every occurrence of the file is test-only.
    Test,
    /// The file has a production occurrence (or none at all); these spans are
    /// test-only in every production occurrence.
    Production(Vec<Range<usize>>),
}

/// The verdict for every Rust file a scan asked about.
#[derive(Debug, Default)]
pub(crate) struct Classification {
    files: HashMap<PathBuf, FileMask>,
    /// What `test_code = "only"` selects: bytes the skip mask covers that
    /// some occurrence does not prove absent from test builds. Disjoint
    /// ascending spans; a span may run past the end of the file.
    tests: HashMap<PathBuf, Vec<Range<usize>>>,
    /// Files whose test selection depends on what a bare `#[test]` names,
    /// which a shadowing site leaves unresolved.
    unresolved: HashSet<PathBuf>,
    sources: HashMap<PathBuf, Option<Arc<[u8]>>>,
    problems: HashMap<PathBuf, String>,
    /// The shadowing sites behind `unresolved`.
    pub(crate) shadows: Vec<String>,
    /// Operator-facing notes, with the rule-selection path for tripwire vetoes.
    pub(crate) notes: Vec<(Option<PathBuf>, String)>,
}

impl Classification {
    pub(crate) fn mask(&self, rel: &Path) -> Option<&FileMask> {
        self.files.get(rel)
    }

    pub(crate) fn test_selection(&self, rel: &Path) -> Option<&[Range<usize>]> {
        self.tests.get(rel).map(Vec::as_slice)
    }

    pub(crate) fn is_unresolved(&self, rel: &Path) -> bool {
        self.unresolved.contains(rel)
    }

    pub(crate) fn source(&self, rel: &Path) -> Option<&Option<Arc<[u8]>>> {
        self.sources.get(rel)
    }

    pub(crate) fn problem(&self, rel: &Path) -> Option<&str> {
        self.problems.get(rel).map(String::as_str)
    }

    /// A classification stated outright, for callers testing how its masks,
    /// selections and refusals are consumed: `files` gives each listed file
    /// its skip mask and its test selection, `unresolved` the files left
    /// unresolved by `shadows`.
    #[cfg(test)]
    pub(crate) fn for_tests(
        files: Vec<(&str, FileMask, Vec<Range<usize>>)>,
        unresolved: &[&str],
        shadows: &[&str],
    ) -> Self {
        let mut out = Self {
            unresolved: unresolved.iter().map(PathBuf::from).collect(),
            shadows: shadows.iter().map(|s| (*s).to_owned()).collect(),
            ..Self::default()
        };
        for (rel, mask, tests) in files {
            out.files.insert(PathBuf::from(rel), mask);
            out.tests.insert(PathBuf::from(rel), tests);
        }
        out
    }
}

/// One crate target's root file, from `cargo metadata`.
#[derive(Debug, Clone)]
pub(crate) struct Root {
    pub(crate) path: PathBuf,
    /// An integration-test target: everything under it is test code.
    pub(crate) test: bool,
}

/// Every workspace target as a root: `test` targets are test roots, every
/// other kind (unknown ones included) a production root.
pub(crate) fn workspace_roots(
    console: &ConsoleSession,
    root: &Path,
) -> Result<Vec<Root>, DevError> {
    let metadata = crate::cargo::metadata::load(
        console,
        root,
        crate::cargo::metadata::Query::workspace(),
        &[],
        Some(crate::cargo_env::Phase::Textlint),
    )?;
    Ok(metadata
        .packages
        .iter()
        .filter(|p| metadata.workspace_members.contains(&p.id))
        .flat_map(|p| &p.targets)
        .map(|t| Root {
            path: PathBuf::from(&t.src_path),
            test: !t.kind.is_empty() && t.kind.iter().all(|k| k == "test"),
        })
        .collect())
}

const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;
const MAX_PATHS: usize = 16_384;
const MAX_EDGES: usize = 65_536;
const MAX_PARSE_BYTES: usize = 128 * 1024 * 1024;

/// A resolver observes path identity and availability together. The graph
/// freezes the result, including failures, across all contexts and verdicts.
pub(crate) enum Source {
    Absent,
    Unreadable(String),
    Unsupported(String),
    Present { canon: PathBuf, bytes: Arc<[u8]> },
}

pub(crate) type Resolve<'a> = dyn Fn(&Path, usize) -> Source + 'a;

#[cfg(test)]
fn resolve_source(
    root: &Path,
    path: &Path,
    max: usize,
    read: impl FnOnce(&Path, usize) -> Result<Arc<[u8]>, String>,
) -> Source {
    let canon = match std::fs::canonicalize(path) {
        Ok(canon) => canon,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Source::Absent;
        }
        Err(error) => return Source::Unreadable(format!("cannot resolve source: {error}")),
    };
    if !canon.starts_with(root) {
        return Source::Unsupported("resolves outside the checkout".into());
    }
    // An ordinary module probe can legitimately find a directory at one of
    // its two candidate spellings. Treat that spelling as absent.
    match std::fs::metadata(&canon) {
        Ok(meta) if meta.is_dir() => return Source::Absent,
        Ok(_) => {}
        Err(error) => return Source::Unreadable(format!("cannot inspect source: {error}")),
    }
    match read(&canon, max) {
        Ok(bytes) => Source::Present { canon, bytes },
        Err(error) => Source::Unreadable(error),
    }
}

struct Sources<'a> {
    resolve: &'a Resolve<'a>,
    paths: HashMap<PathBuf, Rc<Source>>,
    edges: usize,
    bytes: usize,
    retained: usize,
    identities: HashMap<PathBuf, Arc<[u8]>>,
}

impl Sources<'_> {
    fn get(&mut self, path: &Path) -> Result<Rc<Source>, DevError> {
        if let Some(source) = self.paths.get(path) {
            return Ok(Rc::clone(source));
        }
        if self.paths.len() >= MAX_PATHS {
            return Err(limit("source paths", MAX_PATHS));
        }
        let source = match (self.resolve)(path, MAX_SOURCE_BYTES) {
            Source::Present { canon, bytes } => {
                let bytes = match self.identities.entry(canon.clone()) {
                    std::collections::hash_map::Entry::Occupied(entry) => Arc::clone(entry.get()),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        self.retained += bytes.len();
                        if self.retained > MAX_PARSE_BYTES {
                            return Err(limit("bytes of source", MAX_PARSE_BYTES));
                        }
                        entry.insert(Arc::clone(&bytes));
                        bytes
                    }
                };
                Source::Present { canon, bytes }
            }
            observed => observed,
        };
        let source = Rc::new(source);
        self.paths.insert(path.to_owned(), Rc::clone(&source));
        Ok(source)
    }

    fn charge_edges(&mut self, count: usize) -> Result<(), DevError> {
        self.edges += count;
        if self.edges > MAX_EDGES {
            return Err(limit("root and module edges", MAX_EDGES));
        }
        Ok(())
    }

    fn charge_bytes(&mut self, count: usize) -> Result<(), DevError> {
        self.bytes = self.bytes.saturating_add(count);
        if self.bytes > MAX_PARSE_BYTES {
            return Err(limit("bytes of source analysis", MAX_PARSE_BYTES));
        }
        Ok(())
    }

    fn analyze(&mut self, bytes: &[u8], pending: &Pending) -> Result<Analysis, DevError> {
        self.charge_bytes(bytes.len())?;
        let Ok(text) = std::str::from_utf8(bytes) else {
            return Ok(Analysis::Unreadable("is not valid UTF-8 source".into()));
        };
        // No pre-parse depth or token-run guard against stack overflow here, on
        // purpose. The sources are the project's own, which rustc must compile
        // anyway; there is no hostile input to defend against. A guard of that
        // kind was tried, refused an ordinary wide match arm, and failed check
        // on real code. Do not add one back.
        Ok(
            match facts::analyze(text, &pending.entry, pending.context, pending.splice) {
                Ok(facts) => Analysis::Parsed(Box::new(facts)),
                Err(error) => Analysis::Unsupported(format!("does not parse: {error}")),
            },
        )
    }
}

enum Analysis {
    Parsed(Box<Facts>),
    Unreadable(String),
    Unsupported(String),
}

fn limit(what: &str, max: usize) -> DevError {
    DevError::Refused(format!(
        "test_code classification incomplete: exceeded {max} {what}"
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VisitKey {
    canon: PathBuf,
    entry: Entry,
    context: Context,
    splice: bool,
}

/// One production occurrence's masks: proven cfg spans, and bare-`#[test]`
/// spans that count only when nothing shadows the builtin.
#[derive(Clone)]
struct ProductionMasks {
    cfg: Vec<Range<usize>>,
    bare_tests: Vec<Range<usize>>,
}

#[derive(Clone, Default)]
struct Occurrences {
    shown: String,
    production: Vec<ProductionMasks>,
    test: bool,
    /// One entry per occurrence not proven absent from test builds (in any
    /// context): the spans that occurrence proves absent from them.
    live: Vec<Vec<Range<usize>>>,
}

struct Pending {
    path: PathBuf,
    entry: Entry,
    context: Context,
    splice: bool,
}

#[derive(Default)]
struct Walk {
    /// Follow edges declared inside bare-`#[test]` functions as test edges.
    /// Only set on the second walk, once nothing can shadow the attribute.
    bare_is_test: bool,
    /// Whether any edge or refusal came from inside a bare-`#[test]`
    /// function, so a second walk would differ.
    saw_bare: bool,
    /// Whether any production occurrence holds a bare-`#[test]` function.
    bare_candidates: bool,
    test_problems: HashMap<PathBuf, String>,
    seen: HashSet<VisitKey>,
    occurrences: HashMap<PathBuf, Occurrences>,
    refusals: Vec<String>,
    /// Refusals inside bare-`#[test]` functions: they stand unless the
    /// attribute is honored.
    bare_refusals: Vec<String>,
    /// Tripwire evidence with the production file that spelled it.
    evidence: Vec<(String, Evidence)>,
    /// The same, from inside bare-`#[test]` functions.
    bare_evidence: Vec<(String, Evidence)>,
    test_shadows: Vec<String>,
    queue: Vec<Pending>,
}

impl Walk {
    fn run(&mut self, root: &Path, sources: &mut Sources<'_>) -> Result<(), DevError> {
        while let Some(p) = self.queue.pop() {
            if crate::shutdown::should_unwind() {
                return Err(DevError::Interrupted);
            }
            sources.charge_edges(1)?;
            let shown = display(root, &p.path);
            let source = sources.get(&p.path)?;
            let (canon, bytes) = match source.as_ref() {
                Source::Absent => continue,
                Source::Unreadable(why) | Source::Unsupported(why) => {
                    self.refusals.push(format!("{shown}: {why}"));
                    continue;
                }
                Source::Present { canon, bytes } => (canon, bytes),
            };
            let key = VisitKey {
                canon: canon.clone(),
                entry: p.entry.clone(),
                context: p.context,
                splice: p.splice,
            };
            if !self.seen.insert(key) {
                continue;
            }
            match sources.analyze(bytes, &p)? {
                Analysis::Parsed(found) => {
                    self.record(root, sources, canon.clone(), &shown, p.context, *found)?;
                }
                Analysis::Unsupported(error) if p.context.test => {
                    // The incoming edge already proves absence in production.
                    // A live test occurrence still owes a parsed selection.
                    self.occurrence(canon.clone(), &shown).test = true;
                    if !p.context.dead {
                        self.test_problems.insert(canon.clone(), error);
                    }
                }
                Analysis::Unreadable(error) | Analysis::Unsupported(error) => {
                    self.refusals.push(format!("{shown}: {error}"));
                }
            }
        }
        Ok(())
    }

    fn occurrence(&mut self, canon: PathBuf, shown: &str) -> &mut Occurrences {
        let o = self.occurrences.entry(canon).or_default();
        if o.shown.is_empty() {
            shown.clone_into(&mut o.shown);
        }
        o
    }

    fn record(
        &mut self,
        root: &Path,
        sources: &mut Sources<'_>,
        canon: PathBuf,
        shown: &str,
        context: Context,
        found: Facts,
    ) -> Result<(), DevError> {
        if !context.test {
            self.bare_candidates |= !found.bare_tests.is_empty();
        }
        let o = self.occurrence(canon, shown);
        if !context.dead {
            o.live.push(normalize(found.dead));
        }
        if context.test {
            o.test = true;
        } else {
            o.production.push(ProductionMasks {
                cfg: found.masks,
                bare_tests: found.bare_tests,
            });
        }
        self.refusals
            .extend(found.refusals.into_iter().map(|r| format!("{shown}:{r}")));
        self.saw_bare |= !found.bare_refusals.is_empty() || found.edges.iter().any(|e| e.bare);
        self.bare_refusals.extend(
            found
                .bare_refusals
                .into_iter()
                .map(|r| format!("{shown}:{r}")),
        );
        self.test_shadows.extend(
            found
                .test_shadows
                .into_iter()
                .map(|s| format!("{shown}:{s}")),
        );
        self.evidence
            .extend(found.evidence.into_iter().map(|e| (shown.to_owned(), e)));
        self.bare_evidence.extend(
            found
                .bare_evidence
                .into_iter()
                .map(|e| (shown.to_owned(), e)),
        );
        for edge in found.edges {
            self.follow(root, sources, shown, edge)?;
        }
        Ok(())
    }

    fn follow(
        &mut self,
        root: &Path,
        sources: &mut Sources<'_>,
        from: &str,
        mut edge: Edge,
    ) -> Result<(), DevError> {
        edge.test |= edge.bare && self.bare_is_test;
        let context = Context {
            test: edge.test,
            dead: edge.dead,
        };
        match edge.target {
            Target::Explicit(path) => {
                let entry = Entry::owning(&path);
                self.queue.push(Pending {
                    path,
                    entry,
                    context,
                    splice: edge.splice,
                });
            }
            Target::Ordinary { dir, name } => {
                let file = dir.join(format!("{name}.rs"));
                let nested = dir.join(&name).join("mod.rs");
                let file_exists = !matches!(*sources.get(&file)?, Source::Absent);
                let nested_exists = !matches!(*sources.get(&nested)?, Source::Absent);
                if file_exists && nested_exists && !edge.test && !edge.bare {
                    self.refusals.push(format!(
                        "{from}: module {name} is ambiguous: both {} and {} exist",
                        display(root, &file),
                        display(root, &nested)
                    ));
                    return Ok(());
                }
                if file_exists && nested_exists && !edge.test {
                    self.bare_refusals.push(format!(
                        "{from}: module {name} is ambiguous: both {} and {} exist",
                        display(root, &file),
                        display(root, &nested)
                    ));
                }
                if file_exists {
                    self.queue.push(Pending {
                        path: file,
                        entry: Entry {
                            dir: dir.clone(),
                            stem: Some(name.clone()),
                        },
                        context,
                        splice: false,
                    });
                }
                if nested_exists {
                    let entry = Entry::owning(&nested);
                    self.queue.push(Pending {
                        path: nested,
                        entry,
                        context,
                        splice: false,
                    });
                }
            }
        }
        Ok(())
    }

    fn resolve_bare(&mut self, honor: bool) {
        if !honor {
            self.refusals.append(&mut self.bare_refusals);
            self.evidence.append(&mut self.bare_evidence);
        }
        for file in self.occurrences.values_mut() {
            for occurrence in &mut file.production {
                if honor {
                    occurrence.cfg.append(&mut occurrence.bare_tests);
                }
                occurrence.bare_tests.clear();
            }
        }
    }

    fn merge(&mut self, mut other: Self) {
        for (canon, mut file) in other.occurrences {
            let out = self.occurrence(canon, &file.shown);
            out.production.append(&mut file.production);
            out.live.append(&mut file.live);
            out.test |= file.test;
        }
        self.refusals.append(&mut other.refusals);
        self.evidence.append(&mut other.evidence);
        self.test_problems.extend(other.test_problems);
    }
}

fn display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display() // display-contract: graph report path field
        .to_string()
}

/// Sort and merge into disjoint ascending spans.
fn normalize(mut spans: Vec<Range<usize>>) -> Vec<Range<usize>> {
    spans.sort_by_key(|r| r.start);
    let mut out: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for span in spans {
        match out.last_mut() {
            Some(last) if span.start <= last.end => last.end = last.end.max(span.end),
            _ => out.push(span),
        }
    }
    out
}

fn intersect(a: &[Range<usize>], b: &[Range<usize>]) -> Vec<Range<usize>> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        let start = a[i].start.max(b[j].start);
        let end = a[i].end.min(b[j].end);
        if start < end {
            out.push(start..end);
        }
        if a[i].end < b[j].end {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// The normal components of `path`, folded lexically: `.` and roots
/// dropped, `..` cancelling its predecessor (a leading `..` has none and is
/// dropped). What a suffix comparison can honestly match on.
fn components(path: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => out.extend(s.to_str().map(str::to_owned)),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

/// Tripwire evidence keyed by what it can name, so a file looks up its own
/// names and its cost does not grow with the workspace's evidence. Each key
/// keeps the position of the first evidence that spelled it.
struct EvidenceIndex<'a> {
    evidence: &'a [(String, Evidence)],
    modules: HashMap<&'a str, usize>,
    /// Keyed by the literal's folded components.
    paths: HashMap<Vec<String>, usize>,
}

impl<'a> EvidenceIndex<'a> {
    fn new(evidence: &'a [(String, Evidence)]) -> Self {
        let mut modules = HashMap::new();
        let mut paths = HashMap::new();
        for (at, (_, item)) in evidence.iter().enumerate() {
            match item {
                Evidence::ModName { name, .. } => {
                    modules.entry(name.as_str()).or_insert(at);
                }
                Evidence::PathLiteral { value, .. } => {
                    let wanted = components(Path::new(value));
                    if !wanted.is_empty() {
                        paths.entry(wanted).or_insert(at);
                    }
                }
            }
        }
        Self {
            evidence,
            modules,
            paths,
        }
    }

    /// The first evidence that names `file` (absolute): a module name matching
    /// `name.rs` or `name/mod.rs`, or a path literal that is a whole-component
    /// suffix of the file's path.
    fn first_naming(&self, file: &Path) -> Option<&'a (String, Evidence)> {
        let is_mod_rs = file.file_name().is_some_and(|n| n == "mod.rs");
        let module = if is_mod_rs {
            file.parent().and_then(Path::file_name)
        } else {
            file.file_stem()
        };
        let by_module = module
            .and_then(|m| m.to_str())
            .and_then(|m| self.modules.get(m));
        let have = components(file);
        let by_path = (0..have.len()).filter_map(|start| self.paths.get(&have[start..]));
        let first = by_path.chain(by_module).min()?;
        self.evidence.get(*first)
    }
}

fn evidence_site(from: &str, evidence: &Evidence) -> String {
    match evidence {
        Evidence::ModName { name, at } => format!("{from}:{at} declares mod {name} in macro input"),
        Evidence::PathLiteral { value, at } => {
            format!("{from}:{at} spells {value:?} in macro input")
        }
    }
}

/// `a` with every byte of `b` removed; both disjoint and ascending.
fn subtract(a: &[Range<usize>], b: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut cuts = b.iter().peekable();
    for span in a {
        let mut start = span.start;
        while let Some(cut) = cuts.peek() {
            if cut.start >= span.end {
                break;
            }
            if cut.start > start {
                out.push(start..cut.start);
            }
            start = start.max(cut.end);
            if cut.end > span.end {
                break;
            }
            cuts.next();
        }
        if start < span.end {
            out.push(start..span.end);
        }
    }
    out
}

/// What the test selection keeps of `candidates`: bytes some live occurrence
/// does not prove absent from test builds. With no live occurrence, nothing.
fn live_part(candidates: &[Range<usize>], live: &[Vec<Range<usize>>]) -> Vec<Range<usize>> {
    let Some((first, rest)) = live.split_first() else {
        return Vec::new();
    };
    let dead_everywhere = rest.iter().fold(first.clone(), |acc, d| intersect(&acc, d));
    subtract(candidates, &dead_everywhere)
}

/// Standalone files have no known crate scope, so only their cfgs can prove
/// absence. A test selection requires a parse even when a skip rule can scan
/// the same file conservatively as production.
fn standalone(
    rel: &Path,
    abs: &Path,
    bytes: &[u8],
    sources: &mut Sources<'_>,
    problems: &mut HashMap<PathBuf, String>,
) -> Result<(FileMask, Vec<Range<usize>>), DevError> {
    let pending = Pending {
        path: abs.to_owned(),
        entry: Entry::owning(abs),
        context: Context::default(),
        splice: false,
    };
    match sources.analyze(bytes, &pending)? {
        Analysis::Parsed(found) => {
            let masks = normalize(found.masks);
            let tests = subtract(&masks, &normalize(found.dead));
            Ok((FileMask::Production(masks), tests))
        }
        Analysis::Unreadable(why) | Analysis::Unsupported(why) => {
            problems.insert(rel.to_owned(), why);
            Ok((FileMask::Production(Vec::new()), Vec::new()))
        }
    }
}

fn walk_from(
    root: &Path,
    target: &Root,
    sources: &mut Sources<'_>,
    bare_is_test: bool,
) -> Result<Walk, DevError> {
    let mut walk = Walk {
        bare_is_test,
        queue: vec![Pending {
            path: target.path.clone(),
            entry: Entry::owning(&target.path),
            context: Context {
                test: target.test,
                dead: false,
            },
            splice: false,
        }],
        ..Walk::default()
    };
    walk.run(root, sources)?;
    Ok(walk)
}

fn verdicts(
    root: &Path,
    walk: &Walk,
    rust_files: &[PathBuf],
    sources: &mut Sources<'_>,
) -> Result<Classification, DevError> {
    let mut out = Classification::default();
    let tripwires = EvidenceIndex::new(&walk.evidence);
    for rel in rust_files {
        let abs = root.join(rel);
        let source = sources.get(&abs)?;
        let (canon, bytes) = match source.as_ref() {
            Source::Absent => {
                out.sources.insert(rel.clone(), None);
                continue;
            }
            Source::Unreadable(why) | Source::Unsupported(why) => {
                out.problems.insert(rel.clone(), why.clone());
                continue;
            }
            Source::Present { canon, bytes } => (canon, bytes),
        };
        out.sources.insert(rel.clone(), Some(Arc::clone(bytes)));
        let occurrence = walk.occurrences.get(canon);
        let (mask, tests) = match occurrence {
            Some(o) if !o.production.is_empty() => {
                let mut masks = o.production.iter().map(|m| normalize(m.cfg.clone()));
                let first = masks.next().unwrap_or_default();
                let mask = masks.fold(first, |acc, m| intersect(&acc, &m));
                let tests = live_part(&mask, &o.live);
                (FileMask::Production(mask), tests)
            }
            Some(o) if o.test => {
                if let Some((from, evidence)) = tripwires.first_naming(&abs) {
                    out.notes.push((
                        Some(rel.clone()),
                        format!(
                            "{}: reached only as test code, but {}; scanned as production",
                            o.shown,
                            evidence_site(from, evidence)
                        ),
                    ));
                    standalone(rel, &abs, bytes, sources, &mut out.problems)?
                } else {
                    if let Some(why) = walk.test_problems.get(canon) {
                        out.problems.insert(rel.clone(), why.clone());
                    }
                    let whole = 0..bytes.len();
                    let tests = live_part(std::slice::from_ref(&whole), &o.live);
                    (FileMask::Test, tests)
                }
            }
            _ => standalone(rel, &abs, bytes, sources, &mut out.problems)?,
        };
        out.files.insert(rel.clone(), mask);
        out.tests.insert(rel.clone(), tests);
    }
    Ok(out)
}

/// Classify selected Rust files using a single cache of source observations
/// for module lookup, every target's walk and the final lint coordinates.
pub(crate) fn classify(
    root: &Path,
    roots: &[Root],
    rust_files: &[PathBuf],
    resolve: &Resolve<'_>,
    select_tests: bool,
) -> Result<Classification, DevError> {
    let mut sources = Sources {
        resolve,
        paths: HashMap::new(),
        edges: 0,
        bytes: 0,
        retained: 0,
        identities: HashMap::new(),
    };
    let mut workspace = Walk::default();
    let mut alternative = Walk::default();
    let mut shadows = Vec::new();
    let mut differs = false;
    for target in roots {
        let mut crate_walk = walk_from(root, target, &mut sources, false)?;
        // Imports have lexical scope, but expansion and macro imports can
        // change the bindings seen at the use site. A crate is the boundary
        // we can prove from unexpanded source. Other targets resolve afresh.
        let honor = crate_walk.test_shadows.is_empty();
        if !honor {
            shadows.append(&mut crate_walk.test_shadows);
        }
        if honor && crate_walk.saw_bare {
            crate_walk = walk_from(root, target, &mut sources, true)?;
        }
        if select_tests && !honor && (crate_walk.saw_bare || crate_walk.bare_candidates) {
            let mut builtin = walk_from(root, target, &mut sources, true)?;
            builtin.resolve_bare(true);
            alternative.merge(builtin);
            differs = true;
        } else if select_tests {
            crate_walk.resolve_bare(honor);
            alternative.merge(Walk {
                occurrences: crate_walk.occurrences.clone(),
                evidence: crate_walk.evidence.clone(),
                test_problems: crate_walk.test_problems.clone(),
                ..Walk::default()
            });
        }
        crate_walk.resolve_bare(honor);
        workspace.merge(crate_walk);
    }
    if !workspace.refusals.is_empty() {
        workspace.refusals.sort();
        workspace.refusals.dedup();
        return Err(DevError::Refused(format!(
            "test_code cannot classify this workspace's test code; each site is outside the source model:\n  {}",
            workspace.refusals.join("\n  ")
        )));
    }
    let mut out = verdicts(root, &workspace, rust_files, &mut sources)?;
    shadows.sort();
    shadows.dedup();
    if !shadows.is_empty() {
        out.notes.push((
            None,
            format!(
                "bare #[test] functions in these target crates are scanned as production because something could shadow the builtin attribute:\n  {}",
                shadows.join("\n  ")
            ),
        ));
    }
    if differs {
        let alternative = verdicts(root, &alternative, rust_files, &mut sources)?;
        for rel in rust_files {
            let (now, then) = (out.tests.get(rel), alternative.tests.get(rel));
            if now == then {
                continue;
            }
            let body = out
                .source(rel)
                .and_then(Option::as_deref)
                .map_or(0..0, |bytes| {
                    let bom = if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
                        3
                    } else {
                        0
                    };
                    bom..bytes.len()
                });
            let clip = |spans: Option<&Vec<Range<usize>>>| {
                spans.map_or_else(Vec::new, |s| intersect(s, std::slice::from_ref(&body)))
            };
            if clip(now) != clip(then) {
                out.unresolved.insert(rel.clone());
            }
        }
        out.shadows = shadows;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        // Match the source resolver's canonical paths even when the test
        // scratch base is reached through a symlink.
        let dir = crate::test_scratch::SCRATCH
            .dir("test_code_graph", name)
            .canonicalize()
            .unwrap();
        for (rel, body) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        dir
    }

    fn run(dir: &Path, roots: &[(&str, bool)], files: &[&str]) -> Result<Classification, DevError> {
        let roots: Vec<Root> = roots
            .iter()
            .map(|(p, test)| Root {
                path: dir.join(p),
                test: *test,
            })
            .collect();
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        classify(
            dir,
            &roots,
            &files,
            &|p, _| {
                resolve_source(dir, p, MAX_SOURCE_BYTES, |canon, _| {
                    std::fs::read(canon)
                        .map(Arc::from)
                        .map_err(|e| e.to_string())
                })
            },
            true,
        )
    }

    fn selected(c: &Classification, dir: &Path, rel: &str) -> Vec<String> {
        let src = std::fs::read_to_string(dir.join(rel)).unwrap();
        c.test_selection(Path::new(rel))
            .unwrap()
            .iter()
            .map(|r| src[r.start..r.end.min(src.len())].to_owned())
            .collect()
    }

    #[test]
    fn resolver_freezes_paths_across_target_walks_and_lint_selection() {
        let root = Path::new("/virtual");
        let lib = root.join("lib.rs");
        let child = root.join("fixture.rs");
        let roots = [
            Root {
                path: lib.clone(),
                test: false,
            },
            Root {
                path: lib.clone(),
                test: true,
            },
        ];
        let seen = std::cell::RefCell::new(HashSet::new());
        let resolve = |path: &Path, _| {
            assert!(
                seen.borrow_mut().insert(path.to_owned()),
                "looked up {path:?} twice"
            );
            let bytes: &[u8] = if path == lib {
                b"#[cfg(test)] mod fixture;"
            } else if path == child {
                b"fn fixture() {}"
            } else {
                return Source::Absent;
            };
            Source::Present {
                canon: path.to_owned(),
                bytes: Arc::from(bytes),
            }
        };
        let c = classify(root, &roots, &["fixture.rs".into()], &resolve, true).unwrap();
        assert_eq!(c.mask(Path::new("fixture.rs")), Some(&FileMask::Test));
        assert_eq!(
            c.source(Path::new("fixture.rs")).unwrap().as_deref(),
            Some(&b"fn fixture() {}"[..])
        );
    }

    #[test]
    fn unreadable_test_edge_refuses_and_unparsed_standalone_has_a_reason() {
        let root = Path::new("/virtual");
        let lib = root.join("lib.rs");
        let roots = [Root {
            path: lib.clone(),
            test: false,
        }];
        let selected = [PathBuf::from("unattached.rs")];
        let resolve = |path: &Path, _| match path.file_name().and_then(|n| n.to_str()) {
            Some("lib.rs") => Source::Present {
                canon: lib.clone(),
                bytes: Arc::from(&b"#[cfg(test)] mod fixture;"[..]),
            },
            Some("fixture.rs") => Source::Unreadable("permission denied".into()),
            Some("unattached.rs") => Source::Present {
                canon: path.to_owned(),
                bytes: Arc::from(&b"fn ("[..]),
            },
            _ => Source::Absent,
        };
        let result = classify(root, &roots, &selected, &resolve, true).unwrap_err();
        assert!(result.to_string().contains("fixture.rs: permission denied"));
        let out = classify(root, &[], &selected, &resolve, true).unwrap();
        assert!(
            out.problem(&selected[0])
                .unwrap()
                .contains("does not parse")
        );
    }

    #[test]
    fn out_of_tree_source_is_refused_before_reading() {
        let dir = tree("external_root", &[("src/lib.rs", "include!(\"edge.rs\");")]);
        let external = tree("external_target", &[("target.rs", "fn external() {}")]);
        let edge = dir.join("src/edge.rs");
        std::os::unix::fs::symlink(external.join("target.rs"), &edge).unwrap();
        assert!(matches!(
            resolve_source(&dir, &edge, 1024, |_, _| panic!(
                "opened out-of-tree source"
            )),
            Source::Unsupported(_)
        ));
        let result = run(&dir, &[("src/lib.rs", false)], &[]).unwrap_err();
        assert!(
            result
                .to_string()
                .contains("edge.rs: resolves outside the checkout")
        );
    }

    #[test]
    fn shadowing_in_one_target_does_not_disable_another_targets_builtin() {
        let dir = tree(
            "separate_roots",
            &[
                (
                    "src/lib.rs",
                    "use attrs::test;\n#[test]\nfn ambiguous() {}\n",
                ),
                ("src/main.rs", "#[test]\nfn builtin() {}\n"),
            ],
        );
        let c = run(
            &dir,
            &[("src/lib.rs", false), ("src/main.rs", false)],
            &["src/lib.rs", "src/main.rs"],
        )
        .unwrap();
        assert!(c.is_unresolved(Path::new("src/lib.rs")));
        assert!(!c.is_unresolved(Path::new("src/main.rs")));
        assert_eq!(
            selected(&c, &dir, "src/main.rs"),
            ["#[test]\nfn builtin() {}"]
        );
    }

    fn rustc_dependencies(dir: &Path, test: bool) -> String {
        let dep = if test { "test.d" } else { "production.d" };
        let mut cmd = crate::process::spawn::ChildPolicy::plain_command("rustc");
        cmd.current_dir(dir)
            .args(["--edition=2024", "--crate-type=lib", "src/lib.rs"])
            .arg(format!("--emit=dep-info={dep}"));
        if test {
            cmd.arg("--test");
        }
        let console = ConsoleSession::new();
        let output = crate::output::child::command_output(&console, &mut cmd).unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::read_to_string(dir.join(dep)).unwrap()
    }

    #[test]
    fn reachability_matches_rustc_for_cfg_attr_paths_mods_and_includes() {
        let dir = tree(
            "rustc_reachability",
            &[
                (
                    "src/lib.rs",
                    concat!(
                        "#[cfg_attr(not(test), cfg(any()))] mod only;\n",
                        "#[cfg_attr(not(test), path = \"shipping.rs\")] mod switched;\n",
                        "#[cfg(test)] #[cfg_attr(test, path = \"alternate\")] mod outer { mod leaf; }\n",
                        "mod ordinary;\n",
                        "#[cfg(test)] const INCLUDED: u8 = include!(\"expression.rs\");\n",
                        "#[test] fn probe() { assert_eq!(INCLUDED, 1); }\n",
                    ),
                ),
                ("src/only.rs", "mod child;"),
                ("src/only/child.rs", ""),
                ("src/shipping.rs", ""),
                ("src/switched.rs", ""),
                ("src/alternate/leaf.rs", "fn forbidden() {}"),
                ("src/outer/leaf.rs", "fn unused() {}"),
                ("src/ordinary/mod.rs", ""),
                ("src/expression.rs", "1"),
            ],
        );
        let files = [
            "src/only.rs",
            "src/only/child.rs",
            "src/shipping.rs",
            "src/switched.rs",
            "src/alternate/leaf.rs",
            "src/outer/leaf.rs",
            "src/ordinary/mod.rs",
            "src/expression.rs",
        ];
        let prod = rustc_dependencies(&dir, false);
        let test = rustc_dependencies(&dir, true);
        let got = run(&dir, &[("src/lib.rs", false)], &files).unwrap();
        assert_eq!(
            selected(&got, &dir, "src/alternate/leaf.rs"),
            ["fn forbidden() {}"]
        );
        assert!(selected(&got, &dir, "src/outer/leaf.rs").is_empty());
        for file in files {
            let only = test.split_ascii_whitespace().any(|p| p == file)
                && !prod.split_ascii_whitespace().any(|p| p == file);
            assert_eq!(
                got.mask(Path::new(file)) == Some(&FileMask::Test),
                only,
                "{file}"
            );
        }
    }

    #[test]
    fn test_selection_is_test_only_code_live_in_some_test_build() {
        let dir = tree(
            "select",
            &[
                (
                    "src/lib.rs",
                    "mod shared;\nfn p() {}\n#[cfg(test)]\nmod tests {\n    #[cfg(not(test))]\n    fn gone() {}\n    fn live() {}\n}\n#[cfg(test)]\n#[cfg(not(test))]\nmod dead;\n#[cfg(any())]\nfn never() {}\n",
                ),
                ("src/shared.rs", "fn s() {}\n"),
                ("src/dead.rs", "fn d() {}\n"),
                (
                    "tests/it.rs",
                    "#[path = \"../src/shared.rs\"]\nmod shared;\nfn t() {}\n",
                ),
            ],
        );
        let c = run(
            &dir,
            &[("src/lib.rs", false), ("tests/it.rs", true)],
            &["src/lib.rs", "src/shared.rs", "src/dead.rs", "tests/it.rs"],
        )
        .unwrap();
        // The test module less its dead item; the dead declaration and the
        // dead-everywhere function are not selected.
        assert_eq!(
            selected(&c, &dir, "src/lib.rs"),
            vec!["#[cfg(test)]\nmod tests {\n    ", "\n    fn live() {}\n}"]
        );
        // Shipping code an integration test also includes is not test code.
        assert!(selected(&c, &dir, "src/shared.rs").is_empty());
        // Reached only through an edge dead in test builds.
        assert!(selected(&c, &dir, "src/dead.rs").is_empty());
        assert_eq!(
            selected(&c, &dir, "tests/it.rs"),
            vec!["#[path = \"../src/shared.rs\"]\nmod shared;\nfn t() {}\n"]
        );
        // The skip mask is untouched by dead-code proofs.
        assert_eq!(c.mask(Path::new("src/dead.rs")), Some(&FileMask::Test));
    }

    #[test]
    fn a_file_dead_in_one_test_context_stays_selected_through_a_live_one() {
        let dir = tree(
            "select_two",
            &[
                (
                    "src/lib.rs",
                    "#[cfg(test)]\n#[cfg_attr(test, cfg(not(test)))]\n#[path = \"fixture.rs\"]\nmod dead_f;\n#[cfg(test)]\n#[path = \"fixture.rs\"]\nmod f;\n",
                ),
                ("src/fixture.rs", "fn f() {}\n"),
            ],
        );
        let c = run(&dir, &[("src/lib.rs", false)], &["src/fixture.rs"]).unwrap();
        assert_eq!(selected(&c, &dir, "src/fixture.rs"), vec!["fn f() {}\n"]);
        assert!(!c.is_unresolved(Path::new("src/fixture.rs")));
    }

    #[test]
    fn shadowed_bare_test_marks_only_files_whose_selection_it_decides() {
        let dir = tree(
            "select_shadowed",
            &[
                (
                    "src/lib.rs",
                    "use attrs::test;\nmod shared;\n#[test]\nfn example() {\n    #[path = \"shared.rs\"]\n    mod subject;\n}\n#[cfg(not(test))]\n#[test]\nfn impossible() {}\n",
                ),
                ("src/shared.rs", "fn s() {}\n"),
                ("src/other.rs", "#[cfg(test)]\nfn t() {}\n"),
            ],
        );
        let c = run(
            &dir,
            &[("src/lib.rs", false)],
            &["src/lib.rs", "src/shared.rs", "src/other.rs"],
        )
        .unwrap();
        // `example` is test code only if the attribute is the builtin.
        assert!(c.is_unresolved(Path::new("src/lib.rs")));
        // Reached by an ordinary production edge as well: production either way.
        assert!(!c.is_unresolved(Path::new("src/shared.rs")));
        // Unreachable, settled by its own cfg.
        assert!(!c.is_unresolved(Path::new("src/other.rs")));
        assert_eq!(c.shadows.len(), 1);
    }

    #[test]
    fn a_default_path_every_test_build_replaces_is_not_selected() {
        let dir = tree(
            "select_replaced",
            &[
                (
                    "src/lib.rs",
                    "#[cfg_attr(test, path = \"replacement.rs\")]\nmod helper;\n",
                ),
                ("src/helper.rs", "#[cfg(test)]\nfn forbidden() {}\n"),
                ("src/replacement.rs", "fn r() {}\n"),
            ],
        );
        let c = run(&dir, &[("src/lib.rs", false)], &["src/helper.rs"]).unwrap();
        assert!(selected(&c, &dir, "src/helper.rs").is_empty());
        // The skip mask still masks the cfg(test) item.
        assert_eq!(
            c.mask(Path::new("src/helper.rs")).cloned(),
            production(&[(0, 30)])
        );
    }

    #[test]
    fn equal_selections_spelled_differently_are_not_unresolved() {
        let dir = tree(
            "select_spelling",
            &[
                (
                    "src/lib.rs",
                    "use attrs::test;\n#[test]\nfn example() {\n    #[path = \"helper.rs\"]\n    mod helper;\n}\n",
                ),
                ("src/helper.rs", "\u{feff}#![cfg(test)]\nfn helper() {}\n"),
                (
                    "src/script.rs",
                    "#!/usr/bin/env x\n#![cfg(test)]\nfn s() {}\n",
                ),
            ],
        );
        let c = run(&dir, &[("src/lib.rs", false)], &["src/helper.rs"]).unwrap();
        assert!(!c.is_unresolved(Path::new("src/helper.rs")));
        // A shebang the scanner matches is a real difference between the
        // two readings.
        std::fs::write(
            dir.join("src/lib.rs"),
            "use attrs::test;\n#[test]\nfn example() {\n    #[path = \"script.rs\"]\n    mod helper;\n}\n",
        )
        .unwrap();
        let c = run(&dir, &[("src/lib.rs", false)], &["src/script.rs"]).unwrap();
        assert!(c.is_unresolved(Path::new("src/script.rs")));
    }

    #[test]
    fn a_dead_bare_test_is_not_unresolved() {
        let dir = tree(
            "select_dead_bare",
            &[(
                "src/lib.rs",
                "use attrs::test;\n#[cfg(not(test))]\n#[test]\nfn impossible() {}\n",
            )],
        );
        let c = run(&dir, &[("src/lib.rs", false)], &["src/lib.rs"]).unwrap();
        assert!(!c.is_unresolved(Path::new("src/lib.rs")));
    }

    fn production(spans: &[(usize, usize)]) -> Option<FileMask> {
        Some(FileMask::Production(
            spans.iter().map(|&(a, b)| a..b).collect(),
        ))
    }

    #[test]
    fn out_of_line_test_module_and_its_children_are_test() {
        let dir = tree(
            "out_of_line",
            &[
                ("src/lib.rs", "mod a;\n#[cfg(test)]\nmod tests;\n"),
                ("src/a.rs", "pub fn a() {}\n"),
                ("src/tests.rs", "mod helper;\n"),
                ("src/tests/helper.rs", "fn h() {}\n"),
            ],
        );
        let c = run(
            &dir,
            &[("src/lib.rs", false)],
            &["src/a.rs", "src/tests.rs", "src/tests/helper.rs"],
        )
        .unwrap();
        assert_eq!(c.mask(Path::new("src/a.rs")).cloned(), production(&[]));
        assert_eq!(c.mask(Path::new("src/tests.rs")), Some(&FileMask::Test));
        assert_eq!(
            c.mask(Path::new("src/tests/helper.rs")),
            Some(&FileMask::Test)
        );
    }

    #[test]
    fn a_file_with_any_production_occurrence_is_production() {
        let dir = tree(
            "shared",
            &[
                (
                    "src/lib.rs",
                    "#[cfg(test)]\n#[path = \"shared.rs\"]\nmod fixtures;\ninclude!(\"shared.rs\");\n",
                ),
                ("src/shared.rs", "fn s() {}\n"),
            ],
        );
        let c = run(&dir, &[("src/lib.rs", false)], &["src/shared.rs"]).unwrap();
        assert_eq!(c.mask(Path::new("src/shared.rs")).cloned(), production(&[]));
    }

    #[test]
    fn a_test_root_including_the_library_does_not_make_it_test() {
        let dir = tree(
            "test_root",
            &[
                ("src/lib.rs", "pub fn f() {}\n"),
                ("tests/it.rs", "#[path = \"../src/lib.rs\"]\nmod subject;\n"),
            ],
        );
        let c = run(
            &dir,
            &[("src/lib.rs", false), ("tests/it.rs", true)],
            &["src/lib.rs", "tests/it.rs"],
        )
        .unwrap();
        assert_eq!(c.mask(Path::new("src/lib.rs")).cloned(), production(&[]));
        assert_eq!(c.mask(Path::new("tests/it.rs")), Some(&FileMask::Test));
    }

    #[test]
    fn a_file_in_two_production_contexts_keeps_its_own_masks() {
        let body = "#[cfg(test)]\nfn t() {}\nfn p() {}\n";
        let dir = tree(
            "intersect",
            &[
                ("src/lib.rs", "mod body;\n"),
                ("src/main.rs", "#[path = \"body.rs\"]\nmod b;\n"),
                ("src/body.rs", body),
            ],
        );
        let c = run(
            &dir,
            &[("src/lib.rs", false), ("src/main.rs", false)],
            &["src/body.rs"],
        )
        .unwrap();
        assert_eq!(
            c.mask(Path::new("src/body.rs")).cloned(),
            production(&[(0, 22)])
        );
    }

    #[test]
    fn non_mod_rs_children_and_inline_paths_resolve_like_rustc() {
        let dir = tree(
            "non_mod_rs",
            &[
                (
                    "src/lib.rs",
                    "mod outer;\n#[cfg(test)]\n#[path = \"thread_files/child.rs\"]\nmod fixture;\n",
                ),
                (
                    "src/outer.rs",
                    "#[path = \"thread_files\"]\nmod thread {\n    mod child;\n}\n",
                ),
                ("src/thread_files/child.rs", "fn c() {}\n"),
            ],
        );
        let c = run(
            &dir,
            &[("src/lib.rs", false)],
            &["src/thread_files/child.rs"],
        )
        .unwrap();
        assert_eq!(
            c.mask(Path::new("src/thread_files/child.rs")).cloned(),
            production(&[])
        );
    }

    #[test]
    fn included_file_resolves_children_beside_itself() {
        let dir = tree(
            "include_entry",
            &[
                (
                    "src/lib.rs",
                    "include!(\"fragments/body.rs\");\n#[cfg(test)]\n#[path = \"fragments/child.rs\"]\nmod fixtures;\n",
                ),
                ("src/fragments/body.rs", "mod child;\n"),
                ("src/fragments/child.rs", "fn c() {}\n"),
            ],
        );
        let c = run(&dir, &[("src/lib.rs", false)], &["src/fragments/child.rs"]).unwrap();
        assert_eq!(
            c.mask(Path::new("src/fragments/child.rs")).cloned(),
            production(&[])
        );
    }

    #[test]
    fn unreachable_file_is_production_with_its_own_masks() {
        let dir = tree(
            "unreachable",
            &[
                ("src/lib.rs", ""),
                ("src/dead.rs", "#[cfg(test)]\nfn t() {}\n"),
            ],
        );
        let c = run(&dir, &[("src/lib.rs", false)], &["src/dead.rs"]).unwrap();
        assert_eq!(
            c.mask(Path::new("src/dead.rs")).cloned(),
            production(&[(0, 22)])
        );
    }

    #[test]
    fn macro_input_naming_the_file_vetoes_a_test_classification() {
        let files = [
            (
                "src/lib.rs",
                "declare!(mod shared);\n#[cfg(test)]\n#[path = \"shared.rs\"]\nmod fixtures;\n#[cfg(test)]\nmod state;\nfn f() { log!(\"state\"); }\n",
            ),
            ("src/shared.rs", "fn s() {}\n"),
            ("src/state.rs", "fn t() {}\n"),
        ];
        let dir = tree("veto", &files);
        let c = run(
            &dir,
            &[("src/lib.rs", false)],
            &["src/shared.rs", "src/state.rs"],
        )
        .unwrap();
        assert_eq!(c.mask(Path::new("src/shared.rs")).cloned(), production(&[]));
        // A bare identifier or word in a string is not evidence.
        assert_eq!(c.mask(Path::new("src/state.rs")), Some(&FileMask::Test));
        assert_eq!(c.notes.len(), 1);
        assert_eq!(c.notes[0].0.as_deref(), Some(Path::new("src/shared.rs")));
    }

    #[test]
    fn path_literal_evidence_matches_whole_components_only() {
        let names = |v: &str| {
            let evidence = [path_literal(v)];
            EvidenceIndex::new(&evidence)
                .first_naming(Path::new("/w/src/state.rs"))
                .is_some()
        };
        assert!(names("src/state.rs"));
        assert!(names("./state.rs"));
        assert!(!names("estate.rs"));
        assert!(!names("other/state.rs"));
        assert!(names("old/../src/state.rs"));
        assert!(!names("src/../old/state.rs"));
        assert!(!names("."));
    }

    fn path_literal(value: &str) -> (String, Evidence) {
        let evidence = Evidence::PathLiteral {
            value: value.into(),
            at: String::new(),
        };
        (String::new(), evidence)
    }

    fn mod_name(name: &str) -> (String, Evidence) {
        let evidence = Evidence::ModName {
            name: name.into(),
            at: String::new(),
        };
        (String::new(), evidence)
    }

    #[test]
    fn the_first_evidence_naming_a_file_is_reported_whatever_its_kind() {
        let evidence = [
            path_literal("other.rs"),
            path_literal("src/state.rs"),
            mod_name("state"),
            path_literal("state.rs"),
            mod_name("nested"),
            path_literal("nested/mod.rs"),
            path_literal("src/state.rs"),
        ];
        let first = |evidence: &[(String, Evidence)], file: &str| {
            let index = EvidenceIndex::new(evidence);
            let found = index.first_naming(Path::new(file))?;
            evidence.iter().position(|e| std::ptr::eq(e, found))
        };
        assert_eq!(first(&evidence, "/w/src/state.rs"), Some(1));
        assert_eq!(first(&evidence[2..], "/w/src/state.rs"), Some(0));
        assert_eq!(first(&evidence[3..], "/w/src/state.rs"), Some(0));
        assert_eq!(first(&evidence, "/w/src/nested/mod.rs"), Some(4));
        assert_eq!(first(&evidence, "/w/src/mod.rs"), None);
    }

    #[test]
    fn many_test_files_beside_much_macro_evidence_still_classify() {
        const FILES: usize = 300;
        const LITERALS: usize = 300;
        const { assert!(FILES * LITERALS > MAX_EDGES) };
        let mut lib = String::from("fn f() { log!(");
        for n in 0..LITERALS {
            lib.push_str(&format!("\"data/{n}.rs\", "));
        }
        lib.push_str("\"t7.rs\"); }\n");
        for n in 0..FILES {
            lib.push_str(&format!("#[cfg(test)]\nmod t{n};\n"));
        }
        let root = Path::new("/virtual");
        let lib_path = root.join("lib.rs");
        let roots = [Root {
            path: lib_path.clone(),
            test: false,
        }];
        let files: Vec<PathBuf> = (0..FILES).map(|n| format!("t{n}.rs").into()).collect();
        let resolve = |path: &Path, _| {
            let bytes: &[u8] = if path == lib_path {
                lib.as_bytes()
            } else if path.parent() == Some(root) {
                b"fn t() {}"
            } else {
                return Source::Absent;
            };
            Source::Present {
                canon: path.to_owned(),
                bytes: Arc::from(bytes),
            }
        };
        let c = classify(root, &roots, &files, &resolve, true).unwrap();
        for file in &files {
            let vetoed = file == Path::new("t7.rs");
            assert_eq!(c.mask(file) == Some(&FileMask::Test), !vetoed, "{file:?}");
        }
        assert_eq!(c.notes.len(), 1);
    }

    #[test]
    fn edges_inside_an_honored_bare_test_are_test_edges() {
        let dir = tree(
            "bare_edges",
            &[
                (
                    "src/main.rs",
                    "#[test]\nfn t() {\n    include!(\"fixture.rs\");\n    include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/x.rs\"));\n}\n",
                ),
                ("src/fixture.rs", "fn f() {}\n"),
            ],
        );
        let c = run(&dir, &[("src/main.rs", false)], &["src/fixture.rs"]).unwrap();
        assert_eq!(c.mask(Path::new("src/fixture.rs")), Some(&FileMask::Test));

        let dir = tree(
            "bare_edges_shadowed",
            &[(
                "src/main.rs",
                "use x::test;\n#[test]\nfn t() {\n    include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/x.rs\"));\n}\n",
            )],
        );
        assert!(run(&dir, &[("src/main.rs", false)], &[]).is_err());
    }

    #[test]
    fn an_unreachable_file_never_honors_bare_test() {
        // Nothing shadows `test` anywhere the walk can see, but the file's
        // own crate root is invisible, so its bare `#[test]` stays scanned.
        let body = "#[test]\nfn p() {}\n#[cfg(test)]\nfn t() {}\n";
        let dir = tree(
            "standalone_bare",
            &[("src/lib.rs", ""), ("src/dead.rs", body)],
        );
        let c = run(&dir, &[("src/lib.rs", false)], &["src/dead.rs"]).unwrap();
        assert_eq!(
            c.mask(Path::new("src/dead.rs")).cloned(),
            production(&[(18, 40)])
        );
    }

    #[test]
    fn bare_test_functions_are_skipped_unless_something_can_shadow_test() {
        let body = "#[test]\nfn t() {}\nfn p() {}\n";
        let dir = tree("bare", &[("src/main.rs", body)]);
        let c = run(&dir, &[("src/main.rs", false)], &["src/main.rs"]).unwrap();
        assert_eq!(
            c.mask(Path::new("src/main.rs")).cloned(),
            production(&[(0, 17)])
        );

        let dir = tree(
            "bare_shadowed",
            &[
                (
                    "src/main.rs",
                    "include!(\"imports.rs\");\n#[test]\nfn t() {}\n",
                ),
                ("src/imports.rs", "use attributes::identity as test;\n"),
            ],
        );
        let c = run(&dir, &[("src/main.rs", false)], &["src/main.rs"]).unwrap();
        assert_eq!(c.mask(Path::new("src/main.rs")).cloned(), production(&[]));
        assert_eq!(c.notes.len(), 1);
    }

    #[test]
    fn ambiguous_module_file_is_refused_in_production() {
        let dir = tree(
            "ambiguous",
            &[
                ("src/lib.rs", "mod x;\n"),
                ("src/x.rs", ""),
                ("src/x/mod.rs", ""),
            ],
        );
        assert!(run(&dir, &[("src/lib.rs", false)], &[]).is_err());
    }

    #[test]
    fn production_parse_failure_is_refused_and_test_parse_failure_is_not() {
        let dir = tree(
            "parse",
            &[
                ("src/lib.rs", "#[cfg(test)]\nmod t;\n"),
                ("src/t.rs", "fn (\n"),
            ],
        );
        let c = run(&dir, &[("src/lib.rs", false)], &["src/t.rs"]).unwrap();
        assert_eq!(c.mask(Path::new("src/t.rs")), Some(&FileMask::Test));
        let bad = tree(
            "parse_prod",
            &[("src/lib.rs", "mod t;\n"), ("src/t.rs", "fn (\n")],
        );
        assert!(run(&bad, &[("src/lib.rs", false)], &[]).is_err());
    }
}
