//! Stored and wire RFC 3339 timestamps and their precision rules (#1798).
//!
//! Timestamps are persisted and compared as strings, and SQLite reads them
//! back with `strftime` and `julianday`. The UTC type uses Jiff for calendar
//! arithmetic while preserving the exact historical wire and serde grammars.
//!
//! Choose by the shape already stored, never by taste:
//!
//! | Method | Shape |
//! |---|---|
//! | [`Rfc3339::millis_z`] | `2026-11-18T07:00:00.000Z` |
//! | [`Rfc3339::nanos_z`] | `2026-11-18T07:00:00.000000000Z` |
//! | [`Rfc3339::secs_z`] | `2026-11-18T07:00:00Z` |
//! | [`Rfc3339::auto_z`] | 0, 3, 6 or 9 fractional digits, `Z` |
//! | [`Rfc3339::rfc3339_offset`] | like `auto_z`, but UTC prints `+00:00` |
//!
//! `rfc3339_offset` prints UTC as `+00:00`. Changing that suffix changes
//! stored values and digests.

mod instant;
use instant::InvalidTimestamp;
pub use instant::UtcTime;

pub(crate) fn parse_rfc3339(value: &str) -> Result<UtcTime, InvalidTimestamp> {
    UtcTime::parse_wire(value)
}

/// Most callers need the instant. Decision reports retain the source
/// offset so that translating to UTC cannot move the decision to another day.
struct OffsetTime {
    instant: UtcTime,
    offset: i32,
}

impl OffsetTime {
    fn parse(value: &str) -> Result<Self, InvalidTimestamp> {
        let (instant, offset) = instant::parse(value, false)?;
        Ok(Self { instant, offset })
    }
}

impl Rfc3339 for OffsetTime {
    fn parts(&self) -> (UtcTime, i32) {
        (self.instant, self.offset)
    }
}

pub(crate) fn local_wire_date(value: &str) -> Result<String, InvalidTimestamp> {
    // The strict grammar guarantees four local year digits.
    Ok(OffsetTime::parse(value)?.secs_z()[..10].to_owned())
}

/// Only for the chat clock and dated notes. Scheduling separately requires
/// a proven, exact zone name and must never fall back to the display clock.
pub(crate) fn local_clock(instant: UtcTime, format: &str) -> String {
    let timestamp = jiff::Timestamp::from_second(instant.timestamp())
        .expect("local clock reads a current system instant");
    timestamp
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime(format)
        .to_string()
}

/// Existing authority checks accept only the signed 64-bit nanosecond
/// range before flooring to stored milliseconds, including before 1970.
pub(crate) fn truncate_millis(value: UtcTime) -> Result<UtcTime, InvalidTimestamp> {
    let fraction = value.timestamp_subsec_nanos();
    let nanos = i128::from(value.timestamp()) * 1_000_000_000 + i128::from(fraction);
    i64::try_from(nanos).map_err(|_| InvalidTimestamp)?;
    UtcTime::from_timestamp(value.timestamp(), fraction - fraction % 1_000_000)
        .ok_or(InvalidTimestamp)
}

/// Adoption requires one of the four canonical UTC precisions.
pub(crate) fn is_canonical_utc(value: &str) -> bool {
    parse_rfc3339(value).is_ok_and(|time| {
        value.ends_with('Z')
            && [0, 3, 6, 9]
                .into_iter()
                .any(|p| time.render(p, true) == value)
    })
}

/// Byte-stable RFC 3339 printers for every stored timestamp shape.
pub(crate) trait Rfc3339 {
    fn parts(&self) -> (UtcTime, i32);

    /// Milliseconds, `Z` for UTC.
    fn millis_z(&self) -> String {
        let (instant, offset) = self.parts();
        instant.render_at(3, true, offset)
    }
    /// Nanoseconds, `Z` for UTC.
    fn nanos_z(&self) -> String {
        let (instant, offset) = self.parts();
        instant.render_at(9, true, offset)
    }
    /// Whole seconds, `Z` for UTC.
    fn secs_z(&self) -> String {
        let (instant, offset) = self.parts();
        instant.render_at(0, true, offset)
    }
    /// The shortest of 0, 3, 6 or 9 fractional digits, `Z` for UTC.
    fn auto_z(&self) -> String {
        let (instant, offset) = self.parts();
        instant.render_at(instant.precision(), true, offset)
    }
    /// The shortest of 0, 3, 6 or 9 fractional digits; UTC prints `+00:00`.
    fn rfc3339_offset(&self) -> String {
        let (instant, offset) = self.parts();
        instant.render_at(instant.precision(), false, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::{Rfc3339, UtcTime};

    fn at(nanos: u32) -> UtcTime {
        UtcTime::from_ymd_hms(2026, 11, 18, 7, 0, 0).unwrap()
            + jiff::SignedDuration::from_nanos(i64::from(nanos))
    }

    /// (fractional nanoseconds, millis_z, nanos_z, secs_z, auto_z, rfc3339_offset)
    const GOLDEN: &[(u32, &str, &str, &str, &str, &str)] = &[
        (
            0,
            "2026-11-18T07:00:00.000Z",
            "2026-11-18T07:00:00.000000000Z",
            "2026-11-18T07:00:00Z",
            "2026-11-18T07:00:00Z",
            "2026-11-18T07:00:00+00:00",
        ),
        (
            1_000_000,
            "2026-11-18T07:00:00.001Z",
            "2026-11-18T07:00:00.001000000Z",
            "2026-11-18T07:00:00Z",
            "2026-11-18T07:00:00.001Z",
            "2026-11-18T07:00:00.001+00:00",
        ),
        (
            123_456_000,
            "2026-11-18T07:00:00.123Z",
            "2026-11-18T07:00:00.123456000Z",
            "2026-11-18T07:00:00Z",
            "2026-11-18T07:00:00.123456Z",
            "2026-11-18T07:00:00.123456+00:00",
        ),
        (
            // Printing truncates toward zero; it never rounds up a digit.
            999_999_999,
            "2026-11-18T07:00:00.999Z",
            "2026-11-18T07:00:00.999999999Z",
            "2026-11-18T07:00:00Z",
            "2026-11-18T07:00:00.999999999Z",
            "2026-11-18T07:00:00.999999999+00:00",
        ),
        (
            1,
            "2026-11-18T07:00:00.000Z",
            "2026-11-18T07:00:00.000000001Z",
            "2026-11-18T07:00:00Z",
            "2026-11-18T07:00:00.000000001Z",
            "2026-11-18T07:00:00.000000001+00:00",
        ),
    ];

    #[test]
    fn every_stored_utc_shape_is_byte_stable() {
        for &(nanos, millis, nanos_z, secs, auto, offset) in GOLDEN {
            let time = at(nanos);
            assert_eq!(time.millis_z(), millis, "millis_z at {nanos} ns");
            assert_eq!(time.nanos_z(), nanos_z, "nanos_z at {nanos} ns");
            assert_eq!(time.secs_z(), secs, "secs_z at {nanos} ns");
            assert_eq!(time.auto_z(), auto, "auto_z at {nanos} ns");
            assert_eq!(
                time.rfc3339_offset(),
                offset,
                "rfc3339_offset at {nanos} ns"
            );
        }
    }

    #[test]
    fn only_rfc3339_offset_prints_utc_as_plus_zero() {
        let time = at(0);
        for printed in [
            time.millis_z(),
            time.nanos_z(),
            time.secs_z(),
            time.auto_z(),
        ] {
            assert!(printed.ends_with('Z'), "{printed}");
        }
        assert!(time.rfc3339_offset().ends_with("+00:00"));
    }

    #[test]
    fn non_utc_offsets_print_the_offset_in_every_shape() {
        let time = super::OffsetTime::parse("2026-11-18T08:00:00.123+01:00").unwrap();
        assert_eq!(time.instant, at(123_000_000));
        assert_eq!(
            super::local_wire_date("2026-11-18T00:01:00+01:00").unwrap(),
            "2026-11-18"
        );
        assert_eq!(time.millis_z(), "2026-11-18T08:00:00.123+01:00");
        assert_eq!(time.nanos_z(), "2026-11-18T08:00:00.123000000+01:00");
        assert_eq!(time.secs_z(), "2026-11-18T08:00:00+01:00");
        assert_eq!(time.auto_z(), "2026-11-18T08:00:00.123+01:00");
        assert_eq!(time.rfc3339_offset(), "2026-11-18T08:00:00.123+01:00");
    }

    #[test]
    fn every_shape_parses_back_to_the_same_instant_at_its_precision() {
        let time = at(123_456_789);
        let parse = |s: &str| super::parse_rfc3339(s).unwrap();
        assert_eq!(parse(&time.nanos_z()), time);
        assert_eq!(parse(&time.auto_z()), time);
        assert_eq!(parse(&time.rfc3339_offset()), time);
        assert_eq!(parse(&time.millis_z()), at(123_000_000));
        assert_eq!(parse(&time.secs_z()), at(0));
    }

    #[test]
    fn wire_parser_preserves_precision_offsets_and_leaps() {
        for (input, expected) in [
            ("0000-01-01T00:00:00Z", "0000-01-01T00:00:00Z"),
            ("9999-12-31T23:59:59Z", "9999-12-31T23:59:59Z"),
            (
                "1970-01-01 05:30:00.1234567899+05:30",
                "1970-01-01T00:00:00.123456789Z",
            ),
            ("1969-12-31t23:59:59.5z", "1969-12-31T23:59:59.500Z"),
            ("1970-01-01T00:00:00-00:00", "1970-01-01T00:00:00Z"),
            ("1970-01-01T00:00:00+23:59", "1969-12-31T00:01:00Z"),
            ("1970-01-01T00:00:00−01:00", "1970-01-01T01:00:00Z"),
            ("2017-01-01T00:59:60.12+01:00", "2016-12-31T23:59:60.120Z"),
        ] {
            let parsed = super::parse_rfc3339(input).unwrap();
            assert_eq!(parsed.auto_z(), expected, "{input}");
        }
        for bad in [
            "2026-01-01T01:02Z",
            "20260101T010203Z",
            "2026-01-01T01:02:03",
            "2026-01-01T01:02:03+00",
            "2026-01-01T01:02:03+0000",
            "2026-01-01T01:02:03+24:00",
            "2026-01-01T01:02:03+00:60",
            "2026-01-01T01:02:03,1Z",
            "2026-01-01T01:02:03.Z",
            "2026-01-01T01:02:03Z[UTC]",
            "+002026-01-01T01:02:03Z",
            "2026-02-29T12:00:00Z",
            "2026-01-01T01:02:61Z",
            "2026-01-01T24:00:00Z",
            " 2026-01-01T01:02:03Z",
            "2026-01-01T01:02:03Z ",
        ] {
            assert!(super::parse_rfc3339(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stored_milliseconds_floor_before_epoch_and_keep_the_range_check() {
        let utc = |s| super::parse_rfc3339(s).unwrap();
        let before = utc("1969-12-31T23:59:59.999999999Z");
        let truncated = super::truncate_millis(before).unwrap();
        assert_eq!(truncated.auto_z(), "1969-12-31T23:59:59.999Z");
        assert_eq!(truncated.timestamp_millis(), -1);
        assert_eq!(
            super::truncate_millis(utc("1970-01-01T00:00:00.000999Z"))
                .unwrap()
                .timestamp_millis(),
            0
        );
        assert!(super::truncate_millis(utc("2262-04-11T23:47:16.854775807Z")).is_ok());
        assert!(super::truncate_millis(utc("2262-04-11T23:47:16.854775808Z")).is_err());
        assert!(super::truncate_millis(utc("1677-09-21T00:12:43.145224191Z")).is_err());
    }

    #[test]
    fn only_canonical_precisions_are_adopted() {
        for suffix in ["Z", ".000Z", ".000000Z", ".000000000Z"] {
            assert!(super::is_canonical_utc(&format!(
                "2000-02-29T12:34:56{suffix}"
            )));
        }
        for suffix in ["z", ".0Z", ".0000Z", ".0000000000Z", "+00:00"] {
            assert!(!super::is_canonical_utc(&format!(
                "2000-02-29T12:34:56{suffix}"
            )));
        }
    }

    #[test]
    fn stored_mobile_status_and_canonical_digest_survive_sqlite() {
        use crate::automations::contract::canonical_json::{canonicalize, sha256_digest};
        use crate::mobile_memory::enrollment::IntroductionStatus;

        // A previously serialized status has three fractional digits, even
        // for an exact half second. A shorter spelling changes its digest.
        const RECORD: &str = r#"{"id":"00000000-0000-4000-8000-000000000001","state":"expired","expiresAt":"2026-01-02T00:00:00.500Z","deviceId":null,"approvalsReceived":0,"approvalsRequired":1,"attestation":"unattested_device"}"#;
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE saved (record TEXT, expires_at TEXT);")
            .unwrap();
        db.execute(
            "INSERT INTO saved VALUES (?1, json_extract(?1, '$.expiresAt'))",
            [RECORD],
        )
        .unwrap();
        let stored: String = db.query_row(
            "SELECT record FROM saved WHERE expires_at > ?1 AND julianday(expires_at) = julianday(?2) AND strftime('%f', expires_at) = '00.500'",
            [super::parse_rfc3339("2026-01-02T00:00:00Z").unwrap().millis_z(), "2026-01-01T19:00:00.500-05:00".to_owned()],
            |row| row.get(0)
        ).unwrap();
        let status: IntroductionStatus = serde_json::from_str(&stored).unwrap();
        assert_eq!(serde_json::to_string(&status).unwrap(), RECORD);
        assert_eq!(canonicalize(&status).unwrap(), br#"{"approvalsReceived":0,"approvalsRequired":1,"attestation":"unattested_device","deviceId":null,"expiresAt":"2026-01-02T00:00:00.500Z","id":"00000000-0000-4000-8000-000000000001","state":"expired"}"#);
        assert_eq!(
            sha256_digest(&status).unwrap(),
            "e0fa857acd02566cfaa2f2350bddbdb949939c7aaa17da3a3d88f801c1bf275e"
        );
    }
}
