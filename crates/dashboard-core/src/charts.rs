//! The public history page: each zone's last day as an SVG plot, like thermostat-backend's
//! (temperature, dashed setpoint, output shaded and the times the output was disabled in darker
//! red, on a fixed 10-35 °C scale), then every zone's humidity on 0-100 % RH. The paths come from
//! [`crate::plot`], as the screen's plots do, drawn at a larger size.

extern crate alloc;

use alloc::string::String;
use core::fmt::Write as _;

use crate::history::History;
use crate::plot::{self, Area, MAX_C, MAX_RH, MIN_C};

/// The plot area of each chart, in SVG units; the chart scales to the page's width.
const AREA: Area = Area {
    width: 860.0,
    height: 220.0,
};
const LEFT: f32 = 44.0;
const TOP: f32 = 8.0;
const BOTTOM: f32 = 22.0;

/// thermostat-backend's colours (matplotlib's tab10).
const TEMPERATURE: &str = "#1f77b4";
const SETPOINT: &str = "#d62728";
const OUTPUT: &str = "#ff7f0e";
const DISABLED: &str = "#b22222";
const ZONE_COLOURS: [&str; 4] = ["#1f77b4", "#ff7f0e", "#2ca02c", "#9467bd"];

/// Style for the charts, added to the page's own.
pub const CSS: &str = "main.wide{max-width:60em}svg{width:100%;height:auto;display:block}\
.chart text{font-size:12px;fill:#555}.key span{margin-right:1.2em;white-space:nowrap}\
.key i{display:inline-block;width:1.4em;height:.7em;margin-right:.3em;vertical-align:middle}";

/// The page's content: a heading per zone, its chart and legend, then the humidity chart.
pub fn history_page(out: &mut String, history: &History) -> core::fmt::Result {
    let Some(latest) = history.latest() else {
        return out.write_str("<p>No readings yet.</p>");
    };
    let ticks = plot::ticks(latest.time, AREA, plot::DAY);
    write!(
        out,
        "<p>Last 24 hours, to {:02}:{:02} (the thermostat's time).</p>",
        latest.time.local_time_of_day().0,
        latest.time.local_time_of_day().1
    )?;
    let zones = latest.zones.len();
    for zone in 0..zones {
        let z = &latest.zones[zone];
        let name = if z.name.is_empty() {
            let mut n = String::new();
            let _ = write!(n, "Zone {}", zone + 1);
            n
        } else {
            String::from(z.name.as_str())
        };
        write!(out, "<h2>{}</h2>", thermostat_core::http::Escape(&name))?;
        let p = plot::zone_plot(history, zone, AREA, plot::DAY);
        chart_start(out, &ticks, &[(MIN_C, MAX_C, 5.0, "°")])?;
        path(out, &p.disabled, DISABLED, "fill-opacity=.35 stroke=none")?;
        path(out, &p.heating, OUTPUT, "fill-opacity=.25 stroke=none")?;
        path(out, &p.setpoint, "none", "stroke=#d62728 stroke-width=1.2")?;
        path(
            out,
            &p.temperature,
            "none",
            "stroke=#1f77b4 stroke-width=1.6",
        )?;
        out.write_str("</g></svg>")?;
        write!(
            out,
            "<p class=key><span><i style=\"background:{TEMPERATURE}\"></i>Temperature</span>\
<span><i style=\"border-top:2px dashed {SETPOINT};height:0\"></i>Setpoint</span>\
<span><i style=\"background:{OUTPUT};opacity:.4\"></i>Output on</span>\
<span><i style=\"background:{DISABLED};opacity:.5\"></i>Output disabled</span></p>"
        )?;
    }

    // Humidity: zones that have any, one colour each.
    let lines: alloc::vec::Vec<(usize, String)> = (0..zones)
        .map(|z| (z, plot::humidity_line(history, z, AREA, plot::DAY)))
        .filter(|(_, l)| !l.is_empty())
        .collect();
    if !lines.is_empty() {
        out.write_str("<h2>Humidity</h2>")?;
        chart_start(out, &ticks, &[(0.0, MAX_RH, 20.0, "%")])?;
        for (z, line) in &lines {
            let colour = ZONE_COLOURS[z % ZONE_COLOURS.len()];
            write!(
                out,
                "<path d=\"{line}\" fill=none stroke=\"{colour}\" stroke-width=1.6 />"
            )?;
        }
        out.write_str("</g></svg><p class=key>")?;
        for (z, _) in &lines {
            let n = latest.zones[*z].name.as_str();
            write!(
                out,
                "<span><i style=\"background:{}\"></i>{}</span>",
                ZONE_COLOURS[z % ZONE_COLOURS.len()],
                thermostat_core::http::Escape(if n.is_empty() { "Zone" } else { n })
            )?;
        }
        out.write_str("</p>")?;
    }
    Ok(())
}

/// Opens a chart: the SVG, grid lines with labels for the scale (min, max, step, unit), the time
/// ticks, then a group translated to the plot area, left open for the paths.
fn chart_start(
    out: &mut String,
    ticks: &[plot::Tick],
    scales: &[(f32, f32, f32, &str)],
) -> core::fmt::Result {
    let (w, h) = (LEFT + AREA.width + 8.0, TOP + AREA.height + BOTTOM);
    write!(out, "<svg class=chart viewBox=\"0 0 {w} {h}\" role=img>")?;
    for &(min, max, step, unit) in scales {
        let mut v = min;
        while v <= max + 0.01 {
            let y = TOP + (max - v) / (max - min) * AREA.height;
            write!(
                out,
                "<line x1={LEFT} x2={} y1={y:.1} y2={y:.1} stroke=#ddd />\
<text x={} y={:.1} text-anchor=end>{v}{unit}</text>",
                LEFT + AREA.width,
                LEFT - 5.0,
                y + 4.0
            )?;
            v += step;
        }
    }
    for t in ticks {
        let x = LEFT + t.x;
        write!(
            out,
            "<line x1={x:.1} x2={x:.1} y1={TOP} y2={} stroke=#eee />\
<text x={x:.1} y={} text-anchor=middle>{}</text>",
            TOP + AREA.height,
            TOP + AREA.height + 16.0,
            t.text
        )?;
    }
    write!(out, "<g transform=\"translate({LEFT} {TOP})\">")
}

fn path(out: &mut String, d: &str, fill: &str, extra: &str) -> core::fmt::Result {
    if d.is_empty() {
        return Ok(());
    }
    write!(out, "<path d=\"{d}\" fill=\"{fill}\" {extra} />")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Sample, Stamp, ZoneSample};
    use crate::status::ZoneName;

    #[test]
    fn page() {
        let mut empty = String::new();
        history_page(&mut empty, &History::new()).unwrap();
        assert_eq!(empty, "<p>No readings yet.</p>");

        let mut h = History::new();
        let t0 = Stamp::parse("2026-12-11T08:00:00+00:00").unwrap().utc;
        for minute in 0..120u32 {
            let zone = |name: &str, humidity| ZoneSample {
                temperature: Some(1800 + (minute % 10) as i32),
                setpoint: Some(1900),
                heating: minute < 30,
                humidity,
                name: ZoneName::try_from(name).unwrap(),
            };
            h.push(Sample {
                time: Stamp {
                    utc: t0 + minute * 60,
                    offset_min: 0,
                },
                zones: heapless::Vec::from_slice(&[
                    zone("Upstairs", Some(5500)),
                    zone("Down<stairs>", None),
                ])
                .unwrap(),
                output_disabled: (60..70).contains(&minute),
            });
        }
        let mut page = String::new();
        history_page(&mut page, &h).unwrap();
        assert!(page.starts_with("<p>Last 24 hours, to 09:59"));
        assert!(page.contains("<h2>Upstairs</h2>") && page.contains("<h2>Down&lt;stairs&gt;</h2>"));
        assert_eq!(page.matches("<svg").count(), 3); // two zones and humidity
        assert_eq!(page.matches("fill=\"#b22222\"").count(), 2); // disabled, each zone
        assert!(page.contains(">35°</text>") && page.contains(">100%</text>"));
        // Only Upstairs has humidity.
        let humidity = &page[page.find("<h2>Humidity</h2>").unwrap()..];
        assert_eq!(humidity.matches("<path").count(), 1);
        assert!(humidity.contains("Upstairs") && !humidity.contains("Down"));
    }
}
