//! The listing of what was running when a ceiling fired.

use crate::output;

/// Collect a best-effort snapshot alongside shutdown. Killing can race this
/// scan, so some descendants or file-lock waits may already be gone.
pub(super) fn collect_in_flight() -> String {
    let (rows, own_waits) = crate::process::inflight::subtree(std::process::id());
    render_in_flight(&rows, &own_waits)
}

fn render_in_flight(
    rows: &[crate::process::inflight::InFlight],
    own_waits: &[crate::process::inflight::LockWait],
) -> String {
    let mut out = if rows.is_empty() {
        "in flight during watchdog shutdown: no child process found".to_owned()
    } else {
        format!(
            "in flight during watchdog shutdown, {}:",
            output::count(rows.len(), "process")
        )
    };
    for wait in own_waits {
        out.push_str(&format!("\n  brokkr itself {}", render_wait(wait)));
    }
    for row in rows {
        // Bound each row's indentation even for a deliberately deep tree.
        let indent = "  ".repeat((row.depth + 1).min(16));
        let age = row
            .age_secs
            .map(|secs| {
                format!(
                    " {}",
                    output::format_duration(std::time::Duration::from_secs(secs))
                )
            })
            .unwrap_or_default();
        out.push_str(&format!("\n{indent}{}{age} {}", row.pid, row.command));
        for wait in &row.waits_on {
            out.push_str(&format!("\n{indent}  {}", render_wait(wait)));
        }
    }
    out
}

fn render_wait(wait: &crate::process::inflight::LockWait) -> String {
    let path = wait.path.as_deref().map_or_else(
        || "an unnamed file".to_owned(),
        |path| output::path(path).to_string(),
    );
    match &wait.blocker {
        Some(blocker) => {
            let role = if blocker.queued {
                "queued blocker"
            } else {
                "holder"
            };
            format!(
                "waits on a file lock on {path}, reported {role} PID {} ({})",
                blocker.pid, blocker.command
            )
        }
        None => format!("waits on a file lock on {path}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report nests children under their parents and puts a lock wait
    /// under the process blocked on it, naming the file and the holder.
    #[test]
    fn in_flight_report_names_the_waiter_the_lock_and_its_holder() {
        use crate::process::inflight::{InFlight, LockBlocker, LockWait};
        let rows = vec![
            InFlight {
                depth: 0,
                pid: 10,
                age_secs: Some(120),
                command: "cargo metadata --no-deps".into(),
                waits_on: vec![LockWait {
                    path: Some("/c/.package-cache".into()),
                    blocker: Some(LockBlocker {
                        pid: 20,
                        command: "cargo miri test".into(),
                        queued: false,
                    }),
                }],
            },
            InFlight {
                depth: 0,
                pid: 11,
                age_secs: None,
                command: "sh -c cargo miri test".into(),
                waits_on: Vec::new(),
            },
            InFlight {
                depth: 1,
                pid: 20,
                age_secs: Some(119),
                command: "cargo miri test".into(),
                waits_on: Vec::new(),
            },
        ];
        let text = render_in_flight(&rows, &[]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "in flight during watchdog shutdown, 3 processes:");
        assert!(
            lines[1].starts_with("  10 ") && lines[1].ends_with(" cargo metadata --no-deps"),
            "{text}"
        );
        assert_eq!(
            lines[2],
            "    waits on a file lock on /c/.package-cache, reported holder PID 20 (cargo miri test)"
        );
        assert_eq!(lines[3], "  11 sh -c cargo miri test");
        assert!(lines[4].starts_with("    20 "), "{text}");
        assert_eq!(
            render_in_flight(&[], &[]),
            "in flight during watchdog shutdown: no child process found"
        );
    }
}
