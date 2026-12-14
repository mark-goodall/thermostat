//! The dashboard's web UI and JSON API.
//!
//! | route | auth | what |
//! |-------|------|------|
//! | `GET/POST /setup` | – (first boot only) | choose the admin password |
//! | `GET/POST /login`, `POST /logout` | – | session login |
//! | `GET /` | – | history: the last day and week, drawn in the browser (see [`crate::charts`]) |
//! | `GET /history.js` | – | the script that draws them, from the log files |
//! | `GET /log/index.json` | – | the log files and their sizes, for the script |
//! | `GET /log/`, `GET /log/YYYYMMDD.PB` | – | the SD card's log: an index, and each file |
//! | `GET /status` | yes | status: network, thermostat, zones |
//! | `GET/POST /settings` | yes | name, WiFi, thermostat, passwords |
//! | `GET /update` | yes | firmware upload page |
//! | `POST /api/update` | yes | firmware image body (as the thermostat; `?reboot=0` to stay up) |
//! | `GET /api/status` | – | JSON status |
//! | `POST /publish` | Bearer key | the thermostat's reading (see [`crate::publish`]) |
//! | `GET /schedule` | Bearer key | the power-downs, for the thermostat (see [`crate::powerdown`]) |
//! | `GET/POST /power-down` | yes | add and remove power-downs |
//!
//! "yes" accepts a session cookie or HTTP Basic (`admin`, for scripts such as `xtask http-ota`).
//! Until the admin password is set every page redirects to `/setup`.

use core::fmt::Write as _;

use embedded_io_async::{Read, Write};
use heapless::{String, Vec};
use thermostat_core::auth::{DEFAULT_ITERATIONS, PasswordHash, Sessions, TOKEN_LEN, wpa_psk};
use thermostat_core::codec::{base64, hex};
use thermostat_core::http::{self, BufWriter, Escape, HttpError, Json, Method, Request};
use thermostat_core::platform::Ota;
use thermostat_core::store::StoreError;
use thermostat_core::webkit::{
    self, Notice, error, notice, read_form, receive_update, redirect, respond,
};

extern crate alloc;

use crate::charts;
use crate::history::{self, Stamp};
use crate::powerdown::{self, PowerDown};
use crate::publish::{self, Published};
use crate::screen::{self, ScreenMode};
use crate::settings::{MIN_BRIGHTNESS, Settings, Target, target};
use crate::status::Status;
use crate::view::{self, Failure};

/// The only user name; the dashboard has one administrator.
pub const ADMIN_USER: &str = "admin";
/// Request buffer: head plus page.
pub const BUF_LEN: usize = http::MAX_HEAD + PAGE_LEN;
const PAGE_LEN: usize = 8 * 1024;
const MAX_FORM: usize = 2048;

/// A thermostat seen on the network (mDNS `_thermostat._tcp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    pub hostname: String<32>,
    pub address: [u8; 4],
}

/// What the status page and `/api/status` report.
#[derive(Debug, Clone, Default)]
pub struct DeviceStatus {
    pub uptime_s: u64,
    pub network: String<48>,
    /// The WiFi signal in dBm; `None` while not connected.
    pub rssi: Option<i32>,
    /// What the screen shows: the last reading published, or status read after a Boost (kept after
    /// a failure).
    pub shown: Option<Status>,
    pub failure: Option<Failure>,
    /// Readings published since the start, and the hostname of the thermostat that sent the last.
    pub published: u32,
    pub publisher: String<64>,
    pub heap_free: usize,
    /// Touch diagnostics: events read, failed reads, last event position (landscape x, y).
    pub touch_events: u32,
    pub touch_errors: u32,
    pub last_touch: Option<(u16, u16)>,
    /// Touch interrupts (TP_INT falling edges), and reads of the controller they led to.
    pub touch_interrupts: u32,
    pub touch_reads: u32,
    /// The SD card log: e.g. "SDHC 31.9 GB, 1440 readings logged", or why it isn't logging.
    pub sd: String<64>,
    /// Readings in the zones' two-hour plots.
    pub plot_readings: usize,
    /// The backlight now, in percent; 0 while the screen is off.
    pub backlight: u8,
    /// Internal RAM, a JSON object the firmware writes (`memory` in `/api/status`); empty for none.
    pub memory: String<512>,
}

/// What the web UI needs from the device.
pub trait Platform: Ota {
    fn settings(&self) -> Settings;
    fn save_settings(&mut self, s: &Settings) -> Result<(), StoreError>;
    fn sessions<R>(&mut self, f: impl FnOnce(&mut Sessions) -> R) -> R;
    fn random(&mut self, out: &mut [u8]);
    fn now_ms(&self) -> u64;
    fn status(&self) -> DeviceStatus;
    fn discovered(&self) -> Vec<Discovered, 8>;
    /// Restart soon (after the response has gone).
    fn request_reboot(&mut self);
    /// Log and show a reading the thermostat published; returns its number, the reply's `id`.
    fn publish(&mut self, reading: Published) -> u32;
    /// Now, from the thermostat's last reading, with its UTC offset; `None` before the first.
    fn now(&self) -> Option<Stamp>;
    /// The SD card's log files and their sizes, by name; empty without a card.
    fn log_files(&mut self) -> alloc::vec::Vec<(String<12>, u32)>;
    /// Up to `buf.len()` bytes of log file `name` from `offset` (0 at its end); `None` if it can't
    /// be read.
    fn log_read(&mut self, name: &str, offset: u32, buf: &mut [u8]) -> Option<usize>;
}

/// Serve one request on `sock`. `buf` must be [`BUF_LEN`] bytes.
pub async fn handle<S: Read + Write, P: Platform>(
    sock: &mut S,
    p: &mut P,
    buf: &mut [u8],
) -> Result<(), HttpError> {
    let (head_buf, page_buf) = buf.split_at_mut(http::MAX_HEAD);
    let (head_len, read) = http::read_head(sock, head_buf).await?;
    let (head, body_start) = head_buf.split_at_mut(head_len);
    let body_prefix = &body_start[..read - head_len];
    let Ok(req) = http::parse(head) else {
        return error(sock, page_buf, 400, "bad request").await;
    };
    let mut s = p.settings();
    let authed = authenticate(&req, p, &s);

    match (req.method, req.path) {
        (Method::Get, "/api/status") => {
            let st = p.status();
            let version = p.running_version();
            respond(sock, page_buf, 200, "application/json", &[], |w| {
                status_json(w, version, &s, &st)
            })
            .await
        }
        (Method::Get, "/schedule") => {
            if !publish::authorized(req.authorization, &s.publish_key) {
                return bad_key(sock, page_buf).await;
            }
            let now = p.now().map(|t| t.utc);
            if let Some(now) = now
                && powerdown::prune(&mut s.power_downs, now)
            {
                // Not kept if the flash write fails: they are pruned again next time.
                let _ = p.save_settings(&s);
            }
            let due = powerdown::due(&s.power_downs, now);
            let tz = s.tz();
            respond(sock, page_buf, 200, "application/json", &[], |w| {
                powerdown::schedule_json(w, &due, &tz)
            })
            .await
        }
        (Method::Post, "/publish") => {
            if !publish::authorized(req.authorization, &s.publish_key) {
                return bad_key(sock, page_buf).await;
            }
            if req.content_length > publish::MAX_BODY {
                return detail(sock, page_buf, 422, "body too long").await;
            }
            let body =
                read_form(sock, &req, body_prefix, &mut page_buf[..publish::MAX_BODY]).await?;
            match publish::parse(body.as_bytes()) {
                Ok(reading) => {
                    let id = p.publish(reading);
                    respond(sock, page_buf, 201, "application/json", &[], |w| {
                        write!(w, "{{\"id\":{id}}}")
                    })
                    .await
                }
                Err(why) => detail(sock, page_buf, 422, why).await,
            }
        }
        (_, "/setup") if s.is_provisioned() => redirect(sock, page_buf, "/", None).await,
        (Method::Get, "/setup") => {
            frame(sock, page_buf, "Setup", false, |w| setup_form(w, None)).await
        }
        (Method::Post, "/setup") => {
            let form = read_form(sock, &req, body_prefix, &mut page_buf[..MAX_FORM]).await?;
            let pass: String<64> = http::form_field(form, "password").unwrap_or_default();
            let pass2: String<64> = http::form_field(form, "password2").unwrap_or_default();
            if let Err(msg) = check_new_password(&pass, &pass2) {
                return frame(sock, page_buf, "Setup", false, |w| setup_form(w, Some(msg))).await;
            }
            s.admin_hash = Some(new_hash(p, &pass));
            if p.save_settings(&s).is_err() {
                return error(sock, page_buf, 500, "could not save settings").await;
            }
            let token = new_session(p);
            redirect(sock, page_buf, "/settings", Some(&token)).await
        }
        (_, path) if !s.is_provisioned() && !path.starts_with("/api/") => {
            redirect(sock, page_buf, "/setup", None).await
        }
        // Public; drawn in the browser from the log.
        (Method::Get, "/") => {
            let mut body = alloc::string::String::new();
            let _ = charts::history_page(&mut body, p.running_version());
            let nav = if authed { NAV } else { PUBLIC_NAV };
            send_page(sock, page_buf, "History", nav, &body).await
        }
        (Method::Get, "/history.js") => {
            // The page asks for it with the firmware version in the URL, so a year is safe.
            let mut head = BufWriter::new(page_buf);
            let _ = write!(
                head,
                "HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\nContent-Length: {}\r\n\
Connection: close\r\nCache-Control: max-age=31536000, immutable\r\n\r\n",
                charts::SCRIPT.len()
            );
            http::write_all(sock, head.as_bytes()).await?;
            http::write_all(sock, charts::SCRIPT.as_bytes()).await?;
            sock.flush().await.map_err(|_| HttpError::Io)
        }
        // The SD card's log, public as the history page is: an index, and each file.
        (Method::Get, "/log") => redirect(sock, page_buf, "/log/", None).await,
        (Method::Get, "/log/index.json") => {
            let files = p.log_files();
            respond(
                sock,
                page_buf,
                200,
                "application/json",
                &["Cache-Control: no-store"],
                |w| {
                    w.write_char('[')?;
                    let logs = files.iter().filter(|(n, _)| history::is_log_name(n));
                    for (i, (name, size)) in logs.enumerate() {
                        let sep = if i > 0 { "," } else { "" };
                        write!(w, "{sep}{{\"name\":\"{name}\",\"size\":{size}}}")?;
                    }
                    w.write_char(']')
                },
            )
            .await
        }
        (Method::Get, "/log/") => {
            let files = p.log_files();
            let card = p.status().sd;
            let mut body = alloc::string::String::new();
            let _ = log_index(&mut body, &files, &card);
            let nav = if authed { NAV } else { PUBLIC_NAV };
            send_page(sock, page_buf, "SD card", nav, &body).await
        }
        (Method::Get, path) if path.starts_with("/log/") => {
            let name = &path["/log/".len()..];
            let files = p.log_files();
            let found = history::is_log_name(name)
                .then(|| files.iter().find(|(n, _)| n.as_str() == name))
                .flatten();
            let Some(&(_, size)) = found else {
                return error(sock, page_buf, 404, "no such log file").await;
            };
            // Past days don't change; today's (the newest) grows each minute.
            let newest = files
                .iter()
                .rev()
                .find(|(n, _)| history::is_log_name(n))
                .is_some_and(|(n, _)| n.as_str() == name);
            send_log_file(sock, p, page_buf, name, size, newest).await
        }
        (Method::Get, "/login") => {
            frame(sock, page_buf, "Login", false, |w| login_form(w, None)).await
        }
        (Method::Post, "/login") => {
            let form = read_form(sock, &req, body_prefix, &mut page_buf[..MAX_FORM]).await?;
            let pass: String<64> = http::form_field(form, "password").unwrap_or_default();
            if s.admin_hash.as_ref().is_some_and(|h| h.verify(&pass)) {
                let token = new_session(p);
                redirect(sock, page_buf, "/status", Some(&token)).await
            } else {
                frame(sock, page_buf, "Login", false, |w| {
                    login_form(w, Some("Wrong password"))
                })
                .await
            }
        }
        _ if !authed => {
            if req.path.starts_with("/api/") {
                respond(
                    sock,
                    page_buf,
                    401,
                    "text/plain",
                    &["WWW-Authenticate: Basic realm=\"dashboard\""],
                    |w| w.write_str("unauthorized"),
                )
                .await
            } else {
                redirect(sock, page_buf, "/login", None).await
            }
        }
        (Method::Post, "/logout") => {
            if let Some(t) = req.cookie("session") {
                let mut token = [0u8; TOKEN_LEN];
                if hex::decode(t, &mut token).is_some() {
                    p.sessions(|s| s.remove(&token));
                }
            }
            redirect(sock, page_buf, "/login", Some("")).await
        }
        (Method::Get, "/status") => {
            let st = p.status();
            let version = p.running_version();
            frame(sock, page_buf, "Status", true, |w| {
                status_page(w, version, &s, &st)
            })
            .await
        }
        (Method::Get, "/settings") => {
            let found = p.discovered();
            frame(sock, page_buf, "Settings", true, |w| {
                settings_form(w, &s, &found, None)
            })
            .await
        }
        (Method::Post, "/settings") => {
            let form = read_form(sock, &req, body_prefix, &mut page_buf[..MAX_FORM]).await?;
            let before = s.clone();
            let result = apply_settings(p, &mut s, form);
            let found = p.discovered();
            let n = match result {
                Ok(()) => match p.save_settings(&s) {
                    Ok(()) => {
                        if network_changed(&before, &s) {
                            p.request_reboot();
                            Some(Notice::Ok(
                                "Saved. Restarting to join the network with the new settings.",
                            ))
                        } else {
                            Some(Notice::Ok("Saved."))
                        }
                    }
                    Err(_) => {
                        s = before;
                        Some(Notice::Err("Could not write the settings to flash."))
                    }
                },
                Err(msg) => {
                    s = before;
                    Some(Notice::Err(msg))
                }
            };
            frame(sock, page_buf, "Settings", true, |w| {
                settings_form(w, &s, &found, n)
            })
            .await
        }
        (Method::Get, "/power-down") => {
            let now = p.now();
            frame(sock, page_buf, "Power-downs", true, |w| {
                power_down_page(w, &s, now, None)
            })
            .await
        }
        (Method::Post, "/power-down") => {
            let form = read_form(sock, &req, body_prefix, &mut page_buf[..MAX_FORM]).await?;
            let now = p.now();
            let before = s.power_downs.clone();
            let n = match change_power_downs(&mut s, form, now.map(|t| t.utc)) {
                Ok(done) => match p.save_settings(&s) {
                    Ok(()) => Notice::Ok(done),
                    Err(_) => {
                        s.power_downs = before;
                        Notice::Err("Could not write the power-downs to flash.")
                    }
                },
                Err(msg) => Notice::Err(msg),
            };
            frame(sock, page_buf, "Power-downs", true, |w| {
                power_down_page(w, &s, now, Some(n))
            })
            .await
        }
        (Method::Get, "/update") => {
            let version = p.running_version();
            let mut v: String<32> = String::new();
            let _ = v.push_str(version);
            frame(sock, page_buf, "Firmware", true, |w| {
                webkit::update_page(w, &v)
            })
            .await
        }
        (Method::Post, "/api/update") => {
            let reboot = req.query_value("reboot") != Some("0");
            match receive_update(sock, p, &req, body_prefix, page_buf).await? {
                Ok(version) => {
                    if reboot {
                        p.request_reboot();
                    }
                    respond(sock, page_buf, 200, "application/json", &[], |w| {
                        write!(
                            w,
                            "{{\"ok\":true,\"version\":\"{}\",\"reboot\":{reboot}}}",
                            Json(&version)
                        )
                    })
                    .await
                }
                Err(msg) => {
                    respond(sock, page_buf, 400, "application/json", &[], |w| {
                        write!(w, "{{\"ok\":false,\"error\":\"{msg}\"}}")
                    })
                    .await
                }
            }
        }
        _ => error(sock, page_buf, 404, "not found").await,
    }
}

/// The 401 for a missing or wrong Bearer key.
async fn bad_key<S: Write>(sock: &mut S, buf: &mut [u8]) -> Result<(), HttpError> {
    respond(
        sock,
        buf,
        401,
        "application/json",
        &["WWW-Authenticate: Bearer"],
        |w| w.write_str("{\"detail\":\"Invalid or missing API key\"}"),
    )
    .await
}

/// A JSON error reply as FastAPI gives them: `{"detail":"..."}`. `msg` needs no JSON escaping.
async fn detail<S: Write>(
    sock: &mut S,
    buf: &mut [u8],
    status: u16,
    msg: &'static str,
) -> Result<(), HttpError> {
    respond(sock, buf, status, "application/json", &[], |w| {
        write!(w, "{{\"detail\":\"{msg}\"}}")
    })
    .await
}

async fn frame<S: Write>(
    sock: &mut S,
    buf: &mut [u8],
    title: &str,
    nav: bool,
    content: impl FnOnce(&mut BufWriter<'_>) -> core::fmt::Result,
) -> Result<(), HttpError> {
    webkit::page(sock, buf, "Dashboard", nav.then_some(NAV), title, content).await
}

const NAV: &str = "<nav><a href=/>History</a><a href=/log/>SD card</a><a href=/status>Status</a>\
<a href=/power-down>Power-downs</a><a href=/settings>Settings</a><a href=/update>Firmware</a>\
<form method=post action=/logout><button>Log out</button></form></nav>";
/// For the public pages without a login.
const PUBLIC_NAV: &str = "<nav><a href=/>History</a><a href=/log/>SD card</a>\
<a href=/login>Log in</a></nav>";

/// The SD card's log files, newest first, each a download link.
fn log_index(
    out: &mut alloc::string::String,
    files: &[(String<12>, u32)],
    card: &str,
) -> core::fmt::Result {
    write!(
        out,
        "<p>{}. One file a day, <code>LOG/YYYYMMDD.PB</code>: length-delimited protobuf \
<code>Sample</code>s (schema: <code>crates/dashboard-core/history.proto</code>).</p>",
        Escape(card)
    )?;
    let logs: alloc::vec::Vec<_> = files
        .iter()
        .filter(|(n, _)| history::is_log_name(n))
        .rev()
        .collect();
    if logs.is_empty() {
        return out.write_str("<p>No log files.</p>");
    }
    out.write_str("<table><tr><th>Day</th><th>File</th><th>Size</th></tr>")?;
    let mut total = 0u64;
    for (name, size) in logs {
        total += *size as u64;
        write!(
            out,
            "<tr><td>{}-{}-{}</td><td><a href=\"/log/{name}\" download>{name}</a></td>\
<td>{:.1} KB</td></tr>",
            &name[0..4],
            &name[4..6],
            &name[6..8],
            *size as f32 / 1000.0
        )?;
    }
    write!(out, "</table><p>{:.1} MB in all.</p>", total as f32 / 1e6)
}

/// A log file from the card, streamed a chunk at a time (each read is short, so the screen and
/// other connections carry on between them).
async fn send_log_file<S: Write, P: Platform>(
    sock: &mut S,
    p: &mut P,
    buf: &mut [u8],
    name: &str,
    size: u32,
    newest: bool,
) -> Result<(), HttpError> {
    const CHUNK: usize = 2048;
    let mut head = BufWriter::new(buf);
    let _ = write!(
        head,
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {size}\r\n\
Connection: close\r\nCache-Control: {}\r\n\r\n",
        if newest { "no-store" } else { "max-age=86400" }
    );
    http::write_all(sock, head.as_bytes()).await?;
    let mut offset = 0;
    while offset < size {
        let want = CHUNK.min((size - offset) as usize);
        let n = match p.log_read(name, offset, &mut buf[..want]) {
            Some(n) if n > 0 => n,
            // Cut short (the card failed mid-file): the client sees fewer bytes than promised.
            _ => break,
        };
        http::write_all(sock, &buf[..n]).await?;
        offset += n as u32;
    }
    sock.flush().await.map_err(|_| HttpError::Io)
}

/// A page in the shared frame, wider, for content too large for `buf` (the history's charts):
/// the head goes from `buf`, the page from the heap.
async fn send_page<S: Write>(
    sock: &mut S,
    buf: &mut [u8],
    title: &str,
    nav: &str,
    content: &str,
) -> Result<(), HttpError> {
    let mut page = alloc::string::String::new();
    let _ = write!(
        page,
        "<!doctype html><html><head><meta charset=utf-8>\
<meta name=viewport content=\"width=device-width,initial-scale=1\">\
<title>{title} · Dashboard</title><style>{}{}</style></head><body><header><b>Dashboard</b>{nav}\
</header><main class=wide><h1>{title}</h1>{content}</main></body></html>",
        webkit::CSS,
        charts::CSS
    );
    let mut head = BufWriter::new(buf);
    let _ = write!(
        head,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
Connection: close\r\nCache-Control: no-store\r\n\r\n",
        page.len()
    );
    http::write_all(sock, head.as_bytes()).await?;
    http::write_all(sock, page.as_bytes()).await?;
    sock.flush().await.map_err(|_| HttpError::Io)
}

/// Add a power-down (`start`, `end`: `datetime-local` values) or remove one (`remove=START-END`,
/// Unix seconds, so a list reloaded elsewhere meanwhile can't remove the wrong one). Returns what
/// was done.
fn change_power_downs(
    s: &mut Settings,
    form: &str,
    now: Option<u32>,
) -> Result<&'static str, &'static str> {
    if let Some(which) = http::form_value(form, "remove") {
        let (start, end) = which
            .split_once('-')
            .and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))
            .ok_or("Unknown power-down.")?;
        let at = s
            .power_downs
            .iter()
            .position(|p| *p == PowerDown { start, end })
            .ok_or("That power-down was already removed.")?;
        s.power_downs.remove(at);
        return Ok("Removed.");
    }
    let tz = s.tz();
    let field = |name: &str| http::form_field::<24>(form, name).unwrap_or_default();
    let (start, end) = (field("start"), field("end"));
    if start.is_empty() || end.is_empty() {
        return Err("Enter both a start and an end time.");
    }
    let (Some(start), Some(end)) = (
        powerdown::parse_local(&start, &tz),
        powerdown::parse_local(&end, &tz),
    ) else {
        return Err("Times are YYYY-MM-DDTHH:MM.");
    };
    if end <= start {
        return Err("End must be after start.");
    }
    if now.is_some_and(|now| end <= now) {
        return Err("That power-down has already ended.");
    }
    powerdown::add(&mut s.power_downs, PowerDown { start, end })?;
    Ok("Added.")
}

fn power_down_page(
    w: &mut BufWriter<'_>,
    s: &Settings,
    now: Option<Stamp>,
    n: Option<Notice>,
) -> core::fmt::Result {
    notice(w, n)?;
    let tz = s.tz();
    write!(
        w,
        "<p>The thermostat holds its output off during these. It fetches them from \
<code>/schedule</code> every 5 minutes with the publish API key: those not ended that start \
within 3 days, at most {}. Times are in <code>{}</code> (Settings)",
        powerdown::REPLY_MAX,
        Escape(&s.timezone)
    )?;
    match now {
        Some(t) => write!(w, ", now {}.</p>", powerdown::local_text(t.utc, &tz))?,
        None => w.write_str("; the time is not known until the thermostat publishes.</p>")?,
    }
    if let Some(t) = now
        && tz.offset_at(t.utc as i64).0 != t.offset_min as i32 * 60
    {
        w.write_str(
            "<p class=err>The thermostat's readings are in a different time zone from this \
setting: set the time zone under Settings as on the thermostat.</p>",
        )?;
    }
    if s.power_downs.is_empty() {
        w.write_str("<p>No power-downs scheduled.</p>")?;
    } else {
        w.write_str("<table>")?;
        for p in &s.power_downs {
            let state = match now.map(|t| t.utc) {
                Some(now) if p.end < now => " (ended)",
                Some(now) if p.start <= now => " (now)",
                _ => "",
            };
            write!(
                w,
                "<tr><td>{} → {}{state}</td><td><form method=post action=/power-down class=b>\
<input type=hidden name=remove value={}-{}><button>Remove</button></form></td></tr>",
                powerdown::local_text(p.start, &tz),
                powerdown::local_text(p.end, &tz),
                p.start,
                p.end
            )?;
        }
        w.write_str("</table>")?;
    }
    if s.power_downs.len() < powerdown::MAX {
        let mut min: String<24> = String::new();
        if let Some(t) = now {
            let _ = write!(min, " min={}", powerdown::local_input(t.utc, &tz));
        }
        write!(
            w,
            "<form method=post action=/power-down><fieldset><legend>Add</legend>\
<label>Start<input type=datetime-local name=start{min} required></label>\
<label>End<input type=datetime-local name=end{min} required></label>\
<button>Add</button></fieldset></form>"
        )?;
    } else {
        write!(
            w,
            "<p>{} power-downs is the most kept: remove one to add another.</p>",
            powerdown::MAX
        )?;
    }
    Ok(())
}

fn authenticate<P: Platform>(req: &Request<'_>, p: &mut P, s: &Settings) -> bool {
    let now = p.now_ms();
    if let Some(t) = req.cookie("session") {
        let mut token = [0u8; TOKEN_LEN];
        if hex::decode(t, &mut token).is_some() && p.sessions(|ss| ss.validate(&token, now)) {
            return true;
        }
    }
    if let Some(b) = req.authorization.and_then(|a| a.strip_prefix("Basic ")) {
        let mut raw = [0u8; 100];
        if let Some(n) = base64::decode(b.trim(), &mut raw)
            && let Some((user, pass)) = core::str::from_utf8(&raw[..n])
                .ok()
                .and_then(|x| x.split_once(':'))
        {
            return user == ADMIN_USER && s.admin_hash.as_ref().is_some_and(|h| h.verify(pass));
        }
    }
    false
}

fn new_session<P: Platform>(p: &mut P) -> String<32> {
    let mut token = [0u8; TOKEN_LEN];
    p.random(&mut token);
    let now = p.now_ms();
    p.sessions(|s| s.create(token, now));
    hex::encode(&token)
}

fn new_hash<P: Platform>(p: &mut P, pass: &str) -> PasswordHash {
    let mut salt = [0u8; 16];
    p.random(&mut salt);
    PasswordHash::new(pass, salt, DEFAULT_ITERATIONS)
}

fn check_new_password(pass: &str, pass2: &str) -> Result<(), &'static str> {
    if pass.len() < 8 {
        Err("Password must be at least 8 characters.")
    } else if pass != pass2 {
        Err("Passwords do not match.")
    } else {
        Ok(())
    }
}

/// Settings that only take effect on the next start (WiFi and the mDNS/DHCP name).
fn network_changed(a: &Settings, b: &Settings) -> bool {
    a.hostname != b.hostname || a.wifi_ssid != b.wifi_ssid || a.wifi_psk != b.wifi_psk
}

/// Apply the settings form to `s`. Empty password fields keep the stored value.
fn apply_settings<P: Platform>(
    p: &mut P,
    s: &mut Settings,
    form: &str,
) -> Result<(), &'static str> {
    let field = |name: &str| http::form_field::<64>(form, name).ok_or("A field is too long.");
    let hostname = field("hostname")?;
    let host = hostname.as_str();
    if host.is_empty()
        || host.len() > 32
        || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || host.starts_with('-')
    {
        return Err("The name may use letters, digits and '-' (at most 32).");
    }
    s.hostname = String::try_from(host).map_err(|_| "Name too long.")?;

    let ssid = field("ssid")?;
    let wifi_password = field("wifi_password")?;
    if ssid.len() > 32 {
        return Err("The WiFi network name is at most 32 characters.");
    }
    if !wifi_password.is_empty() {
        if wifi_password.len() < 8 {
            return Err("WiFi passwords are 8 to 63 characters.");
        }
        s.wifi_psk = Some(wpa_psk(&wifi_password, &ssid));
    } else if ssid.as_str() != s.wifi_ssid.as_str() && !ssid.is_empty() {
        return Err("Enter the password for the new WiFi network.");
    }
    if ssid.is_empty() {
        s.wifi_psk = None;
    }
    s.wifi_ssid = String::try_from(ssid.as_str()).map_err(|_| "WiFi name too long.")?;

    let thermostat = field("thermostat")?;
    if !thermostat.is_empty() && target(&thermostat).is_none() {
        return Err("Thermostat: give its name (e.g. thermostat) or address (e.g. 192.168.1.20).");
    }
    s.thermostat = thermostat;
    let tp = field("thermostat_password")?;
    if http::form_value(form, "clear_thermostat_password").is_some() {
        s.thermostat_password = String::new();
    } else if !tp.is_empty() {
        s.thermostat_password = tp;
    }
    let key = field("publish_key")?;
    if http::form_value(form, "clear_publish_key").is_some() {
        s.publish_key = String::new();
    } else if !key.is_empty() {
        if !thermostat_core::remote::valid_key(&key) {
            return Err("Publish API key: printable characters without spaces.");
        }
        s.publish_key = key;
    }
    let tz = http::form_field::<48>(form, "timezone")
        .ok_or("The time zone is at most 48 characters.")?;
    if !tz.is_empty() {
        if thermostat_core::clock::TimeZone::parse(&tz).is_err() {
            return Err("Time zone: a POSIX TZ string, e.g. GMT0BST,M3.5.0/1,M10.5.0 or UTC0.");
        }
        s.timezone = tz;
    }

    apply_screen(s, form)?;

    let new_pass = field("new_password")?;
    if !new_pass.is_empty() {
        check_new_password(&new_pass, &field("new_password2")?)?;
        s.admin_hash = Some(new_hash(p, &new_pass));
        p.sessions(|ss| ss.clear());
    }
    Ok(())
}

/// The Screen part of the settings form (left as they are if the form has no Screen section).
fn apply_screen(s: &mut Settings, form: &str) -> Result<(), &'static str> {
    let field = |name: &str| http::form_field::<16>(form, name).ok_or("A field is too long.");
    let mode = field("screen_mode")?;
    if mode.is_empty() {
        return Ok(());
    }
    s.dark = http::form_value(form, "dark").is_some();
    let brightness = field("brightness")?;
    s.brightness = match brightness.parse::<u8>() {
        Ok(b @ MIN_BRIGHTNESS..=100) => b,
        _ => return Err("Brightness is 5 to 100 %."),
    };
    s.screen = match mode.as_str() {
        "on" => ScreenMode::AlwaysOn,
        "tap" => ScreenMode::TapToWake,
        "schedule" => {
            let on = screen::parse_hh_mm(&field("screen_on")?);
            let off = screen::parse_hh_mm(&field("screen_off")?);
            match (on, off) {
                (Some(on), Some(off)) => ScreenMode::Scheduled { on, off },
                _ => return Err("Screen on and off times are HH:MM."),
            }
        }
        _ => return Err("Unknown screen mode."),
    };
    Ok(())
}

fn screen_fieldset(w: &mut BufWriter<'_>, s: &Settings) -> core::fmt::Result {
    let (on, off) = match s.screen {
        ScreenMode::Scheduled { on, off } => (on, off),
        _ => (7 * 60, 23 * 60),
    };
    let selected = |m: &ScreenMode| {
        if core::mem::discriminant(m) == core::mem::discriminant(&s.screen) {
            " selected"
        } else {
            ""
        }
    };
    write!(
        w,
        "<fieldset><legend>Screen</legend>\
<label><input type=checkbox name=dark{}> Dark mode</label>\
<label>Brightness (%)<input type=number name=brightness min={MIN_BRIGHTNESS} max=100 step=5 value={}></label>\
<label>Normally<select name=screen_mode>\
<option value=on{}>On</option>\
<option value=tap{}>Off: a tap wakes it for 30 s</option>\
<option value=schedule{}>On between the times below, otherwise off until tapped</option>\
</select></label>\
<label>On from<input type=time name=screen_on value=\"{:02}:{:02}\"></label>\
<label>Off from<input type=time name=screen_off value=\"{:02}:{:02}\"></label>\
<p><small>Times are the thermostat's local time.</small></p></fieldset>",
        if s.dark { " checked" } else { "" },
        s.brightness,
        selected(&ScreenMode::AlwaysOn),
        selected(&ScreenMode::TapToWake),
        selected(&ScreenMode::Scheduled { on: 0, off: 0 }),
        on / 60,
        on % 60,
        off / 60,
        off % 60,
    )
}

fn setup_form(w: &mut BufWriter<'_>, err: Option<&'static str>) -> core::fmt::Result {
    notice(w, err.map(Notice::Err))?;
    w.write_str(
        "<p>Choose the administrator password for this dashboard (user name <code>admin</code>).</p>\
<form method=post action=/setup><label>Password<input type=password name=password minlength=8 required autofocus></label>\
<label>Repeat password<input type=password name=password2 minlength=8 required></label><button>Save</button></form>",
    )
}

fn login_form(w: &mut BufWriter<'_>, err: Option<&'static str>) -> core::fmt::Result {
    notice(w, err.map(Notice::Err))?;
    w.write_str(
        "<form method=post action=/login><label>Password<input type=password name=password required autofocus></label>\
<button>Log in</button></form>",
    )
}

fn settings_form(
    w: &mut BufWriter<'_>,
    s: &Settings,
    found: &[Discovered],
    n: Option<Notice>,
) -> core::fmt::Result {
    notice(w, n)?;
    write!(
        w,
        "<form method=post action=/settings><fieldset><legend>Network</legend>\
<label>Name (<code>name.local</code>)<input name=hostname value=\"{}\" maxlength=32 required></label>\
<label>WiFi network<input name=ssid value=\"{}\" maxlength=32></label>\
<label>WiFi password (leave empty to keep)<input type=password name=wifi_password maxlength=63 autocomplete=new-password></label>\
</fieldset><fieldset><legend>Thermostat</legend>\
<label>Name or address<input name=thermostat value=\"{}\" maxlength=64 list=found placeholder=thermostat></label><datalist id=found>",
        Escape(&s.hostname),
        Escape(&s.wifi_ssid),
        Escape(&s.thermostat)
    )?;
    for d in found {
        write!(w, "<option value=\"{}\">", Escape(&d.hostname))?;
    }
    w.write_str("</datalist>")?;
    if found.is_empty() {
        w.write_str("<p><small>No thermostats found on the network yet.</small></p>")?;
    } else {
        w.write_str("<p><small>Found: ")?;
        for (i, d) in found.iter().enumerate() {
            let [a, b, c, e] = d.address;
            write!(
                w,
                "{}{} ({a}.{b}.{c}.{e})",
                if i > 0 { ", " } else { "" },
                Escape(&d.hostname)
            )?;
        }
        w.write_str("</small></p>")?;
    }
    write!(
        w,
        "<label>Thermostat admin password, for Boost ({}; leave empty to keep)\
<input type=password name=thermostat_password maxlength=64 autocomplete=off></label>\
<label><input type=checkbox name=clear_thermostat_password> Remove it</label>\
<label>Publish API key ({}; leave empty to keep)\
<input type=password name=publish_key maxlength=64 autocomplete=new-password></label>\
<label><input type=checkbox name=clear_publish_key> Remove it</label>\
<p><small>The thermostat sends its readings here: on its settings page under Home server, give \
this dashboard's IP address, publish path <code>/publish</code>, schedule path \
<code>/schedule</code> and this key.</small></p>\
<label>Time zone, for power-downs (POSIX TZ, as on the thermostat)\
<input name=timezone value=\"{}\" maxlength=48 placeholder=GMT0BST,M3.5.0/1,M10.5.0></label></fieldset>",
        if s.thermostat_password.is_empty() {
            "not set"
        } else {
            "set"
        },
        if s.publish_key.is_empty() {
            "not set: readings are refused"
        } else {
            "set"
        },
        Escape(&s.timezone)
    )?;
    screen_fieldset(w, s)?;
    w.write_str(
        "<fieldset><legend>Dashboard admin password</legend>\
<label>New password (leave empty to keep)<input type=password name=new_password minlength=8 autocomplete=new-password></label>\
<label>Repeat new password<input type=password name=new_password2 autocomplete=new-password></label></fieldset>\
<button>Save</button></form>",
    )
}

fn status_page(
    w: &mut BufWriter<'_>,
    version: &str,
    s: &Settings,
    st: &DeviceStatus,
) -> core::fmt::Result {
    write!(
        w,
        "<table><tr><td>Firmware</td><td>{}</td></tr><tr><td>Network</td><td>{}{}</td></tr>\
<tr><td>Up</td><td>{} min</td></tr><tr><td>Screen</td><td>{}</td></tr>\
<tr><td>SD card</td><td>{}</td></tr><tr><td>Thermostat</td><td>{}</td></tr></table>",
        Escape(version),
        Escape(&st.network),
        Rssi(st.rssi),
        st.uptime_s / 60,
        ScreenState(st.backlight),
        Escape(&st.sd),
        match view::thermostat_name(&s.thermostat, &st.publisher) {
            Some(host) => view::status_line(host, st.shown.as_ref(), st.failure),
            None => String::<128>::try_from("no readings yet: see Publish API key under Settings")
                .unwrap_or_default(),
        }
    )?;
    write!(w, "<p>{} readings published since the start.", st.published)?;
    if s.thermostat.is_empty() {
        w.write_str(" Boost needs the thermostat's name or address under Settings.")?;
    }
    w.write_str("</p>")?;
    if let Some(shown) = &st.shown {
        w.write_str("<table>")?;
        for z in &shown.zones {
            write!(
                w,
                "<tr><td><b>{}</b></td><td>{}</td><td>set {}</td><td>{}</td></tr>",
                Escape(&z.name),
                view::temperature_text(z.temperature),
                view::temperature_text(z.setpoint),
                view::state_text(z)
            )?;
        }
        w.write_str("</table>")?;
    }
    Ok(())
}

/// `, signal -62 dBm`, or nothing while not connected.
struct Rssi(Option<i32>);

impl core::fmt::Display for Rssi {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Some(r) => write!(f, ", signal {r} dBm"),
            None => Ok(()),
        }
    }
}

struct ScreenState(u8);

impl core::fmt::Display for ScreenState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            0 => f.write_str("off"),
            b => write!(f, "on, {b} %"),
        }
    }
}

fn status_json(
    w: &mut BufWriter<'_>,
    version: &str,
    s: &Settings,
    st: &DeviceStatus,
) -> core::fmt::Result {
    write!(
        w,
        "{{\"version\":\"{}\",\"uptime_s\":{},\"provisioned\":{},\"network\":\"{}\",\"rssi\":",
        Json(version),
        st.uptime_s,
        s.is_provisioned(),
        Json(&st.network),
    )?;
    match st.rssi {
        Some(r) => write!(w, "{r}")?,
        None => w.write_str("null")?,
    }
    write!(
        w,
        ",\"thermostat\":\"{}\",\"updated\":",
        Json(&s.thermostat)
    )?;
    match st.shown.as_ref().and_then(|x| x.local_hh_mm()) {
        Some(t) => write!(w, "\"{t}\"")?,
        None => w.write_str("null")?,
    }
    w.write_str(",\"error\":")?;
    match st.failure {
        Some(Failure::Unreachable) => w.write_str("\"unreachable\"")?,
        Some(Failure::Http(code)) => write!(w, "\"http {code}\"")?,
        Some(Failure::BadStatus) => w.write_str("\"bad status\"")?,
        Some(Failure::NoReadings) => w.write_str("\"no readings\"")?,
        None => w.write_str("null")?,
    }
    let zones = st.shown.as_ref().map_or(0, |x| x.zones.len());
    write!(
        w,
        ",\"zones\":{zones},\"published\":{},\"publisher\":\"{}\",\"heap_free\":{},\"sd\":\"{}\",\
\"plot_readings\":{},\"backlight\":{},\
\"touch\":{{\"interrupts\":{},\"reads\":{},\"events\":{},\"errors\":{},\"last\":",
        st.published,
        Json(&st.publisher),
        st.heap_free,
        Json(&st.sd),
        st.plot_readings,
        st.backlight,
        st.touch_interrupts,
        st.touch_reads,
        st.touch_events,
        st.touch_errors
    )?;
    match st.last_touch {
        Some((x, y)) => write!(w, "[{x},{y}]}}")?,
        None => w.write_str("null}")?,
    }
    if !st.memory.is_empty() {
        write!(w, ",\"memory\":{}", st.memory)?;
    }
    w.write_char('}')
}

/// Where a status request goes: resolved from the `thermostat` setting and mDNS discoveries.
pub fn resolve(setting: &str, found: &[Discovered]) -> Option<([u8; 4], u16)> {
    match target(setting)? {
        Target::Address(a, port) => Some((a, port)),
        Target::Mdns(name) => found
            .iter()
            .find(|d| d.hostname.as_str().eq_ignore_ascii_case(name))
            .map(|d| (d.address, 80)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String as StdString;
    use std::vec::Vec as StdVec;
    use thermostat_core::platform::OtaError;

    struct Sock {
        input: StdVec<u8>,
        pos: usize,
        output: StdVec<u8>,
    }

    impl Sock {
        fn new(req: &str) -> Self {
            Self {
                input: req.as_bytes().to_vec(),
                pos: 0,
                output: StdVec::new(),
            }
        }
    }

    impl embedded_io_async::ErrorType for Sock {
        type Error = core::convert::Infallible;
    }
    impl Read for Sock {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let n = buf.len().min(self.input.len() - self.pos).min(7); // small reads, like TCP
            buf[..n].copy_from_slice(&self.input[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }
    impl Write for Sock {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }
        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct Fake {
        settings: Settings,
        saves: usize,
        sessions: Sessions,
        reboot: bool,
        found: Vec<Discovered, 8>,
        image: StdVec<u8>,
        ota_len: u32,
        status: DeviceStatus,
        published: StdVec<Published>,
        now: Option<Stamp>,
        /// SD card log files, by name.
        logs: StdVec<(&'static str, StdVec<u8>)>,
    }

    impl Ota for Fake {
        fn running_version(&self) -> &str {
            "0.1.0@dashboard"
        }
        fn ota_begin(&mut self, len: u32) -> Result<(), OtaError> {
            self.ota_len = len;
            self.image.clear();
            Ok(())
        }
        fn ota_write(&mut self, offset: u32, data: &[u8]) -> Result<(), OtaError> {
            if offset as usize != self.image.len() {
                return Err(OtaError::Sequence);
            }
            self.image.extend_from_slice(data);
            Ok(())
        }
        fn ota_finish(&mut self) -> Result<heapless::String<32>, OtaError> {
            if self.image.starts_with(b"good") {
                Ok(heapless::String::try_from("0.2.0@dashboard").unwrap())
            } else {
                Err(OtaError::Invalid)
            }
        }
        fn ota_abort(&mut self) {}
    }

    impl Platform for Fake {
        fn settings(&self) -> Settings {
            self.settings.clone()
        }
        fn save_settings(&mut self, s: &Settings) -> Result<(), StoreError> {
            self.settings = s.clone();
            self.saves += 1;
            Ok(())
        }
        fn sessions<R>(&mut self, f: impl FnOnce(&mut Sessions) -> R) -> R {
            f(&mut self.sessions)
        }
        fn random(&mut self, out: &mut [u8]) {
            out.fill(0x42);
        }
        fn now_ms(&self) -> u64 {
            1000
        }
        fn status(&self) -> DeviceStatus {
            self.status.clone()
        }
        fn discovered(&self) -> Vec<Discovered, 8> {
            self.found.clone()
        }
        fn request_reboot(&mut self) {
            self.reboot = true;
        }
        fn publish(&mut self, reading: Published) -> u32 {
            self.published.push(reading);
            self.published.len() as u32
        }
        fn now(&self) -> Option<Stamp> {
            self.now
        }
        fn log_files(&mut self) -> alloc::vec::Vec<(String<12>, u32)> {
            self.logs
                .iter()
                .map(|(n, b)| (String::try_from(*n).unwrap(), b.len() as u32))
                .collect()
        }
        fn log_read(&mut self, name: &str, offset: u32, buf: &mut [u8]) -> Option<usize> {
            let (_, bytes) = self.logs.iter().find(|(n, _)| *n == name)?;
            let rest = bytes.get(offset as usize..)?;
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            Some(n)
        }
    }

    fn stamp(text: &str) -> Stamp {
        Stamp::parse(text).unwrap()
    }

    fn body(out: &str) -> &str {
        out.split("\r\n\r\n").nth(1).unwrap()
    }

    #[test]
    fn schedule_for_the_thermostat() {
        let mut p = provisioned();
        let get = |auth: &str| std::format!("GET /schedule HTTP/1.0\r\n{auth}\r\n");
        // No key set, or the wrong one: refused, and nothing pruned.
        p.settings.power_downs =
            powerdown::PowerDowns::from_slice(&[PowerDown { start: 1, end: 2 }]).unwrap();
        p.now = Some(stamp("2026-12-02T12:00:00Z"));
        assert!(run(&mut p, &get(BEARER)).starts_with("HTTP/1.1 401"));
        p.settings.publish_key = String::try_from("s3cret-key").unwrap();
        assert!(
            run(&mut p, &get("Authorization: Bearer nope\r\n"))
                .ends_with("Invalid or missing API key\"}")
        );
        assert_eq!((p.settings.power_downs.len(), p.saves), (1, 0));

        let now = p.now.unwrap().utc;
        p.settings.timezone = String::try_from("GMT0BST,M3.5.0/1,M10.5.0").unwrap();
        for (start, end) in [(now + 3600, now + 7200), (now - 600, now + 600)] {
            powerdown::add(&mut p.settings.power_downs, PowerDown { start, end }).unwrap();
        }
        let out = run(&mut p, &get(BEARER));
        assert!(
            out.starts_with("HTTP/1.1 200 OK\r\nContent-Type: application/json"),
            "{out}"
        );
        assert_eq!(
            body(&out),
            r#"[{"start":"2026-12-02T11:50:00+00:00","end":"2026-12-02T12:10:00+00:00"},{"start":"2026-12-02T13:00:00+00:00","end":"2026-12-02T14:00:00+00:00"}]"#
        );
        // The ended one was pruned and saved; nothing to prune next time, so no save.
        assert_eq!((p.settings.power_downs.len(), p.saves), (2, 1));
        run(&mut p, &get(BEARER));
        assert_eq!(p.saves, 1);
        // Without a time yet (no reading since the start): the earliest, unpruned.
        p.now = None;
        assert!(
            body(&run(&mut p, &get(BEARER)))
                .starts_with(r#"[{"start":"2026-12-02T11:50:00+00:00""#)
        );
        p.settings.power_downs.clear();
        assert_eq!(body(&run(&mut p, &get(BEARER))), "[]");
    }

    #[test]
    fn power_down_page() {
        let mut p = provisioned();
        p.settings.timezone = String::try_from("GMT0BST,M3.5.0/1,M10.5.0").unwrap();
        assert!(run(&mut p, "GET /power-down HTTP/1.1\r\n\r\n").contains("Location: /login"));
        let page = run(
            &mut p,
            &std::format!("GET /power-down HTTP/1.1\r\n{BASIC}\r\n"),
        );
        assert!(page.contains("No power-downs scheduled.") && page.contains("not known until"));
        assert!(
            page.contains("name=start required>"),
            "no min without the time"
        );

        p.now = Some(stamp("2026-06-30T12:00:00+01:00"));
        let add = |start: &str, end: &str| {
            post(
                "/power-down",
                &std::format!("start={start}&end={end}"),
                BASIC,
            )
        };
        let out = run(&mut p, &add("2026-07-01T09%3A00", "2026-07-01T13%3A30"));
        assert!(out.contains("<p class=ok>Added.</p>"), "{out}");
        assert!(out.contains("2026-07-01 09:00 → 2026-07-01 13:30</td>"));
        assert!(out.contains("name=start min=2026-06-30T12:00 required>"));
        // BST: 09:00 local is 08:00 UTC.
        let added = p.settings.power_downs[0];
        assert_eq!(added.start, stamp("2026-07-01T08:00:00Z").utc);
        assert_eq!(p.saves, 1);

        for (start, end, msg) in [
            ("", "2026-07-01T10%3A00", "Enter both"),
            (
                "2026-07-01T10%3A00",
                "2026-07-01T09%3A00",
                "End must be after start",
            ),
            ("2026-06-29T10%3A00", "2026-06-29T11%3A00", "already ended"),
            ("2026-07-01", "2026-07-02", "YYYY-MM-DDTHH:MM"),
        ] {
            assert!(run(&mut p, &add(start, end)).contains(msg), "{msg}");
        }
        assert_eq!((p.settings.power_downs.len(), p.saves), (1, 1));

        // Shown as in progress, then removed.
        p.now = Some(stamp("2026-07-01T10:00:00+01:00"));
        let page = run(
            &mut p,
            &std::format!("GET /power-down HTTP/1.1\r\n{BASIC}\r\n"),
        );
        assert!(page.contains("13:30 (now)</td>"));
        let remove = std::format!("remove={}-{}", added.start, added.end);
        assert!(run(&mut p, &post("/power-down", &remove, BASIC)).contains("Removed."));
        assert!(p.settings.power_downs.is_empty());
        assert!(run(&mut p, &post("/power-down", &remove, BASIC)).contains("already removed"));

        // A time zone that disagrees with the readings is pointed out.
        p.settings.timezone = String::try_from("UTC0").unwrap();
        let page = run(
            &mut p,
            &std::format!("GET /power-down HTTP/1.1\r\n{BASIC}\r\n"),
        );
        assert!(page.contains("different time zone"));
    }

    #[test]
    fn time_zone_setting() {
        let mut p = provisioned();
        let base = "hostname=dashboard&ssid=&thermostat=";
        let out = run(
            &mut p,
            &post("/settings", &std::format!("{base}&timezone=nowhere"), BASIC),
        );
        assert!(out.contains("a POSIX TZ string"));
        assert_eq!(p.settings.timezone, "UTC0");
        run(
            &mut p,
            &post(
                "/settings",
                &std::format!("{base}&timezone=GMT0BST%2CM3.5.0%2F1%2CM10.5.0"),
                BASIC,
            ),
        );
        assert_eq!(p.settings.timezone, "GMT0BST,M3.5.0/1,M10.5.0");
        let page = run(&mut p, &post("/settings", base, BASIC));
        assert!(page.contains("name=timezone value=\"GMT0BST,M3.5.0/1,M10.5.0\""));
        assert!(page.ends_with("</html>"), "page cut short");
    }

    fn run(p: &mut Fake, req: &str) -> StdString {
        StdString::from_utf8_lossy(&run_raw(p, req)).into_owned()
    }

    /// The response's bytes, for binary bodies.
    fn run_raw(p: &mut Fake, req: &str) -> StdVec<u8> {
        let mut sock = Sock::new(req);
        let mut buf = std::vec![0u8; BUF_LEN];
        futures_executor::block_on(handle(&mut sock, p, &mut buf)).unwrap();
        sock.output
    }

    fn post(path: &str, body: &str, extra: &str) -> StdString {
        std::format!(
            "POST {path} HTTP/1.1\r\nContent-Length: {}\r\nContent-Type: application/x-www-form-urlencoded\r\n{extra}\r\n{body}",
            body.len()
        )
    }

    const BASIC: &str = "Authorization: Basic YWRtaW46cGFzc3dvcmQx\r\n"; // admin:password1

    fn provisioned() -> Fake {
        let mut p = Fake::default();
        p.settings.admin_hash = Some(PasswordHash::new("password1", [1; 16], 10));
        p
    }

    #[test]
    fn first_boot_goes_to_setup_and_sets_the_password() {
        let mut p = Fake::default();
        assert!(run(&mut p, "GET / HTTP/1.1\r\n\r\n").contains("Location: /setup"));
        let out = run(
            &mut p,
            &post("/setup", "password=short&password2=short", ""),
        );
        assert!(out.contains("at least 8 characters") && p.saves == 0);
        let out = run(
            &mut p,
            &post("/setup", "password=password1&password2=password1", ""),
        );
        assert!(out.contains("Location: /settings") && out.contains("Set-Cookie: session="));
        assert!(p.settings.admin_hash.as_ref().unwrap().verify("password1"));
        // Setup is closed once done.
        assert!(run(&mut p, "GET /setup HTTP/1.1\r\n\r\n").contains("Location: /"));
    }

    #[test]
    fn login_and_basic_auth() {
        let mut p = provisioned();
        assert!(run(&mut p, "GET /settings HTTP/1.1\r\n\r\n").contains("Location: /login"));
        assert!(run(&mut p, "GET /api/update HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 401"));
        assert!(run(&mut p, &post("/login", "password=wrong", "")).contains("Wrong password"));
        let out = run(&mut p, &post("/login", "password=password1", ""));
        let cookie = out
            .split("session=")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let page = run(
            &mut p,
            &std::format!("GET /settings HTTP/1.1\r\nCookie: session={cookie}\r\n\r\n"),
        );
        assert!(page.starts_with("HTTP/1.1 200") && page.contains("<legend>Thermostat</legend>"));
        assert!(
            run(&mut p, &std::format!("GET /status HTTP/1.1\r\n{BASIC}\r\n"))
                .starts_with("HTTP/1.1 200")
        );
    }

    #[test]
    fn history_page_is_public() {
        let mut p = provisioned();
        let page = run(&mut p, "GET / HTTP/1.1\r\n\r\n");
        assert!(page.starts_with("HTTP/1.1 200 OK"), "{page}");
        assert!(page.contains("<h1>History</h1><h2>Last 24 hours</h2>"));
        assert!(page.contains("<script src=\"/history.js?v=0.1.0@dashboard\" defer>"));
        assert!(page.contains("<a href=/login>Log in</a>") && !page.contains("/settings"));
        let len: usize = page
            .split("Content-Length: ")
            .nth(1)
            .and_then(|s| s.split("\r\n").next())
            .and_then(|s| s.parse().ok())
            .unwrap();
        assert_eq!(len, page.split("\r\n\r\n").nth(1).unwrap().len());
        // Logged in: the full navigation; the status page still needs it.
        let page = run(&mut p, &std::format!("GET / HTTP/1.1\r\n{BASIC}\r\n"));
        assert!(page.contains("<a href=/status>Status</a>") && page.contains("Log out"));
        assert!(run(&mut p, "GET /status HTTP/1.1\r\n\r\n").contains("Location: /login"));
        // The script, cacheable (its URL changes with the firmware).
        let js = run(&mut p, "GET /history.js?v=0.1.0@dashboard HTTP/1.1\r\n\r\n");
        assert!(js.contains("Content-Type: text/javascript") && js.contains("immutable"));
        assert!(js.ends_with(charts::SCRIPT));
    }

    #[test]
    fn log_files_are_public() {
        let mut p = provisioned();
        p.status.sd = String::try_from("SDSC v1 0.5 GB, 3 readings logged").unwrap();
        let today: StdVec<u8> = (0..5000u32).map(|i| i as u8).collect();
        p.logs = std::vec![
            ("20261210.PB", std::vec![1, 2, 3]),
            ("20261211.PB", today.clone()),
            ("NOTES.TXT", std::vec![9]),
        ];
        let index = run(&mut p, "GET /log/ HTTP/1.1\r\n\r\n");
        assert!(index.starts_with("HTTP/1.1 200"), "{index}");
        assert!(index.contains("SDSC v1 0.5 GB"));
        // Newest first; only log files.
        let a = index.find("/log/20261211.PB").unwrap();
        let b = index.find("/log/20261210.PB").unwrap();
        assert!(a < b && !index.contains("NOTES"));
        assert!(index.contains("<td>2026-12-11</td>") && index.contains("<td>5.0 KB</td>"));
        assert!(run(&mut p, "GET /log HTTP/1.1\r\n\r\n").contains("Location: /log/"));
        // The list the history page's script reads: log files only, by name.
        let json = run(&mut p, "GET /log/index.json HTTP/1.1\r\n\r\n");
        assert!(
            json.ends_with(
                r#"[{"name":"20261210.PB","size":3},{"name":"20261211.PB","size":5000}]"#
            )
        );

        // Streamed whole (more than one chunk); today's isn't cached, a past day's is.
        let file = run_raw(&mut p, "GET /log/20261211.PB HTTP/1.1\r\n\r\n");
        let end = file.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = StdString::from_utf8_lossy(&file[..end]);
        assert!(
            head.contains("Content-Length: 5000") && head.contains("no-store"),
            "{head}"
        );
        assert_eq!(&file[end + 4..], &today[..]);
        let past = run(&mut p, "GET /log/20261210.PB HTTP/1.1\r\n\r\n");
        assert!(past.contains("max-age=86400") && past.ends_with("\u{1}\u{2}\u{3}"));
        for missing in ["/log/20261209.PB", "/log/NOTES.TXT", "/log/..%2Fsettings"] {
            let out = run(&mut p, &std::format!("GET {missing} HTTP/1.1\r\n\r\n"));
            assert!(out.starts_with("HTTP/1.1 404"), "{missing}");
        }
    }

    #[test]
    fn settings_save_thermostat_and_keep_passwords() {
        let mut p = provisioned();
        p.settings.wifi_ssid = String::try_from("Engi").unwrap();
        p.settings.wifi_psk = Some([9; 32]);
        p.settings.thermostat_password = String::try_from("old").unwrap();
        let _ = p.found.push(Discovered {
            hostname: String::try_from("thermostat").unwrap(),
            address: [192, 168, 88, 95],
        });
        let body = "hostname=dashboard&ssid=Engi&wifi_password=&thermostat=thermostat&thermostat_password=\
&new_password=&new_password2=";
        let out = run(&mut p, &post("/settings", body, BASIC));
        assert!(out.contains("<p class=ok>Saved.</p>"), "{out}");
        assert_eq!(p.settings.thermostat, "thermostat");
        assert_eq!(p.settings.thermostat_password, "old"); // empty keeps
        assert_eq!(p.settings.wifi_psk, Some([9; 32]));
        assert!(!p.reboot);
        assert!(out.contains("<option value=\"thermostat\">") && out.contains("192.168.88.95"));

        // A new thermostat password, and a WiFi change that needs a restart.
        let body = "hostname=hall&ssid=Engi&wifi_password=&thermostat=192.168.88.95%3A8080&thermostat_password=new%21";
        run(&mut p, &post("/settings", body, BASIC));
        assert_eq!(
            (p.settings.hostname.as_str(), p.settings.thermostat.as_str()),
            ("hall", "192.168.88.95:8080")
        );
        assert_eq!(p.settings.thermostat_password, "new!");
        assert!(p.reboot);
    }

    #[test]
    fn settings_errors_change_nothing() {
        let mut p = provisioned();
        let before = p.settings.clone();
        for (body, msg) in [
            ("hostname=bad%20name&ssid=", "The name may use"),
            (
                "hostname=d&ssid=NewNet&wifi_password=",
                "password for the new WiFi",
            ),
            ("hostname=d&ssid=Net&wifi_password=short", "8 to 63"),
            ("hostname=d&ssid=&thermostat=no%20way", "Thermostat: give"),
            (
                "hostname=d&ssid=&new_password=password2&new_password2=password3",
                "do not match",
            ),
            (
                "hostname=d&ssid=&screen_mode=on&brightness=2",
                "Brightness is 5 to 100",
            ),
            (
                "hostname=d&ssid=&screen_mode=schedule&brightness=50&screen_on=7%3A00&screen_off=23%3A00",
                "times are HH:MM",
            ),
        ] {
            let out = run(&mut p, &post("/settings", body, BASIC));
            assert!(out.contains(msg), "{body}: {out}");
            assert_eq!(p.settings, before);
        }
    }

    #[test]
    fn screen_settings() {
        let mut p = provisioned();
        let page = run(
            &mut p,
            &std::format!("GET /settings HTTP/1.1\r\n{BASIC}\r\n"),
        );
        assert!(page.contains("name=brightness min=5 max=100 step=5 value=100>"));
        assert!(page.contains("<option value=on selected>"));
        assert!(page.contains("name=screen_on value=\"07:00\""));

        let body = "hostname=dashboard&ssid=&thermostat=&dark=on&brightness=40\
&screen_mode=schedule&screen_on=06%3A30&screen_off=22%3A15";
        let out = run(&mut p, &post("/settings", body, BASIC));
        assert!(out.contains("Saved"), "{out}");
        assert!(p.settings.dark);
        assert_eq!(p.settings.brightness, 40);
        assert_eq!(
            p.settings.screen,
            ScreenMode::Scheduled {
                on: 6 * 60 + 30,
                off: 22 * 60 + 15
            }
        );
        let page = run(
            &mut p,
            &std::format!("GET /settings HTTP/1.1\r\n{BASIC}\r\n"),
        );
        assert!(page.contains("name=dark checked>"));
        assert!(page.contains("<option value=schedule selected>"));
        assert!(page.contains("name=screen_off value=\"22:15\""));

        // Unticked: dark mode off. A form without the Screen section leaves it alone.
        let body = "hostname=dashboard&ssid=&thermostat=&brightness=40&screen_mode=tap";
        run(&mut p, &post("/settings", body, BASIC));
        assert_eq!(
            (p.settings.dark, p.settings.screen),
            (false, ScreenMode::TapToWake)
        );
        run(
            &mut p,
            &post("/settings", "hostname=dashboard&ssid=&thermostat=", BASIC),
        );
        assert_eq!(p.settings.screen, ScreenMode::TapToWake);
    }

    #[test]
    fn status_json_and_page() {
        let mut p = provisioned();
        p.settings.thermostat = String::try_from("thermostat").unwrap();
        p.status.network = String::try_from("wifi 192.168.88.60").unwrap();
        p.status.shown =
            Some(crate::status::parse(include_bytes!("../testdata/status-dual.json")).unwrap());
        p.status.failure = Some(Failure::Unreachable);
        p.status.sd = String::try_from("SDHC 31.9 GB, 3 readings logged").unwrap();
        p.status.backlight = 40;
        p.status.published = 7;
        p.status.publisher = String::try_from("thermostat").unwrap();
        p.status.rssi = Some(-71);
        // A name the thermostat sent with a backslash and a quote stays valid JSON.
        let mut odd = p.status.clone();
        odd.publisher = String::try_from("a\\b\"c").unwrap();
        core::mem::swap(&mut p.status, &mut odd);
        let out = run(&mut p, "GET /api/status HTTP/1.1\r\n\r\n");
        let body = out.split("\r\n\r\n").nth(1).unwrap();
        #[derive(serde::Deserialize)]
        struct S {
            publisher: heapless::String<16>,
        }
        let mut buf = [0u8; 64];
        let (s, _) = serde_json_core::from_slice_escaped::<S>(body.as_bytes(), &mut buf).unwrap();
        assert_eq!(s.publisher, "a\\b\"c");
        core::mem::swap(&mut p.status, &mut odd);
        let out = run(&mut p, "GET /api/status HTTP/1.1\r\n\r\n");
        let body = out.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(
            body,
            "{\"version\":\"0.1.0@dashboard\",\"uptime_s\":0,\"provisioned\":true,\"network\":\"wifi 192.168.88.60\",\
\"rssi\":-71,\"thermostat\":\"thermostat\",\"updated\":\"19:06\",\"error\":\"unreachable\",\"zones\":2,\"published\":7,\
\"publisher\":\"thermostat\",\"heap_free\":0,\
\"sd\":\"SDHC 31.9 GB, 3 readings logged\",\"plot_readings\":0,\"backlight\":40,\"touch\":{\"interrupts\":0,\"reads\":0,\"events\":0,\"errors\":0,\"last\":null}}"
        );
        // The firmware's internal-RAM figures go in as given, last.
        p.status.memory = String::try_from("{\"internal_free\":53504}").unwrap();
        let out = run(&mut p, "GET /api/status HTTP/1.1\r\n\r\n");
        let body = out.split("\r\n\r\n").nth(1).unwrap();
        assert!(body.ends_with(",\"last\":null},\"memory\":{\"internal_free\":53504}}"));
        p.status.memory.clear();
        let page = run(&mut p, &std::format!("GET /status HTTP/1.1\r\n{BASIC}\r\n"));
        assert!(page.contains("<td>SD card</td><td>SDHC 31.9 GB, 3 readings logged</td>"));
        assert!(page.contains("<td>Screen</td><td>on, 40 %</td>"));
        assert!(page.contains("<td>wifi 192.168.88.60, signal -71 dBm</td>"));
        assert!(page.contains("No reply from thermostat, last update 19:06"));
        assert!(page.contains("<b>Upstairs</b></td><td>17.5°C</td><td>set 17.8°C</td><td>Idle"));
        assert!(page.contains("<p>7 readings published since the start.</p>"));

        // No thermostat set: named as it names itself, and Boost needs it set.
        p.settings.thermostat.clear();
        p.status.failure = Some(Failure::NoReadings);
        let page = run(&mut p, &std::format!("GET /status HTTP/1.1\r\n{BASIC}\r\n"));
        assert!(page.contains("No readings from thermostat, last update 19:06"));
        assert!(page.contains("Boost needs the thermostat's name or address"));
        p.status.publisher.clear();
        let page = run(&mut p, &std::format!("GET /status HTTP/1.1\r\n{BASIC}\r\n"));
        assert!(page.contains("no readings yet"));
    }

    fn publish_req(body: &str, auth: &str) -> StdString {
        std::format!(
            "POST /publish HTTP/1.0\r\nHost: 192.168.88.158\r\n{auth}Content-Type: application/json\r\n\
Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    const BODY: &str = r#"{"thermostat":"thermostat","time":"2026-12-01T16:20:05+00:00","zones":[{"name":"Upstairs","temperature":19.1,"setpoint":20.0,"humidity":54.6,"output":true}],"output_disabled":false}"#;
    const BEARER: &str = "Authorization: Bearer s3cret-key\r\n";

    #[test]
    fn publish_needs_the_key() {
        // No key set: refused even with one, and before setup too.
        let mut p = Fake::default();
        let out = run(&mut p, &publish_req(BODY, BEARER));
        assert!(out.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{out}");
        assert!(out.contains("WWW-Authenticate: Bearer\r\n"));
        assert!(out.ends_with("{\"detail\":\"Invalid or missing API key\"}"));

        let mut p = provisioned();
        p.settings.publish_key = String::try_from("s3cret-key").unwrap();
        for auth in [
            "",
            "Authorization: Bearer wrong\r\n",
            "Authorization: Basic s3cret-key\r\n",
            BASIC,
        ] {
            assert!(
                run(&mut p, &publish_req(BODY, auth)).starts_with("HTTP/1.1 401"),
                "{auth}"
            );
        }
        assert!(p.published.is_empty());
    }

    #[test]
    fn publish_records_the_reading() {
        let mut p = provisioned();
        p.settings.publish_key = String::try_from("s3cret-key").unwrap();
        let out = run(&mut p, &publish_req(BODY, BEARER));
        assert!(out.starts_with("HTTP/1.1 201 Created\r\n"), "{out}");
        assert!(out.ends_with("{\"id\":1}"));
        assert_eq!(p.published, [publish::parse(BODY.as_bytes()).unwrap()]);
        assert!(run(&mut p, &publish_req(BODY, BEARER)).ends_with("{\"id\":2}"));

        let bad = BODY.replace("+00:00", "");
        let out = run(&mut p, &publish_req(&bad, BEARER));
        assert!(
            out.starts_with("HTTP/1.1 422 Unprocessable Content\r\n"),
            "{out}"
        );
        assert!(out.ends_with("{\"detail\":\"time is not ISO 8601 with a UTC offset\"}"));
        let long = std::format!("{BODY}{}", " ".repeat(publish::MAX_BODY));
        assert!(
            run(&mut p, &publish_req(&long, BEARER)).ends_with("{\"detail\":\"body too long\"}")
        );
        assert_eq!(p.published.len(), 2);
    }

    #[test]
    fn publish_key_setting() {
        let mut p = provisioned();
        let page = run(
            &mut p,
            &std::format!("GET /settings HTTP/1.1\r\n{BASIC}\r\n"),
        );
        assert!(page.contains("Publish API key (not set: readings are refused;"));
        assert!(page.ends_with("</html>"), "page cut short");
        let base = "hostname=dashboard&ssid=&thermostat=";
        let out = run(
            &mut p,
            &post("/settings", &std::format!("{base}&publish_key=a+b"), BASIC),
        );
        assert!(out.contains("printable characters without spaces"));
        run(
            &mut p,
            &post(
                "/settings",
                &std::format!("{base}&publish_key=s3cret-key"),
                BASIC,
            ),
        );
        assert_eq!(p.settings.publish_key, "s3cret-key");
        // Empty keeps it; the box removes it.
        let page = run(
            &mut p,
            &post("/settings", &std::format!("{base}&publish_key="), BASIC),
        );
        assert!(page.contains("Publish API key (set;"));
        assert_eq!(p.settings.publish_key, "s3cret-key");
        run(
            &mut p,
            &post(
                "/settings",
                &std::format!("{base}&publish_key=&clear_publish_key=on"),
                BASIC,
            ),
        );
        assert_eq!(p.settings.publish_key, "");
    }

    #[test]
    fn firmware_upload() {
        let mut p = provisioned();
        let req = std::format!(
            "POST /api/update HTTP/1.1\r\nContent-Length: 12\r\n{BASIC}\r\ngood-image!!"
        );
        let out = run(&mut p, &req);
        assert!(
            out.ends_with("{\"ok\":true,\"version\":\"0.2.0@dashboard\",\"reboot\":true}"),
            "{out}"
        );
        assert_eq!(p.image, b"good-image!!");
        assert!(p.reboot);
        let mut p = provisioned();
        let req = std::format!(
            "POST /api/update?reboot=0 HTTP/1.1\r\nContent-Length: 3\r\n{BASIC}\r\nbad"
        );
        assert!(
            run(&mut p, &req).ends_with("{\"ok\":false,\"error\":\"image failed verification\"}")
        );
        assert!(!p.reboot);
    }

    #[test]
    fn resolving_the_thermostat() {
        let found = [Discovered {
            hostname: String::try_from("Thermostat").unwrap(),
            address: [10, 0, 0, 5],
        }];
        assert_eq!(
            resolve("thermostat.local", &found),
            Some(([10, 0, 0, 5], 80))
        );
        assert_eq!(resolve("upstairs", &found), None);
        assert_eq!(resolve("10.1.2.3:81", &found), Some(([10, 1, 2, 3], 81)));
        assert_eq!(resolve("", &found), None);
    }
}
