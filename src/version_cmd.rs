//! `brokkr --version` (and `-V`): this brokkr's banner, its build stamp and
//! protocol, the build stamps of shipped siblings and the privileged trim
//! helper, and the identity of the results server named by user-wide config.
//! Always exits 0 and reports unreadable stamps and unreachable servers.

use crate::bench::store::wire;
use crate::build_info::companions;
use crate::elf_section::provenance::{Cleanliness, short_commit};
use crate::elf_section::{self, BuildStamp};
use crate::output::ConsoleSession;

pub(crate) fn print_version(console: &ConsoleSession) {
    console.data_stdout(&format!("brokkr {}", crate::cli::LONG_VERSION));
    let local = elf_section::own_stamp();
    let shown = match &local {
        Ok(Some(stamp)) => stamp.to_string(),
        Ok(None) => "unstamped (not installed by brokkr install)".to_owned(),
        Err(e) => format!("stamp unreadable: {e}"),
    };
    console.data_stdout(&format!(
        "local:   {shown}, protocol {}",
        wire::PROTOCOL_VERSION
    ));
    let local = local.as_ref().ok().and_then(Option::as_ref);
    helper_lines(console, local);
    server_line(console, local);
}

/// Read shipped sibling files and the privileged trim helper. Cargo can
/// select a different guard per invocation. The server identity comes
/// from the configured endpoint.
fn helper_lines(console: &ConsoleSession, local: Option<&BuildStamp>) {
    let dir = companions::sibling_bin_dir().ok();
    let helpers = [
        (
            companions::GUARD,
            dir.as_ref().map(|d| d.join(companions::GUARD)),
            "shipped:",
        ),
        (
            companions::RESULTS_SERVER,
            dir.as_ref().map(|d| d.join(companions::RESULTS_SERVER)),
            "shipped:",
        ),
        (
            companions::FSTRIM,
            Some(crate::fstrim::HELPER_PATH.into()),
            "helper: ",
        ),
    ];
    for (name, path, label) in helpers {
        let Some(path) = path else {
            console.data_stdout(&format!(
                "{label} {name}: this brokkr's directory is unknown"
            ));
            continue;
        };
        let shown = path.display(); // display-contract: version banner data
        if !path.exists() {
            console.data_stdout(&format!("{label} {name}: not installed at {shown}"));
            continue;
        }
        let mut line = match elf_section::file_stamp(&path) {
            Ok(Some(stamp)) => {
                let mut line = format!("{label} {name} {}", short_stamp(&stamp));
                if different_commit(local, &stamp) {
                    line.push_str(" - built from a different commit than this brokkr");
                }
                line
            }
            Ok(None) => format!("{label} {name}: unstamped"),
            Err(e) => format!("{label} {name}: stamp unreadable: {e}"),
        };
        if name == companions::FSTRIM {
            line.push_str(&format!(" ({shown})"));
        }
        console.data_stdout(&line);
    }
}

fn server_line(console: &ConsoleSession, local: Option<&BuildStamp>) {
    let server = match crate::config::compose_user_only(console) {
        Ok((_, sources)) => sources.user_layer().and_then(|u| u.results_server.clone()),
        Err(e) => {
            console.data_stdout(&format!("server:  user-wide config unreadable: {e}"));
            return;
        }
    };
    let Some(server) = server else {
        console.data_stdout("server:  none configured (results_server in the user-wide config)");
        return;
    };
    let body = match crate::bench::remote::Client::identity_once(&server) {
        Ok(body) => body,
        Err(e) => {
            console.data_stdout(&format!("server:  {} unreachable: {e}", server.shown));
            return;
        }
    };
    let identity = match wire::Identity::decode(&body) {
        Ok(identity) => identity,
        Err(e) => {
            console.data_stdout(&format!("server:  {} invalid identity: {e}", server.shown));
            return;
        }
    };
    let stamp = identity.stamp_line().and_then(|line| {
        line.map(|line| BuildStamp::parse(line.as_bytes()))
            .transpose()
    });
    let shown = match &stamp {
        Ok(Some(stamp)) => short_stamp(stamp),
        Ok(None) => "unstamped (or older than stamps)".to_owned(),
        Err(e) => format!("stamp unreadable: {e}"),
    };
    let mut line = format!(
        "server:  {} {shown}, protocol {}",
        server.shown, identity.protocol
    );
    if !identity.matches_protocol() {
        line.push_str(" - protocol differs from this brokkr's: upgrade them together");
    } else if let Ok(Some(stamp)) = stamp
        && different_commit(local, &stamp)
    {
        line.push_str(" - built from a different commit than this brokkr");
    }
    console.data_stdout(&line);
}

/// Show the standard commit abbreviation with `-dirty` for an unclean stamp.
fn short_stamp(stamp: &BuildStamp) -> String {
    let cleanliness = Cleanliness::<()>::from_dirty(!stamp.is_clean());
    format!("{}{}", short_commit(stamp.commit()), cleanliness.suffix())
}

fn different_commit(local: Option<&BuildStamp>, other: &BuildStamp) -> bool {
    local.is_some_and(|local| !local.commit().eq_ignore_ascii_case(other.commit()))
}
