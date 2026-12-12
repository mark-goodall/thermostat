//! The public history page: the last 24 hours and the last 7 days, drawn in the browser from the
//! SD card's log files by `web/history.js` (served as `/history.js`): per zone temperature, dashed setpoint, output on shaded and the times the output was
//! disabled in darker red, on a fixed 10-35 °C scale; then every zone's humidity on 0-100 % RH.

/// The script; cached by browsers until the firmware changes (its URL carries the version).
pub const SCRIPT: &str = include_str!("../web/history.js");

/// Style for the charts, added to the page's own.
pub const CSS: &str = "main.wide{max-width:60em}svg{width:100%;height:auto;display:block}\
.chart text{font-size:12px;fill:#555}.key span{margin-right:1.2em;white-space:nowrap}\
.key i{display:inline-block;width:1.4em;height:.7em;margin-right:.3em;vertical-align:middle}";

/// The page's content: where the script draws, and the script. `version` (the firmware's) keys
/// the script's URL, so a cached copy is used until an update.
pub fn history_page(out: &mut impl core::fmt::Write, version: &str) -> core::fmt::Result {
    write!(
        out,
        "<h2>Last 24 hours</h2><div id=day><p>Loading the log…</p></div>\
<h2>Last 7 days</h2><div id=week></div>\
<p><small>Drawn from the <a href=/log/>SD card's log files</a>.</small></p>\
<script src=\"/history.js?v={}\" defer></script>",
        thermostat_core::http::Escape(version)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Sample, Stamp, ZoneSample};
    use crate::status::ZoneName;

    #[test]
    fn page() {
        let mut page = std::string::String::new();
        history_page(&mut page, "0.2.0@dashboard").unwrap();
        assert!(page.contains("<div id=day>") && page.contains("<div id=week>"));
        assert!(page.contains("<script src=\"/history.js?v=0.2.0@dashboard\" defer>"));
    }

    /// Records as the dashboard writes them, for the script to read.
    fn log() -> std::vec::Vec<u8> {
        let t0 = Stamp::parse("2026-12-11T08:00:00+01:00").unwrap();
        let mut file = std::vec::Vec::new();
        for minute in 0..30u32 {
            let s = Sample {
                time: Stamp {
                    utc: t0.utc + minute * 60,
                    ..t0
                },
                zones: heapless::Vec::from_slice(&[
                    ZoneSample {
                        temperature: Some(-150 + minute as i32),
                        setpoint: Some(2050),
                        heating: minute < 10,
                        humidity: Some(5512),
                        name: ZoneName::try_from("Up\"stairs ü").unwrap(),
                    },
                    // A zone without a reading, as the thermostat sends one.
                    ZoneSample::default(),
                ])
                .unwrap(),
                output_disabled: (5..8).contains(&minute),
            };
            let mut buf = [0u8; crate::history::MAX_RECORD];
            let n = s.encode_record(&mut buf);
            file.extend_from_slice(&buf[..n]);
        }
        file.extend_from_slice(&[0x40, 0x08]); // a write cut short
        file
    }

    /// Runs `code` in Node with the script loaded as `h` and the test log as `log` (a
    /// Uint8Array); returns what it prints. `None` without Node.
    fn node(code: &str) -> Option<std::string::String> {
        // A directory per call: the tests run in parallel.
        static RUN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        let run = RUN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(std::format!("history-js-{}-{run}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("history.js"), SCRIPT).unwrap();
        std::fs::write(dir.join("log.pb"), log()).unwrap();
        let script = std::format!(
            "const h=require('./history.js');const log=new Uint8Array(require('fs').readFileSync('log.pb'));{code}"
        );
        let out = std::process::Command::new("node")
            .arg("-e")
            .arg(script)
            .current_dir(&dir)
            .output();
        let _ = std::fs::remove_dir_all(&dir);
        match out {
            Ok(o) => {
                assert!(
                    o.status.success(),
                    "{}",
                    std::string::String::from_utf8_lossy(&o.stderr)
                );
                Some(std::string::String::from_utf8(o.stdout).unwrap())
            }
            Err(_) => {
                std::eprintln!("node not found: the script's tests are skipped");
                None
            }
        }
    }

    #[test]
    fn script_decodes_what_the_dashboard_writes() {
        let Some(out) = node(
            "const S=h.decode(log,[]);\
console.log(JSON.stringify([S.length,S[0],S[29].t-S[0].t,S.filter(s=>s.x).length]));",
        ) else {
            return;
        };
        let t0 = Stamp::parse("2026-12-11T08:00:00+01:00").unwrap().utc;
        assert_eq!(
            out.trim(),
            std::format!(
                r#"[30,{{"t":{t0},"o":60,"z":[{{"t":-1.5,"s":20.5,"h":true,"rh":55.12,"n":"Up\"stairs ü"}},{{}}],"x":false}},1740,3]"#
            )
        );
    }

    #[test]
    fn script_draws_the_charts() {
        let Some(out) = node(
            "const html=h.charts(h.decode(log,[]),86400);\
console.log((html.match(/<svg/g)||[]).length);\
console.log(html.includes('<h3>Up&quot;stairs ü</h3>'),html.includes('<h3>Zone 2</h3>'),html.includes('<h3>Humidity</h3>'));\
console.log(h.charts([],86400));\
console.log(JSON.stringify(h.weekFiles([{name:'20261211.PB'},{name:'20261203.PB'},{name:'20261204.PB'},{name:'NOTES.TXT'},{name:'20261210.PB'},{name:'20261211.PB'}])));",
        ) else {
            return;
        };
        let lines: std::vec::Vec<&str> = out.lines().collect();
        // Two zones and humidity (only the first zone has any).
        assert_eq!(lines[0], "3");
        assert_eq!(lines[1], "true true true");
        assert_eq!(lines[2], "<p>No readings yet.</p>");
        // Newest first, each once, back 7 days (3 December is 8 days before the 11th).
        assert_eq!(lines[3], r#"["20261211.PB","20261210.PB","20261204.PB"]"#);
    }
}
