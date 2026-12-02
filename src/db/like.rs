//! The CLI's guard on a user-supplied prefix before it becomes a literal
//! `LIKE` pattern. The patterns and the `ESCAPE` clause they need are
//! `brokkr_sqlite::search`'s.

use crate::error::DevError;

/// Refuse an empty (or all-whitespace) prefix. `prefix_pattern("")` is `%`,
/// which matches every row - fine for a filter nobody set, fatal for
/// `brokkr invalidate "" -f`, so a caller resolving a user-supplied prefix
/// checks here first. `what` names the thing ("uuid", "commit") in the error.
pub(crate) fn require_prefix(prefix: &str, what: &str) -> Result<(), DevError> {
    if prefix.trim().is_empty() {
        return Err(DevError::Config(format!(
            "empty {what} prefix would match every row - give at least one character"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_prefix_is_refused() {
        assert!(require_prefix("", "uuid").is_err());
        assert!(require_prefix("  ", "uuid").is_err());
        assert!(require_prefix("a", "uuid").is_ok());
    }
}
