//! `POST /publish`: the thermostat's minute readings, taken as the backend (`backend/` in this
//! repository) takes them, so the thermostat can publish to either.
//!
//! The thermostat sends (`thermostat_core::remote::publish_json`), with `Authorization: Bearer <key>`:
//!
//! ```text
//! {"thermostat":"upstairs","time":"2026-12-01T16:20:00+00:00","zones":[{"name":"Upstairs",
//!  "temperature":18.6,"setpoint":18.0,"humidity":54.0,"output":false}],"output_disabled":false}
//! ```
//!
//! As the backend: `time` must carry its UTC offset; each zone needs `name` and `output`;
//! `humidity` may be missing or `null`; other fields are ignored. The reply is `201 {"id":n}`,
//! `401` for a missing or wrong key and `422` for a body that isn't a publish. One difference:
//! `temperature` and `setpoint` may be `null` (or missing), which the thermostat sends for a zone
//! without a fresh reading and the backend refuses.

use heapless::{String, Vec};
use serde::Deserialize;
use thermostat_core::auth::constant_time_eq;

use crate::history::{Sample, Stamp, ZoneSample, centi};
use crate::status::{MAX_ZONES, Reason, Status, Zone, ZoneName};

/// Largest body taken; the thermostat's is about 110 bytes a zone.
pub const MAX_BODY: usize = 2048;

/// A publish, as logged, and which thermostat sent it.
#[derive(Debug, Clone, PartialEq)]
pub struct Published {
    /// The thermostat's hostname (its `thermostat` field); empty if it sent none.
    pub thermostat: String<64>,
    pub sample: Sample,
}

#[derive(Deserialize)]
struct RawPublish {
    #[serde(default)]
    thermostat: Option<String<64>>,
    time: String<40>,
    zones: Vec<RawZone, MAX_ZONES>,
    output_disabled: bool,
}

#[derive(Deserialize)]
struct RawZone {
    name: ZoneName,
    temperature: Option<f32>,
    setpoint: Option<f32>,
    #[serde(default)]
    humidity: Option<f32>,
    output: bool,
}

/// Whether `authorization` (the header's value) is `Bearer <key>`. No key set: nothing is.
pub fn authorized(authorization: Option<&str>, key: &str) -> bool {
    let supplied = authorization
        .and_then(|a| a.strip_prefix("Bearer "))
        .map(str::trim);
    !key.is_empty() && supplied.is_some_and(|s| constant_time_eq(s.as_bytes(), key.as_bytes()))
}

/// Parse a publish body; the error is the `detail` of the 422 reply.
pub fn parse(body: &[u8]) -> Result<Published, &'static str> {
    // Names may contain JSON escapes; this buffer holds one unescaped string at a time.
    let mut unescape = [0u8; 64];
    let (raw, _) =
        serde_json_core::from_slice_escaped::<RawPublish>(body, &mut unescape).map_err(|_| {
            "body is not a publish: JSON with time, zones (at most 4, each with name and output) \
and output_disabled"
        })?;
    let time = Stamp::parse(&raw.time).ok_or("time is not ISO 8601 with a UTC offset")?;
    let zones = raw
        .zones
        .into_iter()
        .map(|z| ZoneSample {
            temperature: centi(z.temperature),
            setpoint: centi(z.setpoint),
            heating: z.output,
            humidity: centi(z.humidity),
            name: z.name,
        })
        .collect();
    Ok(Published {
        thermostat: raw.thermostat.unwrap_or_default(),
        sample: Sample {
            time,
            zones,
            output_disabled: raw.output_disabled,
        },
    })
}

impl Published {
    /// What the screen shows for this reading. A publish says nothing of Boost, so a Boost seen
    /// in `previous` (the last status shown) carries on, less the time since.
    pub fn status(&self, previous: Option<&Status>) -> Status {
        let since = previous
            .and_then(|p| Stamp::parse(p.local_time.as_deref()?))
            .map(|p| self.sample.time.utc.saturating_sub(p.utc));
        let zones = self
            .sample
            .zones
            .iter()
            .enumerate()
            .map(|(i, z)| {
                let boost_remaining_s = previous
                    .and_then(|p| p.zones.get(i))
                    .and_then(|p| p.boost_remaining_s)
                    .and_then(|r| r.checked_sub(since?))
                    .filter(|r| *r > 0);
                Zone {
                    index: i as u8,
                    name: z.name.clone(),
                    temperature: z.temperature_c(),
                    setpoint: z.setpoint_c(),
                    heating: z.heating,
                    boost_remaining_s,
                    reason: Reason::new(),
                }
            })
            .collect();
        Status {
            zones,
            local_time: Some(self.sample.time.rfc3339()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // From backend/tests/test_publish.py: captured from upstairs.local on firmware 0.8.1.
    const UPSTAIRS: &[u8] = br#"{"thermostat":"upstairs","time":"2026-12-02T10:57:04+00:00","zones":[{"name":"Zone 1","temperature":17.8,"setpoint":20.0,"humidity":60.0,"output":true}],"output_disabled":false}"#;
    // thermostat_core::remote's publish_body test: two zones, the second without a reading.
    const DUAL: &[u8] = br#"{"thermostat":"thermostat","time":"2026-12-01T16:20:05+00:00","zones":[{"name":"Up\"stairs","temperature":19.1,"setpoint":20.0,"humidity":54.6,"output":true},{"name":"Zone 2","temperature":null,"setpoint":null,"humidity":null,"output":false}],"output_disabled":false}"#;

    fn name(s: &str) -> ZoneName {
        ZoneName::try_from(s).unwrap()
    }

    #[test]
    fn what_the_thermostat_firmware_sends() {
        use thermostat_core::control::{Readings, SensorReading};
        use thermostat_core::platform::ZoneStatus;
        let mut s = thermostat_core::settings::Settings::default();
        s.zone_names[0] = thermostat_core::settings::ZoneName::try_from("Upstairs").unwrap();
        let readings: Readings = [SensorReading {
            addr: [1; 6],
            temperature_cc: 1855,
            humidity_cp: Some(6123),
            setpoint_dc: 175,
            zone: 0,
            scheduled: false,
        }]
        .into_iter()
        .collect();
        let zones = [
            ZoneStatus {
                heating: true,
                ..Default::default()
            },
            ZoneStatus::default(),
        ];
        let uk = thermostat_core::clock::TimeZone::parse("GMT0BST,M3.5.0/1,M10.5.0").unwrap();
        let now = Stamp::parse("2026-07-01T06:30:00Z").unwrap().utc as i64;
        let mut body = std::string::String::new();
        thermostat_core::remote::publish_json(
            &mut body,
            &s,
            &uk.local(now),
            &zones,
            &readings,
            true,
        )
        .unwrap();

        let p = parse(body.as_bytes()).unwrap();
        assert_eq!(p.thermostat, "thermostat");
        assert_eq!(
            (p.sample.time.utc, p.sample.time.offset_min),
            (now as u32, 60)
        );
        assert!(p.sample.output_disabled);
        assert_eq!(
            p.sample.zones.as_slice(),
            [
                ZoneSample {
                    temperature: Some(1860), // the thermostat sends tenths
                    setpoint: Some(1750),
                    heating: true,
                    humidity: Some(6120),
                    name: name("Upstairs"),
                },
                ZoneSample {
                    name: name("Zone 2"),
                    ..Default::default()
                }
            ]
        );
    }

    #[test]
    fn thermostat_bodies() {
        let p = parse(UPSTAIRS).unwrap();
        assert_eq!(p.thermostat, "upstairs");
        assert_eq!(
            p.sample.time,
            Stamp::parse("2026-12-02T10:57:04+00:00").unwrap()
        );
        assert!(!p.sample.output_disabled);
        assert_eq!(
            p.sample.zones.as_slice(),
            [ZoneSample {
                temperature: Some(1780),
                setpoint: Some(2000),
                heating: true,
                humidity: Some(6000),
                name: name("Zone 1"),
            }]
        );

        let p = parse(DUAL).unwrap();
        assert_eq!(p.sample.zones.len(), 2);
        assert_eq!(p.sample.zones[0].name, "Up\"stairs");
        assert_eq!(p.sample.zones[0].humidity, Some(5460));
        assert_eq!(
            p.sample.zones[1],
            ZoneSample {
                name: name("Zone 2"),
                ..Default::default()
            }
        );
    }

    #[test]
    fn as_the_backend_takes_them() {
        // Summer time keeps its offset; no humidity (firmware before 0.8.1); no thermostat name.
        let p = parse(br#"{"time":"2026-07-01T16:20:00+01:00","zones":[{"name":"Zone 1","temperature":17.9,"setpoint":20.0,"output":true}],"output_disabled":true}"#).unwrap();
        assert_eq!(
            (p.sample.time.utc, p.sample.time.offset_min),
            (Stamp::parse("2026-07-01T15:20:00Z").unwrap().utc, 60)
        );
        assert_eq!(p.sample.zones[0].humidity, None);
        assert!(p.sample.output_disabled && p.thermostat.is_empty());

        for (bad, why) in [
            (
                r#"{"time":"2026-12-01T16:20:00","zones":[],"output_disabled":false}"#,
                "UTC offset",
            ),
            (
                r#"{"time":"not a time","zones":[],"output_disabled":false}"#,
                "UTC offset",
            ),
            (r#"{"zones":[],"output_disabled":false}"#, "not a publish"),
            (
                r#"{"time":"2026-12-01T16:20:00Z","zones":[{"name":"x"}],"output_disabled":false}"#,
                "not a publish",
            ),
            (
                r#"{"time":"2026-12-01T16:20:00Z","zones":[]}"#,
                "not a publish",
            ),
            ("<html>", "not a publish"),
        ] {
            assert!(parse(bad.as_bytes()).unwrap_err().contains(why), "{bad}");
        }
        let five = std::format!(
            r#"{{"time":"2026-12-01T16:20:00Z","output_disabled":false,"zones":[{}]}}"#,
            [r#"{"name":"z","output":false}"#; 5].join(",")
        );
        assert!(parse(five.as_bytes()).is_err());
    }

    #[test]
    fn bearer_keys() {
        assert!(authorized(Some("Bearer k3y"), "k3y"));
        for (header, key) in [
            (None, "k3y"),
            (Some("Bearer wrong"), "k3y"),
            (Some("Basic k3y"), "k3y"),
            (Some("k3y"), "k3y"),
            (Some("Bearer "), ""),
            (Some("Bearer k3"), "k3y"),
        ] {
            assert!(!authorized(header, key), "{header:?}");
        }
    }

    #[test]
    fn the_screen_status_keeps_boost_counting_down() {
        let p = parse(DUAL).unwrap();
        let status = p.status(None);
        assert_eq!(
            status.local_time.as_deref(),
            Some("2026-12-01T16:20:05+00:00")
        );
        assert_eq!(status.local_hh_mm(), Some("16:20"));
        assert_eq!(
            status.zones[0],
            Zone {
                index: 0,
                name: name("Up\"stairs"),
                temperature: Some(19.1),
                setpoint: Some(20.0),
                heating: true,
                boost_remaining_s: None,
                reason: Reason::new(),
            }
        );
        assert_eq!(
            (status.zones[1].index, status.zones[1].temperature),
            (1, None)
        );

        // Read 90 s before with 30 min of Boost left on zone 0 and 60 s on zone 1.
        let mut read = status.clone();
        read.local_time = Some(String::try_from("2026-12-01T16:18:35+00:00").unwrap());
        read.zones[0].boost_remaining_s = Some(1800);
        read.zones[1].boost_remaining_s = Some(60);
        let next = p.status(Some(&read));
        assert_eq!(next.zones[0].boost_remaining_s, Some(1710));
        assert_eq!(next.zones[1].boost_remaining_s, None);
    }
}
