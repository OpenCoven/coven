//! Schedule math for routine recurrence (coven#816).
//!
//! Given the scoped RRULE vocabulary from `rrule.rs` and a definition
//! timezone, compute the next occurrence instant strictly after a cursor.
//! The planner in `occurrences.rs` walks this function forward to find the
//! latest due slot for misfire-latest semantics.

use chrono::{DateTime, Utc};
use jiff::tz::AmbiguousOffset;

use super::definition::RoutineTimezone;
use super::rrule::{parse_rrule, RruleFrequency};

/// Schedules and local date placeholders only need whole seconds. Keep the
/// original cursor for strict comparisons, including fractional instants.
pub(super) fn schedule_second(instant: DateTime<Utc>) -> Result<jiff::Timestamp, String> {
    jiff::Timestamp::from_second(instant.timestamp())
        .map_err(|e| format!("instant outside the supported schedule range: {e}"))
}

/// Earliest schedule instant strictly after the cursor. A weekly slot can
/// disappear in a gap, so search through the following week (up to 14 days).
pub fn next_due(
    rrule_text: &str,
    timezone: &RoutineTimezone,
    from: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, String> {
    let zone = timezone.zone()?;
    let parsed = parse_rrule(rrule_text)?;
    let window_start = zone.to_datetime(schedule_second(from)?).date();

    for offset in 0..15i64 {
        let date = window_start
            .checked_add(jiff::Span::new().days(offset))
            .map_err(|e| e.to_string())?;
        if parsed.frequency == RruleFrequency::Weekly {
            let day = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"]
                [date.weekday().to_monday_zero_offset() as usize];
            if !parsed.by_day.iter().any(|allowed| allowed == day) {
                continue;
            }
        }

        for hour in &parsed.by_hour {
            // BYHOUR is validated as 0..=23. Never shift a nonexistent
            // hour into the next slot or replay the second half of a fold.
            let wall = date.at(*hour as i8, 0, 0, 0);
            let candidate = zone.to_ambiguous_timestamp(wall);
            if matches!(candidate.offset(), AmbiguousOffset::Gap { .. }) {
                continue;
            }
            let instant = candidate.earlier().map_err(|e| e.to_string())?;
            let instant = DateTime::from_timestamp(instant.as_second(), 0)
                .ok_or("schedule instant out of range")?;
            if instant > from {
                return Ok(Some(instant));
            }
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    fn timezone(value: &str) -> RoutineTimezone {
        let definition = super::super::definition::RoutineDefinition::from_json(&json!({
            "schemaVersion": 1,
            "id": "timezone-test",
            "name": "Timezone test",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": value,
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Do the thing."
        }))
        .unwrap();
        definition.timezone
    }

    #[test]
    fn bundled_rules_correct_changed_zones_and_aliases() {
        // Representative whole-hour differences between the old 2025b and bundled 2026f rules.
        for (name, expected_hour) in [
            ("America/Vancouver", 16),
            ("Canada/Pacific", 16),
            ("America/Edmonton", 15),
            ("America/Inuvik", 15),
            ("America/Yellowknife", 15),
            ("Canada/Mountain", 15),
            ("America/Winnipeg", 14),
            ("America/Rainy_River", 14),
            ("Canada/Central", 14),
            ("America/Havana", 13),
            ("Cuba", 13),
        ] {
            assert_eq!(
                next_due(
                    "FREQ=DAILY;BYHOUR=9",
                    &timezone(name),
                    utc(2026, 11, 1, 12, 0)
                )
                .unwrap(),
                Some(utc(2026, 11, 1, expected_hour, 0)),
                "{name}"
            );
        }
        for name in ["Africa/Casablanca", "Africa/El_Aaiun"] {
            assert_eq!(
                next_due(
                    "FREQ=DAILY;BYHOUR=2",
                    &timezone(name),
                    utc(2026, 9, 20, 0, 0)
                )
                .unwrap(),
                Some(utc(2026, 9, 20, 2, 0)),
                "{name}"
            );
        }
        for name in ["Europe/Chisinau", "Europe/Tiraspol"] {
            assert_eq!(
                next_due(
                    "FREQ=DAILY;BYHOUR=2",
                    &timezone(name),
                    utc(2024, 3, 30, 23, 0)
                )
                .unwrap(),
                Some(utc(2024, 3, 31, 0, 0)),
                "{name}"
            );
        }
    }

    #[test]
    fn walking_the_cursor_never_replays_a_fold_or_shifts_a_gap() {
        for (month, day, hour, first, second) in
            [(3, 7, 2, (7, 7), (9, 6)), (11, 1, 1, (1, 5), (2, 6))]
        {
            let mut cursor = utc(2026, month, day, 0, 0);
            for (d, h) in [first, second] {
                cursor = next_due(
                    &format!("FREQ=DAILY;BYHOUR={hour}"),
                    &timezone("America/New_York"),
                    cursor,
                )
                .unwrap()
                .unwrap();
                assert_eq!(cursor, utc(2026, month, d, h, 0));
            }
        }
    }

    #[test]
    fn daily_nine_after_ten_is_next_morning() {
        let next = next_due(
            "FREQ=DAILY;BYHOUR=9",
            &RoutineTimezone::Utc,
            utc(2026, 8, 28, 10, 0),
        )
        .unwrap()
        .unwrap();
        assert_eq!(next, utc(2026, 8, 29, 9, 0));
    }

    #[test]
    fn daily_nine_before_nine_is_today() {
        let next = next_due(
            "FREQ=DAILY;BYHOUR=9",
            &RoutineTimezone::Utc,
            utc(2026, 8, 28, 8, 0),
        )
        .unwrap()
        .unwrap();
        assert_eq!(next, utc(2026, 8, 28, 9, 0));
    }

    #[test]
    fn twice_daily_picks_the_next_of_two_hours() {
        let next = next_due(
            "FREQ=DAILY;BYHOUR=9,17",
            &RoutineTimezone::Utc,
            utc(2026, 8, 28, 12, 0),
        )
        .unwrap()
        .unwrap();
        assert_eq!(next, utc(2026, 8, 28, 17, 0));
    }

    #[test]
    fn weekly_skips_to_the_next_allowed_day() {
        // 2026-08-28 is a Friday. MO,WE,FR -> next is Monday 08-31.
        let next = next_due(
            "FREQ=WEEKLY;BYDAY=MO,WE,FR;BYHOUR=8",
            &RoutineTimezone::Utc,
            utc(2026, 8, 28, 9, 0),
        )
        .unwrap()
        .unwrap();
        assert_eq!(next, utc(2026, 8, 31, 8, 0));
    }

    #[test]
    fn weekly_same_day_later_hour() {
        let next = next_due(
            "FREQ=WEEKLY;BYDAY=MO,WE,FR;BYHOUR=8,17",
            &RoutineTimezone::Utc,
            utc(2026, 8, 28, 9, 0),
        )
        .unwrap()
        .unwrap();
        assert_eq!(next, utc(2026, 8, 28, 17, 0));
    }

    #[test]
    fn default_hour_is_nine() {
        let next = next_due("FREQ=DAILY", &RoutineTimezone::Utc, utc(2026, 8, 28, 10, 0))
            .unwrap()
            .unwrap();
        assert_eq!(next, utc(2026, 8, 29, 9, 0));
    }

    #[test]
    fn weekly_search_crosses_a_skipped_local_slot() {
        let next = next_due(
            "FREQ=WEEKLY;BYDAY=SU;BYHOUR=2",
            &timezone("America/New_York"),
            utc(2026, 3, 1, 12, 0),
        )
        .unwrap()
        .unwrap();
        assert_eq!(next, utc(2026, 3, 15, 6, 0));
    }

    #[test]
    fn spring_forward_nonexistent_wall_time_is_skipped() {
        let next = next_due(
            "FREQ=DAILY;BYHOUR=2",
            &timezone("America/New_York"),
            utc(2026, 3, 7, 8, 0),
        )
        .unwrap()
        .unwrap();

        assert_eq!(next, utc(2026, 3, 9, 6, 0));
    }

    #[test]
    fn fall_back_ambiguous_wall_time_uses_the_first_occurrence() {
        let next = next_due(
            "FREQ=DAILY;BYHOUR=1",
            &timezone("America/New_York"),
            utc(2026, 11, 1, 4, 0),
        )
        .unwrap()
        .unwrap();

        assert_eq!(next, utc(2026, 11, 1, 5, 0));
    }

    #[test]
    fn pinned_iana_zone_keeps_its_wall_time_across_offset_changes() {
        let zone = timezone("America/New_York");
        let winter = next_due("FREQ=DAILY;BYHOUR=9", &zone, utc(2026, 1, 15, 13, 0))
            .unwrap()
            .unwrap();
        let summer = next_due("FREQ=DAILY;BYHOUR=9", &zone, utc(2026, 7, 15, 12, 0))
            .unwrap()
            .unwrap();

        assert_eq!(winter, utc(2026, 1, 15, 14, 0));
        assert_eq!(summer, utc(2026, 7, 15, 13, 0));
    }

    #[test]
    fn daily_schedule_crosses_leap_day_month_and_year_boundaries() {
        let leap_day = next_due(
            "FREQ=DAILY;BYHOUR=9",
            &RoutineTimezone::Utc,
            utc(2028, 2, 28, 10, 0),
        )
        .unwrap()
        .unwrap();
        let new_year = next_due(
            "FREQ=DAILY;BYHOUR=9",
            &RoutineTimezone::Utc,
            utc(2026, 12, 31, 10, 0),
        )
        .unwrap()
        .unwrap();

        assert_eq!(leap_day, utc(2028, 2, 29, 9, 0));
        assert_eq!(new_year, utc(2027, 1, 1, 9, 0));
    }

    #[test]
    fn weekly_schedule_crosses_a_year_boundary() {
        let next = next_due(
            "FREQ=WEEKLY;BYDAY=FR;BYHOUR=8",
            &RoutineTimezone::Utc,
            utc(2026, 12, 31, 12, 0),
        )
        .unwrap()
        .unwrap();

        assert_eq!(next, utc(2027, 1, 1, 8, 0));
    }
}
