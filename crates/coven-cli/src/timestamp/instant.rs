//! UTC instants for persisted records. Jiff supplies the clock, civil
//! calendar and elapsed durations. The wire format also distinguishes a
//! leap second from both adjacent seconds and supports signed extended
//! years in derived records, neither of which fits a bare Jiff Timestamp.
use std::fmt;
use std::ops::{Add, Sub};
use std::str::FromStr;
use std::sync::LazyLock;

use jiff::{civil, SignedDuration};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::Rfc3339;

const BILLION: u32 = 1_000_000_000;
const DAY: i64 = 86_400;
const CYCLE: i64 = 146_097 * DAY;
const YEAR_2000: i64 = 946_684_800;
const EPOCH: civil::DateTime = civil::date(1970, 1, 1).at(0, 0, 0, 0);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct UtcTime {
    seconds: i64,
    // A leap second retains the preceding Unix second with an extra
    // billion nanoseconds. Field ordering puts :60 before the next :00.
    nanos: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct InvalidTimestamp;

impl fmt::Display for InvalidTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid timestamp")
    }
}

impl std::error::Error for InvalidTimestamp {}

impl UtcTime {
    pub(crate) fn now() -> Self {
        Self::from_jiff(jiff::Timestamp::now())
    }

    pub(crate) fn from_system(value: std::time::SystemTime) -> Option<Self> {
        let nanos = match value.duration_since(std::time::UNIX_EPOCH) {
            Ok(after) => after.as_nanos() as i128,
            Err(before) => -(before.duration().as_nanos() as i128),
        };
        Self::from_timestamp(
            nanos.div_euclid(i128::from(BILLION)).try_into().ok()?,
            nanos.rem_euclid(i128::from(BILLION)) as u32,
        )
    }

    pub(crate) fn from_jiff(now: jiff::Timestamp) -> Self {
        let nanos = now.subsec_nanosecond();
        Self {
            seconds: now.as_second() - i64::from(nanos < 0),
            nanos: nanos.rem_euclid(BILLION as i32) as u32,
        }
    }

    pub(crate) fn from_timestamp(seconds: i64, nanos: u32) -> Option<Self> {
        // Preserve the stored date range (years -262143 through 262142).
        if !(-8_334_601_228_800..=8_210_266_876_799).contains(&seconds)
            || nanos >= 2 * BILLION
            || (nanos >= BILLION && seconds.rem_euclid(60) != 59)
        {
            return None;
        }
        Some(Self { seconds, nanos })
    }

    pub(crate) fn from_timestamp_millis(ms: i64) -> Option<Self> {
        Self::from_timestamp(ms.div_euclid(1000), ms.rem_euclid(1000) as u32 * 1_000_000)
    }

    pub(crate) fn timestamp(self) -> i64 {
        self.seconds
    }

    pub(crate) fn timestamp_millis(self) -> i64 {
        self.seconds * 1000 + i64::from(self.nanos / 1_000_000)
    }

    pub(crate) fn parse_wire(input: &str) -> Result<Self, InvalidTimestamp> {
        parse(input, false).map(|(instant, _)| instant)
    }

    pub(crate) fn signed_duration_since(self, other: Self) -> SignedDuration {
        let mut seconds = self.seconds - other.seconds;
        // Count an explicit leap when crossing the end of its minute.
        if self.seconds.rem_euclid(DAY) > other.seconds.rem_euclid(DAY) && other.nanos >= BILLION {
            seconds += 1;
        } else if self.seconds.rem_euclid(DAY) < other.seconds.rem_euclid(DAY)
            && self.nanos >= BILLION
        {
            seconds -= 1;
        }
        SignedDuration::new(seconds, self.nanos as i32 - other.nanos as i32)
    }

    pub(crate) fn timestamp_subsec_nanos(self) -> u32 {
        self.nanos
    }

    #[cfg(test)]
    pub(crate) fn utc_hour(self) -> u32 {
        (self.seconds.rem_euclid(DAY) / 3600) as u32
    }

    #[cfg(test)]
    pub(crate) fn from_ymd_hms(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Option<Self> {
        let dt = civil::DateTime::new(
            year.try_into().ok()?,
            month.try_into().ok()?,
            day.try_into().ok()?,
            hour.try_into().ok()?,
            minute.try_into().ok()?,
            second.try_into().ok()?,
            0,
        )
        .ok()?;
        Self::from_timestamp(dt.duration_since(EPOCH).as_secs(), 0)
    }

    pub(crate) fn checked_sub(self, delta: SignedDuration) -> Option<Self> {
        self.checked_add(delta.checked_neg()?)
    }

    pub(crate) fn checked_add(self, delta: SignedDuration) -> Option<Self> {
        let mut seconds = self.seconds;
        let mut nanos = i64::from(self.nanos) + i64::from(delta.subsec_nanos());
        if self.nanos >= BILLION {
            if delta.as_secs() == 0 && nanos < i64::from(2 * BILLION) {
                return Self::from_timestamp(seconds, nanos as u32);
            }
            seconds += i64::from(delta.as_secs() < 0);
            nanos -= i64::from(BILLION);
        }
        seconds += nanos.div_euclid(i64::from(BILLION));
        Self::from_timestamp(
            seconds.checked_add(delta.as_secs())?,
            nanos.rem_euclid(i64::from(BILLION)) as u32,
        )
    }

    pub(super) fn render(self, precision: usize, z: bool) -> String {
        self.render_at(precision, z, 0)
    }

    pub(super) fn render_at(self, precision: usize, z: bool, offset: i32) -> String {
        let seconds = self.seconds + i64::from(offset);
        // Fold extended years by whole Gregorian cycles before asking Jiff
        // for calendar fields. The 400-year shift preserves month and day.
        let cycles = (seconds - YEAR_2000).div_euclid(CYCLE);
        let civil = EPOCH
            .checked_add(SignedDuration::from_secs(seconds - cycles * CYCLE))
            .expect("reduced year in 2000..2400");
        let year = i64::from(civil.year()) + cycles * 400;
        let year = if (0..=9999).contains(&year) {
            format!("{year:04}")
        } else {
            format!("{year:+05}")
        };
        let second = civil.second() + i8::from(self.nanos >= BILLION);
        let mut out = format!(
            "{year}-{:02}-{:02}T{:02}:{:02}:{second:02}",
            civil.month(),
            civil.day(),
            civil.hour(),
            civil.minute()
        );
        if precision > 0 {
            let fraction = (self.nanos % BILLION) / 10u32.pow(9 - precision as u32);
            out.push_str(&format!(".{fraction:0precision$}"));
        }
        if z && offset == 0 {
            out.push('Z');
        } else {
            let sign = if offset < 0 { '-' } else { '+' };
            let minutes = offset.unsigned_abs() / 60;
            out.push_str(&format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
        }
        out
    }

    pub(super) fn precision(self) -> usize {
        match self.nanos % BILLION {
            0 => 0,
            n if n.is_multiple_of(1_000_000) => 3,
            n if n.is_multiple_of(1_000) => 6,
            _ => 9,
        }
    }
}

impl fmt::Display for UtcTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = self.auto_z();
        write!(f, "{} UTC", text.trim_end_matches('Z').replace('T', " "))
    }
}

impl Add<SignedDuration> for UtcTime {
    type Output = Self;
    fn add(self, delta: SignedDuration) -> Self {
        self.checked_add(delta)
            .expect("timestamp addition overflow")
    }
}
impl std::ops::AddAssign<SignedDuration> for UtcTime {
    fn add_assign(&mut self, delta: SignedDuration) {
        *self = *self + delta;
    }
}

impl std::ops::SubAssign<SignedDuration> for UtcTime {
    fn sub_assign(&mut self, delta: SignedDuration) {
        *self = *self - delta;
    }
}

impl Sub<SignedDuration> for UtcTime {
    type Output = Self;
    fn sub(self, delta: SignedDuration) -> Self {
        self.checked_add(-delta)
            .expect("timestamp subtraction overflow")
    }
}
impl Sub for UtcTime {
    type Output = SignedDuration;
    fn sub(self, other: Self) -> SignedDuration {
        self.signed_duration_since(other)
    }
}

impl Rfc3339 for UtcTime {
    fn parts(&self) -> (UtcTime, i32) {
        (*self, 0)
    }
}

impl FromStr for UtcTime {
    type Err = InvalidTimestamp;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        parse(input, true).map(|(instant, _)| instant)
    }
}

impl Serialize for UtcTime {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.auto_z())
    }
}

impl<'de> Deserialize<'de> for UtcTime {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

// Strict callers require all time fields and a colon in numeric offsets.
// Serde historically reads a wider grammar, including unpadded components,
// compact offsets and the UTC designator. Never use that grammar for strict
// validation. Both paths truncate excess decimal digits after nanoseconds.
pub(super) fn parse(input: &str, relaxed: bool) -> Result<(UtcTime, i32), InvalidTimestamp> {
    static WIRE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\A([0-9]{4})-([0-9]{2})-([0-9]{2})[Tt ]",
            r"([0-9]{2}):([0-9]{2}):([0-9]{2})(?:\.([0-9]+))?",
            r"(?:[Zz]|([+−-])([0-9]{2}):([0-9]{2}))\z",
        ))
        .unwrap()
    });
    static STORED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\A\s*([+-][0-9]+|[0-9]{1,4})\s*-\s*([0-9]{1,2})\s*-\s*([0-9]{1,2})[Tt ]",
            r"\s*([0-9]{1,2})\s*:\s*([0-9]{1,2})\s*:\s*([0-9]{1,2})(?:\.([0-9]+))?",
            r"\s*(?:[Zz]|[Uu][Tt][Cc]|([+−-])([0-9]{2})[\s:]*([0-9]{2}))\s*\z",
        ))
        .unwrap()
    });
    let fields = (if relaxed { &STORED } else { &WIRE })
        .captures(input)
        .ok_or(InvalidTimestamp)?;
    let year: i32 = fields[1].parse().map_err(|_| InvalidTimestamp)?;
    if !(-262143..=262142).contains(&year) {
        return Err(InvalidTimestamp);
    }
    let part = |index: usize| fields[index].parse::<i8>().map_err(|_| InvalidTimestamp);
    let second = part(6)?;
    if second > 60 {
        return Err(InvalidTimestamp);
    }
    let offset = if let Some(sign) = fields.get(8) {
        let (h, m) = (part(9)?, part(10)?);
        if h >= 24 || m >= 60 {
            return Err(InvalidTimestamp);
        }
        (i32::from(h) * 3600 + i32::from(m) * 60) * if sign.as_str() == "+" { 1 } else { -1 }
    } else {
        0
    };
    let mut nanos = 0;
    if let Some(fraction) = fields.get(7) {
        for (i, digit) in fraction.as_str().bytes().take(9).enumerate() {
            nanos += u32::from(digit - b'0') * 10u32.pow(8 - i as u32);
        }
    }
    if second == 60 {
        nanos += BILLION;
    }
    let cycles = (year - 2000).div_euclid(400);
    let date = civil::DateTime::new(
        (year - cycles * 400) as i16,
        part(2)?,
        part(3)?,
        part(4)?,
        part(5)?,
        second.min(59),
        0,
    )
    .map_err(|_| InvalidTimestamp)?;
    let seconds =
        date.duration_since(EPOCH).as_secs() + i64::from(cycles) * CYCLE - i64::from(offset);
    Ok((
        UtcTime::from_timestamp(seconds, nanos).ok_or(InvalidTimestamp)?,
        offset,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_time_preserves_the_instant_on_both_sides_of_the_epoch() {
        use std::time::{Duration, UNIX_EPOCH};
        for (system, expected) in [
            (
                UNIX_EPOCH - Duration::from_nanos(1),
                "1969-12-31T23:59:59.999999999Z",
            ),
            (
                UNIX_EPOCH + Duration::from_nanos(1),
                "1970-01-01T00:00:00.000000001Z",
            ),
        ] {
            assert_eq!(UtcTime::from_system(system).unwrap().auto_z(), expected);
        }
    }

    #[test]
    fn mobile_instants_keep_wire_precision_and_signed_years() {
        for (raw, normalized) in [
            ("0000-01-01T00:00:00+01:00", "-0001-12-31T23:00:00Z"),
            ("1969-12-31T23:59:59.9Z", "1969-12-31T23:59:59.900Z"),
            (
                "2000-02-29t01:00:00.12345+01:00",
                "2000-02-29T00:00:00.123450Z",
            ),
            (
                "2026-01-02 00:00:00.12345670099z",
                "2026-01-02T00:00:00.123456700Z",
            ),
        ] {
            let parsed = UtcTime::parse_wire(raw).unwrap();
            assert_eq!(parsed.auto_z(), normalized);
            let json = serde_json::to_string(&parsed).unwrap();
            assert_eq!(json, format!("\"{normalized}\""));
            assert_eq!(serde_json::from_str::<UtcTime>(&json).unwrap(), parsed);
        }
        let before = UtcTime::parse_wire("1969-12-31T23:59:59.999999999Z").unwrap();
        assert_eq!(before.timestamp(), -1);
        assert_eq!(before.timestamp_millis(), -1);
        assert_eq!((before + SignedDuration::from_nanos(1)).timestamp(), 0);
    }

    #[test]
    fn extended_years_require_an_explicit_sign_in_stored_records() {
        let time = UtcTime::parse_wire("9999-12-31T23:59:59-01:00").unwrap();
        let stored = time.auto_z();
        let unsigned = stored.strip_prefix('+').expect("positive extended year");
        assert_eq!(unsigned, "10000-01-01T00:59:59Z");
        assert!(unsigned.parse::<UtcTime>().is_err());
        assert_eq!(stored.parse::<UtcTime>().unwrap(), time);
        assert_eq!(
            serde_json::to_string(&time).unwrap(),
            format!("\"{stored}\"")
        );
    }

    #[test]
    fn strict_inputs_do_not_inherit_the_serde_grammar() {
        for raw in [
            "2026-1-2T3:04:05Z",
            "2026-01-02T03:04:05+0000",
            "2026-01-02 03:04:05 UTC",
        ] {
            assert!(UtcTime::parse_wire(raw).is_err());
            assert_eq!(
                raw.parse::<UtcTime>().unwrap().auto_z(),
                "2026-01-02T03:04:05Z"
            );
        }
        for bad in [
            "2026-02-29T00:00:00Z",
            "2026-01-01T00:00:00+24:00",
            "2026-01-01T00:00:61Z",
            "2026-01-01T00:00Z",
            "2026-01-01T00:00:00Z[UTC]",
        ] {
            assert!(UtcTime::parse_wire(bad).is_err());
            assert!(bad.parse::<UtcTime>().is_err());
        }
    }

    #[test]
    fn an_expiry_during_a_leap_second_does_not_collapse_to_second_59() {
        let before = UtcTime::parse_wire("2016-12-31T23:59:59.999999999Z").unwrap();
        let leap = UtcTime::parse_wire("2017-01-01T00:59:60+01:00").unwrap();
        let after = UtcTime::parse_wire("2017-01-01T00:00:00Z").unwrap();
        assert!(before < leap && leap < after);
        assert_eq!(leap.auto_z(), "2016-12-31T23:59:60Z");
        assert_eq!(leap - SignedDuration::from_nanos(1), before);
        assert_eq!(leap + SignedDuration::from_secs(1), after);
        assert_eq!(leap - before, SignedDuration::from_nanos(1));
    }
}
