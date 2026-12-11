//! The readings the dashboard logs to its SD card, and the last day of them kept for the plots.
//!
//! Each reading is a protobuf `Sample` (schema in `history.proto`), written length-delimited (a
//! varint length, then the message, as protobuf's `writeDelimitedTo`) to one file per local day:
//! `LOG/YYYYMMDD.PB`. Times are the thermostat's, so the dashboard needs no clock. Readings come
//! from the thermostat's publishes (see [`crate::publish`]) and hold what the backend stores.

extern crate alloc;

use alloc::collections::VecDeque;
use core::fmt::Write as _;

use heapless::{String, Vec};
use micropb::size::{sizeof_len_record, sizeof_sint32, sizeof_varint32};
use micropb::{
    DecodeError, MessageDecode, MessageEncode, PbDecoder, PbEncoder, PbRead, PbWrite, Tag,
    WIRE_TYPE_LEN, WIRE_TYPE_VARINT,
};

use crate::status::{MAX_ZONES, Status, ZoneName};

/// How much is kept in RAM: the longest plot (24 h; about 1440 readings, 600 KiB in PSRAM).
pub const WINDOW_S: u32 = 24 * 3600;
/// The log directory on the card.
pub const DIR: &str = "LOG";
/// Longest encoded sample, length prefix included (each zone is at most 88 bytes, 66 of them its
/// name).
pub const MAX_RECORD: usize = 384;

/// A moment as the thermostat reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stamp {
    /// UTC, seconds since 1970.
    pub utc: u32,
    /// The thermostat's local time minus UTC, in minutes.
    pub offset_min: i16,
}

impl Stamp {
    /// From RFC 3339 with a numeric offset or `Z`, e.g. `2026-12-02T19:06:40+00:00`.
    pub fn parse(text: &str) -> Option<Stamp> {
        let b = text.as_bytes();
        let num = |r: core::ops::Range<usize>| -> Option<u32> {
            let s = b.get(r)?;
            s.iter().try_fold(0u32, |n, &c| {
                c.is_ascii_digit().then(|| n * 10 + (c - b'0') as u32)
            })
        };
        let sep = |i: usize, c: u8| b.get(i) == Some(&c);
        if !(sep(4, b'-') && sep(7, b'-') && (sep(10, b'T') || sep(10, b' ')))
            || !(sep(13, b':') && sep(16, b':'))
        {
            return None;
        }
        let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
        let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
            return None;
        }
        // Skip fractional seconds.
        let mut i = 19;
        if sep(i, b'.') {
            i += 1;
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        let offset_min: i32 = match b.get(i)? {
            b'Z' | b'z' if b.len() == i + 1 => 0,
            &s @ (b'+' | b'-') if b.len() == i + 6 && sep(i + 3, b':') => {
                let m = (num(i + 1..i + 3)? * 60 + num(i + 4..i + 6)?) as i32;
                if s == b'-' { -m } else { m }
            }
            _ => return None,
        };
        let local = days_from_civil(year as i32, month, day) * 86400
            + (hour * 3600 + minute * 60 + second.min(60)) as i64;
        let utc = u32::try_from(local - offset_min as i64 * 60).ok()?;
        Some(Stamp {
            utc,
            offset_min: offset_min as i16,
        })
    }

    /// RFC 3339 local time with its offset, e.g. `2026-12-02T19:06:40+00:00`.
    pub fn rfc3339(&self) -> String<32> {
        let (y, mo, d) = self.local_date();
        let (h, mi, s) = self.local_time_of_day();
        let sign = if self.offset_min < 0 { '-' } else { '+' };
        let off = self.offset_min.unsigned_abs();
        let mut out = String::new();
        let _ = write!(
            out,
            "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}{sign}{:02}:{:02}",
            off / 60,
            off % 60
        );
        out
    }

    /// Seconds since 1970 on the thermostat's local clock.
    pub fn local(&self) -> i64 {
        self.utc as i64 + self.offset_min as i64 * 60
    }

    /// The local calendar date: (year, month, day).
    pub fn local_date(&self) -> (i32, u32, u32) {
        civil_from_days(self.local().div_euclid(86400))
    }

    /// The local time of day: (hours, minutes, seconds).
    pub fn local_time_of_day(&self) -> (u32, u32, u32) {
        let s = self.local().rem_euclid(86400) as u32;
        (s / 3600, s / 60 % 60, s % 60)
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - (month <= 2) as i64;
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// The date `days` after 1970-01-01: (year, month, day).
pub fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (yoe + era * 400 + (month <= 2) as i64) as i32;
    (year, month, day)
}

/// One zone in a [`Sample`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ZoneSample {
    /// Hundredths of a degree C, from the zone's lead sensor; `None` without a reading.
    pub temperature: Option<i32>,
    pub setpoint: Option<i32>,
    /// The zone's output (relay).
    pub heating: bool,
    /// Hundredths of a percent RH, from the lead sensor; `None` if it doesn't report humidity.
    pub humidity: Option<i32>,
    /// The zone's name on the thermostat; empty in readings logged before names were.
    pub name: ZoneName,
}

impl ZoneSample {
    pub fn temperature_c(&self) -> Option<f32> {
        self.temperature.map(|t| t as f32 / 100.0)
    }

    pub fn setpoint_c(&self) -> Option<f32> {
        self.setpoint.map(|t| t as f32 / 100.0)
    }
}

/// One reading: when, each zone in the thermostat's order, and whether the output was disabled.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sample {
    pub time: Stamp,
    pub zones: Vec<ZoneSample, MAX_ZONES>,
    /// The thermostat's output was off by hand or by a schedule window.
    pub output_disabled: bool,
}

pub(crate) fn centi(c: Option<f32>) -> Option<i32> {
    // Readings are within a few hundred degrees; `as` saturates anything absurd.
    c.filter(|c| c.is_finite())
        .map(|c| (c * 100.0 + if c < 0.0 { -0.5 } else { 0.5 }) as i32)
}

impl Sample {
    /// The sample a status gives, or `None` if the thermostat has no time yet (no NTP).
    pub fn from_status(status: &Status) -> Option<Sample> {
        let time = Stamp::parse(status.local_time.as_deref()?)?;
        let zones = status
            .zones
            .iter()
            .map(|z| ZoneSample {
                temperature: centi(z.temperature),
                setpoint: centi(z.setpoint),
                heating: z.heating,
                humidity: None,
                name: z.name.clone(),
            })
            .collect();
        Some(Sample {
            time,
            zones,
            output_disabled: false,
        })
    }

    /// Append this sample, length-delimited, to `out`; returns the bytes written.
    pub fn encode_record(&self, out: &mut [u8; MAX_RECORD]) -> usize {
        let mut w: &mut [u8] = &mut out[..];
        // Cannot fail: MAX_RECORD covers the largest sample.
        let _ = self.encode_len_delimited(&mut PbEncoder::new(&mut w));
        let left = w.len();
        MAX_RECORD - left
    }

    /// Decode the records in a log file, in order, calling `f` for each. Stops at the first
    /// record that doesn't decode (a write cut short); returns how many bytes decoded.
    pub fn decode_records(bytes: &[u8], mut f: impl FnMut(Sample)) -> usize {
        let mut decoder = PbDecoder::new(bytes);
        let mut good = 0;
        while decoder.bytes_read() < bytes.len() {
            let mut s = Sample::default();
            if s.decode_len_delimited(&mut decoder).is_err() {
                break;
            }
            good = decoder.bytes_read();
            f(s);
        }
        good
    }
}

// Field numbers, as in history.proto.
const SAMPLE_TIME: u32 = 1;
const SAMPLE_OFFSET: u32 = 2;
const SAMPLE_ZONES: u32 = 3;
const SAMPLE_OUTPUT_DISABLED: u32 = 4;
const ZONE_TEMPERATURE: u32 = 1;
const ZONE_SETPOINT: u32 = 2;
const ZONE_HEATING: u32 = 3;
const ZONE_HUMIDITY: u32 = 4;
const ZONE_NAME: u32 = 5;

const fn tag(field: u32, wire: u8) -> Tag {
    Tag::from_parts(field, wire)
}

impl MessageEncode for ZoneSample {
    const MAX_SIZE: Result<usize, &'static str> = Ok(1 + 5 + 1 + 5 + 1 + 1 + 1 + 5 + 1 + 1 + 64);

    fn encode<W: PbWrite>(&self, e: &mut PbEncoder<W>) -> Result<(), W::Error> {
        // proto3 `optional`: present (even when zero) iff Some.
        if let Some(t) = self.temperature {
            e.encode_tag(tag(ZONE_TEMPERATURE, WIRE_TYPE_VARINT))?;
            e.encode_sint32(t)?;
        }
        if let Some(t) = self.setpoint {
            e.encode_tag(tag(ZONE_SETPOINT, WIRE_TYPE_VARINT))?;
            e.encode_sint32(t)?;
        }
        if self.heating {
            e.encode_tag(tag(ZONE_HEATING, WIRE_TYPE_VARINT))?;
            e.encode_bool(true)?;
        }
        if let Some(h) = self.humidity {
            e.encode_tag(tag(ZONE_HUMIDITY, WIRE_TYPE_VARINT))?;
            e.encode_sint32(h)?;
        }
        if !self.name.is_empty() {
            e.encode_tag(tag(ZONE_NAME, WIRE_TYPE_LEN))?;
            e.encode_string(&self.name)?;
        }
        Ok(())
    }

    fn compute_size(&self) -> usize {
        self.temperature.map_or(0, |t| 1 + sizeof_sint32(t))
            + self.setpoint.map_or(0, |t| 1 + sizeof_sint32(t))
            + if self.heating { 2 } else { 0 }
            + self.humidity.map_or(0, |h| 1 + sizeof_sint32(h))
            + if self.name.is_empty() {
                0
            } else {
                1 + sizeof_len_record(self.name.len())
            }
    }
}

impl MessageDecode for ZoneSample {
    fn decode<R: PbRead>(
        &mut self,
        d: &mut PbDecoder<R>,
        len: usize,
    ) -> Result<(), DecodeError<R::Error>> {
        let end = d.bytes_read() + len;
        while d.bytes_read() < end {
            let t = d.decode_tag()?;
            match (t.field_num(), t.wire_type()) {
                (ZONE_TEMPERATURE, WIRE_TYPE_VARINT) => self.temperature = Some(d.decode_sint32()?),
                (ZONE_SETPOINT, WIRE_TYPE_VARINT) => self.setpoint = Some(d.decode_sint32()?),
                (ZONE_HEATING, WIRE_TYPE_VARINT) => self.heating = d.decode_bool()?,
                (ZONE_HUMIDITY, WIRE_TYPE_VARINT) => self.humidity = Some(d.decode_sint32()?),
                (ZONE_NAME, WIRE_TYPE_LEN) => {
                    d.decode_string(&mut self.name, micropb::Presence::Implicit)?
                }
                (_, wire) => d.skip_wire_value(wire)?,
            }
        }
        Ok(())
    }
}

impl MessageEncode for Sample {
    const MAX_SIZE: Result<usize, &'static str> = Ok(1 + 5 + 1 + 5 + MAX_ZONES * (1 + 1 + 86) + 2);

    fn encode<W: PbWrite>(&self, e: &mut PbEncoder<W>) -> Result<(), W::Error> {
        if self.time.utc != 0 {
            e.encode_tag(tag(SAMPLE_TIME, WIRE_TYPE_VARINT))?;
            e.encode_varint32(self.time.utc)?;
        }
        if self.time.offset_min != 0 {
            e.encode_tag(tag(SAMPLE_OFFSET, WIRE_TYPE_VARINT))?;
            e.encode_sint32(self.time.offset_min as i32)?;
        }
        for z in &self.zones {
            e.encode_tag(tag(SAMPLE_ZONES, WIRE_TYPE_LEN))?;
            z.encode_len_delimited(e)?;
        }
        if self.output_disabled {
            e.encode_tag(tag(SAMPLE_OUTPUT_DISABLED, WIRE_TYPE_VARINT))?;
            e.encode_bool(true)?;
        }
        Ok(())
    }

    fn compute_size(&self) -> usize {
        let time = if self.time.utc != 0 {
            1 + sizeof_varint32(self.time.utc)
        } else {
            0
        };
        let offset = if self.time.offset_min != 0 {
            1 + sizeof_sint32(self.time.offset_min as i32)
        } else {
            0
        };
        let zones: usize = self
            .zones
            .iter()
            .map(|z| 1 + sizeof_len_record(z.compute_size()))
            .sum();
        time + offset + zones + if self.output_disabled { 2 } else { 0 }
    }
}

impl MessageDecode for Sample {
    fn decode<R: PbRead>(
        &mut self,
        d: &mut PbDecoder<R>,
        len: usize,
    ) -> Result<(), DecodeError<R::Error>> {
        let end = d.bytes_read() + len;
        while d.bytes_read() < end {
            let t = d.decode_tag()?;
            match (t.field_num(), t.wire_type()) {
                (SAMPLE_TIME, WIRE_TYPE_VARINT) => self.time.utc = d.decode_varint32()?,
                (SAMPLE_OFFSET, WIRE_TYPE_VARINT) => {
                    self.time.offset_min = d.decode_sint32()?.clamp(-24 * 60, 24 * 60) as i16
                }
                (SAMPLE_ZONES, WIRE_TYPE_LEN) => {
                    let mut z = ZoneSample::default();
                    d.decode_submessage_delimited(&mut z)?;
                    // Zones past MAX_ZONES are dropped, as the status parser would refuse them.
                    let _ = self.zones.push(z);
                }
                (SAMPLE_OUTPUT_DISABLED, WIRE_TYPE_VARINT) => {
                    self.output_disabled = d.decode_bool()?
                }
                (_, wire) => d.skip_wire_value(wire)?,
            }
        }
        Ok(())
    }
}

/// Whether `name` is a log file's name, `YYYYMMDD.PB`.
pub fn is_log_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 11 && b[..8].iter().all(u8::is_ascii_digit) && &b[8..] == b".PB"
}

/// The log file for a local date, `YYYYMMDD.PB` (an 8.3 name).
pub fn file_name((year, month, day): (i32, u32, u32)) -> String<12> {
    let mut s = String::new();
    let _ = write!(s, "{year:04}{month:02}{day:02}.PB");
    s
}

/// The log files that can hold samples from the window ending at `latest`, oldest first.
pub fn window_files(latest: Stamp) -> Vec<String<12>, 2> {
    let start = Stamp {
        utc: latest.utc.saturating_sub(WINDOW_S),
        ..latest
    };
    let mut files = Vec::new();
    let _ = files.push(file_name(start.local_date()));
    if start.local_date() != latest.local_date() {
        let _ = files.push(file_name(latest.local_date()));
    }
    files
}

/// The samples of the last [`WINDOW_S`], oldest first.
#[derive(Debug, Default, Clone)]
pub struct History {
    samples: VecDeque<Sample>,
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a sample, and drop those that have fallen out of the window. Samples that are not newer
    /// than the latest (the same status read twice, or a clock stepping back) are ignored.
    pub fn push(&mut self, sample: Sample) -> bool {
        if self
            .samples
            .back()
            .is_some_and(|l| sample.time.utc <= l.time.utc)
        {
            return false;
        }
        let oldest = sample.time.utc.saturating_sub(WINDOW_S);
        self.samples.push_back(sample);
        while self.samples.front().is_some_and(|s| s.time.utc < oldest) {
            self.samples.pop_front();
        }
        true
    }

    pub fn latest(&self) -> Option<&Sample> {
        self.samples.back()
    }

    pub fn samples(&self) -> impl Iterator<Item = &Sample> + Clone {
        self.samples.iter()
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(t: Option<i32>, s: Option<i32>, heating: bool) -> ZoneSample {
        ZoneSample {
            temperature: t,
            setpoint: s,
            heating,
            ..Default::default()
        }
    }

    fn sample(utc: u32, zones: &[ZoneSample]) -> Sample {
        Sample {
            time: Stamp { utc, offset_min: 0 },
            zones: Vec::from_slice(zones).unwrap(),
            output_disabled: false,
        }
    }

    #[test]
    fn parse_times() {
        // date -u -d 2026-12-02T19:06:40Z +%s
        let s = Stamp::parse("2026-12-02T19:06:40+00:00").unwrap();
        assert_eq!((s.utc, s.offset_min), (1796238400, 0));
        assert_eq!(s.local_date(), (2026, 12, 2));
        assert_eq!(s.local_time_of_day(), (19, 6, 40));
        let bst = Stamp::parse("2026-07-01T00:30:00+01:00").unwrap();
        assert_eq!(bst.utc, Stamp::parse("2026-06-30T23:30:00Z").unwrap().utc);
        assert_eq!(
            (bst.offset_min, bst.local_date(), bst.local_time_of_day()),
            (60, (2026, 7, 1), (0, 30, 0))
        );
        let india = Stamp::parse("2026-01-01T00:00:00.123-05:30").unwrap();
        assert_eq!(india.offset_min, -330);
        assert_eq!(india.rfc3339(), "2026-01-01T00:00:00-05:30");
        assert_eq!(bst.rfc3339(), "2026-07-01T00:30:00+01:00");
        assert_eq!(s.rfc3339(), "2026-12-02T19:06:40+00:00");
        for bad in [
            "",
            "2026-12-02",
            "2026-12-02T19:06:40",
            "2026-13-02T19:06:40Z",
            "2026-12-02T19:06:40+0000",
            "2026-12-02T19:06:40+00:00x",
        ] {
            assert_eq!(Stamp::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn civil_round_trip() {
        for days in [-1, 0, 59, 365, 11016, 20424, 20515, 47482] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(2000, 2, 29), 11016);
    }

    #[test]
    fn from_status() {
        let status = crate::status::parse(include_bytes!("../testdata/status-dual.json")).unwrap();
        let s = Sample::from_status(&status).unwrap();
        assert_eq!(s.time, Stamp::parse("2026-12-02T19:06:40+00:00").unwrap());
        let named = |z: ZoneSample, name: &str| ZoneSample {
            name: ZoneName::try_from(name).unwrap(),
            ..z
        };
        assert_eq!(
            s.zones.as_slice(),
            [
                named(zone(Some(1750), Some(1780), false), "Upstairs"),
                named(zone(Some(1900), Some(1900), false), "Downstairs")
            ]
        );
        let no_ntp = Status {
            local_time: None,
            ..status
        };
        assert_eq!(Sample::from_status(&no_ntp), None);
    }

    #[test]
    fn record_bytes() {
        // The bytes Python's protobuf gives (history.proto compiled with grpc_tools.protoc) for
        // Sample(time=1796238400, zones=[Zone(temperature_cdeg=1750, setpoint_cdeg=1780),
        // Zone(temperature_cdeg=-5, heating=True)]), with a varint length in front.
        let s = sample(
            1796238400,
            &[
                zone(Some(1750), Some(1780), false),
                zone(Some(-5), None, true),
            ],
        );
        let mut buf = [0u8; MAX_RECORD];
        let n = s.encode_record(&mut buf);
        assert_eq!(
            &buf[..n],
            [
                20, // length
                0x08, 0xC0, 0xD8, 0xC1, 0xD8, 0x06, // time
                0x1A, 0x06, 0x08, 0xAC, 0x1B, 0x10, 0xE8, 0x1B, // zone 0
                0x1A, 0x04, 0x08, 0x09, 0x18, 0x01, // zone 1
            ]
        );
        let mut back = None;
        assert_eq!(Sample::decode_records(&buf[..n], |s| back = Some(s)), n);
        assert_eq!(back, Some(s));
    }

    #[test]
    fn record_bytes_with_publish_fields() {
        // As record_bytes, from Python's protobuf for Sample(time=1796238400, output_disabled=True,
        // zones=[Zone(temperature_cdeg=1750, heating=True, humidity_cpct=5460, name="Up")]).
        let s = Sample {
            zones: Vec::from_slice(&[ZoneSample {
                temperature: Some(1750),
                heating: true,
                humidity: Some(5460),
                name: ZoneName::try_from("Up").unwrap(),
                ..Default::default()
            }])
            .unwrap(),
            output_disabled: true,
            ..sample(1796238400, &[])
        };
        let mut buf = [0u8; MAX_RECORD];
        let n = s.encode_record(&mut buf);
        assert_eq!(
            &buf[..n],
            [
                22, // length
                0x08, 0xC0, 0xD8, 0xC1, 0xD8, 0x06, // time
                0x1A, 0x0C, 0x08, 0xAC, 0x1B, 0x18, 0x01, 0x20, 0xA8, 0x55, 0x2A, 0x02, b'U',
                b'p', // zone 0
                0x20, 0x01, // output_disabled
            ]
        );
        let mut back = None;
        assert_eq!(Sample::decode_records(&buf[..n], |s| back = Some(s)), n);
        assert_eq!(back, Some(s));
    }

    #[test]
    fn records_round_trip_and_stop_at_a_torn_write() {
        let samples = [
            sample(100, &[zone(Some(0), Some(2000), true)]),
            Sample {
                time: Stamp {
                    utc: 160,
                    offset_min: -60,
                },
                zones: core::iter::repeat_n(zone(None, None, false), MAX_ZONES).collect(),
                output_disabled: true,
            },
            sample(220, &[]),
        ];
        let mut file = std::vec::Vec::new();
        for s in &samples {
            let mut buf = [0u8; MAX_RECORD];
            let n = s.encode_record(&mut buf);
            file.extend_from_slice(&buf[..n]);
        }
        let mut read = std::vec::Vec::new();
        assert_eq!(Sample::decode_records(&file, |s| read.push(s)), file.len());
        assert_eq!(read, samples);
        // The last record cut short: the earlier ones still read.
        read.clear();
        let good = Sample::decode_records(&file[..file.len() - 3], |s| read.push(s));
        assert_eq!(read, samples[..2]);
        assert!(good < file.len() - 3);
    }

    #[test]
    fn largest_record_fits() {
        let z = ZoneSample {
            humidity: Some(i32::MIN),
            // Sixteen 4-byte characters.
            name: ZoneName::try_from("\u{1F525}".repeat(16).as_str()).unwrap(),
            ..zone(Some(i32::MIN), Some(i32::MAX), true)
        };
        let s = Sample {
            time: Stamp {
                utc: u32::MAX,
                offset_min: i16::MIN,
            },
            zones: core::iter::repeat_n(z, MAX_ZONES).collect(),
            output_disabled: true,
        };
        assert!(sizeof_len_record(s.compute_size()) <= MAX_RECORD);
        let mut buf = [0u8; MAX_RECORD];
        let n = s.encode_record(&mut buf);
        assert_eq!(n, sizeof_len_record(s.compute_size()));
        let mut back = None;
        Sample::decode_records(&buf[..n], |s| back = Some(s));
        assert_eq!(back.unwrap().zones, s.zones);
    }

    #[test]
    fn files_for_the_window() {
        let at = |t: &str| window_files(Stamp::parse(t).unwrap());
        // A day back always reaches into the previous day's file.
        assert_eq!(
            at("2026-12-02T19:06:40+00:00"),
            ["20261201.PB", "20261202.PB"]
        );
        assert_eq!(
            at("2026-12-03T00:00:00+00:00"),
            ["20261202.PB", "20261203.PB"]
        );
        // Local days: 00:30 BST on 1 July is 23:30 UTC on 30 June, but the files are by local date.
        assert_eq!(
            at("2026-07-01T00:30:00+01:00"),
            ["20260630.PB", "20260701.PB"]
        );
    }

    #[test]
    fn history_keeps_a_day() {
        let mut h = History::new();
        let end = 25 * 60; // minutes
        for minute in 0..=end {
            assert!(h.push(sample(1_000_000 + minute * 60, &[])));
        }
        assert_eq!(h.len(), 24 * 60 + 1); // 0..=1440 minutes back
        assert_eq!(h.samples().next().unwrap().time.utc, 1_000_000 + 60 * 60);
        assert!(!h.push(sample(1_000_000 + end * 60, &[])));
        assert!(!h.push(sample(1_000_000, &[])));
        assert_eq!(h.latest().unwrap().time.utc, 1_000_000 + end * 60);
    }
}
