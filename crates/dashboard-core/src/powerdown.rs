//! Power-downs: times the thermostat holds its output off, served to it as the backend serves them.
//!
//! The thermostat GETs its schedule path (`/schedule`) every 5 minutes with the same Bearer key it
//! publishes with (see `thermostat_core::remote`). As the backend, the dashboard first drops the
//! power-downs that have ended, then replies with up to [`REPLY_MAX`] that haven't ended and start
//! within [`REPLY_WINDOW_S`] (so one in progress is included), earliest first:
//!
//! ```text
//! [{"start":"2026-12-02T09:00:00+00:00","end":"2026-12-02T13:00:00+00:00"}]
//! ```
//!
//! They are kept with the settings, in UTC; the web page enters and shows them in the dashboard's
//! time zone setting.

use core::fmt::Write as _;

use heapless::{String, Vec};
use thermostat_core::clock::{TimeZone, days_from_civil};

/// Most power-downs kept.
pub const MAX: usize = 16;
/// As the backend: at most this many in a reply, starting within this long.
pub const REPLY_MAX: usize = 4;
pub const REPLY_WINDOW_S: u32 = 3 * 86_400;

/// A period, in Unix seconds, during which the thermostat's output is held off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerDown {
    pub start: u32,
    pub end: u32,
}

/// Kept sorted by start.
pub type PowerDowns = Vec<PowerDown, MAX>;

/// Bytes per power-down in the settings record: start and end, u32 little-endian.
pub const ENCODED_LEN: usize = 8;

/// Drop the power-downs that ended before `now`, as the backend's prune; whether any were.
pub fn prune(list: &mut PowerDowns, now: u32) -> bool {
    let before = list.len();
    list.retain(|p| p.end >= now);
    list.len() != before
}

/// Add one, keeping the list sorted by start.
pub fn add(list: &mut PowerDowns, p: PowerDown) -> Result<(), &'static str> {
    if p.end <= p.start {
        return Err("End must be after start.");
    }
    let at = list
        .iter()
        .position(|q| q.start > p.start)
        .unwrap_or(list.len());
    list.insert(at, p)
        .map_err(|_| "No room: remove a power-down first.")
}

/// The reply to the thermostat: those not ended by `now` that start within the window. Without
/// the time (no reading yet since the dashboard started) the earliest are sent; the thermostat
/// drops any that have ended itself.
pub fn due(list: &[PowerDown], now: Option<u32>) -> Vec<PowerDown, REPLY_MAX> {
    list.iter()
        .filter(|p| now.is_none_or(|now| p.end > now && p.start < now + REPLY_WINDOW_S))
        .take(REPLY_MAX)
        .copied()
        .collect()
}

pub fn schedule_json(
    w: &mut impl core::fmt::Write,
    list: &[PowerDown],
    tz: &TimeZone,
) -> core::fmt::Result {
    w.write_char('[')?;
    for (i, p) in list.iter().enumerate() {
        if i > 0 {
            w.write_char(',')?;
        }
        write!(
            w,
            "{{\"start\":\"{}\",\"end\":\"{}\"}}",
            tz.local(p.start as i64),
            tz.local(p.end as i64)
        )?;
    }
    w.write_char(']')
}

/// A `datetime-local` form value (`YYYY-MM-DDTHH:MM`, seconds optional) in `tz`, as Unix seconds.
/// In the hour a clock change repeats, the earlier is taken; a time it skips is taken as after
/// the change.
pub fn parse_local(text: &str, tz: &TimeZone) -> Option<u32> {
    let b = text.as_bytes();
    let num = |r: core::ops::Range<usize>| -> Option<u32> {
        let s = b.get(r)?;
        s.iter().try_fold(0u32, |n, &c| {
            c.is_ascii_digit().then(|| n * 10 + (c - b'0') as u32)
        })
    };
    let sep = |i: usize, c: u8| b.get(i) == Some(&c);
    if !(sep(4, b'-') && sep(7, b'-') && sep(10, b'T') && sep(13, b':')) {
        return None;
    }
    let second = match b.len() {
        16 => 0,
        19 if sep(16, b':') => num(17..19)?,
        _ => return None,
    };
    let (year, month, day) = (num(0..4)? as i32, num(5..7)?, num(8..10)?);
    let (hour, minute) = (num(11..13)?, num(14..16)?);
    let (y2, m2, d2) = thermostat_core::clock::civil_from_days(days_from_civil(year, month, day));
    if (y2, m2, d2) != (year, month, day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let local =
        days_from_civil(year, month, day) * 86_400 + (hour * 3600 + minute * 60 + second) as i64;
    // Read with each of the zone's offsets, keep the readings the zone agrees with (both in a
    // repeated hour, neither in a skipped one) and take the earliest.
    let (standard, daylight) = tz.offsets();
    let consistent = [daylight, standard]
        .into_iter()
        .map(|o| local - o as i64)
        .filter(|&utc| utc + tz.offset_at(utc).0 as i64 == local)
        .min();
    // Skipped: read in standard time, which lands after the change.
    let utc = consistent.unwrap_or(local - standard as i64);
    u32::try_from(utc).ok()
}

/// `2026-12-02 09:00` in `tz`, for the page.
pub fn local_text(utc: u32, tz: &TimeZone) -> String<16> {
    local_with(utc, tz, ' ')
}

/// The same as a `datetime-local` value, `2026-12-02T09:00`.
pub fn local_input(utc: u32, tz: &TimeZone) -> String<16> {
    local_with(utc, tz, 'T')
}

fn local_with(utc: u32, tz: &TimeZone, sep: char) -> String<16> {
    let t = tz.local(utc as i64);
    let mut s = String::new();
    let _ = write!(
        s,
        "{:04}-{:02}-{:02}{sep}{:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const UK: &str = "GMT0BST,M3.5.0/1,M10.5.0";

    fn utc(text: &str) -> u32 {
        crate::history::Stamp::parse(text).unwrap().utc
    }

    #[test]
    fn local_times() {
        let uk = TimeZone::parse(UK).unwrap();
        assert_eq!(
            parse_local("2026-12-02T09:00", &uk),
            Some(utc("2026-12-02T09:00:00Z"))
        );
        assert_eq!(
            parse_local("2026-07-01T09:30:15", &uk),
            Some(utc("2026-07-01T08:30:15Z"))
        );
        // The clocks go forward at 01:00 GMT on 29 March 2026 and back at 02:00 BST on 25 October.
        assert_eq!(
            parse_local("2026-03-29T00:59", &uk),
            Some(utc("2026-03-29T00:59:00Z"))
        );
        assert_eq!(
            parse_local("2026-03-29T02:00", &uk),
            Some(utc("2026-03-29T01:00:00Z"))
        );
        // 01:30 that morning never happens: read in GMT, which is 02:30 BST.
        assert_eq!(
            parse_local("2026-03-29T01:30", &uk),
            Some(utc("2026-03-29T01:30:00Z"))
        );
        assert_eq!(
            parse_local("2026-10-25T01:30", &uk),
            Some(utc("2026-10-25T00:30:00Z"))
        );
        assert_eq!(
            parse_local("2026-10-25T02:30", &uk),
            Some(utc("2026-10-25T02:30:00Z"))
        );
        for bad in [
            "",
            "2026-12-02",
            "2026-12-02 09:00",
            "2026-02-30T09:00",
            "2026-12-02T24:00",
            "2026-12-02T09:00Z",
        ] {
            assert_eq!(parse_local(bad, &uk), None, "{bad}");
        }
        let t = utc("2026-07-01T08:30:00Z");
        assert_eq!(local_text(t, &uk), "2026-07-01 09:30");
        assert_eq!(local_input(t, &uk), "2026-07-01T09:30");
        assert_eq!(parse_local(&local_input(t, &uk), &uk), Some(t));
    }

    #[test]
    fn list_and_reply_as_the_backend() {
        let now = utc("2026-12-02T12:00:00Z");
        let h = 3600;
        let mut list = PowerDowns::new();
        for (start, end) in [
            (now + 2 * 86_400, now + 2 * 86_400 + h),      // later
            (now - 3 * h, now - h),                        // already ended: pruned
            (now - h, now + h),                            // in progress
            (now + h, now + 2 * h),                        // sooner
            (now + 3 * 86_400 - 60, now + 3 * 86_400 + h), // just inside the window
            (now + 3 * 86_400, now + 3 * 86_400 + h),      // outside it
            (now + 20, now + 30),
        ] {
            add(&mut list, PowerDown { start, end }).unwrap();
        }
        assert!(list.windows(2).all(|w| w[0].start <= w[1].start));
        assert!(prune(&mut list, now));
        assert!(!prune(&mut list, now));
        assert_eq!(list.len(), 6);
        let reply = due(&list, Some(now));
        assert_eq!(
            reply.iter().map(|p| p.start).collect::<std::vec::Vec<_>>(),
            [now - h, now + 20, now + h, now + 2 * 86_400]
        );
        // Without the time, the earliest.
        assert_eq!(due(&list, None).len(), REPLY_MAX);

        assert_eq!(
            add(
                &mut list,
                PowerDown {
                    start: now,
                    end: now
                }
            ),
            Err("End must be after start.")
        );
        while list.len() < MAX {
            add(
                &mut list,
                PowerDown {
                    start: now,
                    end: now + 1,
                },
            )
            .unwrap();
        }
        assert!(
            add(
                &mut list,
                PowerDown {
                    start: now,
                    end: now + 1
                }
            )
            .is_err()
        );
    }

    #[test]
    fn reply_parses_on_the_thermostat() {
        let uk = TimeZone::parse(UK).unwrap();
        let list = [
            PowerDown {
                start: utc("2026-07-01T08:00:00Z"),
                end: utc("2026-07-01T09:30:00Z"),
            },
            PowerDown {
                start: utc("2026-12-02T09:00:00Z"),
                end: utc("2026-12-02T13:00:00Z"),
            },
        ];
        let mut json = std::string::String::new();
        schedule_json(&mut json, &list, &uk).unwrap();
        assert_eq!(
            json,
            r#"[{"start":"2026-07-01T09:00:00+01:00","end":"2026-07-01T10:30:00+01:00"},{"start":"2026-12-02T09:00:00+00:00","end":"2026-12-02T13:00:00+00:00"}]"#
        );
        let windows = thermostat_core::remote::parse_windows(&json, 0).unwrap();
        assert_eq!(
            windows
                .iter()
                .map(|w| (w.start as u32, w.end as u32))
                .collect::<std::vec::Vec<_>>(),
            list.iter()
                .map(|p| (p.start, p.end))
                .collect::<std::vec::Vec<_>>()
        );
        let mut empty = std::string::String::new();
        schedule_json(&mut empty, &[], &uk).unwrap();
        assert_eq!(empty, "[]");
    }
}
