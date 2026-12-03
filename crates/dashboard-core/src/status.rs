//! A thermostat's `GET /api/status`, reduced to what the dashboard shows per zone.

use heapless::{String, Vec};
use serde::Deserialize;

/// Most zones a thermostat has (the two-zone board), with room to spare.
pub const MAX_ZONES: usize = 4;
/// The thermostat allows 8 selected sensors.
const MAX_SENSORS: usize = 8;
/// Zone names are at most 16 characters on the thermostat (UTF-8, so up to 64 bytes).
pub type ZoneName = String<64>;
pub type Reason = String<64>;

/// One zone as the dashboard shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Zone {
    /// The zone's index on the thermostat (the `zone` field of `POST /api/boost`).
    pub index: u8,
    pub name: ZoneName,
    /// From the zone's sensor furthest below its setpoint (the one driving demand), as the thermostat
    /// publishes it; `None` without a fresh reading.
    pub temperature: Option<f32>,
    pub setpoint: Option<f32>,
    pub heating: bool,
    pub boost_remaining_s: Option<u32>,
    pub reason: Reason,
}

pub type Zones = Vec<Zone, MAX_ZONES>;

/// The parts of `/api/status` the dashboard uses.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Status {
    pub zones: Zones,
    /// The thermostat's local time, RFC 3339 with offset (e.g. `2026-12-02T19:06:40+00:00`), or `None`
    /// before it has synced NTP. The dashboard shows when it last heard from the thermostat with this,
    /// so it needs no clock of its own.
    pub local_time: Option<String<32>>,
}

impl Status {
    /// `HH:MM` from `local_time`.
    pub fn local_hh_mm(&self) -> Option<&str> {
        self.local_time.as_deref()?.get(11..16)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusError {
    /// Not JSON, or not the shape of `/api/status`.
    Json,
    /// More zones than [`MAX_ZONES`].
    TooManyZones,
}

#[derive(Deserialize)]
struct RawStatus {
    #[serde(default)]
    sensors: Vec<RawSensor, MAX_SENSORS>,
    #[serde(default)]
    zones: Vec<RawZone, MAX_ZONES>,
    #[serde(default)]
    local_time: Option<String<32>>,
}

#[derive(Deserialize)]
struct RawSensor {
    #[serde(default)]
    zone: u8,
    temperature: Option<f32>,
    setpoint: Option<f32>,
}

#[derive(Deserialize)]
struct RawZone {
    name: ZoneName,
    heating: bool,
    #[serde(default)]
    reason: Reason,
    #[serde(default)]
    boost_remaining_s: Option<u32>,
}

/// Parse a `/api/status` body: its zones in the thermostat's order, and its local time.
pub fn parse(body: &[u8]) -> Result<Status, StatusError> {
    // Names and reasons may contain JSON escapes; this buffer holds one unescaped string at a time.
    let mut unescape = [0u8; 64];
    let (raw, _) =
        serde_json_core::from_slice_escaped::<RawStatus>(body, &mut unescape).map_err(|_| {
            if body_zone_count(body) > MAX_ZONES {
                StatusError::TooManyZones
            } else {
                StatusError::Json
            }
        })?;
    let mut zones = Zones::new();
    for (index, z) in raw.zones.into_iter().enumerate() {
        let lead = raw
            .sensors
            .iter()
            .filter(|s| s.zone as usize == index)
            .filter_map(|s| Some((s.temperature?, s.setpoint?)))
            .min_by(|a, b| (a.0 - a.1).total_cmp(&(b.0 - b.1)));
        let _ = zones.push(Zone {
            index: index as u8,
            name: z.name,
            temperature: lead.map(|l| l.0),
            setpoint: lead.map(|l| l.1),
            heating: z.heating,
            boost_remaining_s: z.boost_remaining_s,
            reason: z.reason,
        });
    }
    Ok(Status {
        zones,
        local_time: raw.local_time,
    })
}

/// How many zones the body lists, skipping their contents; only used to explain a failed parse.
fn body_zone_count(body: &[u8]) -> usize {
    #[derive(Deserialize)]
    struct Count {
        #[serde(default)]
        zones: Vec<serde::de::IgnoredAny, 32>,
    }
    let mut unescape = [0u8; 64];
    serde_json_core::from_slice_escaped::<Count>(body, &mut unescape)
        .map_or(0, |(c, _)| c.zones.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured from thermostat.local (0.8.1@dual) and upstairs.local (0.8.1) on 2026-12-02.
    const DUAL: &[u8] = include_bytes!("../testdata/status-dual.json");
    const SINGLE: &[u8] = include_bytes!("../testdata/status-single.json");

    fn s(text: &str) -> ZoneName {
        ZoneName::try_from(text).unwrap()
    }

    #[test]
    fn two_zone_board() {
        let status = parse(DUAL).unwrap();
        assert_eq!(
            status.local_time.as_deref(),
            Some("2026-12-02T19:06:40+00:00")
        );
        assert_eq!(status.local_hh_mm(), Some("19:06"));
        let zones = status.zones;
        assert_eq!(zones.len(), 2);
        assert_eq!(
            zones[0],
            Zone {
                index: 0,
                name: s("Upstairs"),
                temperature: Some(17.5),
                setpoint: Some(17.8),
                heating: false,
                boost_remaining_s: None,
                reason: Reason::try_from("within hysteresis band").unwrap(),
            }
        );
        assert_eq!((zones[1].index, zones[1].name.as_str()), (1, "Downstairs"));
        assert_eq!(
            (zones[1].temperature, zones[1].setpoint),
            (Some(19.0), Some(19.0))
        );
    }

    #[test]
    fn single_zone_board() {
        let zones = parse(SINGLE).unwrap().zones;
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].name.as_str(), "Zone 1");
        assert!(zones[0].temperature.is_some() && zones[0].setpoint.is_some());
    }

    #[test]
    fn lead_sensor_is_furthest_below_setpoint() {
        let body = br#"{"sensors":[
            {"zone":0,"temperature":19.0,"setpoint":20.0},
            {"zone":0,"temperature":18.5,"setpoint":21.0},
            {"zone":1,"temperature":22.0,"setpoint":20.0},
            {"zone":0,"temperature":null,"setpoint":25.0}],
          "zones":[{"name":"A","heating":true,"reason":"r","boost_remaining_s":1800},
                   {"name":"B","heating":false,"reason":"r","boost_remaining_s":null}]}"#;
        let status = parse(body).unwrap();
        assert_eq!(
            (status.local_time.as_deref(), status.local_hh_mm()),
            (None, None)
        ); // no NTP yet
        let zones = status.zones;
        // 18.5 is 2.5 below 21.0; the sensor without a reading is skipped.
        assert_eq!(
            (zones[0].temperature, zones[0].setpoint),
            (Some(18.5), Some(21.0))
        );
        assert_eq!(zones[0].boost_remaining_s, Some(1800));
        assert_eq!(
            (zones[1].temperature, zones[1].setpoint),
            (Some(22.0), Some(20.0))
        );
    }

    #[test]
    fn zone_without_a_reading_and_escaped_name() {
        let body = br#"{"sensors":[],"zones":[{"name":"Kid\"s room","heating":false,"reason":"no sensor reading"}]}"#;
        let zones = parse(body).unwrap().zones;
        assert_eq!(zones[0].name.as_str(), "Kid\"s room");
        assert_eq!((zones[0].temperature, zones[0].setpoint), (None, None));
    }

    #[test]
    fn errors() {
        assert_eq!(parse(b"<html>"), Err(StatusError::Json));
        assert_eq!(parse(br#"{"zones":[{"name":1}]}"#), Err(StatusError::Json));
        let five = br#"{"zones":[{"name":"a","heating":false},{"name":"b","heating":false},
            {"name":"c","heating":false},{"name":"d","heating":false},{"name":"e","heating":false}]}"#;
        assert_eq!(parse(five), Err(StatusError::TooManyZones));
    }
}
