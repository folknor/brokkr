//! `brokkr stack`: the stack lifecycle commands and the grouped listing.
//!
//! `up`, `restart` and `start` run under the dispatch hold with the
//! project's config. The listing, `down` and member `stop` read no config: they act on
//! the per-user stack records and the serve registry alone, so a deleted
//! checkout or a broken `brokkr.toml` cannot strand a stack. Their selector
//! is a stack name at the current state root, or `key:KEY`, a slot's file
//! key as the listing prints it, which works from anywhere.
//!
//! A selector that names no slot anything knows of (no lock file, so no
//! operation ever ran there, and no registry entry tagged with it) is
//! reported not up without acquiring anything: lock files are never
//! removed, so a typo must not create one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::ops::{self, Context};
use super::state::{Kind, Probe, Record, Slot, Store};
use crate::cli::{StackAction, StackCmd};
use crate::error::DevError;
use crate::lockfile::LockGuard;
use crate::output::{self, ConsoleSession};
use crate::project::Detection;
use crate::serve;
use brokkr_lock::RunToken;

/// Which listing to print.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Listing {
    /// Bare `brokkr serve`: every outstanding generation, stack members
    /// grouped under their stack.
    Serves,
    /// Bare `brokkr stack`: the stacks alone.
    Stacks,
}

/// `stack up`, `stack restart` and `stack start`, under the dispatch hold.
pub(crate) fn run_locked(
    console: &ConsoleSession,
    lock: &LockGuard,
    cmd: &StackCmd,
    detection: &Detection,
) -> Result<(), DevError> {
    let cx = Context {
        console,
        lock,
        detection,
    };
    match &cmd.action {
        Some(StackAction::Up { stack }) => ops::up(&cx, stack),
        Some(StackAction::Restart { stack, member }) => ops::restart(&cx, stack, member.as_deref()),
        Some(StackAction::Start { stack, member }) => ops::start(&cx, stack, member),
        _ => Err(DevError::Internal(
            "a stack mode that reads no config reached the locked path".into(),
        )),
    }
}

/// The listing, `stack down` and `stack stop`: no hold, no config.
pub(crate) fn run_unlocked(
    console: &ConsoleSession,
    cmd: &StackCmd,
    detection: Option<&Detection>,
) -> Result<(), DevError> {
    let (selector, member) = match &cmd.action {
        None => return list(console, Listing::Stacks),
        Some(StackAction::Down { stack }) => (stack, None),
        Some(StackAction::Stop { stack, member }) => (stack, Some(member.as_str())),
        Some(StackAction::Forget { stack, operation }) => {
            return forget(console, stack, operation, detection);
        }
        Some(StackAction::Up { .. } | StackAction::Restart { .. } | StackAction::Start { .. }) => {
            return Err(DevError::Internal(
                "a stack mode that reads config reached the unlocked path".into(),
            ));
        }
    };
    let Some(slot) = resolve(selector, detection)? else {
        console.run_msg(&format!("stack {selector} is not up"));
        return Ok(());
    };
    match member {
        None => ops::down(console, &slot),
        Some(member) => ops::stop_member(console, &slot, member),
    }
}

/// `brokkr stack forget STACK OPID`. The slot is resolved without waiting:
/// a key is used as given, and a name at this state root gives its key.
/// The edit itself is [`Store::forget_launch`].
fn forget(
    console: &ConsoleSession,
    selector: &str,
    operation: &str,
    detection: Option<&Detection>,
) -> Result<(), DevError> {
    let Some(id) = RunToken::parse(operation).filter(|id| id.as_str() == operation) else {
        return Err(DevError::Usage(format!(
            "'{operation}' is not an operation id; `brokkr stack` lists the ones outstanding"
        )));
    };
    let (key, expected) = match selector.strip_prefix("key:") {
        Some(key) => (key.to_owned(), None),
        None => match resolve(selector, detection)? {
            Some(slot) => (slot.key(), Some(slot)),
            None => {
                return Err(DevError::Refused(format!(
                    "stack {selector} has no record here"
                )));
            }
        },
    };
    let store = Store::existing()
        .map_err(super::once::state_error)?
        .ok_or_else(|| DevError::Refused("no stack has ever run as this user".into()))?;
    store
        .forget_launch(console, &key, expected.as_ref(), &id)
        .map_err(super::once::state_error)?;
    console.run_msg(&format!(
        "forgot the once steps of operation {operation} on stack key:{key}"
    ));
    Ok(())
}

/// The slot `selector` names, or `None` when nothing knows of it.
fn resolve(selector: &str, detection: Option<&Detection>) -> Result<Option<Slot>, DevError> {
    if let Some(key) = selector.strip_prefix("key:") {
        return by_key(key).map(Some);
    }
    if !serve::valid_name(selector) || selector.starts_with('-') {
        return Err(DevError::Usage(format!(
            "'{selector}' is neither a stack name nor a key:KEY selector"
        )));
    }
    let (root, project) = match detection {
        Some(d) => (
            d.project_root.as_path().to_path_buf(),
            Some(d.project.name().to_owned()),
        ),
        // The config did not load: the root is where it was found, as
        // detection found it.
        None => {
            let cwd = crate::startup::cwd()?;
            let root = crate::project::find_config_dir(cwd).ok_or_else(|| {
                DevError::Refused(format!(
                    "no brokkr.toml in {} or its parent names a stack root here; name the stack \
                     by the key:KEY `brokkr stack` lists",
                    output::path(cwd)
                ))
            })?;
            (root, None)
        }
    };
    let slot = Slot {
        root,
        stack: selector.to_owned(),
        project,
    };
    // Absent only when lock, record and tagged intents all are: a corrupt
    // record is an error, never absence.
    let known = match Store::existing().map_err(super::once::state_error)? {
        Some(store) => {
            store.probe_existing(&slot.key())?.is_some()
                || store
                    .read(&slot)
                    .map_err(super::once::state_error)?
                    .is_some()
        }
        None => false,
    };
    if known || !serve::affiliated(&slot.root, &slot.stack)?.is_empty() {
        Ok(Some(slot))
    } else {
        Ok(None)
    }
}

/// The slot whose file key is `key`: from its record, or, when no record
/// survives, from a registry entry tagged with it. A key names no root, so
/// while an operation holds the slot's lock before publishing its record,
/// the lookup waits for the record or the lock's release.
fn by_key(key: &str) -> Result<Slot, DevError> {
    loop {
        let store = Store::existing().map_err(super::once::state_error)?;
        // Probed before the scans: a lock seen free with nothing found
        // after it is a miss, and a holder that publishes later started
        // after this lookup, as an up may after a down.
        let busy = match &store {
            Some(store) => store.probe_existing(key)? == Some(Probe::Busy),
            None => false,
        };
        if let Some(store) = &store {
            for listed in store.list()? {
                if listed.key != key {
                    continue;
                }
                let record = listed.record.map_err(super::once::state_error)?;
                return Ok(Slot {
                    root: record.root,
                    stack: record.stack,
                    project: record.project,
                });
            }
        }
        for (root, stack) in serve::tagged_slots()? {
            let slot = Slot {
                root,
                stack,
                project: None,
            };
            if slot.key() == key {
                return Ok(slot);
            }
        }
        if !busy {
            return Err(DevError::Refused(format!(
                "no stack has key {key}; `brokkr stack` lists them"
            )));
        }
        std::thread::sleep(ops::DOWN_POLL);
    }
}

/// Print the listing. Reads the stack records and the registry without
/// acquiring, signalling or retiring anything; a record is joined to the
/// registry by token, and a generation counts as a member's only when its
/// intent names the same root, stack, instance and member, as settling
/// judges it.
pub(crate) fn list(console: &ConsoleSession, which: Listing) -> Result<(), DevError> {
    // Records first, then the registry: a generation a record names is
    // published before the record commits it, so one missing from the
    // later registry read is no longer outstanding. A generation started
    // after the record read shows as unaccounted for this one listing.
    let store = Store::existing().map_err(super::once::state_error)?;
    let slots = match &store {
        Some(store) => store.list()?,
        None => Vec::new(),
    };
    let live = serve::listing()?;
    let mut shown: BTreeSet<usize> = BTreeSet::new();
    let mut lines: Vec<String> = Vec::new();
    for listed in &slots {
        let probe = match &store {
            Some(store) => store.probe_existing(&listed.key).map_err(|e| e.to_string()),
            None => Ok(None),
        };
        match &listed.record {
            Ok(record) => {
                render_slot(&mut lines, &listed.key, record, probe, &live, &mut shown);
            }
            Err(e) => lines.push(format!("stack [key:{}] unreadable: {e}", listed.key)),
        }
    }
    // Generations tagged with a slot no record accounts for.
    let mut orphans: BTreeMap<String, (PathBuf, String, Vec<usize>)> = BTreeMap::new();
    for (index, one) in live.iter().enumerate() {
        if shown.contains(&index) {
            continue;
        }
        if let Some((root, _, Some(tag))) = &one.affiliation {
            let key = Slot {
                root: root.clone(),
                stack: tag.stack.clone(),
                project: None,
            }
            .key();
            orphans
                .entry(key)
                .or_insert_with(|| (root.clone(), tag.stack.clone(), Vec::new()))
                .2
                .push(index);
        }
    }
    for (key, (root, stack, indices)) in &orphans {
        lines.push(format!(
            "stack {stack} [key:{key}] has no record, root {}",
            output::path(root)
        ));
        for &index in indices {
            shown.insert(index);
            push_generation(&mut lines, "unaccounted", &live[index]);
        }
    }
    let plain: Vec<&serve::Listed> = live
        .iter()
        .enumerate()
        .filter(|(index, _)| !shown.contains(index))
        .map(|(_, one)| one)
        .collect();
    if which == Listing::Serves && !plain.is_empty() {
        lines.push(format!("{}:", output::count(plain.len(), "serve")));
        for one in plain {
            lines.push(format!("  {}", one.head));
            for detail in &one.details {
                lines.push(format!("    {detail}"));
            }
        }
    }
    if lines.is_empty() {
        console.serve_msg(match which {
            Listing::Serves => "no live serves",
            Listing::Stacks => "no stacks",
        });
    }
    for line in lines {
        console.serve_msg(&line);
    }
    Ok(())
}

fn render_slot(
    lines: &mut Vec<String>,
    key: &str,
    record: &Record,
    probe: Result<Option<Probe>, String>,
    live: &[serve::Listed],
    shown: &mut BTreeSet<usize>,
) {
    let label = record.project.as_deref().map_or_else(
        || record.stack.clone(),
        |project| format!("{project}/{}", record.stack),
    );
    // `started` certifies the startup; members may be stopped since.
    let status = match &record.instance {
        None => "no instance".to_owned(),
        Some(instance) if instance.completed => "started".to_owned(),
        Some(_) => "startup incomplete".to_owned(),
    };
    // The lock says an operation holds the slot, not which: a holder that
    // has not yet published its own leaves its predecessor's recorded.
    let running = match (probe, &record.operation) {
        (Ok(Some(Probe::Busy)), Some(op)) => format!(
            ", an operation holds it (last recorded: {})",
            op.kind.label()
        ),
        (Ok(Some(Probe::Busy)), None) => ", an operation holds it".to_owned(),
        (Ok(_), _) => String::new(),
        (Err(e), _) => format!(", its lock cannot be probed: {e}"),
    };
    lines.push(format!("stack {label} [key:{key}] {status}{running}"));
    lines.push(format!("  root {}", output::path(&record.root)));
    if let Some(failed) = &record.failed_replacement {
        lines.push(format!(
            "  last failed replacement ({}): {}",
            failed
                .members
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            failed.error
        ));
    }
    for (id, scope) in &record.launches {
        lines.push(format!("  {}", record.launch_note(id, scope)));
    }
    let Some(instance) = &record.instance else {
        push_unaccounted(lines, record, live, shown);
        return;
    };
    for name in instance.order() {
        let member = &instance.members[&name];
        if member.kind == Kind::Once {
            lines.push(format!(
                "  {name}: once, {}",
                if instance.completed {
                    "done"
                } else {
                    "startup incomplete"
                }
            ));
            continue;
        }
        if member.planned.is_none() && member.published.is_none() {
            if !member.optional {
                lines.push(format!("  {name}: down"));
            } else if instance.completed {
                lines.push(format!(
                    "  {name}: off (optional; `brokkr stack start {} {name}`)",
                    record.stack
                ));
            } else {
                lines.push(format!("  {name}: off (optional)"));
            }
            continue;
        }
        for (token, what) in [
            (&member.published, "serve"),
            (&member.planned, "uncommitted"),
        ] {
            let Some(token) = token else { continue };
            let found = live.iter().position(|one| &one.token == token);
            match found {
                None => lines.push(format!(
                    "  {name}: {what} serve id:{} is not outstanding",
                    token.as_str()
                )),
                Some(index) if belongs(&live[index], record, &instance.id, &name) => {
                    shown.insert(index);
                    push_generation(lines, &format!("{name}: {what}"), &live[index]);
                }
                // Left for its own grouping: the entry is shown where its
                // intent places it.
                Some(_) => lines.push(format!(
                    "  {name}: records serve id:{}, whose registry entry names another \
                     stack, instance or member",
                    token.as_str()
                )),
            }
        }
    }
    push_unaccounted(lines, record, live, shown);
}

/// Outstanding generations tagged with this slot that its record does not
/// account for. One the record does not name the next operation stops; one
/// it names under another instance or member is a conflict, which the next
/// operation refuses on.
fn push_unaccounted(
    lines: &mut Vec<String>,
    record: &Record,
    live: &[serve::Listed],
    shown: &mut BTreeSet<usize>,
) {
    let recorded: BTreeSet<&str> = record
        .instance
        .iter()
        .flat_map(|instance| instance.tokens().map(|(_, token)| token.as_str()))
        .collect();
    for (index, one) in live.iter().enumerate() {
        if shown.contains(&index) {
            continue;
        }
        if let Some((root, _, Some(tag))) = &one.affiliation
            && tag.stack == record.stack
            && same_root(root, &record.root)
        {
            shown.insert(index);
            let what = if recorded.contains(one.token.as_str()) {
                "conflicting"
            } else {
                "unaccounted"
            };
            push_generation(lines, what, one);
        }
    }
}

fn belongs(
    one: &serve::Listed,
    record: &Record,
    instance: &brokkr_lock::RunToken,
    member: &str,
) -> bool {
    one.affiliation.as_ref().is_some_and(|(root, name, tag)| {
        name == member
            && same_root(root, &record.root)
            && tag
                .as_ref()
                .is_some_and(|tag| tag.stack == record.stack && &tag.instance == instance)
    })
}

fn same_root(a: &Path, b: &Path) -> bool {
    a.components().eq(b.components())
}

fn push_generation(lines: &mut Vec<String>, what: &str, one: &serve::Listed) {
    lines.push(format!("  {what}: {}", one.head));
    for detail in &one.details {
        lines.push(format!("    {detail}"));
    }
}
