//! Cargo formatting invocation.
use crate::output::ConsoleSession;
use crate::{error::DevError, lockfile};

// Cargo and rustfmt interpret the forwarded arguments. The optional hold
// protects tree policy and recovery, including before `fmt --check`. Without
// tree edits to apply, direct formatting can overlap another brokkr command.
pub(crate) fn cmd_fmt(
    console: &ConsoleSession,
    args: &[String],
    lock: Option<&lockfile::LockGuard>,
) -> Result<(), DevError> {
    let mut cargo_args: Vec<String> = vec!["fmt".into()];
    cargo_args.extend(args.iter().cloned());
    match crate::runnables::run_cargo(console, &cargo_args, lock)? {
        0 => Ok(()),
        code => Err(DevError::ExitCode(code)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Component, Path, PathBuf};

    use syn::{Attribute, Item, Lit, Meta};

    /// Lexical normalization, so `src/lock/../lock_probe.rs` and
    /// `src/lock_probe.rs` compare equal.
    fn normalize(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for part in path.components() {
            match part {
                Component::ParentDir => {
                    out.pop();
                }
                Component::CurDir => {}
                other => out.push(other),
            }
        }
        out
    }

    fn path_attr(attrs: &[Attribute]) -> Option<String> {
        attrs.iter().find_map(|attr| match &attr.meta {
            Meta::NameValue(nv) if nv.path.is_ident("path") => match &nv.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: Lit::Str(s), ..
                }) => Some(s.value()),
                _ => None,
            },
            _ => None,
        })
    }

    fn cfg_false(attrs: &[Attribute]) -> bool {
        attrs.iter().any(|attr| match &attr.meta {
            Meta::List(list) if list.path.is_ident("cfg") => list.tokens.to_string() == "false",
            _ => false,
        })
    }

    #[derive(Default)]
    struct Wiring {
        /// Files a literal item-position `include!` splices in.
        included: BTreeSet<PathBuf>,
        /// Files a file-scope `#[cfg(false)] #[path]` module names.
        aliased: BTreeSet<PathBuf>,
        /// Files an ordinary file-scope out-of-line module names.
        modules: BTreeSet<PathBuf>,
    }

    impl Wiring {
        fn includes(&mut self, dir: &Path, items: &[Item]) {
            for item in items {
                match item {
                    Item::Macro(m) if m.mac.path.is_ident("include") => {
                        let lit: syn::LitStr = m.mac.parse_body().expect("a literal include! path");
                        self.included.insert(normalize(&dir.join(lit.value())));
                    }
                    Item::Mod(m) => {
                        if let Some((_, inner)) = &m.content {
                            self.includes(dir, inner);
                        }
                    }
                    _ => {}
                }
            }
        }

        fn file(&mut self, path: &Path) {
            let text = std::fs::read_to_string(path).expect("read a source file");
            let file = syn::parse_file(&text)
                .unwrap_or_else(|e| panic!("{} does not parse: {e}", path.display()));
            let dir = path.parent().expect("a source file has a directory");
            // `include!` is relative to the calling file, inline modules or not.
            self.includes(dir, &file.items);
            let stem = path.file_stem().expect("a source file has a stem");
            let mod_rs = ["mod", "main", "lib"].iter().any(|s| stem == *s);
            let child_dir = if mod_rs {
                dir.to_path_buf()
            } else {
                dir.join(stem)
            };
            for item in &file.items {
                let Item::Mod(m) = item else { continue };
                if m.content.is_some() {
                    continue;
                }
                match path_attr(&m.attrs) {
                    Some(p) if cfg_false(&m.attrs) => {
                        self.aliased.insert(normalize(&dir.join(p)));
                    }
                    Some(p) => {
                        self.modules.insert(normalize(&dir.join(p)));
                    }
                    None => {
                        let name = m.ident.to_string();
                        let flat = child_dir.join(format!("{name}.rs"));
                        let nested = child_dir.join(&name).join("mod.rs");
                        self.modules.insert(normalize(if nested.exists() {
                            &nested
                        } else {
                            &flat
                        }));
                    }
                }
            }
        }
    }

    fn walk(dir: &Path, wiring: &mut Wiring) {
        for entry in std::fs::read_dir(dir).expect("list a source directory") {
            let path = entry.expect("read a directory entry").path();
            if path.is_dir() {
                walk(&path, wiring);
            } else if path.extension().is_some_and(|e| e == "rs") {
                wiring.file(&path);
            }
        }
    }

    /// rustfmt walks module declarations and never follows `include!`, so a
    /// spliced file is formatted, by `brokkr fmt` and check's `fmt` phase
    /// alike, only when some declaration names it: an ordinary module
    /// elsewhere, or a `#[cfg(false)] #[path]` alias, which rustfmt follows
    /// whatever its cfg. This checks that wiring from source; it does not
    /// run rustfmt, so it assumes the declaring files are themselves reached.
    #[test]
    fn every_included_file_is_declared_for_rustfmt() {
        let mut wiring = Wiring::default();
        walk(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut wiring,
        );
        assert!(!wiring.included.is_empty());
        let unreached: Vec<_> = wiring
            .included
            .iter()
            .filter(|p| !wiring.aliased.contains(*p) && !wiring.modules.contains(*p))
            .collect();
        assert!(
            unreached.is_empty(),
            "included but outside rustfmt's walk; add a cfg(false) path module beside the include: {unreached:?}"
        );
        let stale: Vec<_> = wiring
            .aliased
            .iter()
            .filter(|p| !wiring.included.contains(*p) || wiring.modules.contains(*p))
            .collect();
        assert!(
            stale.is_empty(),
            "a cfg(false) path module names a file no include! splices, or one an ordinary module already reaches: {stale:?}"
        );
    }
}
