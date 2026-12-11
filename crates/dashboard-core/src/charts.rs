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

    // The last 7 days, drawn in the browser from the card's log files (see WEEK_JS).
    let (y, m, d) = latest.time.local_date();
    write!(
        out,
        "<h2>Last 7 days</h2><div id=week data-end=\"{y:04}{m:02}{d:02}\"><p>Loading the log \
files…</p></div><script>{WEEK_JS}</script>"
    )
}

/// Fetches the last 8 days' `/log/YYYYMMDD.PB` files one at a time (the dashboard serves two
/// connections; the thermostat needs one), decodes the length-delimited `Sample`s
/// (`history.proto`) and draws the same charts as above over 7 days: per zone, then humidity.
const WEEK_JS: &str = r#"(async()=>{
const el=document.getElementById('week'),E=el.dataset.end,W=860,H=220,L=44,T=8,B=22,GAP=600,SPAN=7*86400;
const DAYS=['Sun','Mon','Tue','Wed','Thu','Fri','Sat'],ZC=['#1f77b4','#ff7f0e','#2ca02c','#9467bd'];
function decode(b,out){let i=0;
 const v=()=>{let n=0,s=1,c;do{c=b[i++];if(c===undefined)throw 0;n+=(c&127)*s;s*=128}while(c&128);return n};
 const zz=n=>n%2?-(n+1)/2:n/2;
 try{while(i<b.length){const e=v()+i;if(e>b.length)break;const s={t:0,o:0,z:[],x:false};
  while(i<e){const k=v(),f=Math.floor(k/8),w=k&7;
   if(w===0){const n=v();if(f===1)s.t=n;else if(f===2)s.o=zz(n);else if(f===4)s.x=!!n}
   else if(w===2){const ze=v()+i;
    if(f===3){const q={};while(i<ze){const k2=v(),f2=Math.floor(k2/8),w2=k2&7;
     if(w2===0){const n=v();if(f2===1)q.t=zz(n)/100;else if(f2===2)q.s=zz(n)/100;else if(f2===3)q.h=!!n;else if(f2===4)q.rh=zz(n)/100}
     else if(w2===2){const l=v();if(f2===5)q.n=new TextDecoder().decode(b.subarray(i,i+l));i+=l}else throw 0}
     s.z.push(q)}
    i=ze}else throw 0}
  out.push(s)}}catch(e){}}
const files=[];
for(let k=7;k>=0;k--){const t=new Date(Date.UTC(+E.slice(0,4),+E.slice(4,6)-1,+E.slice(6,8)-k));
 files.push(t.toISOString().slice(0,10).replace(/-/g,'')+'.PB')}
const p=el.querySelector('p');let S=[];
for(let k=0;k<files.length;k++){p.textContent=`Loading ${files[k]} (${k+1} of ${files.length})…`;
 try{const r=await fetch('/log/'+files[k]);if(r.ok)decode(new Uint8Array(await r.arrayBuffer()),S)}catch(e){}}
S.sort((a,b)=>a.t-b.t);S=S.filter((s,k)=>k===0||s.t>S[k-1].t);
if(!S.length){p.textContent='No log files for these days.';return}
const last=S[S.length-1],t1=last.t,t0=t1-SPAN,off=last.o*60;S=S.filter(s=>s.t>=t0);
const X=t=>((t-t0)/SPAN*W).toFixed(1),Yc=c=>((35-Math.min(35,Math.max(10,c)))/25*H).toFixed(1),
 Yh=h=>((100-Math.min(100,Math.max(0,h)))/100*H).toFixed(1);
function grid(min,max,step,unit){let g=`<svg class=chart viewBox="0 0 ${L+W+8} ${T+H+B}">`;
 for(let v=min;v<=max;v+=step){const y=T+(max-v)/(max-min)*H;
  g+=`<line x1=${L} x2=${L+W} y1=${y} y2=${y} stroke=#ddd /><text x=${L-5} y=${y+4} text-anchor=end>${v}${unit}</text>`}
 for(let d=Math.ceil((t0+off)/86400)*86400;d<=t1+off;d+=86400){const x=L+ +X(d-off),dt=new Date(d*1000);
  g+=`<line x1=${x} x2=${x} y1=${T} y2=${T+H} stroke=#eee /><text x=${x} y=${T+H+16} text-anchor=middle>${DAYS[dt.getUTCDay()]} ${dt.getUTCDate()}</text>`}
 return g+`<g transform="translate(${L} ${T})">`}
function line(get,Y){let d='',prev=null,lx=-1;
 for(const s of S){const v=get(s);if(v===undefined){prev=null;continue}
  const x=+X(s.t);if(prev!==null&&s.t-prev<=GAP){if(x-lx>=0.5){d+=`L${x} ${Y(v)}`;lx=x}}else{d+=`M${x} ${Y(v)}`;lx=x}prev=s.t}
 return d}
function step(get,Y){let d='',prev=null,py=null;
 const end=()=>{if(prev!==null)d+=`H${X(prev)}`;prev=null};
 for(const s of S){const v=get(s);if(v===undefined){end();continue}const x=X(s.t),y=Y(v);
  if(prev!==null&&s.t-prev<=GAP){if(y!==py)d+=`H${x}V${y}`}else{end();d+=`M${x} ${y}`}prev=s.t;py=y}
 end();return d}
function shade(on){let d='',run=null,prev=null;
 const close=e=>{const a=+X(run),b=+X(e);if(b>a)d+=`M${a} 0H${b}V${H}H${a}Z`;run=null};
 for(const s of S){if(run!==null&&s.t-prev>GAP)close(prev+GAP);const o=on(s);
  if(o&&run===null)run=s.t;else if(!o&&run!==null)close(s.t);prev=s.t}
 if(run!==null)close(t1);return d}
const esc=t=>t.replace(/[&<>"]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'})[c]);
const zones=last.z.length,key=document.querySelector('p.key');let html='';
for(let k=0;k<zones;k++){const name=esc(last.z[k].n||`Zone ${k+1}`),z=s=>s.z[k]||{};
 html+=`<h3>${name}</h3>`+grid(10,35,5,'°')
 +`<path d="${shade(s=>s.x)}" fill=#b22222 fill-opacity=.35 />`
 +`<path d="${shade(s=>!!z(s).h)}" fill=#ff7f0e fill-opacity=.25 />`
 +`<path d="${step(s=>z(s).s,Yc)}" fill=none stroke=#d62728 stroke-width=1.2 stroke-dasharray="6 4" />`
 +`<path d="${line(s=>z(s).t,Yc)}" fill=none stroke=#1f77b4 stroke-width=1.6 /></g></svg>`
 +(key?key.outerHTML:'')}
const rh=[...Array(zones).keys()].filter(k=>S.some(s=>(s.z[k]||{}).rh!==undefined));
if(rh.length){html+='<h3>Humidity</h3>'+grid(0,100,20,'%');
 for(const k of rh)html+=`<path d="${line(s=>(s.z[k]||{}).rh,Yh)}" fill=none stroke=${ZC[k%4]} stroke-width=1.6 />`;
 html+='</g></svg><p class=key>'+rh.map(k=>`<span><i style="background:${ZC[k%4]}"></i>${esc(last.z[k].n||'Zone')}</span>`).join('')+'</p>'}
el.innerHTML=html})();"#;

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
        let drawn = page.split("<script>").next().unwrap();
        assert_eq!(drawn.matches("<svg").count(), 3); // two zones and humidity
        // The week is drawn in the browser from the files up to the latest reading's day.
        assert!(page.contains("<div id=week data-end=\"20261211\">"));
        assert!(page.trim_end().ends_with("</script>"));
        assert_eq!(page.matches("fill=\"#b22222\"").count(), 2); // disabled, each zone
        assert!(page.contains(">35°</text>") && page.contains(">100%</text>"));
        // Only Upstairs has humidity.
        let humidity = &drawn[drawn.find("<h2>Humidity</h2>").unwrap()..];
        let humidity = &humidity[..humidity.find("<h2>Last 7 days</h2>").unwrap()];
        assert_eq!(humidity.matches("<path").count(), 1);
        assert!(humidity.contains("Upstairs") && !humidity.contains("Down"));
    }
}
