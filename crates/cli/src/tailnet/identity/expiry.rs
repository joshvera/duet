use serde::{Deserialize, Deserializer, de};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use toml::value::{Datetime, Offset};

// tailcfg.Node.KeyExpiry omits Go's zero time for non-expiring keys.
// Reject explicit nulls and malformed timestamps instead of defaulting them.
pub(super) fn parse<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SystemTime>, D::Error> {
    let raw = String::deserialize(d)?;
    if raw == "0001-01-01T00:00:00Z" {
        return Ok(None);
    }
    timestamp(&raw)
        .map(Some)
        .ok_or_else(|| de::Error::custom("invalid KeyExpiry"))
}

fn timestamp(raw: &str) -> Option<SystemTime> {
    // Reuse TOML's RFC 3339 calendar validation, requiring a full timestamp.
    let stamp = raw.parse::<Datetime>().ok()?;
    let date = stamp.date?;
    let time = stamp.time?;
    let offset = match stamp.offset? {
        Offset::Z => 0,
        Offset::Custom { minutes } => i64::from(minutes),
    };
    let seconds = time.second?;
    if seconds > 59 || raw.as_bytes().get(10) != Some(&b'T') {
        return None;
    }
    // Count Gregorian days using March as month zero, so leap day is last.
    let month = i64::from(date.month);
    let year = i64::from(date.year) - i64::from(month <= 2);
    let march_month = (month + 9) % 12;
    let days = 365 * year + year / 4 - year / 100
        + year / 400
        + (153 * march_month + 2) / 5
        + i64::from(date.day)
        - 1
        - 719_468;
    let minutes = days * 1440 + i64::from(time.hour) * 60 + i64::from(time.minute) - offset;
    let unix = minutes * 60 + i64::from(seconds);
    // Pre-epoch keys are already expired.
    UNIX_EPOCH.checked_add(Duration::new(
        unix.max(0).try_into().ok()?,
        time.nanosecond.unwrap_or_default(),
    ))
}
