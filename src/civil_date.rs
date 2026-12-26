//! Proleptic-Gregorian calendar arithmetic shared by the build script and
//! the runtime. Keep this module core-only so both can include it.

use core::fmt;

pub(crate) const SECONDS_PER_DAY: i64 = 86_400;

/// The UTC date parts for any signed Unix timestamp, including years outside
/// the range of `CivilDate`. Howard Hinnant's `civil_from_days`.
pub(crate) fn unix_date_parts(seconds: i64) -> (i64, i64, i64) {
    // Dividing seconds into days bounds all the intermediate values.
    let days = seconds.div_euclid(SECONDS_PER_DAY) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// One day in the proleptic Gregorian calendar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CivilDate {
    year: i32,
    month: u32,
    day: u32,
}

impl CivilDate {
    /// Construct a valid calendar date.
    pub(crate) fn new(year: i32, month: u32, day: u32) -> Option<Self> {
        let days_in_month = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if is_leap_year(year) => 29,
            2 => 28,
            _ => return None,
        };
        if day == 0 || day > days_in_month {
            return None;
        }
        Some(Self { year, month, day })
    }

    pub(crate) const fn year(self) -> i32 {
        self.year
    }

    /// Format as ISO `YYYY-MM-DD`.
    pub(crate) fn iso(self) -> impl fmt::Display {
        self
    }

    /// Get the UTC calendar date containing a Unix timestamp.
    pub(crate) fn from_unix_timestamp(seconds: i64) -> Option<Self> {
        let (year, month, day) = unix_date_parts(seconds);
        Self::new(
            i32::try_from(year).ok()?,
            u32::try_from(month).ok()?,
            u32::try_from(day).ok()?,
        )
    }

    /// Days since 1970-01-01. Howard Hinnant's `days_from_civil`.
    pub(crate) fn unix_days(self) -> i64 {
        let year = i64::from(self.year) - i64::from(self.month <= 2);
        let era = year.div_euclid(400);
        let year_of_era = year.rem_euclid(400);
        let month = i64::from(self.month);
        let month_prime = if month > 2 { month - 3 } else { month + 9 };
        let day_of_year = (153 * month_prime + 2) / 5 + i64::from(self.day) - 1;
        let day_of_era = 365 * year_of_era + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }
}

impl fmt::Display for CivilDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Four columns include the sign. Only contemporary dates need fixed-width output.
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

const fn is_leap_year(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_dates_cross_the_epoch_and_gregorian_era_boundaries() {
        assert_eq!(unix_date_parts(-1), (1969, 12, 31));
        assert_eq!(unix_date_parts(0), (1970, 1, 1));
        assert_eq!(unix_date_parts(951_782_400), (2000, 2, 29));
        assert!(CivilDate::new(1900, 2, 29).is_none());
        assert!(CivilDate::new(0, 2, 29).is_some());
        assert!(CivilDate::from_unix_timestamp(i64::MIN).is_none());
        assert!(CivilDate::from_unix_timestamp(i64::MAX).is_none());

        for date in [
            CivilDate::new(i32::MIN, 1, 1),
            CivilDate::new(-400, 2, 29),
            CivilDate::new(-1, 12, 31),
            CivilDate::new(0, 1, 1),
            CivilDate::new(1900, 3, 1),
            CivilDate::new(2000, 2, 29),
            CivilDate::new(i32::MAX, 12, 31),
        ] {
            let date = date.expect("valid Gregorian date");
            let day = date.unix_days();
            assert_eq!(
                CivilDate::from_unix_timestamp(day * SECONDS_PER_DAY),
                Some(date)
            );
            assert_eq!(
                CivilDate::from_unix_timestamp((day + 1) * SECONDS_PER_DAY - 1),
                Some(date)
            );
        }
    }
}
