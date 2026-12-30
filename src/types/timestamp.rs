//! RFC 3339 timestamp with the wire format session files and hooks already use.

use std::{fmt, ops::Sub, str::FromStr, time::SystemTime};

use jiff::{
    SignedDuration, Timestamp as JiffTimestamp, ZonedDateTime,
    tz::{Offset, TimeZone},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An instant rendered with Cake's existing RFC 3339 precision rules.
///
/// Chrono emits three fractional digits when milliseconds are exact, six for
/// microseconds, and nine for nanoseconds. Jiff trims trailing zeros by
/// default, so the wrapper pins the wire format for session records, telemetry,
/// hook payloads, and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(JiffTimestamp);

impl Timestamp {
    /// The Unix epoch.
    pub const UNIX_EPOCH: Self = Self(JiffTimestamp::UNIX_EPOCH);

    /// The maximum representable timestamp.
    pub const MAX: Self = Self(JiffTimestamp::MAX);

    /// The current instant.
    pub fn now() -> Self {
        Self(JiffTimestamp::now())
    }

    /// Nanoseconds since the Unix epoch.
    pub fn as_nanosecond(self) -> i128 {
        self.0.as_nanosecond()
    }

    /// Signed duration from `other` to this instant.
    pub fn duration_since(self, other: Self) -> SignedDuration {
        self.0.duration_since(other.0)
    }

    /// Add a signed duration, saturating at the representable bounds.
    pub fn saturating_add(self, duration: SignedDuration) -> Result<Self, jiff::Error> {
        self.0.saturating_add(duration).map(Self)
    }

    /// Convert to a zoned datetime in `time_zone`.
    pub fn to_zoned_datetime(self, time_zone: TimeZone) -> ZonedDateTime {
        self.0.to_zoned_datetime(time_zone)
    }

    /// Format with strftime conversion specifiers.
    pub fn strftime<'a>(&self, format: &'a str) -> impl fmt::Display + 'a {
        self.0.strftime(format)
    }

    /// Format as RFC 3339 in UTC using `Z`.
    pub fn to_rfc3339(self) -> String {
        self.precision().map_or_else(
            || self.0.to_string(),
            |precision| format!("{:.precision$}", self.0),
        )
    }

    /// Format as RFC 3339 with an explicit offset.
    pub fn to_rfc3339_with_offset(self, offset: Offset) -> String {
        let value = self.0.display_with_offset(offset);
        self.precision().map_or_else(
            || value.to_string(),
            |precision| format!("{value:.precision$}"),
        )
    }

    fn precision(self) -> Option<usize> {
        let nanoseconds = self.0.as_nanosecond().rem_euclid(1_000_000_000);
        if nanoseconds == 0 {
            None
        } else if nanoseconds % 1_000_000 == 0 {
            Some(3)
        } else if nanoseconds % 1_000 == 0 {
            Some(6)
        } else {
            Some(9)
        }
    }
}

impl From<JiffTimestamp> for Timestamp {
    fn from(timestamp: JiffTimestamp) -> Self {
        Self(timestamp)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_rfc3339())
    }
}

impl FromStr for Timestamp {
    type Err = jiff::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse::<JiffTimestamp>().map(Self)
    }
}

impl TryFrom<SystemTime> for Timestamp {
    type Error = jiff::Error;

    fn try_from(time: SystemTime) -> Result<Self, Self::Error> {
        JiffTimestamp::try_from(time).map(Self)
    }
}

impl Sub for Timestamp {
    type Output = SignedDuration;

    fn sub(self, other: Self) -> SignedDuration {
        self.0 - other.0
    }
}

impl Serialize for Timestamp {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(&self.to_rfc3339())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}
