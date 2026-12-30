# Convention gates

This page covers the brokkr.toml tables that configure `brokkr check`'s
source-convention phases, its rustdoc phase and its fixture-lint phase. The
convention phases are gremlins, header, textlint, script checks, manifest and
dependency rules. Each `##` section is one table, addressable by its name:
`brokkr man conventions script_check`. The rest of the schema is in
`brokkr man config`, and how each phase runs is in `brokkr man check`.

## gremlins

The `[gremlins]` section tunes the scan for banned Unicode (curly quotes,
dashes, the ellipsis, invisible characters) and the repair. Every `brokkr check`
rewrites what it has a replacement for, and these keys are the only way to opt
a file, a character or the project out. Omit the section to repair and scan
every default file with the built-in banned set. This example sets every key:

```toml
[gremlins]
disable = false                     # skip the phase entirely
exclude = ["docs/reference-manual", "vendor/upstream-docs"]
include = ["LICENSE", "**/*.txt"]   # scan beyond the built-in list
allow = ["U+2019"]                  # un-ban these codepoints
ban = ["U+2011"]                    # flag these codepoints
```

The keys:

- **`disable`** (default `false`): skip the whole gremlin phase, both the
  scan and the repair. Use it to drive a foreign checkout whose Unicode
  you don't want brokkr to police or edit.
- **`exclude`**: files and directories that both the scan and the repair skip.
  Use it for vendored material from an outside source that legitimately has
  typographic punctuation, BOMs and bidi marks. Entries are
  project-root-relative paths, matched by path prefix on the
  git-relative path: `docs/manual` covers `docs/manual/` and below, but not a
  sibling `docs/manual-extra`. brokkr rejects empty and absolute entries at
  parse time. `exclude` wins over `include` and over the built-in extension
  list. Write `vendor` to skip that directory. A leading `./` or any `..`
  component prevents a match, so both the scan and the fixer still visit
  those files. `brokkr check --audit` flags these spellings.
- **`include`** (default empty): globs, in the syntax of the path selectors
  section, naming files to scan beyond the built-in extension list. That list
  is `.rs`, `.toml`, `.md`, `.markdown`, `.js`, `.sh`, `.py`, `.yml` and
  `.yaml`, case-insensitive. Without `include`, brokkr doesn't scan an
  extensionless file such as `LICENSE`, or a file with any other extension.
  brokkr rejects an invalid glob at load time.
- **`allow`**: codepoints to remove from the built-in banned set. The scan
  skips them and the repair leaves them in place. For example, permit
  `U+2019` if a repo deliberately uses curly apostrophes.
- **`ban`**: codepoints to flag beyond the built-in set. This is
  **scan-only**: brokkr has no ASCII mapping for an arbitrary codepoint, so
  the repair doesn't rewrite them, and you fix them by hand.
  Use `U+000A` to flag line feeds or `U+000D` to flag carriage returns.
  If you ban both, a CRLF pair yields two findings at the same column.

The repair follows the scan, so it rewrites an included file too.
Name paths deliberately, never test fixtures that have typographic Unicode on
purpose. An included file gets the same byte scan and fix as any other, with
no check that it is text:

- A binary passes or fails on its bytes, and invalid UTF-8 is reported byte
  by byte.
- A selected symlink is read and rewritten through to its target, including
  outside the project. brokkr refuses a rewrite if the path or file changes
  after the read.
- A selected gitlink of an initialized submodule fails the phase as
  unreadable. Devices and other special files also fail. A link to
  `/dev/null` supplies empty input.

A broad glob such as `**` pulls in lockfiles and data, and the scan cost grows
with it.

The fixer preserves existing trailing spaces and tabs. It trims whitespace
exposed by a replacement or deletion. Replacing a Unicode line or paragraph
separator inserts CRLF if every existing line feed follows a carriage return
and the file has at least one line feed. In other files it inserts LF.

If a later file fails to read or rewrite, brokkr reports the files it already
rewrote before returning the error.

An `allow` or `ban` entry is a `U+XXXX` codepoint string, with a
case-insensitive `U+` prefix and 1 to 6 hex digits. It can also be an
inclusive range, `U+AAAA..U+BBBB` or `U+AAAA..=U+BBBB`. A range bans a whole
block in one entry: `ban = ["U+0400..U+04FF"]` bans Cyrillic. brokkr rejects
a bad token or a reversed range at parse time. An `allow` entry takes priority
when the same codepoint also matches `ban`. The `U+XXXX` form keeps
`brokkr.toml` free of literal gremlin characters, including invisible ones.

brokkr reads files as bytes. A scanned file that isn't valid UTF-8, such as a
Latin-1 `.md` whose raw 0xA0 is an NBSP, reports each invalid byte as
`byte 0xNN INVALID UTF-8` at its own line and column. The repair leaves
such a file untouched, since rewriting it would mean guessing its encoding.

An unreadable file fails the phase, which names the file. The same holds
for the header, textlint and manifest phases. Convention reads have a
128 MiB per-file limit. Textlint applies its own lower limits.

## Path selectors

The header, textlint, manifest and gremlin `include` keys share one glob
syntax. Globs match project-root-relative paths in the check's snapshot of
tracked and untracked-not-ignored files. `**` crosses directory separators,
and `*` stays within one path component. brokkr accepts syntactically valid
globs even when they cannot match a project-relative path.

A dead selector doesn't fail or warn in an ordinary check. That covers a glob
that selects nothing, and an exclusion that excuses everything its selector
picked. An exclusion may reserve a path that is absent today, and user-wide
rules name paths that most projects don't contain. `brokkr check --audit`
reports dead selectors for every key below and for `[gremlins].exclude`,
without running anything else (see `brokkr man check audit`). A
`[[textlint]]` rule can opt in to failing on its own dead scope with
`require_live_paths`.

Each path's first use establishes its presence and target for the check.
Tracked paths missing from the working tree and dangling symlinks keep no
selector live. A path whose presence can't be determined yields an error.

Convention scans share the bytes they read for a file, including through
hard links. When brokkr needs to reread a file, it checks for changes
against its earlier observation. A successful gremlin repair updates the
observation for later scans.

A toolchain pin or Cargo config that brokkr itself edits for the run is
scanned as the project has it (see `brokkr man config disable_toolchain`).

The selectors and what each does:

| Selector | Effect |
| --- | --- |
| `[header].paths`, `[header].exempt` | Select files for the header check, then excuse matching selected files. |
| `[[textlint]].paths`, `[[textlint]].exclude` | Select files for each rule, then excuse matching files from that rule. |
| `[manifest].paths`, `[manifest].exclude` | Select manifests for all enabled checks (default `**/Cargo.toml`), then excuse matching manifests from all checks. |
| `[manifest].shape_exclude` | Skip structural and target-shape checks for matching included manifests; dependency-content checks still run. |
| `[gremlins].include` | Add matching files to the gremlin scan beyond the built-in extension list. A glob counts as matching even when the extension list already covers its files or `[gremlins].exclude` removes them. |

`[gremlins].exclude` is a path-prefix list, not a glob selector; the
gremlins section states its path rules. The audit judges its entries against
the built-in extension list plus `include`.

## header

The `[header]` section turns on the header phase, which checks that each
selected file contains the configured `pattern`. brokkr expands `{year}` in
the pattern to the current UTC year, and missing text or a stale year fails.
brokkr searches for the pattern as a byte substring anywhere in the file and
doesn't check its position. The section is absent by default.

This example requires a copyright line in every crate source file except
examples and one vendored tree:

```toml
[header]
paths = ["crates/**/*.rs"]
pattern = "Copyright (C) 2015-{year}"
exempt = ["**/examples/**", "**/core/rust/**"]
```

`paths` and `exempt` follow the path selectors section. The byte search also
works on files that aren't valid UTF-8, so brokkr judges them on their
content rather than skipping them. brokkr takes the current year from Unix
time, with no date-crate dependency.

## textlint

The `[[textlint]]` array declares rules that forbid a regex on a line, the
textlint phase. It is the generic engine behind grep-style convention hooks.
Each entry scans the files matching `paths`, and a line matching `pattern` is
a violation. The array is empty by default.

This example declares three rules of increasing scope control:

```toml
[[textlint]]
name = "no-todo-macro"
pattern = "todo!\\("
paths = ["crates/**/*.rs"]
message = "finish or file an issue instead of todo!()"

[[textlint]]
name = "anyhow-import-context-only"
pattern = '^\s*use anyhow::'
paths = ["crates/**/*.rs"]
exclude = ["**/*ANYHOW*", "**/anyhow_style_guide*"]  # docs that demo it
except = ['^\s*use anyhow::Context;\s*(//.*)?$']     # the allowed form
message = "only `use anyhow::Context;` is allowed; fully-qualify the rest"

[[textlint]]
name = "no-tokio-spawn-in-adapters"
pattern = 'tokio::spawn\('
paths = ["crates/adapters/**/*.rs"]
exclude = ["**/tests/**"]
skip_after = '^#\[cfg\(test\)\]'   # ignore everything after the test module
message = "adapters must use get_runtime().spawn()"
```

Every rule has four fields:

- **`name`**: the rule's label in violation output
- **`pattern`**: a linear-time `regex`; a match is a violation
- **`paths`**: the files the rule scans, per the path selectors section
- **`message`**: the text shown with each violation

The optional modifiers are bounded. `exclude` follows the path selectors
section; the rest are local to the rule:

- **`exclude`**: files excused after `paths`, such as docs that deliberately
  show the forbidden pattern, or `tests/` trees.
- **`allow_marker`**: a line containing this literal is skipped, such as an
  author's `// allow-...` comment. `allow_marker_above = N` also skips a
  line when the marker is on one of the N lines above it; 0 means the same
  line only. Use it for markers that a wrapped construct pushes off the
  offending line. An empty marker matches every line.
- **`only_if_file_matches`**: a regex; the rule fires only in files where
  some line matches it. This is a cheap stand-in for import awareness: flag a
  bare `Instant::now()` only where the file imports `Instant`. Set
  `only_if_file_matches_above = true` to require the precondition at or above
  each match, so a later line can't arm an earlier match.
- **`region`**: `code`, `string` or `comment`. It scopes
  where `pattern` may match: `code` never flags a pattern quoted in a comment
  or string, and `string` targets message text, such as a `", got"` phrasing
  rule. brokkr tokenizes with the rustc tokenizer as `ra-ap-rustc_lexer`
  publishes it, so current literal forms such as raw C strings split
  correctly. Because the tokens are Rust's, every effective `paths` glob,
  presets included, must end in the literal `.rs`; brokkr refuses the rule
  at load otherwise. `src/**`, `*.ts` and `*.{rs,ts}` are all refused.
  To lint other file types by token, use a `[[script_check]]`. Markers,
  `except` and reporting use the full line.
- **`join_wrapped_use`**: when `true`, brokkr matches `pattern` against whole
  `use ...;` statements. It first reconstructs a rustfmt-wrapped import onto
  one line, with comments stripped, so `use tracing::.*warn` catches a
  multi-line `use` block. brokkr reports the violation at the `use` line, and
  `allow_marker` matches on any physical line of the statement. The
  statement must finish on or before the `skip_after` boundary. The
  lexer also sees import-shaped macro input. Its `paths` globs must end in
  `.rs`, as for `region`.
- **`multiline`**: when `true`, brokkr matches `pattern` against the whole
  file instead of each line, so a pattern can span a rustfmt-wrapped call.
  The multiline section below has the rules.
- **`except`**: regexes; a line matching any of them is exempt. Use it to
  allow one specific form of an otherwise forbidden pattern. For
  `join_wrapped_use`, the exception reads the same reconstructed import
  that `pattern` sees.
- **`in_toml_section`**: only consider lines while the last-seen `[section]`
  header equals this value. Match the header's spelling inside the brackets,
  including any quotes around keys.
- **`table_row_only`**: only consider lines whose first non-whitespace
  character is `|`. This includes lines in fenced examples and skips table
  rows without a leading pipe.
- **`skip_after`**: a regex; once a line in a file matches it, every
  *following* line in that file is exempt, though brokkr still checks the
  matching line itself. Use `skip_after = '^#\[cfg\(test\)\]'` to stop a rule
  firing inside the test module. It is a textual cut; `test_code` is the
  structural one.
- **`test_code`**: `"include"` (the default), `"skip"` or `"only"`. It
  scopes `pattern` to production code or to test code, as the test_code
  section describes. It composes with `region` and can't be combined with
  `join_wrapped_use`. `skip_test = true` reads as `test_code = "skip"` and
  `skip_test = false` as `"include"`; one table may not set both keys.
- **`must_scan`**: exact project-relative paths this rule must actually scan.
  A listed path the rule didn't scan is a violation at `path:0`; the
  conditions follow this list.
- **`require_live_paths`**: when `true`, the rule's dead scope fails the
  textlint phase instead of being an audit finding only; the conditions
  follow this list. It is off by default. A preset may set it, and a rule may
  set it back to `false`.

`join_wrapped_use` scans reconstructed imports. Use representative
violating inputs to check that `except` leaves the imports you want to forbid.

Each `must_scan` path must be a present, readable text file selected by
`paths` and not `exclude`, with at least one eligible line. An eligible line
meets every condition:

- It isn't cut off by `skip_after`.
- It satisfies `only_if_file_matches`, at or above the line when positional.
- It satisfies any table-row or section filter.
- It holds non-blank text in the requested `region`.
- Under `test_code` in a `.rs` file, it holds code in scope, not only a
  comment beside it. Any other file admits on non-blank content under
  `"skip"`, and never under `"only"`.

`must_scan` guards against a rule whose scope has silently stopped covering
the files it was written for. It is a sentinel, not proof that every byte of
the file was covered.

Under `require_live_paths`, every `paths` glob must select a present file.
brokkr judges each glob alone, so a live sibling can't hide a dead one.
`exclude`, all its globs together, must leave at least one of the files
`paths` selects. Each failure is a violation of the rule, printed as
`[name] require_live_paths: ...` with no file or line. A dead `exclude` glob
stays legal, since an exclusion may reserve a path that is absent today, and
the audit keeps reporting it.

`require_live_paths` judges by path, like the audit. A rule whose selected
files are all binary, refused by `only_if_file_matches`, or emptied by
`test_code` still passes; `must_scan` is the guard for files that must
actually be scanned.

A rule matches one physical line at a time unless it sets
`join_wrapped_use`, which matches reconstructed `use` statements, or
`multiline`. Either way a CRLF file reads like an LF one: the line pass
drops a line's trailing `\r`, and a lone `\r` is text, not a line break.

### multiline

A `multiline = true` rule matches `pattern` against the whole file, so `\s`
and a negated class such as `[^)]` cross line breaks:

```toml
[[textlint]]
name = "no-io-error-restringing"
pattern = '\bio::Error::new\(\s*\w+\.kind\(\)\s*,\s*(?:\w+\.to_string\(\)|format!)'
paths = ["crates/**/*.rs"]
region = "code"
multiline = true
message = "wrap the io::Error instead of rebuilding it from its kind and text"
```

The file reads with every CRLF folded to LF, and an explicit `\n` matches in
either kind of file. A lone `\r` stays text, as it is for the line pass.
By default `^` and `$` mean line start and end and `.` doesn't cross a
line. These are regex flag defaults, so a pattern can override them inline:
`(?s:.)` crosses lines, `(?-m:^)` means the file's start, and `(?R:...)`
treats a lone `\r` as a line break inside the group.

brokkr reports each match at the line of its first non-whitespace
character, so a leading `\s*` that starts on a blank line above still
points at the code. A match holding only whitespace, or nothing (`^$`), is
dropped. Matches are the regex's own leftmost-first, non-overlapping ones:
a dropped match still consumed its text, so one alternative that matches
blank text can hide another.

The match's **span** runs from the line of its first non-whitespace
character to the line of its last. Its gates read the span:

- `allow_marker` suppresses it when the marker is on any span line, or in
  the `allow_marker_above` window above the first.
- `except` suppresses it when any span line matches.
- Above windows count from the first span line, below windows from the last.
- `only_if_file_matches_above` is judged at the first span line.

So a marker on a closing `);` counts only when the pattern reaches that
line.

`region` and `test_code` scope a multiline rule differently:

- `region` blanks out-of-region text to spaces, as the line pass does, so
  `\s` crosses a comment between tokens. Two literals a `string` rule sees
  can be joined across the code between them the same way.
- `test_code` and `skip_after` bound what a match may consume: no match
  crosses hidden test code or runs past the `skip_after` cut (the boundary
  line itself stays in scope). Assertions such as `^`, `\b` and `\z` still
  read the text beside the bound, so a match after a hidden item starts on
  its true line. That text is region-projected: under `region`, a blanked
  neighbour reads as a space.

`multiline` can't be combined with `join_wrapped_use`, `table_row_only` or
`in_toml_section`, which judge one line or statement; brokkr refuses that
at load. `must_scan` admits a file per line, as for any rule.

One regex search is linear in the text it searches. Iterating multiline
matches can rescan the remaining text after each hit. Each rule has a search
time budget per file for the searches after the first in each eligible span.
Exhaustion makes the scan incomplete. A line rule searches once per line.

brokkr decodes a matched file that isn't valid UTF-8 lossily and scans it.
ASCII, which patterns are written against, survives verbatim, and an invalid
byte becomes U+FFFD. The exception is `test_code`: a Rust file the classifier
reaches in production context must be valid UTF-8 to parse, so an invalid one
refuses the classification instead.

brokkr skips a *binary* file, one with a NUL in its first 8000 bytes, which
is git's heuristic. A broad `paths` glob legitimately sweeps in images and
archives, where a line pattern means nothing.

### test_code

The `test_code` key scopes a textlint rule to production code or to test
code in `.rs` files. This example declares one rule of each kind:

```toml
[[textlint]]
name = "no-private-epsilon"
pattern = '[0-9.][eE]-[0-9]'
paths = ["crates/strategy/src/**/*.rs"]
exclude = ["crates/strategy/src/tolerance.rs"]
region = "code"
test_code = "skip"
allow_marker = "// epsilon-ok:"
must_scan = ["crates/strategy/src/fill/sorting.rs"]
message = "name a tolerance-module constant instead of a private epsilon"

[[textlint]]
name = "test-data-paths-via-common"
pattern = '\bdata/'
paths = ["src/**/*.rs", "tests/**/*.rs"]
exclude = ["tests/common/**"]
region = "string"
test_code = "only"
message = "resolve datasets through tests/common, not a data/ literal"
```

`test_code = "skip"` hides every byte that brokkr's test-code classifier
proves absent from every non-test build, before matching `pattern`.
`test_code = "only"` is its complement, for code that exists for tests. It
hides every other byte, and also what is proven absent from test builds as
well, as described below. The line pass blanks hidden bytes; a `multiline`
rule can't consume them instead (the multiline section). `allow_marker`,
`except` and the context windows still read the raw physical line.

The classifier needs a Cargo workspace. Its roots are every workspace target
from `cargo metadata --no-deps`, with integration-test targets as test roots
and every other kind as production roots. The classifier runs only when some
rule with a `test_code` scope selects a Git-visible `.rs` file. A
user-wide scoped rule costs nothing in a tree with no Rust to scan.

`"skip"` skips three kinds of code:

- Files reached only through test contexts: `#[cfg(test)] mod x;` and
  everything below it, `#[path]` targets of such declarations, and
  integration-test targets. Modules resolve with rustc's directory rules, and
  `#[path]` is followed plainly or under `cfg_attr`. A file isn't classified
  by its name: a production file called `tests.rs` stays covered.
- Items, statements, fields, arms, generic parameters and arguments whose
  `cfg` is false whenever `test` is false, including cfgs introduced by
  `cfg_attr`. The proof uses three-valued logic
  with every other cfg atom unknown, so `cfg(all(test, feature = "x"))` is
  skipped and `cfg(any(test, feature = "x"))` isn't.
- Free functions with a bare `#[test]` (single segment, no arguments), with
  everything they declare or include.

The bare `#[test]` rule applies when no reachable source in its target
crate can shadow the builtin attribute. A shadowing site is a `use` binding
`test` or a `#[macro_use] extern crate` that can import it. brokkr considers
conditional attributes and import-shaped macro input. It scans ambiguous
functions as production for `"skip"` and reports the sites. Other target
crates resolve their own attributes. A glob-imported `test` that collides
with the builtin is an ambiguity error in rustc.

A file reached in several contexts keeps a byte skipped only when every
production occurrence skips it. A file nothing reaches, or one the tripwire
hands back, is scanned as production with only its own `cfg` masks applied.
Its bare `#[test]` functions stay scanned, since its crate root, where a
shadowing `#[macro_use]` could sit, is out of sight.

The classification is scoped to the **unexpanded source model**. Macro
expansion and generated source are outside it, for module edges and for
skipped spans alike:

- Macro input is opaque. A `#[cfg(test)]` inside a `macro_rules!` body or a
  macro call proves nothing, and that code is scanned. brokkr reads macro
  input only in the loud direction: for literal `include!`s, shadowing
  imports and the tripwire.
- Attribute macros may rewrite the cfg attributes inside their input, and
  derives may emit code no source scan sees.
- brokkr accepts `include!(concat!(env!("OUT_DIR"), ...))` as generated
  source without following it.

brokkr follows literal `include!`s, including ones inside macro input. It
resolves source paths inside the checkout and reuses each path observation
throughout classification. Lint matches use the bytes that supplied their
masks.

The classifier refuses rather than guess, naming each site, and the textlint
phase fails with that refusal. It refuses when a production context holds any
of these:

- any other computed `include!`
- a node `syn` keeps verbatim
- an inline module with a `cfg_attr` path
- a module with both `x.rs` and `x/mod.rs`
- a reachable file that doesn't parse

In a test-only inline module, brokkr looks for child files in every directory
a test build may select. A `cfg_attr` path that `test` settles is followed or
dropped. With an unknown guard such as `unix`, or a plain and a conditional
path together, brokkr follows each candidate. A file in any of them counts as
test code, so an `"only"` rule can report one that this host doesn't build.

An unreadable or out-of-checkout edge also refuses classification.
Traversal has limits on source bytes, path observations, edge visits and
source nesting. When a standalone file cannot parse, `"skip"` scans it as
production. An `"only"` rule whose selected file needs an unavailable parse
reports that file and the cause.

A workspace-wide refusal withholds the Rust files of each `test_code` rule.
brokkr scans every other pair and reports its findings ahead of the
refusal, including `require_live_paths` findings and `must_scan` paths
outside the Git file list or rule selectors. The same holds when the classification
can't run at all, such as `cargo metadata` failing: the phase fails with that
error, not a generic failure.

The classifier also runs a tripwire, as detection rather than proof. brokkr
hands a file the walk calls test-only back to production when production
macro input names it. brokkr warns if at least one `"skip"` or `"only"` rule
selects the file after applying its `paths` and `exclude` globs.
A name is a `mod NAME` inside macro tokens, or a path-shaped string literal
whose components are a suffix of the file's path. A string literal is
path-shaped when it contains `/` or ends in `.rs`.

`"only"` selects exactly what `"skip"` skips, less code that no test build
contains. A byte stays selected when some occurrence of its file doesn't
prove it absent from test builds. That proof evaluates `cfg` with `test` true
and every other atom unknown, and also reads the `cfg` a `cfg_attr`
introduces. So `#[cfg(not(test))]` inside a test module, `#[cfg(any())]`, and
a module declared at such a position are dropped. brokkr doesn't track
correlations between atoms: `#[cfg(feature = "x")] #[cfg(not(feature =
"x"))]` is impossible but stays selected.

The exclusive definition has these consequences:

- Shipping code is never test code, even when an integration test also
  includes it by `#[path]`. A rule meant for both uses the default
  `include`.
- `#[cfg(any(test, feature = "x"))]` helpers ship under a feature, so they
  are production and not selected.
- Test code the source model can't see, inside macro input or generated by a
  macro, isn't selected; nor is any file that isn't Rust.
- A file nothing reaches, or one the tripwire hands back, has only its own
  `#[cfg(test)]` spans selected.

When something could shadow the builtin `#[test]`, `"skip"` scans a bare
`#[test]` function as production, which errs toward scanning. For `"only"`
the same doubt would drop the function silently. So the classifier also
classifies as if every bare `#[test]` were the builtin. An `"only"` rule that
selects a file whose selection differs between the two readings refuses,
naming the files and the shadowing sites.

That refusal withholds only those (rule, file) pairs. The classification
stands for every other rule and file, which brokkr scans and reports ahead of
the refusal. brokkr doesn't refuse a file that an independent proof settles
either way, such as production code also reached through a bare test
function.

## textlint_preset

A `[textlint_preset.NAME]` table is a named bundle of textlint scope and
predicate fields that rules pull in with `preset`. Use it for a family of
rules that differ only in `pattern` and `message` but share a long `exclude`
list, the shape a ported hook suite converges on. The preset single-sources
the scope, so adding one exempt file is a one-line edit, not the same edit in
every rule of the family.

This example shares one scope between two rules, and the second rule adds an
exclusion of its own:

```toml
[textlint_preset.dst-scope]
paths = ["crates/*/src/**/*.rs"]
exclude = [
    "crates/adapters/**", "crates/backtest/**", "crates/pyo3/**",
    "**/tests/**", "**/*_test.rs",
]
region = "code"
skip_after = '^\s*#\[cfg\((all\()?test'
allow_marker = "dst-ok"

[[textlint]]
name = "dst-no-wallclock-qualified"
preset = "dst-scope"
pattern = 'std::time::Instant::now\(\)|chrono::Utc::now\(\)'
message = "route through a DST seam"

[[textlint]]
name = "dst-tcp-seam-qualified"
preset = "dst-scope"
pattern = 'tokio::net::TcpStream::connect\b'
exclude = ["crates/network/src/net.rs"]   # appended to the preset's list
message = "route through nautilus_network::net"
```

A preset may set any `[[textlint]]` field except `name`, `pattern` and
`message`, the three that identify one rule. An unknown or misspelled field
in a project preset is a load-time error, even if no rule uses the preset. A
project preset that **no rule references** is also a load-time error: brokkr
rejects dead config that would load clean, so define a preset only where a
rule draws on it. The exception is a preset defined only in the user-wide
file: brokkr drops it unvalidated and silently when no composed rule
references it (see the user-wide layer in `brokkr.toml.md`).

brokkr merges a preset into a rule by these rules:

- **Nearest value wins.** brokkr keeps a field the rule sets itself, even one
  set back to its own default: `join_wrapped_use = false` beats a preset's
  `true`. The merge works on raw TOML before deserialization, so "set to
  false" and "absent" stay distinguishable.
- **`paths`, `exclude` and `except` concatenate**, preset entries first, so a
  rule *adds* to a shared list instead of replacing it. Narrow a preset's
  `paths` with the rule's own `exclude`.
  Existing precedence treats a non-array preset value as a fallback. An
  array that takes precedence can discard that value before deserialization.
- **A list of presets** (`preset = ["rust-src", "dst-markers"]`) applies left
  to right under the same rule. For a scalar, the rule's own value wins, then
  the first-listed preset, and so on. For a list, the entries concatenate in
  declaration order: `preset = ["a", "b"]` gives `a`'s entries, then `b`'s,
  then the rule's own. Lists and scalars agree that the earlier-listed source
  wins.

brokkr resolves presets entirely at parse time. The check phases see ordinary
fully resolved rules and have no notion of a preset.

## script_check

The `[[script_check]]` array runs commands and asserts their output, the
script-check phase. It is the escape hatch for gates brokkr's native phases
can't express, such as semantic analysers or external formatter conventions.
Each entry runs `command` through `sh -c`. The shell must exit normally
and the selected output must match `expect`. brokkr accepts any numeric
exit code. If a signal kills the shell, the entry fails.

An entry can't run `cargo` or `rustc`, and it can't write files unless it sets
`writes = true`. The commands and writes sections have the rules.

brokkr keeps at most 1 MiB per output stream. For each selected stream,
brokkr must reach end of file within the drain grace and retain the full
output. On failure, brokkr shows the captured output and marks any capture
loss in either stream.

This example sets every key, with each key's values and default in its
comment:

```toml
[[script_check]]
name    = "docs-conventions"
command = "bash .pre-commit-hooks/check_docs_conventions.sh"
expect  = "All documentation conventions are valid"
match   = "last-line"   # exact | last-line | contains
stream  = "stdout"      # stdout | stderr | both
stage   = "pre-clippy"  # pre-clippy | pre-test | post-test | background
diagnostics = "opaque"  # opaque | rustc
when    = "always"      # off | gate | always
note    = "notice:"     # line prefix echoed on a pass, default none
writes  = false         # true lets the command write files
needs_lock = false      # true keeps it under the lock, default varies
```

The keys:

- **`name`**: the label shown when the entry **fails**
  (`beta: stdout did not match "ok"`), or ahead of a passing entry's `note`
  lines.
- **`command`**: run as `sh -c "COMMAND"` with the code tree as the working
  directory, so pipes, redirects and environment expansion work. See the
  commands section for what it can't run.
- **`expect`**: the success sentinel. Keep it ASCII: a non-ASCII sentinel,
  such as a check mark, would trip the gremlin scan on `brokkr.toml` itself.
- **`match`**: `exact` (the whole trimmed output equals `expect`),
  `last-line` (the last non-empty line equals `expect`; the default), or
  `contains` (substring).
- **`stream`**: `stdout` (the default), `stderr` or `both`.
- **`stage`**: where in the check pipeline the entry runs; see the stage
  section.
- **`diagnostics`**: the output shape a **failure** is rendered against; see
  the diagnostics section.
- **`when`**: which runs the entry is part of; see the when section.
- **`note`**: a line prefix for the script's pass-time disclosures; see the
  note section.
- **`writes`** (default `false`): whether the command may write files; see
  the writes section.
- **`needs_lock`** (default `false` for a read-only `pre-clippy` entry, `true`
  for any other): whether the entry runs only under the brokkr lock; see the
  needs_lock section.

`stream = "both"` concatenates the separately captured streams: stdout, a
newline, then stderr. It can't preserve their original write order. `exact`
compares the full combined text after trimming, so it can match a stderr-only
sentinel or an expected value containing both streams. `last-line` uses the
last non-empty line of the concatenation, which comes from stderr whenever
stderr has a non-empty line. If the sentinel must follow actual print order,
redirect both streams into one in the command, for example with `2>&1`, and
select that stream.

A passing stage reports once, not one line per entry. For `pre-clippy` that
is `script-check (N checks)` on the conventions line; a later stage prints
its own `script-check: ok (N checks)` line. A passing gate's name gives you
nothing to act on, while the count still says which corpus passed. A stage
with some failures prints `script-check: M of N ok` above the failure block.

When the shell exits, brokkr waits for the output to settle, then kills what
is left in the entry's process group. After an entry that ran without the lock
it ends everything the entry started, in whatever group. If it can't, the
entry's answer doesn't count and the run waits for the lock.

### commands

A script check has to stay cheap, so its `command` can't run `cargo` or
`rustc`. brokkr refuses the config at load, names the entry and points at what
runs that work instead:

| Command | Use instead |
| --- | --- |
| `cargo doc` | The `[rustdoc]` table |
| `cargo build`, `check`, `clippy`, `test`, `nextest` | A `[[check]]` or `[[lint_sweep]]` entry (`brokkr man sweeps`) |
| `cargo tree`, `cargo metadata` | A `[[dependency_rule]]` entry |
| Anything else, such as `cargo miri` | `brokkr lock run -- COMMAND`, run by itself |

brokkr looks for the name where the shell would run it:

- in each command of a list, a pipeline, a subshell or a `$(...)`
- after assignments, and after `env`, `command`, `exec`, `nohup`, `nice`,
  `time`, `timeout` and `rustup run TOOLCHAIN`
- inside `sh -c`, and the same for `bash`, `dash`, `ksh` and `zsh`
- written with a path, such as `~/.cargo/bin/cargo`

A name the shell only reads passes: a `grep` pattern, a file name, quoted text
or `command -v cargo`. So do other programs, `rustdoc` and `cargo-deny`
included. brokkr doesn't guess: a command line with a `case`, a function, a
here-document or an option it doesn't know passes too.

brokkr doesn't read the script files a command runs. The writes section says
what stops a build there.

### writes

A script check can't write files unless it sets `writes = true`. The kernel
enforces it, for the command and everything the command starts, at every
stage and with `--script`. The entry sees the whole file system read-only.
Creating, changing, renaming or removing a file, or changing its mode, owner
or times, fails with `Read-only file system`.

This entry clears a scratch directory, so it has to opt in:

```toml
[[script_check]]
name = "clear-test-scratch"
command = "python3 scripts/clear_scratch.py"
expect = "scratch is empty"
stage = "pre-test"
writes = true
```

What a read-only entry can still do, and what it can't:

- **Output** works: stdout, stderr, pipes between commands, and `/dev/null`.
- **Reading** works, Git queries included. Git skips refreshing its index, and
  Python skips its bytecode cache.
- **Temporary files** don't work, wherever `TMPDIR` points. `mktemp`, Python's
  `tempfile` and `multiprocessing`, a `sort` too large for memory and a large
  bash here-document all need one. brokkr offers no scratch directory instead:
  a script that needs one sets `writes = true`.
- **Standard input** is empty, and no other descriptor of brokkr's is open.
  A make jobserver isn't passed on.
- **Other owners** show as `nobody` and `nogroup`. A script that checks who
  owns a file sees only your own user and group.
- **Privileges** can't be gained: `sudo` and other setuid programs don't work.
- **A cargo build** started from a script file fails, because cargo can't open
  its build directory. `cargo metadata` works only when it has nothing to
  download and no `Cargo.lock` to update.

A refused write is the command's own error. It doesn't fail the entry by
itself: a script that prints its sentinel anyway still passes. Let the sentinel
depend on every step.

The restriction needs Linux 5.12 and unprivileged user namespaces. The next
section says what happens where the kernel refuses it.

The restriction covers what the command writes itself. It doesn't stop a
running daemon the command asks to write, a lock the command takes on a file
it reads, or a process that leaves the entry's process group and keeps
reading.

`writes = true` doesn't allow `cargo` or `rustc`.

### sandboxes

A sandbox around brokkr, such as the one codex runs its commands in, can
refuse the read-only file system view. A read-only entry then runs under a
Landlock ruleset and a system call filter instead. They refuse the same
writes. This needs Linux 6.2, on x86-64 or AArch64.

A script can notice these differences under the fallback:

- A file it may not open for writing fails with `Permission denied`, not
  `Read-only file system`.
- Files show their real owners.
- It can't write to a named pipe in the tree, or to a device other than
  `/dev/null`, `/dev/zero`, `/dev/full` and `/dev/tty`.
- Reading a file can update its access time.

The check names the entries that ran this way. A pass counts in an ordinary
check. Under a profile that certifies `complete` it leaves the check
`incomplete`, since a certificate stands for the environment the gate was
written for. A failure is a failure either way.

Where the kernel refuses the fallback too, brokkr doesn't run the entry. It
never runs the entry unrestricted. The check carries on through its other
phases and ends `incomplete` with exit 11, never as a pass (`brokkr man check
exit-codes`).

The sandbox is the cause of an entry that didn't run, not the project. Don't
edit `brokkr.toml` for it, and don't run the script or its work another way.
If you are an agent, stop and tell the user which script checks could not run.

### needs_lock

The `needs_lock` key says whether an entry has to run under the brokkr lock.
When a check would have to wait for the lock, brokkr first runs what doesn't
need it (`brokkr man check lock-wait`):

- `brokkr check --script NAME` is answered there, pass or fail, if no entry it
  names needs the lock. That holds at every `stage`.
- In an ordinary check, a `pre-clippy` entry that doesn't need the lock can end
  the check there with a failure. After a pass it runs again under the lock.
  Entries of the other stages always wait.

An entry that doesn't need the lock promises that its pass or failure is valid
under these conditions:

- Other builds, tests and benchmarks run beside it, also in the same checkout.
- The entries before it didn't run.
- It runs more than once. brokkr can stop it after 10s and start over under the
  lock.
- brokkr's own `.brokkr/` directory and `BROKKR_` variables differ. The entry
  must not depend on them.

Without the key, only a read-only `pre-clippy` entry makes that promise. Set
`needs_lock = false` on an entry of another stage that reads nothing but the
project's own files, such as this link checker:

```toml
[[script_check]]
name = "doc-links"
command = "python3 scripts/check_doc_links.py"
expect = "links ok"
stage = "background"
needs_lock = false
```

An entry that reads built binaries or test output needs the lock, since another
command can be rewriting them. So does one that shares a service with the
tests. Set `needs_lock = true` on such an entry if it is read-only and
`pre-clippy`. At any other stage that's the default.

An entry with `writes = true` always needs the lock, so brokkr refuses the
config if it also sets `needs_lock = false`.

### when

The `when` key decides which runs a script check is part of. It uses the
same vocabulary as `[member_check]` and `[[fixture_lint]]`:

| `when` | Runs |
| --- | --- |
| `always` (default) | In every `brokkr check` that runs the `script_check` phase |
| `gate` | Only under a `certifies = "complete"` profile (`--gate`, or a complete `--profile` or `default_profile`) |
| `off` | Never in a plain check |

The defaults differ on purpose. A `[[script_check]]` entry without `when`
runs everywhere, and `[[lint_sweep]]` (`brokkr man sweeps`) also defaults to
`always`. `[member_check]` and `[[fixture_lint]]` are expensive by nature and
default to gate-only.

Use `gate` for an expensive check, such as a full documentation site build,
that belongs in the pre-landing run and not the edit loop. It avoids a
`skip_phases` profile, which would also drop the cheap phases. `when` is
orthogonal to `stage`, so a gate-only entry may sit at any stage, and
`background` suits a slow one.

`brokkr check --script NAME` runs the named entry whatever its `when`. It is
an explicit request, and the way to try a gate-only check without running the
gate. Set `off` and use `--script` for a check you run only on demand. A
profile's `skip_phases = ["script_check"]` still drops every entry whatever
its `when`, and a complete profile can't skip phases.

brokkr doesn't count an entry its `when` leaves out on the stage's
`script-check (N checks)` line. The run log names the entries left out, for
example `script-check: 1 gate-only check not run, no complete claim: site`.
The console stays quiet, since that line would be noise on every edit-loop
run.

A `gate` entry defined in the project's own config, its `brokkr.toml` or an
include, is a **load error** when no `[test.profiles.*]` declares `certifies =
"complete"`. Add a complete profile, or set `when = "off"` and run it on
demand with `--script`. To change an include's entry, repeat the whole entry
under the same name. brokkr replaces the included entry in full.

Entries from the user-wide config are exempt from that load error. That file
reaches every project, including trees without a `brokkr.toml`. Such an
entry runs under a complete claim. Other runs log it as not run. In a
project without a complete profile, `brokkr check --audit` reports the
entry as a finding (see `brokkr man check audit`).

### note

The `note` key lets a passing script check report what it skipped. A passing
entry prints nothing of its own, so a script that passes while skipping an
optional part, such as a cross-check whose tool isn't installed, looks the
same as one that ran it. When the entry **passes**, brokkr prints each
captured line that starts with the prefix, after leading whitespace, as
`script-check: NAME: LINE`. stdout's lines come before stderr's, whatever
`stream` says.

A note never changes the verdict, and the stage's count line is unchanged. A
failing entry prints its whole output anyway.

brokkr shows at most five note lines per entry, then
`and N more note line(s)`. For each shown line, brokkr does the following:

- strips terminal escapes and control characters
- redacts recognized credential forms and the current home path, when it
  is absolute and UTF-8
- clips it to 240 characters

If capture is incomplete, brokkr scans only complete retained lines from
that stream and reports that some output went unscanned.

Notes print as each entry finishes, so under `pre-clippy` they come before
the conventions line. A `--script` run that brokkr answers without the lock
prints them together at the end. A `background` stage prints its notes when it is
joined, and not at all if the run was interrupted. A blank or multi-line
prefix is a load error. The absence of a note is the script's silence, not
proof the optional part ran.

### diagnostics

The `diagnostics` key declares what a script check's output looks like, so
brokkr can render a failure down to the part worth reading. The same pass
rule applies to both views.

| `diagnostics` | Failure shows |
| --- | --- |
| `opaque` (default) | Both captured streams, with recognized credentials and the current absolute home path redacted for display |
| `rustc` | Every `error:` / `error[CODE]:` block, then a line counting the warnings not shown |

Both views redact the following:

- recognized credential fields and credential flags
- URL user information and credential query parameters
- bearer and basic values
- the current `HOME` path, when it is absolute and UTF-8

Redaction affects display only; the check still matches the original
captured streams. Neither value caps by line or block count.

The only narrowing `rustc` performs is by diagnostic level, which is a claim
about what you need. The warning count says that brokkr chose the omission,
so a `warning:`-shaped cause reads as withheld rather than absent.

Set `rustc` on a command that prints diagnostics in rustc's shape, such as an
analyser that copies it. Use it where the errors that fail the entry come
mixed with warnings that don't.

Only `error` and `warning` at **column zero** open a block. A column-zero
`note:` doesn't, so rustc's trailing notes stay attached to the diagnostic
they explain instead of outnumbering it. Indented source context quoting the
word can't forge a block.

An entry that declares `rustc` but fails with no `error` block falls back to
the `opaque` view. A gate can fail because its sentinel never appeared at
all, and that failure's evidence is the output.

Leave `diagnostics` off for a bespoke analyser. The default exists for a tool
free to print the word `error` in prose, which is why you declare the shape
rather than brokkr sniffing it.

### stage

The `stage` key names the point in the check pipeline where a script check
runs, once:

| `stage` | Runs | For |
| --- | --- | --- |
| `pre-clippy` (default) | With the other convention phases, before clippy builds anything | Cheap source-level gates, which fail before the run spends time compiling |
| `pre-test` | After clippy, before the test phase | Gates that want a clippy-clean tree but shouldn't wait on the suite |
| `post-test` | After the test phase and the coverage audit | Gates that need built binaries or test output |
| `background` | Starts with the convention scans, after the gremlin repair, concurrently with everything up to the prepare phase's builds; joined before any test binary is listed | Slow gates that should not hold the pipeline up |

Entries at the same stage run in declaration order. Every entry at a stage
runs even when an earlier one failed, so a run surfaces all broken gates at
once.

A script that edits a manifest needs `writes = true`, and it can change which
lanes the run owes. Put it at `pre-clippy`, so that brokkr plans the lanes
after the edit and clippy sees it. `brokkr man check invocation-selection` says what happens at each stage.

`background` entries are the exception to ordering. Each runs on its own,
concurrently with the other background entries, the convention scans,
clippy, rustdoc and the prepare phase's builds. brokkr joins them after those
builds and before anything is listed, and prints their one
`script-check: ok (N background checks)` line or failure block then. So a
background entry never runs beside a listing or a test of its own check, both
of which run under wall-clock limits. A run with no listing joins them before
its verdict, and every run joins them before it ends.

brokkr starts background entries once the gremlin repair has succeeded. If a
repair fails, brokkr starts none.

Each background entry gets the script_check ceiling, measured from its own
start. A background failure takes precedence over ordinary foreground
failures and names `script_check` as the failed phase. A watchdog stop uses
the scope of the expired clock.

The `background` stage is opt-in because brokkr can't tell from a command
what it reads. A `background` command must not depend on anything the
convention phases, clippy or the build write, except for the gremlin repairs
brokkr completes before launch. One with `writes = true` must also write
nothing that they read: sources, generated inputs, and the target dirs the run
builds into.

brokkr skips `post-test` entries **entirely when the test phase failed**. The
test phase fails fast, so its later lanes never ran. A script check has no
partial-run reading, unlike the coverage audit, which deliberately still runs
there.

brokkr also skips `post-test` entries when the test phase **didn't run**,
because of a profile's `skip_phases = ["test"]` or the markdown-only
shortcut. A `script-check: N post-test checks skipped` line says so, since
there is no test phase for them to judge.

All stages share the one `script_check` phase name. A profile's
`skip_phases = ["script_check"]` drops every stage. When a script failure
decides the verdict, brokkr reports `failed_phase: "script_check"`. The
failure block names the failing entry.

## manifest

The `[manifest]` section configures the manifest phase: native structural
`Cargo.toml` conventions, as discrete named toggles rather than a rule
language. Each check reads a manifest with `toml_edit`, so it sees structure
that a value-only parse discards, such as blank-line groups and key order.
The section is inert unless a check is enabled, and without it the phase is
skipped.

This example sorts dependencies in every manifest outside `fuzz/`:

```toml
[manifest]
paths = ["**/Cargo.toml"]   # default when omitted
exclude = ["fuzz/**"]
sort_dependencies = true
```

The keys:

- **`paths`, `exclude`, `shape_exclude`**: file selection, per the path
  selectors section. `shape_exclude` skips structural and target-shape checks
  while dependency-content checks still apply.
- **`sort_dependencies`** (default `false`): dependency keys must be
  alphabetical within each blank-line-separated group of a dependency table.
  The tables are `[dependencies]`, `[dev-dependencies]`,
  `[build-dependencies]` and `[workspace.dependencies]`, including the Cargo
  underscore aliases and target-cfg variants. The same ordering applies to
  inline tables. brokkr checks package, target and workspace dependency
  tables and ignores similarly named tables under package metadata. A blank
  line resets the ordering, so intentionally grouped manifests pass. Dotted
  assignments such as `serde.workspace = true` sort with the ordinary ones.
  Full headers such as `[dependencies.serde]` sort among themselves.
- **`section_order`** (a list; empty means off): the required relative order
  of top-level sections. Only sections both present and listed are
  constrained; a listed section before an earlier-listed one is a violation.
- **`crate_type_order`** (a list; empty means off): the required relative
  order of `[lib] crate-type` entries, such as
  `["rlib", "staticlib", "cdylib"]`.
- **`package_field_order`** (a list; empty means off): the required relative
  order of `[package]` keys.
- **`lints_workspace_required`** (default `false`): a crate with a `[lib]` or
  `[[bin]]` table must set `[lints] workspace = true`.
- **`bin_doc_false`, `bin_test_false`** (default `false`): every `[[bin]]`
  must set `doc = false` or `test = false`; a missing or `true` flag is a
  violation.
- **`example_doc_false`** (default `false`): every `[[example]]` must set
  `doc = false`.
- **`cargo_machete_ignored_declared`** (default `false`): each
  `[package.metadata.cargo-machete] ignored` value must be an array of
  strings. Each string must name a declared dependency.
- **`[[manifest.version_align]]`**: repeatable groups, shown below.
- **`[manifest.adapter_group]`**: a workspace-level boundary, shown below.

Each `[[manifest.version_align]]` entry lists dependency keys in `crates`.
Use the key written in the manifest, including an alias if you renamed the
dependency. When brokkr can compare versions for at least two listed keys,
it compares every declaration for those keys across package, target and
workspace dependency tables.

brokkr parses each requirement and compares the major or minor version of
its first comparator, according to `granularity`. Minor is the default and
treats an omitted minor as zero, so `">=1, <2"` has the key `1.0`. A
requirement without a numeric comparator, such as `"*"`, supplies no key.
brokkr reads bare strings, version fields and inherited requirements in
regular and inline TOML tables.

For inheritance, brokkr uses the manifest's own workspace, the root named
by `package.workspace` within the project, or the nearest ancestor
workspace within the project. brokkr can read a root for inheritance even
when `paths` or `exclude` leaves it out of the scan. An unreadable or
unparseable ancestor manifest ends the lookup.

This example keeps `arrow` and `parquet` on one minor version:

```toml
[[manifest.version_align]]
crates = ["arrow", "parquet"]
granularity = "minor"
```

`[manifest.adapter_group]` names a comment-labelled group inside each
scanned workspace's `[workspace.dependencies]`. brokkr selects the first
group whose header comment contains the `marker` substring. For a dotted
dependency such as `foo.workspace = true`, brokkr reads comments and blank
lines above the first assignment to that dependency. Full dependency
subtables can provide a header comment above the table header. A matching
group must contain at least one dependency declaration.

For each package in `forbidden_in`, brokkr checks package and target
dependencies against the group in the package's workspace. Include the
workspace root in the scan to apply its group. The marker must match in at
least one scanned workspace. This example keeps adapter dependencies out of
two core crates:

```toml
[manifest.adapter_group]
marker = "Adapter dependencies"
forbidden_in = ["nautilus-core", "nautilus-model"]
```

The section and target-shape checks skip a `cargo-fuzz = true` crate, which
matches a standalone fuzz workspace. Those checks are `section_order`,
`crate_type_order`, `package_field_order`, `lints_workspace_required` and the
bin and example flags. The target-shape checks use the tables you declare
in each manifest, including inline target entries. Targets Cargo discovers
from source paths alone are outside their scope. The dependency-content
checks, `sort_dependencies`,
`cargo_machete_ignored_declared` and `version_align`, apply to every
manifest.

A matched manifest that isn't valid UTF-8 or doesn't parse as TOML is one
`unparseable` violation for that file. It isn't a skip, which would pass
every enabled check on a file none of them read. It isn't a phase error
either, which would let one broken fixture kill the phase. Exempt a
deliberately non-manifest file, such as a `cargo-generate` template or a
fixture, with `exclude`.

If any selected manifest fails to parse, brokkr keeps findings from the
other files and reports inherited versions it can't resolve per file.
It checks known adapter groups and packages, but defers missing marker,
table and package errors until every selected manifest parses.

## rustdoc

The `[rustdoc]` section turns on `brokkr check`'s rustdoc phase. The phase
runs `cargo doc --no-deps --message-format=json` per build shape, fails on any
rustdoc diagnostic and renders it like clippy's. An empty table enables the
phase. brokkr probes rustdoc once per run and uses lint-only mode
(`--check`) when the probe lists that option. If the probe fails or omits the
option, brokkr records the reason in the run log and runs regular
documentation. See `brokkr man check rustdoc`.

When brokkr selects lint-only mode, it attempts freshness stamps inside
Cargo's target directory so later runs can reuse completed doc units. The
stamp skips symlinks below the target directory and files with multiple hard
links. brokkr warns if a stamp fails.

This example documents private items:

```toml
[rustdoc]
document_private_items = true   # default false
```

`document_private_items` passes `--document-private-items`, so private items
get pages and links to them resolve. It does **not** silence
`rustdoc::private_intra_doc_links`. rustdoc still warns when a public item's
docs link a private one, because that link breaks in a public-only build. On
a measured 14-crate workspace with the flag on, 120 of 158 diagnostics were
that lint.

To accept private links, allow the lint in `Cargo.toml`, with
`[lints.rustdoc] private_intra_doc_links = "allow"` or the
`[workspace.lints.rustdoc]` form. You can also suppress the diagnostic in
brokkr with `[lints] allow` by exact code or `allow_exact` by site. See
`brokkr man check rustdoc` for how the phase applies these settings.

## fixture_lint

The `[[fixture_lint]]` array proves that clippy's `disallowed_methods`,
`disallowed_macros` and `disallowed_types` actually fire. Those lints fail
open: a configured path that no longer resolves, after an item moved or a
typo, seals nothing, and a nested `clippy.toml` silently shadows the root
one. The fixture-lint phase lints an in-tree fixture crate that calls the
sealed items, once per environment variant, and holds the diagnostics to a
manifest.

This example declares one fixture, linted twice: once with clippy finding the
config itself, and once with the config directory set explicitly:

```toml
[[fixture_lint]]
name = "origin-seal"
path = "origin-seal"                  # fixture crate, relative to the root
manifest = "origin-seal/expect.toml"
seed_lock = true
lint_args = ["-W", "clippy::disallowed_methods",
             "-W", "unfulfilled-lint-expectations"]
when = "gate"                         # "off" | "gate" (default) | "always"

[[fixture_lint.variant]]
name = "walk-up"                      # clippy finds the root clippy.toml
unset = ["CLIPPY_CONF_DIR"]

[[fixture_lint.variant]]
name = "explicit"
env = { CLIPPY_CONF_DIR = "{root}" }  # {root} is the build root
```

The manifest maps every fixture source file to what it must produce:

```toml
[files."src/submit_order_method.rs"]
expect = [{ lint = "clippy::disallowed_methods",
            path = "nautilus_trading::Strategy::submit_order" }]

[files."src/lib.rs"]
clean = true
```

**The fixture.** `path` and `manifest` must resolve inside the project tree,
after `..` and symlinks. `name` is letters, digits, `-` and `_`, since it
names the target dir. The fixture's `Cargo.toml` is its own single-package
workspace with `[package]` and `[workspace]` tables. brokkr checks the
expectation manifest and its disk inventory before resolving or seeding the
fixture. The lint selects its lib target, or its only bin when it has no lib,
and brokkr refuses any other shape.

**The run, per variant.** brokkr first runs `cargo clean -p FIXTURE`, then
`cargo clippy --no-deps --locked TARGET --message-format=json -- LINT_ARGS`.
Both run under the variant's environment and the persistent target dir
`TARGET_DIR/.brokkr-targets/.fixture-NAME`, whose size the ok line reports
(as a lower bound when part of it can't be read). A name with an uppercase
letter gets `.fixture.HASH` instead, so two names differing only in case
never share a directory on a case-folding filesystem. The same
directory holds intermediate files by default. A variant can set or unset
`CARGO_BUILD_BUILD_DIR`. brokkr resolves the fixture under the base
environment. For clippy, `[cargo_env]` can
override values from a variant's `env`. brokkr applies `unset` last to
remove variables from the child's environment.

The clean is there because cargo replays a fresh unit's cached diagnostics.
Without it, a variant whose difference clippy didn't fingerprint would
silently report the previous variant's output. The run must also produce the
selected fixture target's artifact with `fresh: false` and
`profile.test: false`. If the artifact reports a source path, it must match
the target's source from metadata. `--no-deps` limits clippy to
the fixture: the product crates it depends on are path dependencies and would
otherwise be linted under the variant's config too. brokkr injects no
`[lints]` allows, since one could suppress the very lint being proven.

**Warnings, not errors.** The run must compile: rustc emits no artifact after
an error, and the artifact is the proof the whole crate was analysed. So
expected diagnostics are warnings, `lint_args` passes `-W`, and `-D` or `-F`
there is a load error. Any error diagnostic fails the variant, including one
from an ambient `-D warnings` in a cargo config the fixture inherits. Whether
the lints are denied in the product is the product clippy phase's question.

**The verdict, per file and variant.** Every expectation must appear in its
file. The diagnostic's lint code must equal `lint`: the namespace exactly,
with `-` and `_` unified in the lint name. One complete backticked token of
its message must exactly equal `path`, never a substring, since
`submit_order` is a prefix of `submit_order_list`. Each expectation needs a
distinct warning, even when one message names several expected paths.

Every fixture warning must match an expectation of the file its primary span
is in. A `clean` file must produce nothing, and a warning whose span is in no
listed file, or that carries no package ID, fails as unattributed. brokkr
refuses a manifest where every file is clean. Reading the path out of the message is a toolchain-dependent
adapter: a rewording shows up as a visible failure, never a loose match.

**The inventory.** The `.rs` files under the fixture dir, except its own
`target/`, must equal the manifest's files. brokkr visits each directory
once and keeps the disk scan inside the fixture. An unreadable directory
fails the inventory. Every listed file must be reached from the target root
through unconditional `mod` declarations. Every reached `.rs` file inside
that boundary must also be listed. The module walk applies these rules:

- A `cfg` or `cfg_attr` on any route is refused: a `mod` item, an inline
  module, or a file's inner attributes.
- A `mod` inside a function or macro isn't followed.
- `include!` is never followed.
- `#[path]` is followed only at file scope. It can reach shared sources
  beyond the fixture's disk inventory.

So a `clean` file means "compiled, and produced nothing". The exception is
item-level `cfg` inside a reached file, which the walk doesn't judge: keep
sealed calls and `#[expect]` attributes out of conditional items.

**`seed_lock`.** brokkr reads the main workspace's `Cargo.lock` and checks
that it contains a package inventory before copying it into the fixture.
Cargo adds the fixture's own entries once with an unlocked `cargo metadata`.
brokkr then checks **external identity containment** against the copied
inventory. Every registry or git package in the fixture's lock must match
the same name, version and source, git rev included. A package that only
the fixture pulls in fails.

That check is containment, not graph equivalence: where the main lock holds
two versions of a crate, a fixture edge may resolve to either. Every lint run
is then `--locked`. Before the first variant, brokkr records the lock bytes
and identifies any existing symlink. After each variant, even on an
operational error, brokkr checks the bytes and detects a change from a
regular file to a symlink or a replacement of the original symlink.
A changed or unreadable lock stops the fixture. A passing fixture keeps the
resolved lock in its own directory. If seeding, validation or a lint
variant fails, brokkr restores the previous file's contents and permissions,
restores the previous symlink, or removes the new lock if there was none.
Seeding leaves a symlink's target untouched.
The fixture's `Cargo.lock` must be gitignored because brokkr rewrites the
entry every run.

Before seeding, brokkr saves the previous lock state in the project's
`.brokkr` directory. After a hard exit, the next fixture-lint phase in that
checkout restores the pending lock before inspecting fixtures. If the
previous Cargo resolver is still active, the phase reports the pending seed
and leaves it for a later run.

With `--commands`, brokkr shows the target-directory probe and both locked
metadata queries with their working directories. A main-workspace query
can reuse a result from earlier in the same check.

**Path identity** is always checked. Every path package in the fixture's
resolve other than its root must be a path package of the main resolve, with
the same name, version and canonical manifest. Every direct dependency of the
fixture root whose resolved package name is a main workspace member must
resolve to that member. A registry or git twin fails, renamed or not. brokkr
doesn't read `[patch]` and `[replace]`: cargo applies only the root's
overrides, and their effect shows in the resolved packages that are compared.

**When it runs.** Each entry's `when` is judged against the claim, as for
`[member_check]`, independent of `-p`. The default `when = "gate"` runs
only under a profile that declares `certifies = "complete"`. Set
`when = "always"` to run the fixture outside a complete claim. A partial
profile may name `fixture_lint` in `skip_phases`. To see gate-only fixtures
that no profile admits, run `brokkr check --audit` (see
`brokkr man check audit`).

Two checks stay in the project as script checks, since both only read files:

- that the manifest's paths equal the paths configured in `clippy.toml`
- that no nested `clippy.toml` files exist

## dependency_rule

The optional `[[dependency_rule]]` array judges the direct Cargo dependencies
of one or more workspace packages. A rule has either a `forbid` list, where
listed names are violations, or an `allow` list, where unlisted names are
violations. `brokkr check` enforces these rules before clippy and tests, by
reading `cargo metadata --no-deps`. With no entries, the phase is skipped
silently. A rule that sets `sweep` judges that sweep's resolved graph,
transitively, instead; see the last part of this section.

This example forbids two crates in `app`, and `rusqlite` in two packages:

```toml
[[dependency_rule]]
name = "app-db-boundary"
from = "app"
forbid = ["db", "service-state"]

[[dependency_rule]]
name = "core-no-sqlite"
from = ["rtsk", "app"]
forbid = "rusqlite"
```

The keys:

- **`name`** (optional): the label shown in violation output.
- **`from`**: a workspace package name, or an array of names,
  whose direct dependency list is checked. The wildcard `"*"` means every
  workspace package; use it to ban an external crate across the whole
  workspace. An array containing `"*"` selects the whole workspace and
  skips lookup of the other names. Repeated names select a package once.
  Required unless `from_paths` is set.
- **`from_paths`** (optional): globs over workspace members' package
  directories, relative to the cargo workspace root, whose members join the
  `from` set. A member added later under a matching directory is covered with
  no edit. `*` stays within one directory level, so `crates/*` selects
  `crates/core` but not `crates/net/http`, which `crates/**` reaches. The root
  package's directory is `.`. Every glob must select at least one member,
  even beside `from = "*"`, so a typo can't leave the rule armed only by
  the wildcard. A string or an array.
- **`forbid`**: a package name, or an array of names, that may not appear in
  those direct dependencies. It can name workspace or external crates.
- **`allow`**: the inverse polarity, the package names that are the *only*
  permitted direct dependencies; any other in-scope edge is a violation. Set
  exactly one of `forbid` and `allow`. `allow = []` means no in-scope
  dependencies at all. An `allow` entry nothing depends on isn't an error,
  since the list states what is permitted, not what is required.
- **`except`** (optional): workspace package names to drop from the `from`
  and `from_paths` set.
  With `from = "*"` it says "no crate may depend on X, except these". Every
  entry must match a package `from` selects; brokkr refuses unmatched
  entries. If the exceptions cover the entire selection, the rule checks
  zero packages.
- **`kinds`** (optional): the dependency kinds the rule applies to,
  `normal`, `dev` or `build`, as a string or array. Empty, the default, means
  every kind, so the rule never silently stops catching a kind.
  `kinds = ["normal"]` allows a `[dev-dependencies]` entry, a
  self-documenting "dev-deps OK".
- **`optional`** (optional): when set, the rule matches only dependencies
  whose `optional` flag equals it. `optional = false` matches only
  non-optional dependencies, so it says "if this crate is present it must be
  `optional = true`".
- **`sweep`** (optional): a `[[check]]` or `[[lint_sweep]]` name. The rule
  then judges what that sweep compiles, transitively. A name that matches no
  sweep is a load error.

The phase refuses on the first bad `from` or `except` name or dead
`from_paths` glob, giving the rule name or its position in the array. It
also reports violations from rules whose selectors resolve. `brokkr check
--audit` lists every bad selector across all rules. See `brokkr man check
audit`.

This example keeps `anyhow` out of every library crate, present and future,
while the binaries under `bins/` use it:

```toml
[[dependency_rule]]
name = "libraries-use-thiserror"
from_paths = "crates/*"
forbid = "anyhow"
```

`kinds` and `optional` both scope the *same* present-dependency match, and
absence is never a violation. So manifest conventions follow directly from
the forbid mechanism, as this example shows:

```toml
[[dependency_rule]]
name = "openssl-only-in-tls-adapter"
from = "*"
forbid = "openssl"
except = ["tls-adapter"]

# Sync-core crates: no tokio as a regular dependency, dev-deps OK.
[[dependency_rule]]
name = "sync-core-no-tokio"
from = ["nautilus-core", "nautilus-model", "nautilus-data"]
forbid = "tokio"
kinds = ["normal"]

# The common crate's tokio must be optional.
[[dependency_rule]]
name = "common-tokio-optional"
from = "nautilus-common"
forbid = "tokio"
kinds = ["normal"]
optional = false
```

Write a leaf boundary as an allow-list, not a forbid-list. A forbid-list
fails open: a crate added to the workspace or lockfile later is permitted
until someone extends every list. This example makes a test crate a leaf for
normal dependencies, leaving dev-dependencies unconstrained:

```toml
[[dependency_rule]]
name = "test-scratch-is-a-leaf"
from = "broadarrow-test-scratch"
allow = ["broadarrow-file-lock", "libc"]
kinds = ["normal"]
```

Both polarities match by real package name, never the rename key. So
`foo = { package = "bar" }` is judged as `bar`, and a rename can't slip past
either list. `kinds`, `optional`, `from = "*"` and `except` scope an `allow`
rule exactly as they scope a `forbid` rule.

A rule without `sweep` checks direct edges only: brokkr rejects `app -> db`
when `db` appears in `app`'s manifest dependencies, whether or not any
feature enables it.

A rule with `sweep` checks what that sweep's cargo would compile. brokkr
plans the sweep as `brokkr check` plans it: its packages, its features
projected onto them, its `feature_unification`, profile, `target`, `env` and
`rustflags`. It does this whichever sweeps or `-p` the current run selected.
It then runs `cargo check --unit-graph` and follows the graph from each
`from` package. Every forbidden package version the rule reaches is a
violation, reported with the shortest path and the sweep's unification and
target:

```toml
# The core build must not pull in the renderer, even through another crate,
# although a sibling member enables it and a dev-dependency uses another
# version of it.
[[dependency_rule]]
name = "core-no-wgpu"
sweep = "core"
from = "sluggrs"
forbid = "wgpu"
kinds = ["normal", "build"]
```

```text
[core-no-wgpu] sweep core (selected unification, host): sluggrs 0.1.0 -> wgpu 30.0.2
```

How the keys read under `sweep`:

- **`kinds`** names the edges a path may use. `normal` is every library
  dependency, proc macros included. `build` is a build script's
  dependencies, and a package's own build script is how a path reaches
  them. A normal dependency of a build dependency is a normal edge again,
  so `kinds = ["build"]` doesn't follow it. Without `dev` the graph is the
  library and binaries; with `dev` it is `--all-targets`. Under resolver 2
  and later, the features dev-dependencies enable are therefore part of the
  graph only when the rule asks about dev edges; resolver 1 unifies them
  either way, and the graph shows what cargo did. Empty `kinds` follows all
  three.
- **`from`**, **`from_paths`** and **`except`** select roots as above. Every
  root must be a package the sweep selects: the members its `packages` select
  (`brokkr man sweeps check-package-operands`), or cargo's default members
  when it has none. The selection resolves as in the
  sweep's own build: together, or one package at a time under
  `feature_unification = "package"`.
- A path of length zero is the root itself and never matches. Another
  version of the root's name does.

A `sweep` rule refuses these:

- **`allow`**, since an allow list would have to name the whole transitive
  graph.
- **`optional`**, since a resolved graph holds only what the sweep's
  features turn on.
- **`kinds` with `dev` but not `normal`**. In the unit graph, a crate declared
  both normal and dev is one edge, and a test harness looks like its
  library, so dev edges can't all be told apart. Include `normal`, or omit
  `sweep` to check declared direct dependencies.

The graph excludes two kinds of unit edge: cargo passing `links` metadata
between build scripts, and the standard library units `-Zbuild-std` adds. A
`links` override that replaces a build script removes that script's
dependencies, since the build no longer compiles them.

A `sweep` rule needs a nightly cargo (`-Zunstable-options`), even for an
unpinned sweep. The phase refuses, and never passes, when cargo refuses the
flags, when the graph has no unit for a root or doesn't decode, or when a
reached package isn't in `cargo metadata --all-features --locked`. That
metadata query resolves every feature and target, so offline it needs every
optional dependency already downloaded, including ones no sweep builds.

The target in a violation is read from the graph's root units, so it names
the build cargo resolved, whether the sweep's `target`, `CARGO_BUILD_TARGET`
or `build.target` selected it.
