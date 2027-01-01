//! Rust source tokenization for `[[textlint]]` region scoping and reconstructed
//! `use` statements. Backed by the rust-lang tokenizer as rust-analyzer
//! republishes it (`ra-ap-rustc_lexer`), so the string/char/comment
//! boundaries are the *real* ones and keep up with the language: raw strings
//! (`r#"..."#`), byte and C strings (`cr#"..."#` included), the
//! lifetime-vs-char trap (`'a` vs `'x'`), and nested block comments are all
//! classified correctly, which a hand-rolled scanner reliably gets wrong.
//!
//! The engine consumes this as a masking layer: [`classify`] labels every byte
//! of a file, and [`mask_line_by`] blanks out the bytes of a line that fall
//! outside what a rule keeps - a target region, and under `test_code` the
//! test-only bytes or everything outside the test selection - so a textlint `pattern` can be scoped to match only in
//! code, only in string literals, or only in comments.

use ra_ap_rustc_lexer::{LiteralKind, TokenKind, tokenize};
// Declared only to cap its version for the lexer (see Cargo.toml).
use unicode_ident as _;

/// Which lexical region a byte belongs to. Numeric literals, identifiers,
/// punctuation and whitespace are all [`Region::Code`]; only *textual* literals
/// (string/char/byte, raw or not) count as [`Region::Str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    Code,
    Str,
    Comment,
}

impl Region {
    /// Parse a `region = "..."` config value.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "code" => Some(Self::Code),
            "string" => Some(Self::Str),
            "comment" => Some(Self::Comment),
            _ => None,
        }
    }
}

/// Label every byte of `src` with its lexical region. The returned vector has
/// exactly `src.len()` entries (the tokenizer's token lengths tile the input).
pub fn classify(src: &str) -> Vec<Region> {
    let mut regions = Vec::with_capacity(src.len());
    for token in tokens(src) {
        let region = match token.kind {
            TokenKind::LineComment { .. } | TokenKind::BlockComment { .. } => Region::Comment,
            TokenKind::Literal { kind, .. } => match kind {
                LiteralKind::Str { .. }
                | LiteralKind::ByteStr { .. }
                | LiteralKind::CStr { .. }
                | LiteralKind::RawStr { .. }
                | LiteralKind::RawByteStr { .. }
                | LiteralKind::RawCStr { .. }
                | LiteralKind::Char { .. }
                | LiteralKind::Byte { .. } => Region::Str,
                LiteralKind::Int { .. } | LiteralKind::Float { .. } => Region::Code,
            },
            _ => Region::Code,
        };
        regions.resize(regions.len() + token.len, region);
    }
    regions
}

/// One token as `(kind, byte length)`.
struct Tok {
    kind: TokenKind,
    len: usize,
}

/// The rustc tokenizer over a whole file. A leading shebang is ordinary
/// tokens here and frontmatter is not recognised: textlint scans arbitrary
/// `.rs` files, and every byte still lands in exactly one token.
fn tokens(src: &str) -> impl Iterator<Item = Tok> + '_ {
    tokenize(src, ra_ap_rustc_lexer::FrontmatterAllowed::No).map(|t| Tok {
        kind: t.kind,
        len: t.len as usize,
    })
}

/// A copy of `line` with every char whose file byte offset fails `keep`
/// replaced by a single space (kept chars are verbatim, so a pattern still
/// matches real text). `offset` is the byte position of `line` within its
/// file. Masked-out multi-byte chars collapse to one space - columns drift
/// only inside the ignored text, which never carries a reported match. Region
/// scoping and test-code masking compose through `keep`.
pub fn mask_line_by(line: &str, offset: usize, keep: impl Fn(usize) -> bool) -> String {
    let mut out = String::with_capacity(line.len());
    for (j, ch) in line.char_indices() {
        if keep(offset + j) {
            out.push(ch);
        } else {
            out.push(' ');
        }
    }
    out
}

/// A reconstructed import and its byte range in the unprojected source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseStmt {
    pub bytes: std::ops::Range<usize>,
    pub joined: String,
}

/// Recognize lexical imports, including import-shaped macro input. Macros
/// can emit those imports, so excluding them would give an ownership rule a
/// bypass. Only files whose names end in `.rs` reach it: textlint refuses a
/// lexical rule that could select anything else.
pub fn use_statements(src: &str, regions: &[Region]) -> Vec<UseStmt> {
    let mut tokens = tokens(src)
        .scan(0, |offset, token| {
            let start = *offset;
            *offset += token.len;
            Some((start, *offset, token.kind))
        })
        .peekable();
    let mut out = Vec::new();
    while let Some((start, end, kind)) = tokens.next() {
        if kind != TokenKind::Ident || &src[start..end] != "use" {
            continue;
        }
        let mut braces = 0usize;
        while let Some(&(at, end, kind)) = tokens.peek() {
            match kind {
                TokenKind::Ident if &src[at..end] == "use" => break,
                TokenKind::OpenBrace => braces += 1,
                TokenKind::CloseBrace if braces > 0 => braces -= 1,
                TokenKind::Semi if braces == 0 => {
                    out.push(UseStmt {
                        bytes: start..end,
                        joined: join_range(src, regions, start, end),
                    });
                    tokens.next();
                    break;
                }
                TokenKind::Ident
                | TokenKind::RawIdent
                | TokenKind::Colon
                | TokenKind::Star
                | TokenKind::Dollar
                | TokenKind::Comma
                | TokenKind::Whitespace
                | TokenKind::LineComment { .. }
                | TokenKind::BlockComment { .. } => {}
                _ => break,
            }
            tokens.next();
        }
    }
    out
}

/// Flatten `src[start..end]` to one line: comment bytes and whitespace runs
/// become a single space, code is verbatim (so `foo::bar` stays adjacent).
fn join_range(src: &str, regions: &[Region], start: usize, end: usize) -> String {
    let mut joined = String::new();
    let mut prev_space = false;
    for (k, ch) in src[start..end].char_indices() {
        let drop = ch.is_whitespace() || regions.get(start + k).copied() == Some(Region::Comment);
        if drop {
            if !prev_space {
                joined.push(' ');
                prev_space = true;
            }
        } else {
            joined.push(ch);
            prev_space = false;
        }
    }
    joined.trim().to_string()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn imports(src: &str) -> Vec<UseStmt> {
        use_statements(src, &classify(src))
    }

    fn mask_line(line: &str, offset: usize, regions: &[Region], target: Region) -> String {
        mask_line_by(line, offset, |b| regions.get(b).copied() == Some(target))
    }

    #[test]
    fn raw_c_string_does_not_swallow_the_code_after_it() {
        // An older tokenizer read `cr#"a"b"#` as a string ending at the first
        // quote, then opened another string at the closing one and swallowed
        // the following function as string content.
        let src = "const S: &CStr = cr#\"a\"b\"#;\nfn production() { let _ = 1e-9; }\n";
        let regs = classify(src);
        let line = src.lines().nth(1).unwrap();
        let offset = src.find("fn production").unwrap();
        assert_eq!(mask_line(line, offset, &regs, Region::Code), line);
    }

    fn regions_of(src: &str) -> Vec<Region> {
        classify(src)
    }

    #[test]
    fn classify_tiles_the_whole_input() {
        let src = "let x = \"hi\"; // c\n";
        assert_eq!(classify(src).len(), src.len());
    }

    #[test]
    fn string_and_comment_regions_are_labelled() {
        let src = r#"let m = "a, got b"; // note"#;
        let regs = regions_of(src);
        // The `,` inside the string is Str, not Code.
        let comma = src.find(',').unwrap();
        assert_eq!(regs[comma], Region::Str);
        // The `note` in the trailing comment is Comment.
        let note = src.find("note").unwrap();
        assert_eq!(regs[note], Region::Comment);
        // The leading `let` is Code.
        assert_eq!(regs[0], Region::Code);
    }

    #[test]
    fn lifetime_is_not_a_char_literal() {
        // The classic trap: `'a` is a lifetime (Code), `'x'` is a char (Str).
        let src = "fn f<'a>(c: char) { let _ = 'x'; }";
        let regs = regions_of(src);
        let life = src.find("'a").unwrap();
        assert_eq!(regs[life], Region::Code);
        let ch = src.find("'x'").unwrap();
        assert_eq!(regs[ch], Region::Str);
    }

    #[test]
    fn raw_string_hashes_and_content_are_str() {
        let src = "r#\"a // not a comment\"#";
        let regs = regions_of(src);
        // The `//` inside a raw string must NOT be seen as a comment.
        let slashes = src.find("//").unwrap();
        assert_eq!(regs[slashes], Region::Str);
    }

    #[test]
    fn use_statement_single_line() {
        let s = imports("use tracing::info;\n");
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].bytes, 0.."use tracing::info;".len());
        assert_eq!(s[0].joined, "use tracing::info;");
    }

    #[test]
    fn use_statement_wrapped_across_lines_is_joined() {
        // rustfmt-style wrap: the full path is on no single physical line.
        let src = "use tracing::{\n    info,\n    warn,\n};\nfn f() {}\n";
        let s = imports(src);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].bytes, 0..src.find(';').unwrap() + 1);
        assert_eq!(s[0].joined, "use tracing::{ info, warn, };");
        // `use tracing::` and the imported names are matchable on one line.
        assert!(s[0].joined.contains("use tracing::"));
        assert!(s[0].joined.contains("warn"));
    }

    #[test]
    fn use_statement_semicolon_inside_braces_is_not_the_end() {
        // A `;`-free brace group; the terminating `;` is the statement's own.
        let src = "use a::{b, c};\nlet x = 1;\n";
        let s = imports(src);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].joined, "use a::{b, c};");
        assert_eq!(s[0].bytes, 0..src.find(';').unwrap() + 1);
    }

    #[test]
    fn use_keyword_in_string_or_comment_is_not_a_statement() {
        let src = "let s = \"use x::y;\";\n// use a::b;\n";
        assert!(imports(src).is_empty());
    }

    #[test]
    fn precise_capturing_bound_is_not_a_use_statement() {
        // `use<'a>` is the Rust 2024 precise-capturing bound, not an import;
        // it must not open a statement that swallows the real `use` below.
        let src = "fn f<'a>(x: &'a u8) -> impl Sized + use<'a> { x }\nuse a::b;\n";
        let s = imports(src);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].joined, "use a::b;");
        assert_eq!(&src[s[0].bytes.clone()], "use a::b;");
        let spaced = imports("fn g() -> impl Sized + use /* c */ <> {}\nuse c::d;\n");
        assert_eq!(spaced.len(), 1);
        assert_eq!(spaced[0].joined, "use c::d;");
    }

    #[test]
    fn mask_line_keeps_only_target_region() {
        let line = r#"foo("bar"); // baz"#;
        let regs = classify(line);
        let code = mask_line(line, 0, &regs, Region::Code);
        // Code view keeps foo(...); and blanks the string body + comment.
        assert!(code.contains("foo("));
        assert!(!code.contains("bar"));
        assert!(!code.contains("baz"));
        let strs = mask_line(line, 0, &regs, Region::Str);
        assert!(strs.contains("bar"));
        assert!(!strs.contains("foo"));
    }
}
