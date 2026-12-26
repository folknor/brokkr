//! Parser for cargo's `--message-format=json` output.
//!
//! Turns cargo/clippy/rustc JSON diagnostics into structured [`Diagnostic`]
//! values that the `check` text renderer formats.
//!
//! Cargo's own manifest lints (`cargo::unused_dependencies` and others)
//! reach stderr only, as text. `manifest_lints_by_block` recognizes them by
//! a `Cargo.toml` arrow plus a lint identity, and check's clippy, test and
//! support-build paths classify them through `OwnerIndex`.

use crate::diagnostic::Diagnostic;
use crate::output::ConsoleSession;
use crate::rustc_text::Level;

// --- Parsing ---

/// One cargo `--message-format=json` record on stdout, classified by its
/// `reason`. The single decoder of cargo's `build-finished` terminator, shared
/// by the artifact stream and `brokkr test`'s doc-run classifier.
pub(crate) enum CargoRecord {
    /// The recognized terminator, with `Err` for an unreadable `success`.
    BuildFinished(Result<bool, ()>),
    /// Any other cargo record, by reason.
    Other(String),
}

impl CargoRecord {
    /// Read just the build evidence fields. The typed reader rejects
    /// duplicate fields and skips unused fields without materializing them.
    /// The diagnostic reader uses a JSON value, which collapses duplicates
    /// and applies a nesting limit to extensions the build reader skips.
    pub(crate) fn parse(line: &str) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Record {
            reason: String,
        }
        let record = serde_json::from_str::<Record>(line).ok()?;
        if record.reason != "build-finished" {
            return Some(Self::Other(record.reason));
        }
        #[derive(serde::Deserialize)]
        struct Finished {
            success: bool,
        }
        Some(Self::BuildFinished(
            serde_json::from_str::<Finished>(line)
                .map(|r| r.success)
                .map_err(|_| ()),
        ))
    }
}

/// The required target identity in the test and member inventory projections.
#[derive(serde::Deserialize)]
pub(crate) struct ArtifactTarget {
    pub(crate) name: String,
    pub(crate) kind: Vec<String>,
}

/// A line of cargo stdout interpreted as a diagnostic or artifact record.
/// Output from programs run by cargo can share this stream.
pub(crate) struct CargoLine<'a> {
    pub(crate) number: usize,
    pub(crate) text: &'a str,
    pub(crate) event: CargoEvent,
}

pub(crate) enum CargoEvent {
    OtherOutput,
    Malformed(String),
    CompilerMessage(serde_json::Value),
    CompilerArtifact(serde_json::Value),
    /// A reason-tagged record outside these projections, including new kinds.
    OtherRecord,
}

pub(crate) fn cargo_lines(stdout: &str) -> impl Iterator<Item = CargoLine<'_>> {
    stdout.lines().enumerate().map(|(index, text)| {
        let number = index + 1;
        let event = match parse_cargo_json_line(text, number) {
            Ok(Some(record)) => match record.get("reason").and_then(serde_json::Value::as_str) {
                Some("compiler-message") => CargoEvent::CompilerMessage(record),
                Some("compiler-artifact") => CargoEvent::CompilerArtifact(record),
                Some(_) => CargoEvent::OtherRecord,
                // libtest JSON and arbitrary test output share cargo's stdout.
                None => CargoEvent::OtherOutput,
            },
            Ok(None) => CargoEvent::OtherOutput,
            Err(error) => CargoEvent::Malformed(error),
        };
        CargoLine {
            number,
            text,
            event,
        }
    })
}

/// The lines of a cargo JSON stream that are not recognised cargo records,
/// in order, one per line: what a build tool (a proc macro, a wrapper) printed
/// to stdout during the build. A failed build's report replays them after its
/// diagnostics and stderr, since they can be the only explanation. A line the
/// decoder reports as malformed stays out; one it does not recognise as a
/// record at all is ordinary output.
pub(crate) fn non_record_lines(stdout: &str) -> String {
    let mut out = String::new();
    for line in cargo_lines(stdout) {
        if matches!(line.event, CargoEvent::OtherOutput) {
            out.push_str(line.text);
            out.push('\n');
        }
    }
    out
}

/// The header shared by structured findings and rustc's rendered messages.
/// Each caller decides which severities to display and how to report malformed
/// headers. A rendered message can still be useful with an empty summary.
pub(crate) struct CompilerMessage<'a> {
    pub(crate) level: &'a str,
    pub(crate) text: &'a str,
    pub(crate) rendered: Option<&'a str>,
    package_id: Option<&'a str>,
    fields: &'a serde_json::Map<String, serde_json::Value>,
}

impl<'a> CompilerMessage<'a> {
    pub(crate) fn parse(record: &'a serde_json::Value) -> Result<Self, &'static str> {
        use serde_json::Value;
        let fields = record
            .get("message")
            .and_then(Value::as_object)
            .ok_or("missing object `message`")?;
        let level = fields
            .get("level")
            .and_then(Value::as_str)
            .ok_or("missing string `message.level`")?;
        let text = fields
            .get("message")
            .and_then(Value::as_str)
            .ok_or("missing string `message.message`")?;
        Ok(Self {
            level,
            text,
            rendered: fields.get("rendered").and_then(Value::as_str),
            package_id: record.get("package_id").and_then(Value::as_str),
            fields,
        })
    }
}

/// Parse cargo `--message-format=json` stdout into structured diagnostics.
/// Other output and record kinds are ignored. Malformed compiler messages
/// and undecodable cargo-shaped records report their location and reason.
pub fn parse_cargo_diagnostics(console: &ConsoleSession, stdout: &str) -> Vec<Diagnostic> {
    cargo_lines(stdout)
        .filter_map(|line| line.into_diagnostic(console))
        .collect()
}

impl CargoLine<'_> {
    pub(crate) fn into_diagnostic(self, console: &ConsoleSession) -> Option<Diagnostic> {
        match self.event {
            CargoEvent::CompilerMessage(record) => {
                project_diagnostic(console, &record, self.number)
            }
            CargoEvent::Malformed(error) => Some(Diagnostic::new(Level::Error, None, error)),
            _ => None,
        }
    }
}

fn span_site(span: &serde_json::Value) -> Option<crate::diagnostic::Site> {
    Some(crate::diagnostic::Site {
        file: span.get("file_name")?.as_str()?.into(),
        line: span.get("line_start").and_then(serde_json::Value::as_u64),
        column: span.get("column_start").and_then(serde_json::Value::as_u64),
    })
}

#[allow(clippy::too_many_lines)] // Keep the compiler-message projection together.
fn project_diagnostic(
    console: &ConsoleSession,
    record: &serde_json::Value,
    line_number: usize,
) -> Option<Diagnostic> {
    let message_record = match CompilerMessage::parse(record) {
        Ok(message) if !message.text.is_empty() => message,
        Ok(_) => {
            return Some(malformed_compiler_message(
                line_number,
                "empty `message.message`",
            ));
        }
        Err(reason) => return Some(malformed_compiler_message(line_number, reason)),
    };
    let level_name = message_record.level;
    let level = match level_name {
        "warning" => Level::Warning,
        "error" | "error: internal compiler error" => Level::Error,
        "note" | "help" | "failure-note" => return None,
        // A future severity is a schema extension. Count only known findings
        // and leave the disposition of a fatal diagnostic to cargo's status.
        _ => {
            let package = message_record
                .package_id
                .map_or_else(String::new, |id| format!(" ({id:?})"));
            console.detail(&format!(
                "cargo stdout line {line_number}{package}: skipped diagnostic level {level_name:?}"
            ));
            return None;
        }
    };
    let msg = message_record.fields;
    let message = message_record.text;
    let code = msg
        .get("code")
        .and_then(|c| c.get("code"))
        .and_then(|v| v.as_str())
        .map(std::string::ToString::to_string);

    // Whether this compiler-message carries any spans. rustc's summary
    // and meta-noise messages ("N warnings emitted", "generated N
    // warnings", "aborting due to N previous errors") always arrive with
    // an empty `spans` array and a null `code`.
    let spans_empty = msg
        .get("spans")
        .and_then(|s| s.as_array())
        .is_none_or(Vec::is_empty);

    // A location-less, uncoded summary is not a finding. Use the same
    // classifier as the text readers so the JSON path cannot inflate the
    // lint count with compiler and cargo bookkeeping.
    if spans_empty
        && code.is_none()
        && matches!(
            crate::rustc_text::classify_diagnostic(level, message),
            crate::rustc_text::BlockKind::FailureSummary
                | crate::rustc_text::BlockKind::CargoStatus
                | crate::rustc_text::BlockKind::Progress
        )
    {
        return None;
    }

    // Primary span for file/line/column.
    let primary_span = msg
        .get("spans")
        .and_then(|s| s.as_array())
        .and_then(|spans| {
            spans
                .iter()
                .find(|s| s.get("is_primary") == Some(&serde_json::Value::Bool(true)))
        });

    let site = primary_span.and_then(span_site);
    let primary_label = primary_span.and_then(|span| {
        span.get("label")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(std::string::ToString::to_string)
    });

    // Child diagnostics: their level and message. The "expected/found"
    // detail is scraped from any child; a link failure's cause is in its
    // `note` children, where rustc puts the linker's own output.
    let children: Vec<(String, String)> = msg
        .get("children")
        .and_then(|c| c.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|child| {
                    let message = child.get("message")?.as_str()?;
                    let level = child.get("level").and_then(|v| v.as_str()).unwrap_or("");
                    Some((level.to_owned(), message.to_owned()))
                })
                .filter(|(_, child_msg)| !child_msg.is_empty())
                .collect()
        })
        .unwrap_or_default();

    // JSON supplies the code separately and attaches linker notes to
    // their diagnostic. Bracketed prose and later Cargo summaries never
    // supply either field.
    let detail = if is_link_failure(message) {
        linker_detail(
            children
                .iter()
                .filter(|(level, _)| level == "note")
                .map(|(_, message)| message.as_str()),
        )
    } else {
        let messages: Vec<String> = children.into_iter().map(|(_, m)| m).collect();
        detail_from_json(primary_label.as_deref(), &messages)
    };
    // The crate a link failure's symbols are rooted at is the target's crate
    // name, which a renamed lib, a named bin or an integration test makes
    // differ from the package; `clean --cargo` takes the package.
    let stale_hint = if level == Level::Error && is_link_failure(message) {
        let crate_ident = record
            .get("target")
            .and_then(|target| target.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(|name| name.replace('-', "_"));
        let package = message_record
            .package_id
            .map(crate::executable_artifact::package_name_from_id);
        match (detail.as_deref(), crate_ident, package) {
            (Some(detail), Some(ident), Some(package)) => {
                stale_cache_hint(detail, &ident, &package)
            }
            _ => None,
        }
    } else {
        None
    };
    let mut diagnostic = Diagnostic::new(level, code, message.to_owned());
    diagnostic.site = site;
    diagnostic.calls =
        std::iter::successors(primary_span, |span| span.get("expansion")?.get("span"))
            .skip(1)
            .filter_map(span_site)
            .collect();
    diagnostic.detail = detail;
    diagnostic.package_id = message_record.package_id.map(str::to_owned);
    diagnostic.stale_hint = stale_hint;
    Some(diagnostic)
}

/// Parse cargo's line-delimited record shape. The same stdout can carry text
/// and JSON that are not cargo's (libtest events, a test's own prints), so a
/// line that does not parse as an object is ignored - unless it opens the way
/// cargo serializes every record (`{"reason":`), in which case it is a cargo
/// record we could not decode. Report the parser failure and position without
/// echoing the record, which can contain arbitrarily long or sensitive text.
/// Keep the exact prefix check for broken JSON: it is Cargo's wire format,
/// not a guess. Cargo's `Message::to_json_string` writes the literal
/// `{"reason":` ahead of compact serde output, so a Cargo record that fails
/// here (truncated, or past the nesting limit) still opens with it, given
/// intact line framing. A broken line with the key spaced, reordered or
/// absent was written by something else on the shared stream (a proc macro, a
/// wrapper, a test) and is that tool's output, which failure replay exists to
/// show. Widening the check would hide such lines and turn them into build
/// failures here and in the artifact and freshness readers.
pub(crate) fn parse_cargo_json_line(
    line: &str,
    line_number: usize,
) -> Result<Option<serde_json::Value>, String> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with('{') {
        return Ok(None);
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(value) if value.is_object() => Ok(Some(value)),
        Ok(_) => Ok(None),
        Err(error) if trimmed.starts_with("{\"reason\":") => Err(format!(
            "malformed cargo JSON on stdout line {line_number}: {error}"
        )),
        Err(_) => Ok(None),
    }
}

fn malformed_compiler_message(line_number: usize, reason: &str) -> Diagnostic {
    Diagnostic::new(
        Level::Error,
        None,
        format!("malformed compiler-message on cargo stdout line {line_number}: {reason}"),
    )
}

/// Cargo's own manifest lints (`[lints.cargo]`: `unused_dependencies`,
/// `unused_workspace_dependencies`, ...) among a run's stderr `blocks`
/// (split by `rustc_text::rustc_blocks`), each with its block index - so a
/// renderer can tell which blocks a diagnostic list already carries.
///
/// Cargo renders these as text on stderr even under `--message-format=json` -
/// they never reach the JSON stream [`parse_cargo_diagnostics`] reads, which is
/// why a green `check` used to be silent about them. A manifest lint is a
/// rustc-shaped block whose `-->` arrow points at a `Cargo.toml` (rustc's own
/// diagnostics travel as JSON on stdout, so its arrows never appear here).
///
/// A block is a manifest lint only with a lint identity, not by its arrow
/// alone: cargo's ordinary manifest errors (a bad TOML string, an invalid
/// version) carry the same `--> Cargo.toml:L:C` arrow, and swallowing one as a
/// one-line diagnostic would hide the excerpt that explains it. The identity
/// is the lint cargo names (`` `cargo::unused_dependencies` is set to `warn` ``),
/// which it does only on the first hit per lint per manifest. Any other hit
/// takes the code of a named block in the *same* manifest with the same
/// message shape (the message with its backticked spans emptied), and only
/// when that shape names exactly one lint there; an unnamed block with no such
/// sibling, or an ambiguous one, stays in the stream.
///
/// The arrow and the identity are read from the lint's own lines only
/// ([`manifest_lint_text`]), never from text `rustc_blocks` attached after
/// them, so a following line cannot make a block a lint. Read the blocks
/// through [`stderr_blocks`], which also splits that text off.
///
/// Every event has `package_id: None` - stderr text names no package. Check's
/// clippy, test, and support-build paths classify each one by its manifest
/// path through `OwnerIndex`; clippy also narrows member findings to the
/// selected packages. The path is as cargo printed it: relative to the
/// workspace root, whatever directory cargo ran in.
pub fn manifest_lints_by_block(blocks: &[crate::rustc_text::Block]) -> Vec<(usize, Diagnostic)> {
    struct Candidate<'a> {
        index: usize,
        level: Level,
        message: &'a str,
        file: &'a str,
        line: Option<u64>,
        column: Option<u64>,
        shape: String,
        code: Option<String>,
    }
    let candidates: Vec<Candidate<'_>> = blocks
        .iter()
        .enumerate()
        .filter_map(|(index, block)| {
            let (level, message) = manifest_lint_header(block)?;
            let lint = manifest_lint_text(&block.text);
            let (file, line, column) = manifest_lint_location(lint)?;
            Some(Candidate {
                index,
                level,
                message,
                file,
                line,
                column,
                shape: message_shape(message),
                code: lint.lines().find_map(named_cargo_lint),
            })
        })
        .collect();

    // Every lint each (manifest, shape) pair names, in either direction of the
    // stream: a named hit may follow the unnamed one it vouches for.
    let mut named: std::collections::HashMap<(&str, &str), std::collections::BTreeSet<&str>> =
        std::collections::HashMap::new();
    for c in &candidates {
        if let Some(code) = &c.code {
            named
                .entry((c.file, c.shape.as_str()))
                .or_default()
                .insert(code.as_str());
        }
    }

    candidates
        .iter()
        .filter_map(|c| {
            let code = match &c.code {
                Some(code) => code.clone(),
                None => {
                    let codes = named.get(&(c.file, c.shape.as_str()))?;
                    if codes.len() != 1 {
                        return None;
                    }
                    (*codes.first()?).to_owned()
                }
            };
            let mut diagnostic = Diagnostic::new(c.level, Some(code), c.message.to_owned());
            diagnostic.site = Some(crate::diagnostic::Site {
                file: std::path::PathBuf::from(c.file),
                line: c.line,
                column: c.column,
            });
            Some((c.index, diagnostic))
        })
        .collect()
}

/// Cargo stderr split into rustc-shaped blocks, with every manifest lint
/// ([`manifest_lints_by_block`]) cut at the end of its own lines
/// ([`manifest_lint_text`]): whatever `rustc_text::rustc_blocks` attached
/// after them - a build script's print, a `Caused by:` section, cargo's
/// progress - becomes a [`Level::Other`] block right after the lint. Removing
/// or withholding a lint therefore never takes that text with it.
///
/// `rustc_blocks` yields `Level::Other` only as the first block, so an `Other`
/// block at any later index of this vector is such a cut tail. Every reader
/// that pairs block indices with manifest lints reads this one vector, and
/// [`manifest_lints_by_block`] over it gives the same lints at the same
/// indices (the cut lints are already only their own lines).
pub fn stderr_blocks(stderr: &str) -> Vec<crate::rustc_text::Block> {
    let mut blocks = crate::rustc_text::rustc_blocks(stderr);
    let lints: std::collections::BTreeSet<usize> = manifest_lints_by_block(&blocks)
        .into_iter()
        .map(|(index, _)| index)
        .collect();
    // From the back, so an insertion never shifts an index still to visit.
    for index in lints.into_iter().rev() {
        let text = &blocks[index].text;
        let own = manifest_lint_text(text).len();
        let tail = text[own..].trim_start_matches('\n');
        if tail.is_empty() {
            continue;
        }
        let tail = tail.to_owned();
        blocks[index].text.truncate(own);
        blocks.insert(
            index + 1,
            crate::rustc_text::Block {
                level: Level::Other,
                text: tail,
            },
        );
    }
    blocks
}

/// A manifest-lint-shaped block's own text: its header plus the longest run
/// of the lines cargo's ASCII renderer puts under a diagnostic - blank lines,
/// `-->` and `:::` origins, gutter rows (`  |` with anything after the bar),
/// numbered source and suggestion rows (`9 | ...`, `9 - ...`, `9 + ...`,
/// `10 ~ ...`), `...` fold rows, `= ` notes and column-zero `help:` / `note:`
/// lines. The first other line ends it.
///
/// A heuristic over unframed text: a foreign line that happens to have one of
/// these shapes (`note: probe failed`, `  | output`) stays with the lint, and
/// a renderer shape not listed here ends the lint early, which keeps the rest
/// in the stream rather than hiding it.
fn manifest_lint_text(text: &str) -> &str {
    let mut end = 0;
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 && !is_lint_line(line) {
            break;
        }
        // Every line after the first follows its `\n` separator.
        end += line.len() + usize::from(index > 0);
    }
    &text[..end]
}

/// Whether a line has one of the shapes [`manifest_lint_text`] keeps.
fn is_lint_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty()
        || trimmed.starts_with("--> ")
        || trimmed.starts_with("::: ")
        || trimmed.starts_with("= ")
        || trimmed == "..."
        || trimmed.starts_with('|')
        || line.starts_with("help:")
        || line.starts_with("note:")
    {
        return true;
    }
    let after_number = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
    if after_number.len() == trimmed.len() {
        return false;
    }
    let mut chars = after_number.chars();
    chars.next() == Some(' ')
        && matches!(chars.next(), Some('|' | '-' | '+' | '~'))
        && chars.next().is_none_or(|c| c == ' ')
}

/// The level and message of a block's header line (`warning: unused
/// dependency `x``, `error[code]: ...`).
fn manifest_lint_header(block: &crate::rustc_text::Block) -> Option<(Level, &str)> {
    let level = match block.level {
        Level::Error => Level::Error,
        Level::Warning => Level::Warning,
        Level::Other => return None,
    };
    let header = block.text.lines().next()?;
    let message = header
        .strip_prefix("error: ")
        .or_else(|| header.strip_prefix("warning: "))
        .or_else(|| {
            let end = header.find("]: ")? + 3;
            header.get(end..)
        })?;
    Some((level, message))
}

/// Whether a diagnostic message is rustc's linker failure
/// (`` linking with `cc` failed: exit status: 1 ``).
pub(crate) fn is_link_failure(message: &str) -> bool {
    message.starts_with("linking with ")
}

/// The stale-incremental hint for one link failure, judged over its linker
/// output (the [`linker_detail`], so the command-line note, which lists every
/// codegen unit of an incremental build, never counts). It fires when an
/// undefined symbol is rooted at `crate_ident` and an object referencing that
/// same symbol is an `.rcgu.o` codegen unit, a heuristic for a phantom symbol
/// left in incremental state. Each linker's reference shape is read on its
/// own terms:
/// - wild: `Undefined symbol SYM, referenced by OBJ`, OBJ inline or on the
///   next line when that line is a bare continuation;
/// - LLD: `undefined symbol: SYM` and the `>>> referenced by` lines under it;
/// - GNU ld: `PREFIX: undefined reference to `SYM'`, where an object PREFIX
///   names the object itself and a source-location PREFIX inherits the
///   object of the last `OBJ: in function` header.
///
/// A missing symbol from another crate, or one only a native object
/// references, gets no hint.
pub(crate) fn stale_cache_hint(detail: &str, crate_ident: &str, package: &str) -> Option<String> {
    let lines: Vec<&str> = detail.lines().map(str::trim).collect();
    let rooted = |symbol: &str| {
        symbol
            .trim_start_matches(['`', '\'', '"'])
            .strip_prefix(crate_ident)
            .is_some_and(|rest| rest.starts_with("::"))
    };
    // A line that opens a new reference or diagnostic, never a continuation.
    let opens = |line: &str| {
        line.contains("Undefined symbol ")
            || line.contains("undefined symbol: ")
            || line.contains("undefined reference to ")
            || line.contains(": in function")
            || line.contains("error:")
    };
    // GNU ld's object prefix: a `:`-field names an object file or archive
    // member, where a source-location prefix names a source file.
    let object_prefix = |prefix: &str| {
        prefix
            .split(':')
            .map(str::trim)
            .any(|field| field.ends_with(".o") || field.contains(".o(") || field.contains(".a("))
    };
    let mut gnu_object: Option<&str> = None;
    let mut stale = false;
    for (index, line) in lines.iter().enumerate() {
        if let Some(at) = line.find("Undefined symbol ") {
            gnu_object = None;
            let rest = &line[at + "Undefined symbol ".len()..];
            if let Some((symbol, object)) = rest.split_once(", referenced by") {
                let object = match object.trim() {
                    "" => lines
                        .get(index + 1)
                        .copied()
                        .filter(|next| !opens(next))
                        .unwrap_or(""),
                    object => object,
                };
                stale |= rooted(symbol) && object.contains(".rcgu.o");
            }
        } else if let Some(at) = line.find("undefined symbol: ") {
            gnu_object = None;
            let symbol = &line[at + "undefined symbol: ".len()..];
            let referenced = lines[index + 1..]
                .iter()
                .take_while(|next| next.starts_with(">>>"))
                .any(|next| next.contains(".rcgu.o"));
            stale |= rooted(symbol) && referenced;
        } else if let Some(at) = line.find(": in function") {
            gnu_object = Some(&line[..at]);
        } else if let Some(at) = line.find("undefined reference to ") {
            let symbol = &line[at + "undefined reference to ".len()..];
            let prefix = &line[..at];
            let object = if object_prefix(prefix) {
                Some(prefix)
            } else {
                gnu_object
            };
            stale |= rooted(symbol) && object.is_some_and(|object| object.contains(".rcgu.o"));
        } else if line.contains("error:") {
            gnu_object = None;
        }
    }
    stale.then(|| {
        format!(
            "  stale incremental cache suspected (phantom symbol in an \
             incremental codegen unit) - run: brokkr clean --cargo {package}"
        )
    })
}

/// The cause of a link failure, from that diagnostic's own notes: what the
/// linker printed, which is where a wrong `-fuse-ld`, a missing library or an
/// undefined symbol is named. The note quoting the linker command line (huge,
/// and the cause is never in it) and the "some arguments are omitted" pointer
/// are left out. Continuation lines are kept, indented under the diagnostic.
pub(crate) fn linker_detail<'a>(notes: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let lines: Vec<&str> = notes
        .into_iter()
        .filter(|note| {
            let note = note.trim_start();
            !(note.starts_with('"')
                || note.starts_with("LC_ALL=")
                || note.starts_with("env -u")
                || note.starts_with("some arguments are omitted"))
        })
        .flat_map(str::lines)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n    "))
}

fn detail_from_json(primary_label: Option<&str>, children: &[String]) -> Option<String> {
    if let Some(label) = primary_label
        && label.contains("expected")
        && label.contains("found")
    {
        return Some(collapse_whitespace(label));
    }
    children
        .iter()
        .find(|child| child.contains("expected") && child.contains("found"))
        .map(|child| collapse_whitespace(&child.replace('\n', ", ")))
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The location of the block's first `-->` arrow, when it names a
/// `Cargo.toml`: `path:line:col`, or a bare `path` - cargo falls back to the
/// manifest alone when it has no span for the offending entry.
fn manifest_lint_location(text: &str) -> Option<(&str, Option<u64>, Option<u64>)> {
    let arrow = text
        .lines()
        .find_map(|l| l.trim_start().strip_prefix("--> "))?
        .trim_end();
    let mut parts = arrow.rsplitn(3, ':');
    let spanned = match (parts.next(), parts.next(), parts.next()) {
        (Some(col), Some(line), Some(file)) => match (line.parse().ok(), col.parse().ok()) {
            (Some(line), Some(col)) => Some((file, Some(line), Some(col))),
            _ => None,
        },
        _ => None,
    };
    let (file, line, column) = spanned.unwrap_or((arrow, None, None));
    (std::path::Path::new(file).file_name()? == "Cargo.toml").then_some((file, line, column))
}

/// The lint a `= note: `cargo::NAME` is set to ...` line names.
fn named_cargo_lint(line: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix("= note: `")?;
    let (name, tail) = rest.split_once('`')?;
    (name.starts_with("cargo::") && tail.starts_with(" is set to")).then(|| name.to_owned())
}

/// A message with every backticked span emptied: `unused dependency `toml``
/// and `unused dependency `anyhow`` share the shape `unused dependency ```.
fn message_shape(message: &str) -> String {
    message
        .split('`')
        .enumerate()
        .filter(|(i, _)| i % 2 == 0)
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join("``")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;

    /// [`manifest_lints_by_block`] over a whole stderr, block indices dropped.
    fn parse_manifest_lints(stderr: &str) -> Vec<Diagnostic> {
        let blocks = stderr_blocks(stderr);
        manifest_lints_by_block(&blocks)
            .into_iter()
            .map(|(_, e)| e)
            .collect()
    }

    fn sample_compiler_message(
        level: &str,
        code: &str,
        message: &str,
        file: &str,
        line: u64,
    ) -> String {
        format!(
            r#"{{"reason":"compiler-message","message":{{"rendered":"rendered text","level":"{level}","code":{{"code":"{code}"}},"message":"{message}","spans":[{{"file_name":"{file}","line_start":{line},"column_start":5,"line_end":{line},"column_end":10,"is_primary":true}}],"children":[{{"level":"help","message":"try this","spans":[]}}]}}}}"#
        )
    }

    #[test]
    fn expanded_message_merges_only_at_the_same_displayed_caller() {
        let console = &crate::output::ConsoleSession::new();
        let input = serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "level": "error", "message": "first\r\nsecond\nthird\rlast",
                "spans": [{
                    "is_primary": true, "file_name": "/rust/library/core/macros.rs",
                    "line_start": 45, "column_start": 24,
                    "expansion": {"span": {
                        "file_name": "../ws-other/lib.rs",
                        "expansion": {"span": {
                            "file_name": "src/main.rs", "line_start": 9, "column_start": 3
                        }}
                    }}
                }]
            }
        });
        let mut events = parse_cargo_diagnostics(console, &input.to_string());
        let diagnostic = &mut events[0];
        let primary = diagnostic.site.clone();
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            std::path::Path::new("/ws"),
            std::path::Path::new("/ws"),
            &Default::default(),
            &Default::default(),
        );
        diagnostic.classify_owner(&owners);
        assert_eq!(
            format!("[consumer] {}\n", diagnostic.format_as(Level::Error)),
            "[consumer] error src/main.rs:9:3 first second third last\n"
        );
        assert_eq!(diagnostic.site, primary);
        let key = diagnostic.key_as(Level::Error);
        let mut other = diagnostic.clone();
        other.calls[0].line = Some(7);
        other.classify_owner(&owners);
        assert_eq!(other.key_as(Level::Error), key);
        other.calls[1].line = Some(10);
        other.classify_owner(&owners);
        assert_ne!(other.key_as(Level::Error), key);
        assert_eq!(diagnostic.message, "first\r\nsecond\nthird\rlast");
    }

    #[test]
    fn parse_captures_primary_span_detail() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0308"},"message":"mismatched types","spans":[{"file_name":"src/foo.rs","line_start":20,"column_start":5,"line_end":20,"column_end":10,"is_primary":true,"label":"expected `i32`, found `&str`"}],"children":[],"rendered":"rendered"}}"#;
        let events = parse_cargo_diagnostics(console, input);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].detail.as_deref(),
            Some("expected `i32`, found `&str`")
        );
    }

    /// The ticket's case: the cause sat in a note nobody saw.
    #[test]
    fn a_link_failure_carries_the_linker_output() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-message","message":{"level":"error","code":null,"message":"linking with `clang` failed: exit status: 1","spans":[],"children":[{"level":"note","message":"\"clang\" \"-m64\" \"-fuse-ld=wild\" \"-fuse-ld=lld\"","spans":[]},{"level":"note","message":"some arguments are omitted. use `--verbose` to show all linker arguments","spans":[]},{"level":"note","message":"clang: error: invalid linker name in argument '-fuse-ld=lld'\n","spans":[]}],"rendered":"rendered"}}"#;
        let events = parse_cargo_diagnostics(console, input);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].detail.as_deref(),
            Some("clang: error: invalid linker name in argument '-fuse-ld=lld'")
        );
        assert!(events[0].format_one().contains("invalid linker name"));
    }

    #[test]
    fn a_typed_link_failure_names_its_package_from_the_targets_crate() {
        let console = &crate::output::ConsoleSession::new();
        // Package `my-pkg` whose lib is renamed `engine`: the symbol is
        // rooted at the target's crate, the clean takes the package.
        let input = r#"{"reason":"compiler-message","package_id":"path+file:///x/my-pkg#0.1.0","target":{"name":"engine","kind":["lib"]},"message":{"level":"error","code":null,"message":"linking with `cc` failed: exit status: 1","spans":[],"children":[{"level":"note","message":"wild: error: Undefined symbol engine::tests::x, referenced by\n    /t/deps/engine-1.abc.rcgu.o","spans":[]}],"rendered":"rendered"}}"#;
        let events = parse_cargo_diagnostics(console, input);
        assert!(
            events[0]
                .stale_hint
                .as_deref()
                .is_some_and(|hint| hint.ends_with("brokkr clean --cargo my-pkg")),
            "{events:?}"
        );
        let foreign = input.replace("engine::tests", "other::engine::tests");
        assert!(
            parse_cargo_diagnostics(console, &foreign)[0]
                .stale_hint
                .is_none()
        );
    }

    #[test]
    fn a_stale_hint_needs_the_symbols_own_object_to_be_a_codegen_unit() {
        let hint = |detail: &str| stale_cache_hint(detail, "my_crate", "my-crate");
        assert!(
            hint(
                "wild: error: Undefined symbol my_crate::x, referenced by native.o\n\
             wild: error: Undefined symbol other::y, referenced by other.rcgu.o"
            )
            .is_none()
        );
        assert!(
            hint("wild: error: Undefined symbol my_crate::x, referenced by a.rcgu.o").is_some()
        );
        assert!(
            hint(
                "/t/deps/my_crate-1.abc.rcgu.o: in function `f':\n\
             src/lib.rs:3:(.text+0x1): undefined reference to `my_crate::x'"
            )
            .is_some()
        );
        assert!(hint("/t/main.o: undefined reference to `my_crate::x'").is_none());
        assert!(hint("a.rcgu.o: undefined reference to `other_my_crate::x'").is_none());
        // A wild reference whose object is on the next line never borrows
        // the object of the next reference.
        assert!(
            hint(
                "wild: error: Undefined symbol my_crate::x, referenced by\n\
             wild: error: Undefined symbol other::y, referenced by other.rcgu.o"
            )
            .is_none()
        );
        // LLD's reference group.
        assert!(
            hint(
                "ld.lld: error: undefined symbol: my_crate::x\n\
             >>> referenced by lib.rs:3\n\
             >>>               /t/deps/my_crate-1.abc.rcgu.o:(f)"
            )
            .is_some()
        );
        assert!(
            hint("ld.lld: error: undefined symbol: my_crate::x\n>>> referenced by main.o")
                .is_none()
        );
        // GNU ld: every reference under a function header inherits its
        // object, and an explicit object prefix wins over the header.
        assert!(
            hint(
                "/usr/bin/ld: /t/a.rcgu.o: in function `f':\n\
             lib.rs:3:(.text+0x1): undefined reference to `other::y'\n\
             lib.rs:4:(.text+0x9): undefined reference to `my_crate::x'"
            )
            .is_some()
        );
        assert!(
            hint(
                "/usr/bin/ld: /t/a.rcgu.o: in function `f':\n\
             /usr/bin/ld: native.o: undefined reference to `my_crate::x'"
            )
            .is_none()
        );
    }

    #[test]
    fn parse_omits_empty_primary_label() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-message","message":{"level":"warning","code":{"code":"unused_variables"},"message":"unused","spans":[{"file_name":"src/a.rs","line_start":1,"column_start":1,"line_end":1,"column_end":2,"is_primary":true,"label":""}],"children":[],"rendered":"rendered"}}"#;
        let events = parse_cargo_diagnostics(console, input);
        assert!(events[0].detail.is_none());
    }

    /// Seen on a failed clippy run: rustc's spanless `--explain` pointer arrives
    /// as its own compiler-message and was reported as an error.
    #[test]
    fn a_failure_note_is_not_a_diagnostic() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-message","message":{"level":"failure-note","code":null,"message":"For more information about this error, try `rustc --explain E0027`.","spans":[],"children":[],"rendered":"For more information about this error, try `rustc --explain E0027`.\n"}}"#;
        assert!(parse_cargo_diagnostics(console, input).is_empty());
    }

    #[test]
    fn parse_single_error() {
        let console = &crate::output::ConsoleSession::new();
        let input =
            sample_compiler_message("error", "E0425", "cannot find value", "src/main.rs", 10);
        let events = parse_cargo_diagnostics(console, &input);
        assert_eq!(events.len(), 1);
        let d = &events[0];
        assert_eq!(d.level, Level::Error);
        assert_eq!(d.code.as_deref(), Some("E0425"));
        assert_eq!(d.message, "cannot find value");
        let site = d.site.as_ref().unwrap();
        assert_eq!(site.file, std::path::PathBuf::from("src/main.rs"));
        assert_eq!(site.line, Some(10));
        assert_eq!(site.column, Some(5));
        assert_eq!(d.detail, None);
    }

    #[test]
    fn skips_non_compiler_messages() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-artifact","target":{"name":"foo"}}"#;
        let events = parse_cargo_diagnostics(console, input);
        assert!(events.is_empty());
    }

    #[test]
    fn skips_aborting_errors() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-message","message":{"level":"error","code":null,"message":"aborting due to 3 previous errors","spans":[],"children":[],"rendered":"error: aborting"}}"#;
        let events = parse_cargo_diagnostics(console, input);
        assert!(events.is_empty());
    }

    #[test]
    fn real_clippy_warning_produces_one_diagnostic() {
        let console = &crate::output::ConsoleSession::new();
        // A genuine lint: has both spans and a code -> must survive.
        let input = sample_compiler_message(
            "warning",
            "clippy::needless_return",
            "unneeded return statement",
            "src/a.rs",
            7,
        );
        let events = parse_cargo_diagnostics(console, &input);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].code.as_deref(), Some("clippy::needless_return"));
        assert_eq!(
            events[0].site.as_ref().map(|site| site.file.as_path()),
            Some(std::path::Path::new("src/a.rs"))
        );
    }

    #[test]
    fn skips_warnings_emitted_summary() {
        let console = &crate::output::ConsoleSession::new();
        // rustc's "N warnings emitted": empty spans, null code -> zero diagnostics.
        let input = r#"{"reason":"compiler-message","message":{"level":"warning","code":null,"message":"2 warnings emitted","spans":[],"children":[],"rendered":"warning: 2 warnings emitted"}}"#;
        let events = parse_cargo_diagnostics(console, input);
        assert!(
            events.is_empty(),
            "expected the summary line to be filtered, got {} event(s)",
            events.len()
        );
    }

    #[test]
    fn skips_generated_warnings_summary() {
        let console = &crate::output::ConsoleSession::new();
        // cargo's per-crate roll-up: "`crate` (lib) generated N warnings".
        let input = r#"{"reason":"compiler-message","message":{"level":"warning","code":null,"message":"`brokkr` (lib) generated 3 warnings","spans":[],"children":[],"rendered":"warning: `brokkr` (lib) generated 3 warnings"}}"#;
        let events = parse_cargo_diagnostics(console, input);
        assert!(
            events.is_empty(),
            "expected the generated-warnings roll-up to be filtered, got {} event(s)",
            events.len()
        );
    }

    #[test]
    fn multiple_diagnostics() {
        let console = &crate::output::ConsoleSession::new();
        let mut input =
            sample_compiler_message("error", "E0308", "mismatched types", "src/a.rs", 1);
        input.push('\n');
        input.push_str(&sample_compiler_message(
            "warning",
            "unused_variables",
            "unused var",
            "src/b.rs",
            2,
        ));
        let events = parse_cargo_diagnostics(console, &input);
        assert_eq!(events.len(), 2);
    }

    /// Cargo's stderr from a real failing run: two manifest lints on one
    /// manifest (only the first names its lint), a workspace-level one, the
    /// per-manifest tallies, and a build-script failure that is not a manifest
    /// lint at all.
    const MANIFEST_STDERR: &str = "\
warning: unused workspace dependency `config`
   --> Cargo.toml:150:1
    |
150 | config = \"0.15.27\"
    | ^^^^^^
    |
    = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `config`
warning: workspace (manifest) generated 1 warning
   Compiling yeslogic-fontconfig-sys v6.0.1
error: failed to run custom build command for `yeslogic-fontconfig-sys v6.0.1`

Caused by:
  process didn't exit successfully: `target/debug/build/x/build_script_build` (exit status: 101)
warning: unused dependency `anyhow`
  --> crates/shared/jaerlogg-test/Cargo.toml:25:1
   |
25 | anyhow = { workspace = true }
   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_dependencies` is set to `warn` by default
help: consider removing the dependency on `anyhow`
warning: unused dependency `toml`
  --> crates/shared/jaerlogg-test/Cargo.toml:19:1
   |
19 | toml = { workspace = true }
   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
help: consider removing the dependency on `toml`
warning: `jaerlogg-test` (manifest) generated 2 warnings
";

    #[test]
    fn manifest_lints_parse_from_stderr() {
        let events = parse_manifest_lints(MANIFEST_STDERR);
        let got: Vec<String> = events
            .iter()
            .map(|e| {
                format!(
                    "{} {} {}:{}:{} {}",
                    match e.level {
                        crate::rustc_text::Level::Error => "error",
                        crate::rustc_text::Level::Warning => "warning",
                        crate::rustc_text::Level::Other => "other",
                    },
                    e.code.as_deref().unwrap_or("-"),
                    e.site
                        .as_ref()
                        .map_or("-", |site| site.file.to_str().unwrap_or("-")),
                    e.site.as_ref().and_then(|site| site.line).unwrap_or(0),
                    e.site.as_ref().and_then(|site| site.column).unwrap_or(0),
                    e.message
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                "warning cargo::unused_workspace_dependencies Cargo.toml:150:1 unused workspace dependency `config`",
                "warning cargo::unused_dependencies crates/shared/jaerlogg-test/Cargo.toml:25:1 unused dependency `anyhow`",
                // No note of its own: the code comes from `anyhow`'s block.
                "warning cargo::unused_dependencies crates/shared/jaerlogg-test/Cargo.toml:19:1 unused dependency `toml`",
            ]
        );
    }

    /// cargo's `non_kebab_case_bins` shape: a `help:` with its own arrow and
    /// `-`, `+` and `~` suggestion rows, then text no renderer wrote.
    const SUGGESTION_LINT: &str = "warning: binary `foo_bar` should have a kebab-case name
   |
 1 | target/debug/foo_bar
   |              ^^^^^^^
   |
   = note: `cargo::non_kebab_case_bins` is set to `warn` in `[lints]`
help: to change the binary name to `foo-bar`, convert `package.name`
  --> Cargo.toml:3:8
   |
 3 - name = \"foo_bar\"
 3 + name = \"foo-bar\"
   |
10 ~ non_kebab_case_bins = \"warn\"
   |
";

    #[test]
    fn a_lint_ends_at_the_first_line_it_did_not_render() {
        let stderr = format!(
            "{SUGGESTION_LINT}\nbuild script says hi\n   Compiling core v0.1.0\nCaused by:\n  probe failed\nerror: could not compile `core`"
        );
        let blocks = stderr_blocks(&stderr);
        let texts: Vec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(texts.len(), 3);
        // The blank line after the last gutter is the lint's own.
        assert_eq!(texts[0], SUGGESTION_LINT);
        assert_eq!(blocks[1].level, crate::rustc_text::Level::Other);
        assert_eq!(
            texts[1],
            "build script says hi\n   Compiling core v0.1.0\nCaused by:\n  probe failed"
        );
        assert_eq!(texts[2], "error: could not compile `core`");
        // The split is stable: the cut lint is still the same lint.
        let lints = manifest_lints_by_block(&blocks);
        assert_eq!(lints.len(), 1);
        assert_eq!(lints[0].0, 0);
        assert_eq!(
            lints[0].1.code.as_deref(),
            Some("cargo::non_kebab_case_bins")
        );
        assert_eq!(stderr_blocks(&stderr), blocks);
    }

    /// An identity note after foreign text is not the lint's: an unnamed hit
    /// gains no code from it, and a later unnamed sibling no witness.
    #[test]
    fn identity_after_foreign_text_does_not_count() {
        let stderr = "warning: unused dependency `toml`
 --> Cargo.toml:9:1
  |
9 | toml = \"1\"
  | ^^^^
relayed tool output
  = note: `cargo::unused_dependencies` is set to `warn` in `[lints]`
warning: unused dependency `serde`
 --> Cargo.toml:10:1
  |
10 | serde = \"1\"
   | ^^^^^
";
        assert!(parse_manifest_lints(stderr).is_empty());
        assert_eq!(stderr_blocks(stderr).len(), 2);
    }

    #[test]
    fn a_non_manifest_arrow_is_not_a_manifest_lint() {
        let stderr = "warning: something\n  --> src/lib.rs:3:1\n   |\n";
        assert!(parse_manifest_lints(stderr).is_empty());
    }

    /// Cargo's ordinary manifest errors carry the same arrow, but name no
    /// lint: left in the stream, where their excerpt explains them.
    #[test]
    fn a_manifest_parse_error_is_not_a_manifest_lint() {
        let stderr = "\
error: invalid string
expected `\"`, `'`
 --> Cargo.toml:3:8
  |
3 | name = foo
  |        ^
";
        assert!(parse_manifest_lints(stderr).is_empty());
    }

    fn codes(stderr: &str) -> Vec<(String, Option<String>)> {
        parse_manifest_lints(stderr)
            .into_iter()
            .map(|e| (e.message, e.code.map(|code| code.as_str().to_owned())))
            .collect()
    }

    /// The named hit may come after the unnamed one it vouches for.
    #[test]
    fn a_later_named_hit_names_an_earlier_one() {
        let stderr = "\
warning: unused dependency `toml`
  --> a/Cargo.toml:19:1
warning: unused dependency `anyhow`
  --> a/Cargo.toml:25:1
   = note: `cargo::unused_dependencies` is set to `warn` by default
";
        let unused = Some("cargo::unused_dependencies".to_owned());
        assert_eq!(
            codes(stderr),
            [
                ("unused dependency `toml`".to_owned(), unused.clone()),
                ("unused dependency `anyhow`".to_owned(), unused),
            ]
        );
    }

    /// Borrowing stays within one manifest, and a shape naming two lints
    /// there names neither.
    #[test]
    fn borrowing_is_per_manifest_and_unambiguous() {
        let stderr = "\
warning: unused dependency `anyhow`
  --> a/Cargo.toml:25:1
   = note: `cargo::unused_dependencies` is set to `warn` by default
warning: unused dependency `toml`
  --> b/Cargo.toml:19:1
warning: odd entry `x`
  --> c/Cargo.toml:1:1
   = note: `cargo::lint_one` is set to `warn` by default
warning: odd entry `y`
  --> c/Cargo.toml:2:1
   = note: `cargo::lint_two` is set to `warn` by default
warning: odd entry `z`
  --> c/Cargo.toml:3:1
";
        let got: Vec<String> = codes(stderr).into_iter().map(|(m, _)| m).collect();
        assert_eq!(
            got,
            [
                "unused dependency `anyhow`",
                "odd entry `x`",
                "odd entry `y`"
            ]
        );
    }

    /// Cargo falls back to the manifest alone when it has no span.
    #[test]
    fn a_path_only_arrow_is_a_location() {
        let stderr = "\
warning: unused dependency `toml`
  --> a/Cargo.toml
   = note: `cargo::unused_dependencies` is set to `warn` by default
";
        let events = parse_manifest_lints(stderr);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].site.as_ref().map(|site| site.file.as_path()),
            Some(std::path::Path::new("a/Cargo.toml"))
        );
        assert_eq!(
            events[0].site.as_ref().map(|site| (site.line, site.column)),
            Some((None, None))
        );
    }
}
