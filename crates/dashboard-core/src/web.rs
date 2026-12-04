//! The dashboard's web UI and JSON API.
//!
//! | route | auth | what |
//! |-------|------|------|
//! | `GET/POST /setup` | – (first boot only) | choose the admin password |
//! | `GET/POST /login`, `POST /logout` | – | session login |
//! | `GET /` | yes | status: network, thermostat, zones |
//! | `GET/POST /settings` | yes | name, WiFi, thermostat, passwords |
//! | `GET /update` | yes | firmware upload page |
//! | `POST /api/update` | yes | firmware image body (as the thermostat; `?reboot=0` to stay up) |
//! | `GET /api/status` | – | JSON status |
//!
//! "yes" accepts a session cookie or HTTP Basic (`admin`, for scripts such as `xtask http-ota`).
//! Until the admin password is set every page redirects to `/setup`.

use core::fmt::Write as _;

use embedded_io_async::{Read, Write};
use heapless::{String, Vec};
use thermostat_core::auth::{DEFAULT_ITERATIONS, PasswordHash, Sessions, TOKEN_LEN, wpa_psk};
use thermostat_core::codec::{base64, hex};
use thermostat_core::http::{self, BufWriter, Escape, HttpError, Method, Request};
use thermostat_core::platform::Ota;
use thermostat_core::store::StoreError;
use thermostat_core::webkit::{
    self, Notice, error, notice, read_form, receive_update, redirect, respond,
};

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
    /// The last status read from the thermostat (kept after a failed fetch).
    pub shown: Option<Status>,
    pub failure: Option<Failure>,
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
        (Method::Get, "/login") => {
            frame(sock, page_buf, "Login", false, |w| login_form(w, None)).await
        }
        (Method::Post, "/login") => {
            let form = read_form(sock, &req, body_prefix, &mut page_buf[..MAX_FORM]).await?;
            let pass: String<64> = http::form_field(form, "password").unwrap_or_default();
            if s.admin_hash.as_ref().is_some_and(|h| h.verify(&pass)) {
                let token = new_session(p);
                redirect(sock, page_buf, "/", Some(&token)).await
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
        (Method::Get, "/") => {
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
                            Escape(&version)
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

async fn frame<S: Write>(
    sock: &mut S,
    buf: &mut [u8],
    title: &str,
    nav: bool,
    content: impl FnOnce(&mut BufWriter<'_>) -> core::fmt::Result,
) -> Result<(), HttpError> {
    const NAV: &str = "<nav><a href=/>Status</a><a href=/settings>Settings</a><a href=/update>Firmware</a>\
<form method=post action=/logout><button>Log out</button></form></nav>";
    webkit::page(sock, buf, "Dashboard", nav.then_some(NAV), title, content).await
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
<label><input type=checkbox name=clear_thermostat_password> Remove it</label></fieldset>",
        if s.thermostat_password.is_empty() {
            "not set"
        } else {
            "set"
        }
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
        "<table><tr><td>Firmware</td><td>{}</td></tr><tr><td>Network</td><td>{}</td></tr>\
<tr><td>Up</td><td>{} min</td></tr><tr><td>Screen</td><td>{}</td></tr>\
<tr><td>SD card</td><td>{}</td></tr><tr><td>Thermostat</td><td>{}</td></tr></table>",
        Escape(version),
        Escape(&st.network),
        st.uptime_s / 60,
        ScreenState(st.backlight),
        Escape(&st.sd),
        if s.thermostat.is_empty() {
            String::<128>::try_from("not set: choose one under Settings").unwrap_or_default()
        } else {
            view::status_line(&s.thermostat, st.shown.as_ref(), st.failure)
        }
    )?;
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
        "{{\"version\":\"{}\",\"uptime_s\":{},\"provisioned\":{},\"network\":\"{}\",\"thermostat\":\"{}\",\"updated\":",
        Escape(version),
        st.uptime_s,
        s.is_provisioned(),
        Escape(&st.network),
        Escape(&s.thermostat)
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
        None => w.write_str("null")?,
    }
    let zones = st.shown.as_ref().map_or(0, |x| x.zones.len());
    write!(
        w,
        ",\"zones\":{zones},\"heap_free\":{},\"sd\":\"{}\",\"plot_readings\":{},\"backlight\":{},\
\"touch\":{{\"interrupts\":{},\"reads\":{},\"events\":{},\"errors\":{},\"last\":",
        st.heap_free,
        Escape(&st.sd),
        st.plot_readings,
        st.backlight,
        st.touch_interrupts,
        st.touch_reads,
        st.touch_events,
        st.touch_errors
    )?;
    match st.last_touch {
        Some((x, y)) => write!(w, "[{x},{y}]}}}}"),
        None => w.write_str("null}}"),
    }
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
        fn out(&self) -> StdString {
            StdString::from_utf8_lossy(&self.output).into_owned()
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
    }

    fn run(p: &mut Fake, req: &str) -> StdString {
        let mut sock = Sock::new(req);
        let mut buf = std::vec![0u8; BUF_LEN];
        futures_executor::block_on(handle(&mut sock, p, &mut buf)).unwrap();
        sock.out()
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
            run(&mut p, &std::format!("GET / HTTP/1.1\r\n{BASIC}\r\n")).starts_with("HTTP/1.1 200")
        );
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
        let out = run(&mut p, "GET /api/status HTTP/1.1\r\n\r\n");
        let body = out.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(
            body,
            "{\"version\":\"0.1.0@dashboard\",\"uptime_s\":0,\"provisioned\":true,\"network\":\"wifi 192.168.88.60\",\
\"thermostat\":\"thermostat\",\"updated\":\"19:06\",\"error\":\"unreachable\",\"zones\":2,\"heap_free\":0,\
\"sd\":\"SDHC 31.9 GB, 3 readings logged\",\"plot_readings\":0,\"backlight\":40,\"touch\":{\"interrupts\":0,\"reads\":0,\"events\":0,\"errors\":0,\"last\":null}}"
        );
        let page = run(&mut p, &std::format!("GET / HTTP/1.1\r\n{BASIC}\r\n"));
        assert!(page.contains("<td>SD card</td><td>SDHC 31.9 GB, 3 readings logged</td>"));
        assert!(page.contains("<td>Screen</td><td>on, 40 %</td>"));
        assert!(page.contains("No reply from thermostat, last update 19:06"));
        assert!(page.contains("<b>Upstairs</b></td><td>17.5°C</td><td>set 17.8°C</td><td>Idle"));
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
