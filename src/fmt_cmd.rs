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

    use crate::test_code::{is_named, path_attr};
    use syn::ext::IdentExt;
    use syn::{Attribute, Item, Meta};

    /// Lexical normalization, so `src/launch/../build.rs` and `src/build.rs`
    /// compare equal.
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

    fn cfg_false(attrs: &[Attribute]) -> bool {
        attrs.iter().any(|attr| match &attr.meta {
            Meta::List(list) if is_named(&list.path, "cfg") => list.tokens.to_string() == "false",
            _ => false,
        })
    }

    /// The one `cfg(false)` alias the tree keeps, as (declaring file,
    /// declared file): `build.rs` compiles the launch helper as its own
    /// crate, and this puts it in rustfmt's walk, which follows module
    /// declarations whatever their cfg.
    const HELPER_ALIAS: (&str, &str) = ("build.rs", "src/launch/helper_main.rs");

    type Declaration = (String, String);

    #[derive(Default)]
    struct Wiring {
        root: PathBuf,
        /// Files a file-scope `#[cfg(false)] #[path]` module names.
        aliased: BTreeSet<Declaration>,
        /// Files that spell `include!` anywhere.
        including: Vec<String>,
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
                    after_include = ident.unraw() == "include";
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

    #[test]
    fn raw_wiring_counts_as_source_wiring() {
        let tokens = r#"#[r#cfg(false)] #[r#path = "alias.rs"] mod alias;"#;
        let file = syn::parse_file(tokens).expect("parse alias");
        let Item::Mod(module) = &file.items[0] else {
            panic!("expected module");
        };
        assert!(cfg_false(&module.attrs));
        assert_eq!(path_attr(&module.attrs).as_deref(), Some("alias.rs"));
        let tokens = r#"r#include!("fragment.rs")"#.parse().expect("tokens");
        assert_eq!(spelled_includes(tokens), 1);
    }

    impl Wiring {
        fn relative(&self, path: &Path) -> String {
            let path = normalize(path);
            path.strip_prefix(&self.root)
                .unwrap_or(&path)
                .display()
                .to_string()
        }

        fn file(&mut self, path: &Path) {
            let text = std::fs::read_to_string(path).expect("read a source file");
            let file = syn::parse_file(&text)
                .unwrap_or_else(|e| panic!("{} does not parse: {e}", path.display()));
            let name = self.relative(path);
            let tokens: proc_macro2::TokenStream = text.parse().expect("a source file lexes");
            if spelled_includes(tokens) != 0 {
                self.including.push(name.clone());
            }
            let dir = path.parent().expect("a source file has a directory");
            for item in &file.items {
                let Item::Mod(m) = item else { continue };
                if m.content.is_none()
                    && cfg_false(&m.attrs)
                    && let Some(p) = path_attr(&m.attrs)
                {
                    let declared = self.relative(&dir.join(p));
                    self.aliased.insert((name.clone(), declared));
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

    /// No source file spells `include!`, in `src/`, the workspace's member
    /// crates under `crates/` or `build.rs`: share source through a crate or
    /// a module, and split a module with real submodules. The only rustfmt
    /// alias is the launch helper's. This reads source spelling; it does not
    /// expand macros.
    #[test]
    fn no_source_file_includes_another() {
        let root = normalize(Path::new(env!("CARGO_MANIFEST_DIR")));
        let mut wiring = Wiring {
            root: root.clone(),
            ..Wiring::default()
        };
        walk(&root.join("src"), &mut wiring);
        walk(&root.join("crates"), &mut wiring);
        wiring.file(&root.join("build.rs"));
        assert!(
            wiring.including.is_empty(),
            "include! is closed; give the file a module or a crate: {:?}",
            wiring.including
        );
        let expected = BTreeSet::from([(HELPER_ALIAS.0.to_owned(), HELPER_ALIAS.1.to_owned())]);
        assert_eq!(
            wiring.aliased, expected,
            "cfg(false) path aliases differ from the launch helper's"
        );
    }
}
