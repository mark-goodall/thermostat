//! A zone's plot over the last two hours or the last day, as SVG path commands for Slint `Path`
//! elements whose viewbox is the plot area in pixels: like thermostat-backend's history plots, a
//! temperature line, the setpoint as a dashed step line, and shading while heating, on a fixed
//! 10-35 °C scale. A day is 1440 readings across ~430 pixels, so the temperature line keeps at
//! most one point per pixel column and the setpoint only its corners.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::history::{History, Sample, Stamp, WINDOW_S, ZoneSample};

pub const MIN_C: f32 = 10.0;
pub const MAX_C: f32 = 35.0;
/// The humidity plot's scale is 0 to this, in % RH.
pub const MAX_RH: f32 = 100.0;
/// Readings further apart than this aren't joined (the dashboard reads every minute).
pub const GAP_S: u32 = 5 * 60;
/// The setpoint's dashes, in pixels.
const DASH_ON: f32 = 6.0;
const DASH_OFF: f32 = 4.0;
/// How far back a plot goes, and how often its time axis is labelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub seconds: u32,
    pub tick_s: u32,
}

pub const TWO_HOURS: Span = Span {
    seconds: 2 * 3600,
    tick_s: 30 * 60,
};
/// As much as the history keeps.
pub const DAY: Span = Span {
    seconds: WINDOW_S,
    tick_s: 3 * 3600,
};

/// The plot area in pixels; set as the `Path` elements' size and viewbox.
#[derive(Debug, Clone, Copy)]
pub struct Area {
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Default, PartialEq)]
pub struct ZonePlot {
    pub temperature: String,
    pub setpoint: String,
    pub heating: String,
    /// While the thermostat's output was disabled (by hand or a power-down).
    pub disabled: String,
}

/// A time-axis label: its x in pixels and the local time.
#[derive(Debug, PartialEq)]
pub struct Tick {
    pub x: f32,
    pub text: heapless::String<5>,
}

struct Scale {
    area: Area,
    start: u32,
    span: u32,
}

impl Scale {
    fn new(area: Area, end: u32, span: Span) -> Self {
        Scale {
            area,
            start: end.saturating_sub(span.seconds),
            span: span.seconds,
        }
    }

    fn x(&self, utc: u32) -> f32 {
        (utc.saturating_sub(self.start) as f32 / self.span as f32 * self.area.width)
            .min(self.area.width)
    }

    fn y(&self, centi: i32) -> f32 {
        let c = (centi as f32 / 100.0).clamp(MIN_C, MAX_C);
        (MAX_C - c) / (MAX_C - MIN_C) * self.area.height
    }
}

fn point(out: &mut String, command: char, (x, y): (f32, f32)) {
    let _ = write!(out, "{command}{x:.1} {y:.1} ");
}

/// Draw `line` (connected points) dashed into `out`.
fn dashed(out: &mut String, line: &[(f32, f32)]) {
    let mut on = true;
    let mut left = DASH_ON; // of the current dash or gap
    if let Some(&first) = line.first() {
        point(out, 'M', first);
    }
    for pair in line.windows(2) {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        let length = libm::hypotf(x1 - x0, y1 - y0);
        if length == 0.0 {
            continue;
        }
        let mut done = 0.0;
        while length - done > left {
            done += left;
            let at = (
                x0 + (x1 - x0) * done / length,
                y0 + (y1 - y0) * done / length,
            );
            point(out, if on { 'L' } else { 'M' }, at);
            on = !on;
            left = if on { DASH_ON } else { DASH_OFF };
        }
        left -= length - done;
        if on {
            point(out, 'L', (x1, y1));
        }
    }
}

/// Drop the points of a line that sit between two others on the same level (a step line's flats).
fn corners(line: &mut Vec<(f32, f32)>) {
    let mut kept: Vec<(f32, f32)> = Vec::with_capacity(line.len());
    for (i, &p) in line.iter().enumerate() {
        let flat =
            kept.last().is_some_and(|k| k.1 == p.1) && line.get(i + 1).is_some_and(|n| n.1 == p.1);
        if !flat && kept.last() != Some(&p) {
            kept.push(p);
        }
    }
    *line = kept;
}

/// A line through the readings `y` gives a height for (in pixels), broken where one is missing or
/// late, with at most one point per pixel column (the last reading of a stretch is always drawn).
fn line<'a>(
    scale: &Scale,
    samples: impl Iterator<Item = &'a Sample>,
    y: impl Fn(&Sample) -> Option<f32>,
) -> String {
    let mut out = String::new();
    let mut previous: Option<u32> = None;
    let mut drawn_x = f32::NEG_INFINITY;
    let mut pending: Option<(f32, f32)> = None; // a point skipped as too close, kept for the end
    for s in samples {
        match y(s) {
            Some(y) => {
                let at = (scale.x(s.time.utc), y);
                let joined = previous.is_some_and(|p| s.time.utc - p <= GAP_S);
                if !joined {
                    if let Some(p) = pending.take() {
                        point(&mut out, 'L', p);
                    }
                    point(&mut out, 'M', at);
                    drawn_x = at.0;
                } else if at.0 - drawn_x >= 1.0 {
                    point(&mut out, 'L', at);
                    drawn_x = at.0;
                    pending = None;
                } else {
                    pending = Some(at);
                }
                previous = Some(s.time.utc);
            }
            None => {
                if let Some(p) = pending.take() {
                    point(&mut out, 'L', p);
                }
                previous = None;
            }
        }
    }
    if let Some(p) = pending {
        point(&mut out, 'L', p);
    }
    out.truncate(out.trim_end().len());
    out
}

/// Zone `zone`'s humidity over the `span` ending at the latest sample, as a line on a fixed
/// 0-100 % RH scale (like thermostat-backend's humidity plot); empty without humidity readings.
pub fn humidity_line(history: &History, zone: usize, area: Area, span: Span) -> String {
    let Some(latest) = history.latest() else {
        return String::new();
    };
    let scale = Scale::new(area, latest.time.utc, span);
    let samples = history.samples().filter(|s| s.time.utc >= scale.start);
    line(&scale, samples, |s| {
        let h = s.zones.get(zone)?.humidity? as f32 / 100.0;
        Some((MAX_RH - h.clamp(0.0, MAX_RH)) / MAX_RH * area.height)
    })
}

/// Zone `zone`'s plot from the history, over the `span` ending at the latest sample.
pub fn zone_plot(history: &History, zone: usize, area: Area, span: Span) -> ZonePlot {
    let mut plot = ZonePlot::default();
    let Some(latest) = history.latest() else {
        return plot;
    };
    let scale = Scale::new(area, latest.time.utc, span);
    fn reading(s: &Sample, zone: usize) -> Option<&ZoneSample> {
        s.zones.get(zone)
    }
    let samples = || history.samples().filter(|s| s.time.utc >= scale.start);

    plot.temperature = line(&scale, samples(), |s| {
        reading(s, zone)?.temperature.map(|t| scale.y(t))
    });

    // Setpoint: held until the next reading (or for at most GAP_S), dashed.
    let mut line: Vec<(f32, f32)> = Vec::new();
    let mut held: Option<(u32, i32)> = None;
    let finish = |line: &mut Vec<(f32, f32)>, out: &mut String| {
        corners(line);
        if line.len() > 1 {
            dashed(out, line);
        }
        line.clear();
    };
    for s in samples() {
        let set = reading(s, zone).and_then(|z| z.setpoint);
        if let Some((from, value)) = held {
            if s.time.utc - from <= GAP_S {
                line.push((scale.x(s.time.utc), scale.y(value)));
            } else {
                line.push((scale.x(from + GAP_S), scale.y(value)));
                finish(&mut line, &mut plot.setpoint);
            }
        }
        match set {
            Some(v) => {
                line.push((scale.x(s.time.utc), scale.y(v)));
                held = Some((s.time.utc, v));
            }
            None => {
                finish(&mut line, &mut plot.setpoint);
                held = None;
            }
        }
    }
    finish(&mut line, &mut plot.setpoint);

    plot.heating = shading(&scale, samples(), latest.time.utc, |s| {
        reading(s, zone).is_some_and(|z| z.heating)
    });
    plot.disabled = shading(&scale, samples(), latest.time.utc, |s| s.output_disabled);
    plot.setpoint.truncate(plot.setpoint.trim_end().len());
    plot
}

/// Full-height shading from each reading `on` holds for to the next (or for at most GAP_S).
fn shading<'a>(
    scale: &Scale,
    samples: impl Iterator<Item = &'a Sample>,
    latest: u32,
    on: impl Fn(&Sample) -> bool,
) -> String {
    let mut out = String::new();
    let mut run: Option<u32> = None; // start of the current run
    let mut previous: Option<u32> = None;
    let h = scale.area.height;
    let shade = |out: &mut String, from: u32, to: u32| {
        let (x0, x1) = (scale.x(from), scale.x(to));
        if x1 > x0 {
            point(out, 'M', (x0, 0.0));
            point(out, 'L', (x1, 0.0));
            point(out, 'L', (x1, h));
            point(out, 'L', (x0, h));
            out.push_str("Z ");
        }
    };
    for s in samples {
        let t = s.time.utc;
        if let (Some(start), Some(p)) = (run, previous)
            && t - p > GAP_S
        {
            shade(&mut out, start, p + GAP_S);
            run = None;
        }
        match (run, on(s)) {
            (None, true) => run = Some(t),
            (Some(start), false) => {
                shade(&mut out, start, t);
                run = None;
            }
            _ => {}
        }
        previous = Some(t);
    }
    if let Some(start) = run {
        shade(&mut out, start, latest);
    }
    out.truncate(out.trim_end().len());
    out
}

/// Time-axis labels (local time, every `span.tick_s`) for the `span` ending at `end`.
pub fn ticks(end: Stamp, area: Area, span: Span) -> Vec<Tick> {
    let scale = Scale::new(area, end.utc, span);
    let offset = end.offset_min as i64 * 60;
    let tick = span.tick_s as i64;
    let first_local = (scale.start as i64 + offset).div_euclid(tick) * tick;
    let mut ticks = Vec::new();
    let mut local = first_local;
    while local - offset <= end.utc as i64 {
        let utc = (local - offset) as u32;
        if utc >= scale.start {
            let at = Stamp {
                utc,
                offset_min: end.offset_min,
            };
            let (h, m, _) = at.local_time_of_day();
            let mut text = heapless::String::new();
            let _ = write!(text, "{h:02}:{m:02}");
            ticks.push(Tick {
                x: scale.x(utc),
                text,
            });
        }
        local += tick;
    }
    ticks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::ZoneSample;

    const AREA: Area = Area {
        width: 240.0,
        height: 250.0,
    };
    const T0: u32 = 1_800_000_000; // 2027-01-15T08:00:00Z

    fn push(h: &mut History, minute: u32, t: Option<i32>, s: Option<i32>, heating: bool) {
        h.push(Sample {
            time: Stamp {
                utc: T0 + minute * 60,
                offset_min: 0,
            },
            zones: heapless::Vec::from_slice(&[ZoneSample {
                temperature: t,
                setpoint: s,
                heating,
                ..Default::default()
            }])
            .unwrap(),
            output_disabled: false,
        });
    }

    #[test]
    fn empty_history_draws_nothing() {
        assert_eq!(
            zone_plot(&History::new(), 0, AREA, TWO_HOURS),
            ZonePlot::default()
        );
    }

    #[test]
    fn a_day_is_thinned_to_the_pixels() {
        let mut h = History::new();
        for minute in 0..=1440 {
            let wobble = (minute % 7) as i32 * 10;
            push(
                &mut h,
                minute,
                Some(2000 + wobble),
                Some(2000),
                minute % 120 < 30,
            );
        }
        // 1441 readings over 240 px: one point per pixel column, plus the last reading.
        let p = zone_plot(&h, 0, AREA, DAY);
        let points = p.temperature.matches(['M', 'L']).count();
        assert!((240..=242).contains(&points), "{points}");
        assert!(p.temperature.starts_with("M0.0 "));
        assert!(p.temperature.contains("L240.0 "));
        // A constant setpoint is one dashed flat line: 240 px of 6-on/4-off dashes.
        assert_eq!(p.setpoint.matches('M').count(), 24);
        // Heating for the first half hour of every two: 12 runs.
        assert_eq!(p.heating.matches('Z').count(), 12);

        // The two-hour plot of the same history starts two hours back.
        let p = zone_plot(&h, 0, AREA, TWO_HOURS);
        assert!(p.temperature.starts_with("M0.0 "));
        assert_eq!(p.temperature.matches(['M', 'L']).count(), 121);
    }

    #[test]
    fn lines_and_shading() {
        let mut h = History::new();
        // 2 px per minute; the window is minutes 0..=120.
        push(&mut h, 0, Some(1000), Some(2000), true);
        push(&mut h, 1, Some(3500), Some(2000), true);
        push(&mut h, 2, Some(5000), Some(1000), false);
        push(&mut h, 3, None, None, true); // no reading, but heating
        push(&mut h, 4, Some(2250), Some(2000), false);
        push(&mut h, 120, Some(2250), Some(2000), true);
        let p = zone_plot(&h, 0, AREA, TWO_HOURS);
        // Clamped to 10-35 °C; broken at the missing reading and across the 116-minute gap.
        assert_eq!(
            p.temperature,
            "M0.0 250.0 L2.0 0.0 L4.0 0.0 M8.0 125.0 M240.0 125.0"
        );
        // Heating from minute 0 to 2, 3 to 4, and the last reading (no width, so nothing).
        assert_eq!(
            p.heating,
            "M0.0 0.0 L4.0 0.0 L4.0 250.0 L0.0 250.0 Z M6.0 0.0 L8.0 0.0 L8.0 250.0 L6.0 250.0 Z"
        );
        // 20 °C (y 150) from 0 to 2 min, down to 10 °C (y 250), held to minute 3: dashes of 6 px
        // and gaps of 4 px along that step line (drawn through its corners only).
        assert!(
            p.setpoint
                .starts_with("M0.0 150.0 L4.0 150.0 L4.0 152.0 M4.0 156.0 L4.0 162.0 M"),
            "{}",
            p.setpoint
        );
        // The setpoint at minute 4 is held for at most 5 minutes (to x 18), then the gap.
        assert!(!p.setpoint.contains("240.0"));
    }

    #[test]
    fn humidity() {
        let mut h = History::new();
        assert_eq!(humidity_line(&h, 0, AREA, DAY), "");
        let rh = |minute: u32, humidity: Option<i32>| Sample {
            time: Stamp {
                utc: T0 + minute * 60,
                offset_min: 0,
            },
            zones: heapless::Vec::from_slice(&[ZoneSample {
                humidity,
                ..Default::default()
            }])
            .unwrap(),
            output_disabled: false,
        };
        // 1 px per 6 minutes over a day; 0-100 % RH over 250 px.
        h.push(rh(0, Some(5000)));
        h.push(rh(5, Some(12000))); // clamped to 100 %
        h.push(rh(10, None));
        h.push(rh(1440, Some(0)));
        assert_eq!(
            humidity_line(&h, 0, AREA, DAY),
            "M0.0 125.0 L0.8 0.0 M240.0 250.0"
        );
        // Another zone, or none with humidity: nothing.
        assert_eq!(humidity_line(&h, 1, AREA, DAY), "");
    }

    #[test]
    fn dashes_continue_across_corners() {
        let mut out = String::new();
        dashed(&mut out, &[(0.0, 0.0), (3.0, 0.0), (3.0, 10.0)]);
        // 3 px on, the corner, 3 more px on, 4 off, 3 on to the end.
        assert_eq!(out, "M0.0 0.0 L3.0 0.0 L3.0 3.0 M3.0 7.0 L3.0 10.0 ");
    }

    #[test]
    fn half_hour_ticks() {
        let end = Stamp::parse("2026-12-02T19:06:40+00:00").unwrap();
        let t = ticks(end, AREA, TWO_HOURS);
        let texts: Vec<&str> = t.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, ["17:30", "18:00", "18:30", "19:00"]);
        // 17:30 is 23m20s after the window starts at 17:06:40: 2 px a minute.
        assert!((t[0].x - 46.67).abs() < 0.01);
        let bst = Stamp::parse("2026-07-01T00:10:00+01:00").unwrap();
        let texts: Vec<_> = ticks(bst, AREA, TWO_HOURS)
            .into_iter()
            .map(|t| t.text)
            .collect();
        assert_eq!(texts, ["22:30", "23:00", "23:30", "00:00"]);
    }

    #[test]
    fn three_hour_ticks_over_a_day() {
        let end = Stamp::parse("2026-12-02T19:06:40+00:00").unwrap();
        let texts: Vec<_> = ticks(end, AREA, DAY).into_iter().map(|t| t.text).collect();
        assert_eq!(
            texts,
            [
                "21:00", "00:00", "03:00", "06:00", "09:00", "12:00", "15:00", "18:00"
            ]
        );
    }
}
