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

    /// Every `include!` the crate may spell, as (including file, inline
    /// module path, included file), one entry per site. All of them share the
    /// lock cluster between the main binary and the standalone rustc guard;
    /// extracting the lock crate deletes them. Splitting a module across files
    /// is not on this list: give the file a module of its own.
    const SITES: &[(&str, &str, &str)] = &[
        ("src/bin/rustc_guard.rs", "lock_probe", "src/lock_probe.rs"),
        ("src/bin/rustc_guard.rs", "lock_record", "src/lock_record.rs"),
        (
            "src/bin/rustc_guard.rs",
            "user_dirs::layout",
            "src/user_dirs/lock_layout.rs",
        ),
        (
            "src/bin/rustc_guard.rs",
            "user_dirs::paths",
            "src/user_dirs/paths.rs",
        ),
        ("src/lock/mod.rs", "lock_probe", "src/lock_probe.rs"),
        ("src/lock/mod.rs", "lock_probe", "src/lock_tokens.rs"),
        ("src/lock/mod.rs", "lock_record", "src/lock_record.rs"),
        ("src/lock/mod.rs", "lock_record", "src/lock_record_codec.rs"),
        ("src/lock_probe.rs", "protocol", "src/lock_protocol.rs"),
        ("src/user_dirs/paths.rs", "protocol", "src/lock_protocol.rs"),
    ];

    /// How rustfmt reaches each included file, as (declaring file, declared
    /// file): the never-compiled `#[cfg(false)] #[path]` aliases, which
    /// rustfmt follows whatever their cfg.
    const ALIASES: &[(&str, &str)] = &[
        ("src/lock/mod.rs", "src/lock_probe.rs"),
        ("src/lock/mod.rs", "src/lock_protocol.rs"),
        ("src/lock/mod.rs", "src/lock_record.rs"),
        ("src/lock/mod.rs", "src/lock_record_codec.rs"),
        ("src/lock/mod.rs", "src/lock_tokens.rs"),
    ];

    /// The one alias for a file nothing includes: `build.rs` compiles the
    /// launch helper as its own crate, and this puts it in rustfmt's walk.
    /// It outlives the lock crate.
    const HELPER_ALIAS: (&str, &str) = ("build.rs", "src/launch/helper_main.rs");

    /// The included files an ordinary module reaches instead.
    const MODULES: &[(&str, &str)] = &[
        ("src/user_dirs.rs", "src/user_dirs/lock_layout.rs"),
        ("src/user_dirs.rs", "src/user_dirs/paths.rs"),
    ];

    type Site = (String, String, String);
    type Declaration = (String, String);

    #[derive(Default)]
    struct Wiring {
        root: PathBuf,
        /// Literal item-position `include!` sites.
        sites: Vec<Site>,
        /// Files a file-scope `#[cfg(false)] #[path]` module names.
        aliased: BTreeSet<Declaration>,
        /// Files an ordinary file-scope out-of-line module names.
        modules: BTreeSet<Declaration>,
        /// Files whose spelled `include!` count differs from their item sites.
        unrecognized: Vec<String>,
    }

    /// Counts every spelled `include!`, at any depth: fn bodies, expression
    /// position, macro arguments, computed paths. String literals are tokens
    /// of their own, so source fixtures that mention it do not count.
    fn spelled_includes(tokens: proc_macro2::TokenStream) -> usize {
        let mut count = 0;
        let mut after_include = false;
        for tree in tokens {
            match tree {
                proc_macro2::TokenTree::Ident(ident) => {
                    after_include = ident == "include";
                    continue;
                }
                proc_macro2::TokenTree::Punct(p) if after_include && p.as_char() == '!' => {
                    count += 1;
                }
                proc_macro2::TokenTree::Group(g) => count += spelled_includes(g.stream()),
                _ => {}
            }
            after_include = false;
        }
        count
    }

    impl Wiring {
        fn relative(&self, path: &Path) -> String {
            let path = normalize(path);
            path.strip_prefix(&self.root)
                .unwrap_or(&path)
                .display()
                .to_string()
        }

        fn includes(&mut self, file: &str, dir: &Path, module: &[String], items: &[Item]) {
            for item in items {
                match item {
                    Item::Macro(m) if m.mac.path.is_ident("include") => {
                        let lit: syn::LitStr = m.mac.parse_body().expect("a literal include! path");
                        let target = self.relative(&dir.join(lit.value()));
                        self.sites
                            .push((file.to_owned(), module.join("::"), target));
                    }
                    Item::Mod(m) => {
                        if let Some((_, inner)) = &m.content {
                            let mut nested = module.to_vec();
                            nested.push(m.ident.to_string());
                            self.includes(file, dir, &nested, inner);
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
            let name = self.relative(path);
            let tokens: proc_macro2::TokenStream = text.parse().expect("a source file lexes");
            let before = self.sites.len();
            let dir = path.parent().expect("a source file has a directory");
            // `include!` is relative to the calling file, inline modules or not.
            self.includes(&name, dir, &[], &file.items);
            if spelled_includes(tokens) != self.sites.len() - before {
                self.unrecognized.push(name.clone());
            }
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
                        let declared = self.relative(&dir.join(p));
                        self.aliased.insert((name.clone(), declared));
                    }
                    Some(p) => {
                        let declared = self.relative(&dir.join(p));
                        self.modules.insert((name.clone(), declared));
                    }
                    None => {
                        let module = m.ident.to_string();
                        let flat = child_dir.join(format!("{module}.rs"));
                        let nested = child_dir.join(&module).join("mod.rs");
                        let declared = self.relative(if nested.exists() { &nested } else { &flat });
                        self.modules.insert((name.clone(), declared));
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

    fn owned(entries: &[(&str, &str)]) -> BTreeSet<Declaration> {
        entries
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    /// `include!` is closed to the listed lock-cluster sites, in `src/` and
    /// `build.rs` alike, and rustfmt still reaches each included file. This
    /// reads source spelling: it does not expand macros, and it does not run
    /// rustfmt, so it assumes the declaring files are themselves reached.
    #[test]
    fn include_is_closed_to_the_shared_lock_sites() {
        let root = normalize(Path::new(env!("CARGO_MANIFEST_DIR")));
        let mut wiring = Wiring {
            root: root.clone(),
            ..Wiring::default()
        };
        walk(&root.join("src"), &mut wiring);
        wiring.file(&root.join("build.rs"));
        assert!(
            wiring.unrecognized.is_empty(),
            "include! outside item position or with a computed path; give the file a module: {:?}",
            wiring.unrecognized
        );
        let mut found = wiring.sites.clone();
        found.sort();
        let mut expected: Vec<Site> = SITES
            .iter()
            .map(|(a, b, c)| ((*a).to_owned(), (*b).to_owned(), (*c).to_owned()))
            .collect();
        expected.sort();
        assert_eq!(
            found, expected,
            "include! sites differ from SITES; split a module with real submodules, and drop entries the lock crate retired"
        );
        let mut aliases = owned(ALIASES);
        aliases.insert((HELPER_ALIAS.0.to_owned(), HELPER_ALIAS.1.to_owned()));
        assert_eq!(
            wiring.aliased, aliases,
            "cfg(false) path aliases differ from ALIASES"
        );
        let reached = owned(MODULES);
        let missing: Vec<_> = reached.difference(&wiring.modules).collect();
        assert!(missing.is_empty(), "MODULES entries no longer declared: {missing:?}");
        let declared: BTreeSet<&str> = ALIASES.iter().chain(MODULES).map(|(_, f)| *f).collect();
        let included: BTreeSet<&str> = SITES.iter().map(|(_, _, f)| *f).collect();
        assert_eq!(
            included, declared,
            "every included file needs exactly one way into rustfmt's walk"
        );
    }
}
