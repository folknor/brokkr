//! Compare this installation with an unbuilt checkout. Only declarations
//! are evidence here. The upgrade test measures actual compiler work.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use brokkr_build_store::{BUILD_GENERATION, SCHEMA_VERSION};
use brokkr_lock::protocol::GUARD_PROTOCOL;
use serde::Serialize;
use syn::{Expr, Item, Lit};

use crate::error::DevError;
use crate::output::{ConsoleSession, format_duration};
use crate::{build_store, check_cmd, config, fs_probe, project, startup, user_dirs};

fn source(path: &Path) -> Option<syn::File> {
    let (mut file, _) = fs_probe::open_regular(path, fs_probe::LeafSymlinks::Follow).ok()??;
    syn::parse_file(&std::io::read_to_string(&mut file).ok()?).ok()
}

fn constant<'a>(file: &'a syn::File, name: &str) -> Option<&'a Expr> {
    let mut matches = file.items.iter().filter_map(|item| match item {
        Item::Const(c) if c.ident == name => Some(c.expr.as_ref()),
        _ => None,
    });
    let value = matches.next()?;
    matches.next().is_none().then_some(value)
}

fn number(expr: &Expr) -> Option<u32> {
    let Expr::Lit(value) = expr else { return None };
    let Lit::Int(n) = &value.lit else { return None };
    n.base10_parse().ok()
}

fn generation(file: &syn::File) -> Option<(u32, String)> {
    let Expr::Tuple(pair) = constant(file, "BUILD_GENERATION")? else {
        return None;
    };
    let n = number(pair.elems.first()?)?;
    let Expr::Lit(reason) = pair.elems.last()? else {
        return None;
    };
    let Lit::Str(reason) = &reason.lit else {
        return None;
    };
    let reason = reason.value();
    (pair.elems.len() == 2 && (n == 0 || !reason.trim().is_empty())).then_some((n, reason))
}

fn schema(file: &syn::File) -> Option<i64> {
    let Expr::Field(field) = constant(file, "SCHEMA_VERSION")? else {
        return None;
    };
    if !matches!(&*field.base, Expr::Path(p) if p.path.is_ident("SCHEMA"))
        || !matches!(&field.member, syn::Member::Named(n) if n == "version")
    {
        return None;
    }
    let Expr::Struct(value) = constant(file, "SCHEMA")? else {
        return None;
    };
    value.fields.iter().find_map(|field| match &field.member {
        syn::Member::Named(n) if n == "version" => number(&field.expr).map(i64::from),
        _ => None,
    })
}

fn cargo_pin(text: &str) -> Option<(String, String)> {
    let manifest = text.parse::<toml::Table>().ok()?;
    let cargo = manifest.get("dependencies")?.get("cargo")?;
    Some((
        cargo.get("git")?.as_str()?.into(),
        cargo.get("rev")?.as_str()?.into(),
    ))
}

#[derive(Default, Serialize)]
struct Preview {
    builds_kept: Option<bool>,
    install_while_busy: Option<bool>,
    reasons: Vec<String>,
    cold_check_us: BTreeMap<PathBuf, Option<u64>>,
}

impl Preview {
    // A known incompatibility takes precedence over missing evidence.
    fn compatibility(&mut self, name: &str, installed: i64, checkout: Option<i64>) {
        match checkout {
            Some(new) if new != installed => {
                self.install_while_busy = Some(false);
                self.reasons.push(format!("{name} {installed} to {new}"));
            }
            None => {
                if self.install_while_busy == Some(true) {
                    self.install_while_busy = None;
                }
                self.reasons.push(format!("checkout {name} unknown"));
            }
            _ => {}
        }
    }

    fn compare(
        generation: Option<(u32, String)>,
        schema: Option<i64>,
        format: Option<u32>,
        guard: Option<u32>,
        same_cargo: Option<bool>,
        pinned: bool,
    ) -> Self {
        let mut report = Self {
            install_while_busy: Some(true),
            ..Self::default()
        };
        let old = BUILD_GENERATION.0;
        match generation {
            Some((new, reason)) if new > old => {
                report.builds_kept = Some(false);
                report
                    .reasons
                    .push(format!("build generation {old} to {new}: {reason}"));
            }
            Some((new, _)) if new == old => {
                if schema.is_some_and(|n| n >= SCHEMA_VERSION) && same_cargo == Some(true) {
                    report.builds_kept = Some(true);
                }
            }
            Some((new, _)) => report
                .reasons
                .push(format!("older build generation {new}, installed {old}")),
            None => report
                .reasons
                .push("checkout build generation unknown".into()),
        }
        match same_cargo {
            Some(false) => report.reasons.push("linked Cargo changes".into()),
            None => report.reasons.push("linked Cargo unknown".into()),
            Some(true) => {}
        }
        report.compatibility("build schema", SCHEMA_VERSION, schema);
        report.compatibility(
            "rustc guard protocol",
            GUARD_PROTOCOL.into(),
            guard.map(i64::from),
        );
        // A retained versioned front end still reads the old CLI's plans.
        if !pinned && format != Some(brokkr_build_plan::FORMAT) {
            report.compatibility(
                "plan format",
                brokkr_build_plan::FORMAT.into(),
                format.map(i64::from),
            );
            report
                .reasons
                .push("no versioned front end for waiting commands".into());
        }
        if report.install_while_busy != Some(true) {
            report
                .reasons
                .push("commands keep their original brokkr".into());
        }
        report
    }

    fn costs(&mut self) {
        let Some(targets) =
            user_dirs::build_stores().and_then(|list| build_store::listed(&list).ok())
        else {
            self.reasons.push("project list unknown".into());
            return;
        };
        let host = config::hostname().ok();
        for target in targets {
            if !target.is_absolute() || !target.join(brokkr_build_store::CONTAINER).is_dir() {
                continue;
            }
            let Some(parent) = target.parent() else {
                continue;
            };
            let root = project::find_config_dir(parent).unwrap_or_else(|| parent.to_owned());
            self.cold_check_us.entry(root.clone()).or_insert_with(|| {
                host.as_ref().and_then(|h| {
                    check_cmd::runtime_budget::last_cold(&root, h)
                        .ok()
                        .flatten()
                })
            });
        }
        if self.cold_check_us.is_empty() {
            self.reasons.push("no known project costs".into());
        }
    }

    fn print(&self, console: &ConsoleSession, json: bool) -> Result<(), DevError> {
        if json {
            return Ok(console.try_data_stdout(&serde_json::to_string(self)?)?);
        }
        console.try_data_stdout(match self.builds_kept {
            Some(true) => "builds kept",
            Some(false) => "builds will be rebuilt",
            None => "build reuse unknown",
        })?;
        console.try_data_stdout(match self.install_while_busy {
            Some(true) => "can install while commands run or wait",
            Some(false) => "wait until no commands run or wait",
            None => "compatibility unknown, wait until no commands run or wait",
        })?;
        for reason in &self.reasons {
            console.try_data_stdout(reason)?;
        }
        for (root, us) in &self.cold_check_us {
            let wall = us.map_or_else(
                || "unknown".into(),
                |us| format_duration(Duration::from_micros(us)),
            );
            console.try_data_stdout(&format!(
                "{}: last cold check {wall}",
                crate::output::path(root)
            ))?;
        }
        Ok(())
    }
}

// A development binary can't speak for a different installed executable.
// Never probe --version: it can contact a results server.
fn running_installation(root: &Path) -> Option<bool> {
    use crate::build_info::{InstallRoot, install_root};
    let env = crate::rustflags::EffectiveEnv::new(&[]);
    let dir = match install_root(root, root, env).ok()? {
        InstallRoot::Default(dir) | InstallRoot::Environment(dir) => dir,
        InstallRoot::Overridden(_) => return None,
    };
    let installed = dir.join("bin/brokkr").metadata().ok()?;
    let running = std::fs::metadata("/proc/self/exe").ok()?;
    Some((installed.dev(), installed.ino()) == (running.dev(), running.ino()))
}

pub(super) fn run(console: &ConsoleSession, json: bool) -> Result<(), DevError> {
    let root = startup::cwd()?;
    let mut preview = Preview::default();
    if !super::own_manifests(root) {
        return Err(DevError::Refused(
            "run install --preview in brokkr's checkout root".into(),
        ));
    }
    if running_installation(root) != Some(true) {
        preview.reasons.push(
            "installed version unknown, run the installed brokkr with install --preview".into(),
        );
    } else {
        let records = source(&root.join("crates/build-store/src/records.rs"));
        let format = source(&root.join("crates/build-plan/src/lib.rs"))
            .and_then(|file| number(constant(&file, "FORMAT")?));
        let cargo = fs_probe::read_text_input(&root.join("cargo-front/Cargo.toml"))
            .ok()
            .and_then(|text| cargo_pin(&text));
        let installed = cargo_pin(include_str!("../../cargo-front/Cargo.toml"));
        let pinned =
            crate::front::program().is_ok_and(|path| path.ends_with(brokkr_build_plan::COMPATIBLE));
        let guard = source(&root.join("crates/lock/src/protocol.rs"))
            .and_then(|file| number(constant(&file, "GUARD_PROTOCOL")?));
        preview = Preview::compare(
            records.as_ref().and_then(generation),
            records.as_ref().and_then(schema),
            format,
            guard,
            installed.zip(cargo).map(|(a, b)| a == b),
            pinned,
        );
        if preview.builds_kept == Some(false) {
            preview.costs();
        }
    }
    preview.print(console, json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_declarations_match_the_compiled_values() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let records = source(&root.join("crates/build-store/src/records.rs")).expect("records");
        assert_eq!(
            generation(&records),
            Some((BUILD_GENERATION.0, BUILD_GENERATION.1.into()))
        );
        assert_eq!(schema(&records), Some(SCHEMA_VERSION));
        let plan = source(&root.join("crates/build-plan/src/lib.rs")).expect("plan");
        assert_eq!(
            constant(&plan, "FORMAT").and_then(number),
            Some(brokkr_build_plan::FORMAT)
        );
        assert!(cargo_pin(include_str!("../../cargo-front/Cargo.toml")).is_some());
    }

    #[test]
    fn reuse_and_waiting_are_independent() {
        let current = Some((BUILD_GENERATION.0, String::new()));
        let schema = Some(SCHEMA_VERSION);
        let format = Some(brokkr_build_plan::FORMAT);
        let changed = Some(brokkr_build_plan::FORMAT + 1);
        let guard = Some(GUARD_PROTOCOL);
        let answers = |p: Preview| (p.builds_kept, p.install_while_busy);
        let forecast =
            |s, f, g, c, pinned| answers(Preview::compare(current.clone(), s, f, g, c, pinned));
        let yes = Some(true);
        let no = Some(false);
        assert_eq!(forecast(schema, format, guard, yes, false), (yes, yes));
        assert_eq!(
            forecast(Some(SCHEMA_VERSION + 1), format, guard, yes, true),
            (yes, no)
        );
        assert_eq!(forecast(schema, changed, guard, no, false), (None, no));
        assert_eq!(forecast(schema, format, None, yes, true), (yes, None));
        assert_eq!(forecast(None, None, None, None, false), (None, None));
        let loss = Some((BUILD_GENERATION.0 + 1, "new layout".into()));
        let report = Preview::compare(loss, schema, changed, guard, no, true);
        assert!(report.reasons[0].contains("new layout"));
        assert_eq!(answers(report), (no, yes));
    }
}
