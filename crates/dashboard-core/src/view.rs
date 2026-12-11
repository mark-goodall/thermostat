//! The text the screen shows, worked out here so the device and the desktop build show the same.

use core::fmt::Write;

use heapless::String;

use crate::status::{Status, Zone};

/// `17.5°C`, or `--` without a reading.
pub fn temperature_text(t: Option<f32>) -> String<16> {
    let mut s = String::new();
    match t {
        Some(t) => {
            let _ = write!(s, "{t:.1}°C");
        }
        None => {
            let _ = s.push_str("--");
        }
    }
    s
}

/// `Boost 45 min` while boosted (whole minutes, rounded up), else `Heating` or `Idle`.
pub fn state_text(zone: &Zone) -> String<24> {
    let mut s = String::new();
    let _ = match zone.boost_remaining_s {
        Some(secs) => write!(s, "Boost {} min", secs.div_ceil(60)),
        None if zone.heating => s.push_str("Heating").map_err(|_| core::fmt::Error),
        None => s.push_str("Idle").map_err(|_| core::fmt::Error),
    };
    s
}

/// Why the thermostat's state may be out of date: a Boost or status request failed, or its
/// readings have stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// No connection, or no complete reply (DNS, refused, timeout).
    Unreachable,
    /// The thermostat answered with this HTTP status instead of 200.
    Http(u16),
    /// The reply wasn't a status we could read.
    BadStatus,
    /// No reading has been published for a while.
    NoReadings,
}

/// A firmware update, as the screen shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateProgress {
    /// Being uploaded: percent received.
    Receiving(u8),
    /// Staged; restarting so the bootloader swaps it in (it fills the bar at the left edge).
    Installing,
}

/// The WiFi icon's bars, 0 to 4, for a signal in dBm; -1 when not connected.
pub fn wifi_bars(rssi: Option<i32>) -> i32 {
    match rssi {
        None => -1,
        Some(r) if r >= -55 => 4,
        Some(r) if r >= -67 => 3,
        Some(r) if r >= -75 => 2,
        Some(r) if r >= -85 => 1,
        Some(_) => 0,
    }
}

/// What to call the thermostat: the `thermostat` setting, else the hostname it publishes under.
pub fn thermostat_name<'a>(setting: &'a str, publisher: &'a str) -> Option<&'a str> {
    [setting, publisher].into_iter().find(|n| !n.is_empty())
}

/// The line under the dials: which thermostat, and when it last replied or why it can't be read.
/// `last` is the last status read successfully (it stays on screen after a failure).
pub fn status_line(host: &str, last: Option<&Status>, failure: Option<Failure>) -> String<128> {
    let mut s = String::new();
    let since = last.and_then(|st| st.local_hh_mm());
    let _ = match (failure, since) {
        // Plain ASCII separators: the panel's embedded font has no "·".
        (None, Some(t)) => write!(s, "{host}, updated {t}"),
        (None, None) => write!(s, "{host}"),
        (Some(f), since) => {
            let _ = match f {
                Failure::Unreachable => write!(s, "No reply from {host}"),
                Failure::Http(code) => write!(s, "{host} answered HTTP {code}"),
                Failure::BadStatus => write!(s, "Unreadable status from {host}"),
                Failure::NoReadings => write!(s, "No readings from {host}"),
            };
            match since {
                Some(t) => write!(s, ", last update {t}"),
                None => Ok(()),
            }
        }
    };
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::{Reason, ZoneName, Zones};

    fn zone(heating: bool, boost: Option<u32>) -> Zone {
        Zone {
            index: 0,
            name: ZoneName::try_from("Upstairs").unwrap(),
            temperature: Some(17.5),
            setpoint: Some(20.0),
            heating,
            boost_remaining_s: boost,
            reason: Reason::new(),
        }
    }

    #[test]
    fn temperatures() {
        assert_eq!(temperature_text(Some(17.5)), "17.5°C");
        assert_eq!(temperature_text(Some(20.0)), "20.0°C");
        assert_eq!(temperature_text(Some(-0.04)), "-0.0°C");
        assert_eq!(temperature_text(None), "--");
    }

    #[test]
    fn states() {
        assert_eq!(state_text(&zone(false, None)), "Idle");
        assert_eq!(state_text(&zone(true, None)), "Heating");
        assert_eq!(state_text(&zone(true, Some(3600))), "Boost 60 min");
        assert_eq!(state_text(&zone(true, Some(2641))), "Boost 45 min");
        assert_eq!(state_text(&zone(true, Some(1))), "Boost 1 min");
    }

    #[test]
    fn wifi_signal() {
        let bars = |r: &[i32]| {
            r.iter()
                .map(|&r| wifi_bars(Some(r)))
                .collect::<std::vec::Vec<_>>()
        };
        assert_eq!(
            bars(&[-40, -55, -56, -67, -68, -75, -76, -85, -86, -100]),
            [4, 4, 3, 3, 2, 2, 1, 1, 0, 0]
        );
        assert_eq!(wifi_bars(None), -1);
    }

    #[test]
    fn status_lines() {
        let at = Status {
            zones: Zones::new(),
            local_time: Some(String::try_from("2026-12-02T19:06:40+00:00").unwrap()),
        };
        let no_time = Status::default();
        let h = "thermostat.local";
        assert_eq!(
            status_line(h, Some(&at), None),
            "thermostat.local, updated 19:06"
        );
        assert_eq!(status_line(h, Some(&no_time), None), "thermostat.local");
        assert_eq!(
            status_line(h, Some(&at), Some(Failure::Unreachable)),
            "No reply from thermostat.local, last update 19:06"
        );
        assert_eq!(
            status_line(h, None, Some(Failure::Unreachable)),
            "No reply from thermostat.local"
        );
        assert_eq!(
            status_line(h, None, Some(Failure::Http(404))),
            "thermostat.local answered HTTP 404"
        );
        assert_eq!(
            status_line(h, None, Some(Failure::BadStatus)),
            "Unreadable status from thermostat.local"
        );
        assert_eq!(
            status_line(h, Some(&at), Some(Failure::NoReadings)),
            "No readings from thermostat.local, last update 19:06"
        );
    }
}
