//! Fixtures for the checkout's external guard decision probe, emitted on
//! explicit request. The probe drives the installed shape of the wrapper
//! through exec with scratch lock files. This module does no filesystem I/O.

use std::io;
use std::path::Path;

use serde::Serialize;

use super::{NESTED_VERSION_ARGS, Nonce, ProtocolPaths, VERSION_PROBE_ARGS, protocol};
use brokkr_child_env as child_env;
use brokkr_lock::protocol::AUTH_KEY as AUTH;

pub(super) const ARG: &str = "--decision-probe";

const MATCHING_NONCE: &str = "0123456789abcdef0123456789abcdef";
const OTHER_NONCE: &str = "fedcba9876543210fedcba9876543210";
const COMPILE_ARGS: &[&str] = &["lib.rs", "--emit=metadata"];
const TARGET_ARGS: &[&str] = &[
    "-",
    "--crate-name",
    "___",
    "--print=file-names",
    "--crate-type",
    "bin",
    "--print=sysroot",
    "--print=cfg",
    "-Wwarnings",
];
const LINK_ARGS: &[&str] = &["lib.rs", "--print=link-args"];
#[derive(Serialize)]
struct Case<'a> {
    label: &'static str,
    record: Option<&'a str>,
    held: bool,
    capability: Option<&'static str>,
    override_value: Option<&'static str>,
    script_check: bool,
    args: &'static [&'static str],
    state_dir: bool,
    relative_home: bool,
    exit: i32,
    lease: Option<bool>,
    diagnostic: Option<&'static str>,
}

impl<'a> Case<'a> {
    fn compile(label: &'static str, record: Option<&'a str>, held: bool) -> Self {
        Self {
            label,
            record,
            held,
            capability: None,
            override_value: None,
            script_check: false,
            args: COMPILE_ARGS,
            state_dir: true,
            relative_home: false,
            exit: 0,
            lease: Some(true),
            diagnostic: None,
        }
    }

    fn refuses(
        label: &'static str,
        record: &'a str,
        capability: Option<&'static str>,
        diagnostic: &'static str,
    ) -> Self {
        Self {
            capability,
            exit: 1,
            lease: None,
            diagnostic: Some(diagnostic),
            ..Self::compile(label, Some(record), true)
        }
    }
}

pub(super) fn emit(out: impl io::Write) -> io::Result<()> {
    let paths = ProtocolPaths::from_home(Some(Path::new("")))
        .ok_or_else(|| io::Error::other("cannot resolve lock paths from a fixture home"))?;
    let nonce = Nonce::parse(MATCHING_NONCE)
        .ok_or_else(|| io::Error::other("invalid fixture capability"))?;
    let active_record = record(nonce.auth_hash().as_str(), false);
    let draining_record = record("", true);
    let invalid_record = record("short", false);
    let cases = cases(&active_record, &draining_record, &invalid_record);
    let plan = serde_json::json!({
        "home_env": protocol::HOME_ENV,
        "capability_env": child_env::CAPABILITY_ENV,
        "override_env": child_env::CARGO_OVERRIDE_ENV,
        "lease_env": child_env::LEASE_MARKER_ENV,
        "script_env": child_env::SCRIPT_CHECK_ENV,
        "lock_file": paths.lock_file,
        "compile_lock": paths.compile_lock,
        "cases": cases,
    });
    serde_json::to_writer(out, &plan).map_err(io::Error::other)
}

fn record(auth: &str, draining: bool) -> String {
    format!(
        "pid=1\nstarttime=1\nboot_id=fixture\n{AUTH}={auth}\ndraining={}\n",
        u8::from(draining)
    )
}

fn cases<'a>(active: &'a str, draining: &'a str, invalid: &'a str) -> [Case<'a>; 19] {
    [
        Case::compile("idle, unlocked record", Some(draining), false),
        Case::compile("idle, stale active record", Some(active), false),
        Case::compile("lease available, holder file missing", None, false),
        Case {
            state_dir: false,
            lease: Some(false),
            diagnostic: Some("compiling without a lease"),
            ..Case::compile("lease directory missing", None, false)
        },
        Case::refuses("hold draining", draining, None, "hold is starting up"),
        Case::refuses("held, invalid hash", invalid, None, "invalid auth hash"),
        Case::refuses(
            "active, no capability",
            active,
            None,
            "carries no brokkr capability",
        ),
        Case::refuses(
            "active, empty capability",
            active,
            Some(""),
            "carries no brokkr capability",
        ),
        Case::refuses(
            "active, other capability",
            active,
            Some(OTHER_NONCE),
            "for a different hold",
        ),
        Case {
            capability: Some(MATCHING_NONCE),
            ..Case::compile("active, matching capability", Some(active), true)
        },
        Case {
            capability: Some(MATCHING_NONCE),
            relative_home: true,
            lease: Some(false),
            diagnostic: Some("HOME is relative"),
            ..Case::compile("active, relative HOME", Some(active), true)
        },
        Case {
            args: VERSION_PROBE_ARGS,
            lease: Some(false),
            ..Case::compile("active, version query", Some(active), true)
        },
        Case {
            args: NESTED_VERSION_ARGS,
            lease: Some(false),
            ..Case::compile("active, nested chain version query", Some(active), true)
        },
        Case {
            args: TARGET_ARGS,
            lease: Some(false),
            ..Case::compile("active, target query", Some(active), true)
        },
        Case {
            args: LINK_ARGS,
            ..Case::refuses(
                "active, compile-continuing print",
                active,
                None,
                "refusing to compile",
            )
        },
        Case {
            override_value: Some("1"),
            lease: Some(false),
            ..Case::compile("active, manual override", Some(active), true)
        },
        Case {
            held: false,
            script_check: true,
            ..Case::refuses(
                "idle, script check",
                active,
                None,
                "script check may not run cargo",
            )
        },
        Case {
            override_value: Some("1"),
            script_check: true,
            ..Case::refuses(
                "active, script check with a capability and the override",
                active,
                Some(MATCHING_NONCE),
                "script check may not run cargo",
            )
        },
        Case {
            args: VERSION_PROBE_ARGS,
            lease: Some(false),
            script_check: true,
            ..Case::compile("active, script check version query", Some(active), true)
        },
    ]
}
