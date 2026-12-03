//! A zone's two-hour plot, as SVG path commands for Slint `Path` elements whose viewbox is the
//! plot area in pixels: like thermostat-backend's history plots, a temperature line, the setpoint
//! as a dashed step line, and shading while heating, on a fixed 10-35 °C scale.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::history::{History, Sample, Stamp, WINDOW_S};

pub const MIN_C: f32 = 10.0;
pub const MAX_C: f32 = 35.0;
/// Readings further apart than this aren't joined (the dashboard reads every minute).
pub const GAP_S: u32 = 5 * 60;
/// The setpoint's dashes, in pixels.
const DASH_ON: f32 = 6.0;
const DASH_OFF: f32 = 4.0;
/// Time-axis labels every half hour.
const TICK_S: u32 = 30 * 60;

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
}

impl Scale {
    fn new(area: Area, end: u32) -> Self {
        Scale {
            area,
            start: end.saturating_sub(WINDOW_S),
        }
    }

    fn x(&self, utc: u32) -> f32 {
        (utc.saturating_sub(self.start) as f32 / WINDOW_S as f32 * self.area.width)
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

/// Zone `zone`'s plot from the history, over the window ending at the latest sample.
pub fn zone_plot(history: &History, zone: usize, area: Area) -> ZonePlot {
    let mut plot = ZonePlot::default();
    let Some(latest) = history.latest() else {
        return plot;
    };
    let scale = Scale::new(area, latest.time.utc);
    let reading = |s: &Sample| s.zones.get(zone).copied();

    // Temperature: a line through the readings, broken where one is missing or late.
    let mut previous: Option<u32> = None;
    for s in history.samples() {
        match reading(s).and_then(|z| z.temperature) {
            Some(t) => {
                let joined = previous.is_some_and(|p| s.time.utc - p <= GAP_S);
                let command = if joined { 'L' } else { 'M' };
                point(
                    &mut plot.temperature,
                    command,
                    (scale.x(s.time.utc), scale.y(t)),
                );
                previous = Some(s.time.utc);
            }
            None => previous = None,
        }
    }

    // Setpoint: held until the next reading (or for at most GAP_S), dashed.
    let mut line: Vec<(f32, f32)> = Vec::new();
    let mut held: Option<(u32, i32)> = None;
    let finish = |line: &mut Vec<(f32, f32)>, out: &mut String| {
        if line.len() > 1 {
            dashed(out, line);
        }
        line.clear();
    };
    for s in history.samples() {
        let set = reading(s).and_then(|z| z.setpoint);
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

    // Heating: shaded from each heating reading to the next (or for at most GAP_S).
    let mut run: Option<u32> = None; // start of the current heating run
    let mut previous: Option<u32> = None;
    let h = area.height;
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
    for s in history.samples() {
        let t = s.time.utc;
        if let (Some(start), Some(p)) = (run, previous)
            && t - p > GAP_S
        {
            shade(&mut plot.heating, start, p + GAP_S);
            run = None;
        }
        let heating = reading(s).is_some_and(|z| z.heating);
        match (run, heating) {
            (None, true) => run = Some(t),
            (Some(start), false) => {
                shade(&mut plot.heating, start, t);
                run = None;
            }
            _ => {}
        }
        previous = Some(t);
    }
    if let Some(start) = run {
        shade(&mut plot.heating, start, latest.time.utc);
    }
    let trim = |s: &mut String| s.truncate(s.trim_end().len());
    trim(&mut plot.temperature);
    trim(&mut plot.setpoint);
    trim(&mut plot.heating);
    plot
}

/// Labels for each half hour (local time) in the window ending at `end`.
pub fn ticks(end: Stamp, area: Area) -> Vec<Tick> {
    let scale = Scale::new(area, end.utc);
    let offset = end.offset_min as i64 * 60;
    let first_local = (scale.start as i64 + offset).div_euclid(TICK_S as i64) * TICK_S as i64;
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
        local += TICK_S as i64;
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
            }])
            .unwrap(),
        });
    }

    #[test]
    fn empty_history_draws_nothing() {
        assert_eq!(zone_plot(&History::new(), 0, AREA), ZonePlot::default());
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
        let p = zone_plot(&h, 0, AREA);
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
        // and gaps of 4 px along that step line.
        assert!(
            p.setpoint
                .starts_with("M0.0 150.0 L2.0 150.0 L4.0 150.0 L4.0 152.0 M4.0 156.0 L4.0 162.0 M"),
            "{}",
            p.setpoint
        );
        // The setpoint at minute 4 is held for at most 5 minutes (to x 18), then the gap.
        assert!(!p.setpoint.contains("240.0"));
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
        let t = ticks(end, AREA);
        let texts: Vec<&str> = t.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, ["17:30", "18:00", "18:30", "19:00"]);
        // 17:30 is 23m20s after the window starts at 17:06:40: 2 px a minute.
        assert!((t[0].x - 46.67).abs() < 0.01);
        let bst = Stamp::parse("2026-07-01T00:10:00+01:00").unwrap();
        let texts: Vec<_> = ticks(bst, AREA).into_iter().map(|t| t.text).collect();
        assert_eq!(texts, ["22:30", "23:00", "23:30", "00:00"]);
    }
}
