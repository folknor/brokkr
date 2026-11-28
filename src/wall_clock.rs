//! Unix wall-clock conversions. A caller with an unsigned storage format
//! decides how to handle a reading before the epoch.

use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

pub(crate) fn since_unix_epoch(at: SystemTime) -> Result<Duration, SystemTimeError> {
    at.duration_since(UNIX_EPOCH)
}

/// Signed Unix milliseconds, rounded down on either side of the epoch.
pub(crate) fn unix_millis(at: SystemTime) -> i128 {
    let (duration, sign) = match since_unix_epoch(at) {
        Ok(duration) => (duration, 1),
        Err(error) => (error.duration(), -1),
    };
    let nanos =
        i128::from(duration.as_secs()) * 1_000_000_000 + i128::from(duration.subsec_nanos());
    (sign * nanos).div_euclid(1_000_000)
}
