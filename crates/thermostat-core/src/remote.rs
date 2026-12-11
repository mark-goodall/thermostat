//! Home server link: the thermostat POSTs its state to the server's publish
//! path every minute and GETs the server's schedule path for the times the
//! output must be off.
//!
//! Both requests carry `Authorization: Bearer <api key>`. The schedule reply
//! is a JSON array of windows, empty when none are planned:
//!
//! ```text
//! [{"start":"2026-12-01T22:00:00+00:00","end":"2026-12-02T06:30:00+00:00"}]
//! ```
//!
//! Times are ISO 8601 with a UTC offset (or `Z`). Windows live in RAM only:
//! they are fetched again after a restart.

use core::fmt::{self, Write};

use heapless::Vec;

use crate::control::{Readings, cc_to_dc};
use crate::http::Tenths;
use crate::platform::ZoneStatus;
use crate::settings::Settings;

/// Most off windows kept; the earliest are kept when the server sends more.
pub const MAX_WINDOWS: usize = 8;

/// Publish interval.
pub const PUBLISH_MS: u64 = 60_000;
/// Schedule fetch interval, once a fetch has succeeded (failures retry each minute).
pub const SCHEDULE_MS: u64 = 5 * 60_000;

/// Most publishes kept while the server can't be reached; the oldest go first.
pub const MAX_QUEUED: usize = 10;

/// What a publish's reply means for the reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Accepted (2xx): done with it.
    Sent,
    /// Refused for good (a 4xx other than 408 and 429, e.g. a wrong key or a body the server
    /// rejects): dropped, so it can't hold up the readings behind it.
    Refused,
    /// Not taken (no connection, no reply, 408, 429, 5xx): kept, and sent again later.
    Retry,
}

/// `status`: the reply's HTTP status, `None` if there was no reply.
pub fn outcome(status: Option<u16>) -> Outcome {
    match status {
        Some(200..=299) => Outcome::Sent,
        Some(408 | 429) => Outcome::Retry,
        Some(400..=499) => Outcome::Refused,
        _ => Outcome::Retry,
    }
}

/// A period, in Unix seconds, during which every relay is held off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub start: i64,
    pub end: i64,
}

pub type Windows = Vec<Window, MAX_WINDOWS>;

/// The window in force at `now`, if any.
pub fn active(windows: &[Window], now: i64) -> Option<&Window> {
    windows.iter().find(|w| w.start <= now && now < w.end)
}

/// What the link has done lately, for the status page and `/api/status`.
#[derive(Debug, Clone, Default)]
pub struct State {
    /// Off windows from the last successful fetch (already-ended ones dropped).
    pub windows: Windows,
    /// Unix time of the last successful schedule fetch.
    pub fetched_at: Option<i64>,
    /// Whether the last publish was accepted (2xx); `None` before the first.
    pub published_ok: Option<bool>,
    /// The last failure, cleared by the next success of the same kind.
    pub publish_error: Option<Error>,
    pub schedule_error: Option<Error>,
    /// Readings waiting to be published (at most [`MAX_QUEUED`]).
    pub queued: u8,
}

/// A failure description, e.g. "schedule: HTTP 401".
pub type Error = heapless::String<64>;

pub fn error(args: fmt::Arguments<'_>) -> Error {
    let mut e = Error::new();
    let _ = e.write_fmt(args);
    e
}

impl State {
    /// Forget windows that have ended.
    pub fn expire(&mut self, now: i64) {
        self.windows.retain(|w| w.end > now);
    }
}

/// `a.b.c.d` or `a.b.c.d:port` (default port 80).
pub fn parse_server(s: &str) -> Option<([u8; 4], u16)> {
    let (host, port) = match s.split_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok().filter(|p| *p != 0)?),
        None => (s, 80),
    };
    let mut ip = [0u8; 4];
    let mut parts = host.split('.');
    for b in ip.iter_mut() {
        *b = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some((ip, port))
}

/// The home server, from the `server` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server<'a> {
    /// `a.b.c.d[:port]`.
    Address([u8; 4], u16),
    /// A name to look up by mDNS as `<name>.local` (given with or without `.local`), and the port.
    Mdns(&'a str, u16),
}

/// Parse the `server` setting: `a.b.c.d[:port]` or `name[.local][:port]` (port 80 by default).
pub fn parse_target(s: &str) -> Option<Server<'_>> {
    if let Some((ip, port)) = parse_server(s) {
        return Some(Server::Address(ip, port));
    }
    let (host, port) = match s.split_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok().filter(|p| *p != 0)?),
        None => (s, 80),
    };
    let name = host.strip_suffix(".local").unwrap_or(host);
    let valid = !name.is_empty()
        && name.len() <= 63
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.starts_with('-')
        // A dotted-quad that isn't an address (e.g. 10.0.0.256) is a mistake, not a name.
        && !name.bytes().all(|b| b.is_ascii_digit());
    valid.then_some(Server::Mdns(name, port))
}

/// A request path: starts with `/`; letters, digits and `/-._~%?=+,;:@!$*()`
/// only (nothing that needs HTML escaping, which keeps the settings page
/// within its buffer).
pub fn valid_path(p: &str) -> bool {
    p.starts_with('/')
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-._~%?=+,;:@!$*()".contains(&b))
}

/// An API key that can go in a header: printable ASCII without spaces.
pub fn valid_key(k: &str) -> bool {
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_graphic())
}

/// Parse `YYYY-MM-DDTHH:MM[:SS[.fff]]` followed by `Z` or `±HH[:]MM` into
/// Unix seconds. A space may stand for the `T`; the offset is required.
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |r: core::ops::Range<usize>| -> Option<u32> {
        let t = b.get(r)?;
        t.iter().all(u8::is_ascii_digit).then_some(())?;
        core::str::from_utf8(t).ok()?.parse().ok()
    };
    let year = num(0..4)? as i32;
    let month = num(5..7)?;
    let day = num(8..10)?;
    if b.get(4) != Some(&b'-')
        || b.get(7) != Some(&b'-')
        || !matches!(b.get(10), Some(b'T' | b't' | b' '))
    {
        return None;
    }
    let hour = num(11..13)?;
    let minute = num(14..16)?;
    if b.get(13) != Some(&b':') {
        return None;
    }
    let mut i = 16;
    let mut second = 0;
    if b.get(i) == Some(&b':') {
        second = num(17..19)?;
        i = 19;
        if b.get(i) == Some(&b'.') {
            i += 1;
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
    }
    let offset_s: i64 = match b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        &sign @ (b'+' | b'-') => {
            let oh = num(i + 1..i + 3)? as i64;
            let om = match b.len() - i {
                6 if b[i + 3] == b':' => num(i + 4..i + 6)?,
                5 => num(i + 3..i + 5)?,
                3 => 0,
                _ => return None,
            } as i64;
            if oh > 23 || om > 59 {
                return None;
            }
            let o = oh * 3600 + om * 60;
            if sign == b'-' { -o } else { o }
        }
        _ => return None,
    };
    let days_in = [
        31,
        28 + leap(year) as u32,
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in[month as usize - 1]
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = crate::clock::days_from_civil(year, month, day);
    Some(days * 86_400 + (hour * 3600 + minute * 60 + second) as i64 - offset_s)
}

fn leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// A minimal JSON reader, enough for an array of flat objects.
struct Json<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Json<'a> {
    fn ws(&mut self) {
        while self.s.get(self.i).is_some_and(u8::is_ascii_whitespace) {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    /// A string's raw contents (escapes are kept as written).
    fn string(&mut self) -> Option<&'a str> {
        if !self.eat(b'"') {
            return None;
        }
        let start = self.i;
        loop {
            match self.s.get(self.i)? {
                b'"' => break,
                b'\\' => self.i += 2,
                _ => self.i += 1,
            }
        }
        let text = core::str::from_utf8(&self.s[start..self.i]).ok()?;
        self.i += 1;
        Some(text)
    }

    /// Skip any value (nested ones included).
    fn skip(&mut self) -> Option<()> {
        self.ws();
        match self.s.get(self.i)? {
            b'"' => self.string().map(drop),
            b'{' | b'[' => {
                let mut depth = 0usize;
                loop {
                    match self.s.get(self.i)? {
                        b'"' => {
                            self.string()?;
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                self.i += 1;
                                return Some(());
                            }
                        }
                        _ => {}
                    }
                    self.i += 1;
                }
            }
            _ => {
                let start = self.i;
                while self
                    .s
                    .get(self.i)
                    .is_some_and(|c| !matches!(c, b',' | b'}' | b']') && !c.is_ascii_whitespace())
                {
                    self.i += 1;
                }
                (self.i > start).then_some(())
            }
        }
    }
}

/// Parse the schedule reply. Windows that ended before `now` are dropped; of
/// the rest the earliest [`MAX_WINDOWS`] are kept, sorted by start.
pub fn parse_windows(body: &str, now: i64) -> Result<Windows, &'static str> {
    const BAD: &str = "schedule reply is not a JSON array of {\"start\",\"end\"}";
    let mut j = Json {
        s: body.as_bytes(),
        i: 0,
    };
    let mut all: Vec<Window, 32> = Vec::new();
    if !j.eat(b'[') {
        return Err(BAD);
    }
    if !j.eat(b']') {
        loop {
            if !j.eat(b'{') {
                return Err(BAD);
            }
            let (mut start, mut end) = (None, None);
            if !j.eat(b'}') {
                loop {
                    let key = j.string().ok_or(BAD)?;
                    if !j.eat(b':') {
                        return Err(BAD);
                    }
                    match key {
                        "start" | "end" => {
                            let t = j.string().ok_or(BAD)?;
                            let t = parse_iso8601(t)
                                .ok_or("schedule time is not ISO 8601 with an offset")?;
                            if key == "start" {
                                start = Some(t);
                            } else {
                                end = Some(t);
                            }
                        }
                        _ => j.skip().ok_or(BAD)?,
                    }
                    if j.eat(b'}') {
                        break;
                    }
                    if !j.eat(b',') {
                        return Err(BAD);
                    }
                }
            }
            let (Some(start), Some(end)) = (start, end) else {
                return Err("schedule window lacks a start or end");
            };
            if end <= start {
                return Err("schedule window ends before it starts");
            }
            if end > now {
                all.push(Window { start, end })
                    .map_err(|_| "schedule has too many windows")?;
            }
            if j.eat(b']') {
                break;
            }
            if !j.eat(b',') {
                return Err(BAD);
            }
        }
    }
    j.ws();
    if j.i != j.s.len() {
        return Err(BAD);
    }
    all.sort_unstable_by_key(|w| w.start);
    Ok(all.iter().take(MAX_WINDOWS).copied().collect())
}

/// The publish body:
///
/// ```text
/// {"thermostat":"upstairs","time":"2026-12-01T16:20:00+00:00","zones":[{"name":"Upstairs",
///  "temperature":18.6,"setpoint":18.0,"humidity":54.0,"output":false}],"output_disabled":false}
/// ```
///
/// `time` is local time with its UTC offset (nothing is published until NTP
/// has set the clock). A zone's temperature, setpoint and humidity (% RH) are
/// those of its sensor furthest below its setpoint (the one driving demand);
/// `null` without a fresh reading, and humidity is also `null` if that sensor
/// doesn't report it. `output` is the zone's relay; `output_disabled` is true
/// while the output is off by hand or by a schedule window.
pub fn publish_json(
    w: &mut impl Write,
    s: &Settings,
    time: &crate::clock::DateTime,
    zones: &[ZoneStatus],
    readings: &Readings,
    output_disabled: bool,
) -> fmt::Result {
    w.write_str("{\"thermostat\":\"")?;
    json_escape(w, &s.hostname)?;
    write!(w, "\",\"time\":\"{time}\",\"zones\":[")?;
    for (z, zs) in zones.iter().enumerate() {
        if z > 0 {
            w.write_char(',')?;
        }
        w.write_str("{\"name\":\"")?;
        match s.zone_names.get(z).map(|n| n.as_str()) {
            Some(n) if !n.is_empty() => json_escape(w, n)?,
            _ => write!(w, "Zone {}", z + 1)?,
        }
        w.write_str("\",")?;
        let lead = readings
            .iter()
            .filter(|r| r.zone as usize == z)
            .min_by_key(|r| r.temperature_cc - r.setpoint_dc as i32 * 10);
        match lead {
            Some(r) => write!(
                w,
                "\"temperature\":{},\"setpoint\":{},",
                Tenths(cc_to_dc(r.temperature_cc) as i32),
                Tenths(r.setpoint_dc as i32)
            )?,
            None => w.write_str("\"temperature\":null,\"setpoint\":null,")?,
        }
        match lead.and_then(|r| r.humidity_cp) {
            Some(h) => write!(w, "\"humidity\":{},", Tenths(h as i32 / 10))?,
            None => w.write_str("\"humidity\":null,")?,
        }
        write!(w, "\"output\":{}}}", zs.heating)?;
    }
    write!(w, "],\"output_disabled\":{output_disabled}}}")
}

fn json_escape(w: &mut impl Write, s: &str) -> fmt::Result {
    for c in s.chars() {
        match c {
            '"' => w.write_str("\\\"")?,
            '\\' => w.write_str("\\\\")?,
            c if (c as u32) < 0x20 => write!(w, "\\u{:04x}", c as u32)?,
            c => w.write_char(c)?,
        }
    }
    Ok(())
}

/// The request head for the server (HTTP/1.0, so the reply is never chunked).
pub fn request_head(
    w: &mut impl Write,
    method: &str,
    path: &str,
    server: &str,
    key: &str,
    body_len: Option<usize>,
) -> fmt::Result {
    write!(
        w,
        "{method} {path} HTTP/1.0\r\nHost: {server}\r\nAuthorization: Bearer {key}\r\n"
    )?;
    if let Some(n) = body_len {
        write!(
            w,
            "Content-Type: application/json\r\nContent-Length: {n}\r\n"
        )?;
    } else {
        w.write_str("Accept: application/json\r\n")?;
    }
    w.write_str("Connection: close\r\n\r\n")
}

/// Split a reply into its status code and body.
pub fn parse_reply(reply: &[u8]) -> Option<(u16, &[u8])> {
    let end = reply.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = core::str::from_utf8(&reply[..end]).ok()?;
    let status = head.strip_prefix("HTTP/1.")?.get(2..5)?.parse().ok()?;
    Some((status, &reply[end + 4..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::SensorReading;

    #[test]
    fn server_addresses() {
        assert_eq!(
            parse_server("192.168.88.10"),
            Some(([192, 168, 88, 10], 80))
        );
        assert_eq!(parse_server("10.0.0.1:8080"), Some(([10, 0, 0, 1], 8080)));
        for bad in [
            "",
            "10.0.0",
            "10.0.0.1.2",
            "10.0.0.256",
            "host.local",
            "10.0.0.1:",
            "10.0.0.1:0",
        ] {
            assert_eq!(parse_server(bad), None, "{bad}");
        }
    }

    #[test]
    fn server_names() {
        assert_eq!(
            parse_target("192.168.88.158"),
            Some(Server::Address([192, 168, 88, 158], 80))
        );
        assert_eq!(
            parse_target("10.0.0.1:8080"),
            Some(Server::Address([10, 0, 0, 1], 8080))
        );
        assert_eq!(
            parse_target("thermodash.local"),
            Some(Server::Mdns("thermodash", 80))
        );
        assert_eq!(
            parse_target("thermodash"),
            Some(Server::Mdns("thermodash", 80))
        );
        assert_eq!(
            parse_target("my-server.local:8000"),
            Some(Server::Mdns("my-server", 8000))
        );
        for bad in [
            "",
            ".local",
            "bad name",
            "-x",
            "thermodash:",
            "thermodash:0",
            "a.b.local",
            "10.0.0.256",
            "server.example.com",
        ] {
            assert_eq!(parse_target(bad), None, "{bad}");
        }
    }

    #[test]
    fn iso8601() {
        let t = parse_iso8601("2026-12-01T22:00:00+00:00").unwrap();
        assert_eq!(t, 1_796_162_400);
        assert_eq!(parse_iso8601("2026-12-01T22:00:00Z"), Some(t));
        assert_eq!(parse_iso8601("2026-12-01 22:00Z"), Some(t));
        assert_eq!(parse_iso8601("2026-12-01T22:00:00.250Z"), Some(t));
        assert_eq!(parse_iso8601("2026-12-01T23:00:00+01:00"), Some(t));
        assert_eq!(parse_iso8601("2026-12-01T23:00:00+0100"), Some(t));
        assert_eq!(parse_iso8601("2026-12-01T23:00:00+01"), Some(t));
        assert_eq!(parse_iso8601("2026-12-01T17:00:00-05:00"), Some(t));
        // BST: 07:30 local on 1 July is 06:30 UTC.
        assert_eq!(
            parse_iso8601("2026-07-01T07:30:00+01:00"),
            parse_iso8601("2026-07-01T06:30:00Z")
        );
        assert_eq!(
            parse_iso8601("2028-02-29T00:00:00Z").map(|t| t % 86_400),
            Some(0)
        );
        for bad in [
            "2026-12-01T22:00:00",  // no offset
            "2026-12-01",           // no time
            "2026-13-01T22:00:00Z", // month
            "2026-02-29T22:00:00Z", // not a leap year
            "2026-12-01T24:00:00Z", // hour
            "2026-12-01T22:00:00+1:00",
            "2026-12-01T22:00:00Zjunk",
            "1796162400",
        ] {
            assert_eq!(parse_iso8601(bad), None, "{bad}");
        }
    }

    #[test]
    fn schedule_replies() {
        let now = parse_iso8601("2026-12-01T12:00:00Z").unwrap();
        assert_eq!(parse_windows("[]", now), Ok(Windows::new()));
        assert_eq!(parse_windows(" [ ] \n", now), Ok(Windows::new()));
        let w = parse_windows(
            r#"[{"start":"2026-12-02T06:00:00Z","end":"2026-12-02T07:00:00Z","note":"x"},
                {"id":3,"start":"2026-12-01T22:00:00+00:00","end":"2026-12-02T01:00:00+00:00","tags":["a",{"b":null}]},
                {"start":"2026-12-01T08:00:00Z","end":"2026-12-01T09:00:00Z"}]"#,
            now,
        )
        .unwrap();
        // Sorted by start; the window that already ended is gone.
        assert_eq!(
            w.as_slice(),
            &[
                Window {
                    start: parse_iso8601("2026-12-01T22:00:00Z").unwrap(),
                    end: parse_iso8601("2026-12-02T01:00:00Z").unwrap()
                },
                Window {
                    start: parse_iso8601("2026-12-02T06:00:00Z").unwrap(),
                    end: parse_iso8601("2026-12-02T07:00:00Z").unwrap()
                },
            ]
        );
        // A window already under way is kept.
        let w = parse_windows(
            r#"[{"start":"2026-12-01T11:00:00Z","end":"2026-12-01T13:00:00Z"}]"#,
            now,
        )
        .unwrap();
        assert_eq!(active(&w, now), Some(&w[0]));
        assert_eq!(active(&w, w[0].end), None);
        for bad in [
            "",
            "{}",
            "[{}]",
            r#"[{"start":"2026-12-01T22:00:00Z"}]"#,
            r#"[{"start":"2026-12-01T22:00:00","end":"2026-12-01T23:00:00"}]"#,
            r#"[{"start":"2026-12-01T23:00:00Z","end":"2026-12-01T22:00:00Z"}]"#,
            r#"[{"start":"2026-12-01T22:00:00Z","end":"2026-12-01T23:00:00Z"},]"#,
            r#"[{"start":"2026-12-01T22:00:00Z","end":"2026-12-01T23:00:00Z"}] x"#,
        ] {
            assert!(parse_windows(bad, now).is_err(), "{bad}");
        }
        // More than MAX_WINDOWS: the earliest are kept.
        let mut many = std::string::String::from("[");
        for h in (0..12).rev() {
            if h != 11 {
                many.push(',');
            }
            many += &std::format!(
                r#"{{"start":"2026-12-02T{h:02}:00:00Z","end":"2026-12-02T{h:02}:30:00Z"}}"#
            );
        }
        many.push(']');
        let w = parse_windows(&many, now).unwrap();
        assert_eq!(w.len(), MAX_WINDOWS);
        assert_eq!(w[0].start, parse_iso8601("2026-12-02T00:00:00Z").unwrap());
    }

    #[test]
    fn publish_body() {
        let mut s = Settings::default(); // hostname "thermostat"
        s.zone_names[0] = crate::settings::ZoneName::try_from("Up\"stairs").unwrap();
        let reading = |addr: u8, t: i32, h: Option<u16>, sp: i16, zone: u8| SensorReading {
            addr: [addr; 6],
            temperature_cc: t,
            humidity_cp: h,
            setpoint_dc: sp,
            zone,
            scheduled: false,
        };
        let readings: Readings = [
            reading(1, 1860, Some(6100), 180, 0),
            // Furthest below its setpoint in zone 0: reported, humidity included.
            reading(2, 1910, Some(5466), 200, 0),
        ]
        .into_iter()
        .collect();
        let zones = [
            ZoneStatus {
                heating: true,
                ..Default::default()
            },
            ZoneStatus::default(),
        ];
        let mut out = std::string::String::new();
        let utc = crate::clock::TimeZone::UTC.local(parse_iso8601("2026-12-01T16:20:05Z").unwrap());
        publish_json(&mut out, &s, &utc, &zones, &readings, false).unwrap();
        assert_eq!(
            out,
            r#"{"thermostat":"thermostat","time":"2026-12-01T16:20:05+00:00","zones":[{"name":"Up\"stairs","temperature":19.1,"setpoint":20.0,"humidity":54.6,"output":true},{"name":"Zone 2","temperature":null,"setpoint":null,"humidity":null,"output":false}],"output_disabled":false}"#
        );
        // A lead sensor that reports no humidity publishes null, not another sensor's value.
        let no_humidity: Readings = [
            reading(1, 1860, Some(6100), 180, 0),
            reading(2, 1910, None, 200, 0),
        ]
        .into_iter()
        .collect();
        let mut out = std::string::String::new();
        publish_json(&mut out, &s, &utc, &zones[..1], &no_humidity, false).unwrap();
        assert!(
            out.contains(r#""temperature":19.1,"setpoint":20.0,"humidity":null,"output":true"#),
            "{out}"
        );
        // Local time with its offset: BST in summer, GMT in winter.
        let uk = crate::clock::TimeZone::parse("GMT0BST,M3.5.0/1,M10.5.0").unwrap();
        for (utc, local) in [
            ("2026-07-01T06:30:00Z", "2026-07-01T07:30:00+01:00"),
            ("2026-12-01T16:20:05Z", "2026-12-01T16:20:05+00:00"),
        ] {
            let mut out = std::string::String::new();
            let t = uk.local(parse_iso8601(utc).unwrap());
            publish_json(&mut out, &s, &t, &zones[..1], &readings, true).unwrap();
            assert!(
                out.starts_with(&std::format!(
                    r#"{{"thermostat":"thermostat","time":"{local}","zones":["#
                )) && out.ends_with(r#""output_disabled":true}"#),
                "{out}"
            );
        }
    }

    #[test]
    fn publish_outcomes() {
        for (status, want) in [
            (Some(200), Outcome::Sent),
            (Some(201), Outcome::Sent),
            (Some(401), Outcome::Refused),
            (Some(404), Outcome::Refused),
            (Some(422), Outcome::Refused),
            (Some(408), Outcome::Retry),
            (Some(429), Outcome::Retry),
            (Some(500), Outcome::Retry),
            (Some(503), Outcome::Retry),
            (None, Outcome::Retry),
        ] {
            assert_eq!(outcome(status), want, "{status:?}");
        }
    }

    #[test]
    fn requests_and_replies() {
        let mut head = std::string::String::new();
        request_head(
            &mut head,
            "POST",
            "/t/publish",
            "10.0.0.1:8080",
            "k3y",
            Some(42),
        )
        .unwrap();
        assert_eq!(
            head,
            "POST /t/publish HTTP/1.0\r\nHost: 10.0.0.1:8080\r\nAuthorization: Bearer k3y\r\n\
Content-Type: application/json\r\nContent-Length: 42\r\nConnection: close\r\n\r\n"
        );
        assert_eq!(
            parse_reply(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n[]"),
            Some((200, &b"[]"[..]))
        );
        assert_eq!(
            parse_reply(b"HTTP/1.0 401 Unauthorized\r\n\r\n"),
            Some((401, &b""[..]))
        );
        assert_eq!(parse_reply(b"HTTP/1.1 200 OK\r\n"), None);
        assert_eq!(parse_reply(b"garbage\r\n\r\n"), None);
    }
}
