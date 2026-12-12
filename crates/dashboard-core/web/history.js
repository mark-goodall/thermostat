// The dashboard's history page (crates/dashboard-core/src/charts.rs): draws the last 24 hours and
// the last 7 days from the SD card's log files. /log/index.json
// lists the files; each /log/YYYYMMDD.PB is length-delimited protobuf Samples (history.proto),
// decoded here by hand. Files are fetched one at a time (the dashboard serves two connections and
// the thermostat needs one), newest first, so the day is drawn before the rest arrive.
'use strict';

const W = 860, H = 220, L = 44, T = 8, B = 22, GAP = 600;
const DAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
const ZC = ['#1f77b4', '#ff7f0e', '#2ca02c', '#9467bd'];

// Append the Samples in `b` (a Uint8Array) to `out` as {t, o, x, z: [{t, s, h, rh, n}]}: UTC
// seconds, offset minutes, output disabled, and per zone °C, setpoint °C, output, % RH, name.
// Stops at a record that doesn't decode (a write cut short), as the dashboard does.
function decode(b, out) {
  let i = 0;
  const v = () => {
    let n = 0, s = 1, c;
    do { c = b[i++]; if (c === undefined) throw 0; n += (c & 127) * s; s *= 128; } while (c & 128);
    return n;
  };
  const zz = n => (n % 2 ? -(n + 1) / 2 : n / 2);
  try {
    while (i < b.length) {
      const end = v() + i;
      if (end > b.length) break;
      const s = { t: 0, o: 0, z: [], x: false };
      while (i < end) {
        const k = v(), f = Math.floor(k / 8), w = k & 7;
        if (w === 0) {
          const n = v();
          if (f === 1) s.t = n; else if (f === 2) s.o = zz(n); else if (f === 4) s.x = !!n;
        } else if (w === 2) {
          const ze = v() + i;
          if (f === 3) {
            const q = {};
            while (i < ze) {
              const k2 = v(), f2 = Math.floor(k2 / 8), w2 = k2 & 7;
              if (w2 === 0) {
                const n = v();
                if (f2 === 1) q.t = zz(n) / 100; else if (f2 === 2) q.s = zz(n) / 100;
                else if (f2 === 3) q.h = !!n; else if (f2 === 4) q.rh = zz(n) / 100;
              } else if (w2 === 2) {
                const l = v();
                if (f2 === 5) q.n = new TextDecoder().decode(b.subarray(i, i + l));
                i += l;
              } else throw 0;
            }
            s.z.push(q);
          }
          i = ze;
        } else throw 0;
      }
      out.push(s);
    }
  } catch (e) { /* a torn last record */ }
  return out;
}

// The charts for the `span` seconds up to the latest sample, as HTML: a chart per zone, then
// humidity for the zones that have it. `samples` sorted by time.
function charts(samples, span) {
  if (!samples.length) return '<p>No readings yet.</p>';
  const last = samples[samples.length - 1], t1 = last.t, t0 = t1 - span, off = last.o * 60;
  const S = samples.filter(s => s.t >= t0);
  const X = t => ((t - t0) / span * W).toFixed(1);
  const Yc = c => ((35 - Math.min(35, Math.max(10, c))) / 25 * H).toFixed(1);
  const Yh = h => ((100 - Math.min(100, Math.max(0, h))) / 100 * H).toFixed(1);
  // Time ticks: every 3 hours over a day, at midnight over a week.
  const tick = span <= 86400 ? 3 * 3600 : 86400;
  const label = d => {
    const dt = new Date(d * 1000);
    return tick < 86400 ? dt.toISOString().slice(11, 16) : `${DAYS[dt.getUTCDay()]} ${dt.getUTCDate()}`;
  };
  function grid(min, max, step, unit) {
    let g = `<svg class=chart viewBox="0 0 ${L + W + 8} ${T + H + B}">`;
    for (let v = min; v <= max; v += step) {
      const y = T + (max - v) / (max - min) * H;
      g += `<line x1=${L} x2=${L + W} y1=${y} y2=${y} stroke=#ddd /><text x=${L - 5} y=${y + 4} text-anchor=end>${v}${unit}</text>`;
    }
    for (let d = Math.ceil((t0 + off) / tick) * tick; d <= t1 + off; d += tick) {
      const x = L + +X(d - off);
      g += `<line x1=${x} x2=${x} y1=${T} y2=${T + H} stroke=#eee /><text x=${x} y=${T + H + 16} text-anchor=middle>${label(d)}</text>`;
    }
    return g + `<g transform="translate(${L} ${T})">`;
  }
  // A line through the readings, broken at gaps, at most a point per half pixel.
  function line(get, Y) {
    let d = '', prev = null, lx = -1;
    for (const s of S) {
      const v = get(s);
      if (v === undefined) { prev = null; continue; }
      const x = +X(s.t);
      if (prev !== null && s.t - prev <= GAP) {
        if (x - lx >= 0.5) { d += `L${x} ${Y(v)}`; lx = x; }
      } else { d += `M${x} ${Y(v)}`; lx = x; }
      prev = s.t;
    }
    return d;
  }
  // A step line (each value held until the next reading), broken at gaps.
  function step(get, Y) {
    let d = '', prev = null, py = null;
    const end = () => { if (prev !== null) d += `H${X(prev)}`; prev = null; };
    for (const s of S) {
      const v = get(s);
      if (v === undefined) { end(); continue; }
      const x = X(s.t), y = Y(v);
      if (prev !== null && s.t - prev <= GAP) { if (y !== py) d += `H${x}V${y}`; }
      else { end(); d += `M${x} ${y}`; }
      prev = s.t; py = y;
    }
    end();
    return d;
  }
  // Full-height shading while `on`, from each reading to the next (at most GAP).
  function shade(on) {
    let d = '', run = null, prev = null;
    const close = e => { const a = +X(run), b = +X(e); if (b > a) d += `M${a} 0H${b}V${H}H${a}Z`; run = null; };
    for (const s of S) {
      if (run !== null && s.t - prev > GAP) close(prev + GAP);
      const o = on(s);
      if (o && run === null) run = s.t; else if (!o && run !== null) close(s.t);
      prev = s.t;
    }
    if (run !== null) close(t1);
    return d;
  }
  const esc = t => t.replace(/[&<>"]/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);
  const name = k => esc((last.z[k] && last.z[k].n) || `Zone ${k + 1}`);
  const key = '<p class=key><span><i style="background:#1f77b4"></i>Temperature</span>'
    + '<span><i style="border-top:2px dashed #d62728;height:0"></i>Setpoint</span>'
    + '<span><i style="background:#ff7f0e;opacity:.4"></i>Output on</span>'
    + '<span><i style="background:#b22222;opacity:.5"></i>Output disabled</span></p>';
  const zones = last.z.length;
  let html = '';
  for (let k = 0; k < zones; k++) {
    const z = s => s.z[k] || {};
    html += `<h3>${name(k)}</h3>` + grid(10, 35, 5, '°')
      + `<path d="${shade(s => s.x)}" fill=#b22222 fill-opacity=.35 />`
      + `<path d="${shade(s => !!z(s).h)}" fill=#ff7f0e fill-opacity=.25 />`
      + `<path d="${step(s => z(s).s, Yc)}" fill=none stroke=#d62728 stroke-width=1.2 stroke-dasharray="6 4" />`
      + `<path d="${line(s => z(s).t, Yc)}" fill=none stroke=#1f77b4 stroke-width=1.6 /></g></svg>` + key;
  }
  const rh = [...Array(zones).keys()].filter(k => S.some(s => (s.z[k] || {}).rh !== undefined));
  if (rh.length) {
    html += '<h3>Humidity</h3>' + grid(0, 100, 20, '%');
    for (const k of rh) html += `<path d="${line(s => (s.z[k] || {}).rh, Yh)}" fill=none stroke=${ZC[k % 4]} stroke-width=1.6 />`;
    html += '</g></svg><p class=key>' + rh.map(k => `<span><i style="background:${ZC[k % 4]}"></i>${name(k)}</span>`).join('') + '</p>';
  }
  return html;
}

// The log files to fetch: the newest, and those up to 7 days older, newest first.
function weekFiles(index) {
  // Each name once (a card can hold two entries of one name: see sd.rs's append).
  const names = [...new Set(index.map(f => f.name).filter(n => /^\d{8}\.PB$/.test(n)))].sort().reverse();
  if (!names.length) return [];
  const day = n => Date.UTC(+n.slice(0, 4), +n.slice(4, 6) - 1, +n.slice(6, 8)) / 86400000;
  const newest = day(names[0]);
  return names.filter(n => newest - day(n) <= 7);
}

async function main() {
  const dayEl = document.getElementById('day'), weekEl = document.getElementById('week');
  let files;
  try { files = weekFiles(await (await fetch('/log/index.json')).json()); }
  catch (e) { dayEl.textContent = 'The SD card log could not be read.'; weekEl.textContent = ''; return; }
  if (!files.length) { dayEl.innerHTML = '<p>No readings yet.</p>'; weekEl.textContent = ''; return; }
  const S = [];
  const sorted = () => { S.sort((a, b) => a.t - b.t); return S.filter((s, k) => k === 0 || s.t > S[k - 1].t); };
  for (let k = 0; k < files.length; k++) {
    weekEl.textContent = `Loading ${files[k]} (${k + 1} of ${files.length})…`;
    try {
      const r = await fetch('/log/' + files[k]);
      if (r.ok) decode(new Uint8Array(await r.arrayBuffer()), S);
    } catch (e) { /* skip the day */ }
    // Today and yesterday cover the last 24 hours.
    if (k === Math.min(1, files.length - 1)) dayEl.innerHTML = charts(sorted(), 86400);
  }
  weekEl.innerHTML = charts(sorted(), 7 * 86400);
}

if (typeof document !== 'undefined') main();
if (typeof module !== 'undefined') module.exports = { decode, charts, weekFiles };
