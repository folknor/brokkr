//! rustc's option arity, and the walk that says where an option ends and its
//! operand starts.
//!
//! The option inventory is copied from `rustc_optgroups` in
//! `rustc_session/src/config.rs` at rust-lang/rust
//! 2860a8a2f8a0b52f22ec181857c1698cf076afb0, which parses with getopts
//! 0.2.24. Unstable options are listed with the stable ones: rustc registers
//! every group before checking stability, so an unstable spelling still has an
//! operand boundary.
//!
//! Three consumers read rustc arguments, each under its own policy, and this
//! module is the arity they agree on, not a policy:
//!
//! - `rustflags::cfg_args` walks a sweep's rustflags with [`items`] to find
//!   the `--cfg` and `--check-cfg` rustc reads. The walk sees one fragment,
//!   assumed to start in option position: a preceding config layer ending in
//!   a value option, or a response file, can change how rustc reads its first
//!   tokens, and nothing in the fragment shows that.
//! - `cargo_config_strip::matching` keeps its own operand-less spellings as a
//!   `strip_rustflags` compatibility set. A test pins them equal to the
//!   declared flags here, so an inventory change that would turn a refusal
//!   into a deletion fails the test instead of changing the key.
//! - The rustc guard keeps its hand-written classifier, since it is an
//!   admission allowlist that fails closed, and a shared walk would admit
//!   spellings (`--L=path`) the guard deliberately leaves gated. Its tests
//!   assert that every option it lets carry a value is a value option here.
//!
//! Dependency-free so the guard binary can include it by path.

/// Short options that take no operand.
pub(crate) const SHORT_FLAGS: &[char] = &['g', 'h', 'O', 'v', 'V'];
/// Short options that take an operand, attached (`-Lpath`) or as the next
/// argument (`-L path`).
pub(crate) const SHORT_VALUES: &[char] = &['A', 'C', 'D', 'F', 'L', 'l', 'o', 'W', 'j', 'Z'];
/// Long options that take no operand, without the leading `--`.
pub(crate) const LONG_FLAGS: &[&str] = &["help", "test", "verbose", "version"];
/// Long options that take an operand, attached (`--name=value`) or as the
/// next argument, without the leading `--`.
pub(crate) const LONG_VALUES: &[&str] = &[
    "allow",
    "cap-lints",
    "cfg",
    "check-cfg",
    "codegen",
    "color",
    "crate-name",
    "crate-type",
    "deny",
    "diagnostic-width",
    "edition",
    "emit",
    "error-format",
    "explain",
    "extern",
    "forbid",
    "force-warn",
    "jobs",
    "jobs-backend",
    "jobs-frontend",
    "jobs-linker",
    "json",
    "out-dir",
    "print",
    "remap-path-prefix",
    "remap-path-scope",
    "sysroot",
    "target",
    "warn",
];

/// One argument as getopts reads it: the elements `start..end` it spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Item<'a> {
    pub start: usize,
    pub end: usize,
    /// The declared long option name (no `--`), when the item is one.
    pub long: Option<&'a str>,
}

/// Split `args` into the items getopts reads, left to right.
///
/// Long lookup is exact; a one-character long name (`--L=path`) is getopts'
/// short option. In a short cluster the first value letter ends it, taking
/// the rest of the token (`-gLfoo`) or, when it ends the token, the next
/// element whatever it looks like (`-gL --cfg=x` gives `--cfg=x` to `-L`).
/// Positionals float, so options after one are still options; `--` ends
/// option reading only when it is read as its own item. getopts refuses an
/// unknown option; here it is one element with no operand, so a following
/// element is read afresh rather than by a grammar rustc never accepted. A
/// value option at the end takes nothing, and the item is that one element.
pub(crate) fn items<S: AsRef<str>>(args: &[S]) -> Vec<Item<'_>> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut options = true;
    while i < args.len() {
        let arg = args[i].as_ref();
        let start = i;
        let mut long = None;
        let mut span = 1;
        if options && arg == "--" {
            options = false;
        } else if options && let Some(body) = arg.strip_prefix("--") {
            let (name, attached) = match body.split_once('=') {
                Some((name, _)) => (name, true),
                None => (body, false),
            };
            let mut letters = name.chars();
            let takes_value = match (letters.next(), letters.next()) {
                (Some(letter), None) => SHORT_VALUES.contains(&letter),
                _ => {
                    long = LONG_VALUES
                        .iter()
                        .chain(LONG_FLAGS)
                        .find(|known| **known == name)
                        .map(|_| name);
                    LONG_VALUES.contains(&name)
                }
            };
            if takes_value && !attached {
                span = 2;
            }
        } else if options && arg.len() > 1 && arg.starts_with('-') {
            let mut letters = arg[1..].chars();
            while let Some(letter) = letters.next() {
                if SHORT_FLAGS.contains(&letter) {
                    continue;
                }
                if SHORT_VALUES.contains(&letter) && letters.as_str().is_empty() {
                    span = 2;
                }
                break;
            }
        }
        let end = (start + span).min(args.len());
        out.push(Item { start, end, long });
        i = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(args: &[&str]) -> Vec<(usize, usize)> {
        items(args)
            .iter()
            .map(|item| (item.start, item.end))
            .collect()
    }

    #[test]
    fn value_options_take_attached_or_next() {
        assert_eq!(
            spans(&["-C", "x", "-Cx", "--emit", "y", "--emit=y"]),
            [(0, 2), (2, 3), (3, 5), (5, 6)]
        );
    }

    #[test]
    fn the_first_value_letter_ends_a_cluster() {
        assert_eq!(
            spans(&["-gL", "--cfg=x", "-gLfoo", "-O"]),
            [(0, 2), (2, 3), (3, 4)]
        );
    }

    #[test]
    fn a_dash_dash_is_an_operand_where_one_is_owed() {
        assert_eq!(spans(&["-L", "--", "--cfg=x"]), [(0, 2), (2, 3)]);
        let after_end = items(&["--", "--cfg", "x"]);
        assert_eq!(after_end.len(), 3);
        assert!(after_end.iter().all(|item| item.long.is_none()));
    }

    #[test]
    fn a_one_letter_long_name_is_the_short_option() {
        assert_eq!(
            spans(&["--L", "p", "--L=p", "--g", "x"]),
            [(0, 2), (2, 3), (3, 4), (4, 5)]
        );
    }

    #[test]
    fn unknown_options_and_positionals_are_one_element() {
        assert_eq!(spans(&["-qL", "x", "--nope", "y", "-", "src.rs"]).len(), 6);
    }

    #[test]
    fn a_trailing_value_option_takes_nothing() {
        assert_eq!(spans(&["--cfg"]), [(0, 1)]);
        assert_eq!(items(&["--cfg"])[0].long, Some("cfg"));
    }
}
