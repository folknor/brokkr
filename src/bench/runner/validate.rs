//! A script's `validate(params, keys)`: run for every arm as soon as the
//! params bind, before anything else the invocation does, on every run and
//! under `--dry-run`, so a value the bench cannot run is refused before
//! anything is built and nothing is stored.
//!
//! It is pure: the Lua seam refuses every launch, handle and `since()` in the
//! validate phase. The host supplies the params as path strings, `config()`,
//! `json`, `fail()` and `print`.

use std::sync::Arc;

use super::host::{stop_pending, stopping};
use crate::bench::lua::{self, Abort};

/// The builtins' side for one arm's `validate()`, and for its `fstrim()`,
/// which is pure the same way.
pub(super) struct ValidateHost {
    pub(super) config: Arc<lua::Value>,
}

impl lua::Host for ValidateHost {
    fn stop(&mut self) -> Result<(), Abort> {
        stopping()
    }

    fn stop_requested() -> bool {
        stop_pending()
    }

    fn config(&mut self) -> Result<Arc<lua::Value>, Abort> {
        stopping()?;
        Ok(Arc::clone(&self.config))
    }
}
