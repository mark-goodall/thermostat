//! The dashboard on a PC: the same screen as the device, fed from a real thermostat.
//!
//! ```text
//! dashboard-desktop --thermostat HOST[:PORT] [--password PW] [--interval SECS] [--png FILE]
//!     [--status-file F] [--history LOG.PB]... [--record LOG.PB] [--plot ZONE [--day]] [--humidity]
//!     [--rssi DBM] [--update PERCENT|installing]
//!     [--dark]
//! ```
//!
//! Fetches `/api/status` every `--interval` seconds (default 60), and right after a boost. Boost
//! needs the thermostat's admin password; without `--password` the button reports that instead.
//! `--png FILE` fetches once, renders the screen to FILE at 480x320 and exits, with no window
//! (the same software renderer and RGB565 pixels as the panel). With `--status-file F` it renders
//! a saved `/api/status` body instead of fetching.
//!
//! The zones' two-hour plots start from `--history` files (the SD card's `LOG/YYYYMMDD.PB`), and
//! take each reading fetched. `--record FILE` appends each reading to FILE in the card's format.
//! `--plot ZONE` opens that zone's plot (0 is the first), as tapping its dial does; `--day` shows
//! its last 24 hours rather than 2. `--humidity` opens the humidity plot, as its button does.
//! `--rssi DBM` shows that WiFi signal (the PC's own isn't read; without it the icon shows the
//! WiFi as connected at full strength). `--update` shows the firmware update screen. `--dark`
//! uses the dark colours (the dashboard's "Dark mode" setting).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use dashboard_core::client;
use dashboard_core::history::{self, History, Sample};
use dashboard_core::status::{self, Status};
use dashboard_core::view::Failure;
use dashboard_ui::{AppWindow, HEIGHT, WIDTH};
use slint::ComponentHandle;

const TIMEOUT: Duration = Duration::from_secs(10);

struct Args {
    host: String,
    password: Option<String>,
    interval: Duration,
    png: Option<String>,
    /// Render this saved `/api/status` body instead of fetching (with --png).
    status_file: Option<String>,
    history: Vec<String>,
    record: Option<String>,
    plot: Option<usize>,
    day: bool,
    humidity: bool,
    /// None: not connected.
    rssi: Option<i32>,
    /// The firmware update overlay: percent received, or -2 for installing.
    update: Option<i32>,
    dark: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let (mut host, mut password, mut interval, mut png, mut status_file) =
        (None, None, 60, None, None);
    let (mut history, mut record, mut plot, mut day, mut humidity, mut dark) =
        (Vec::new(), None, None, false, false, false);
    let mut rssi = Some(-40);
    let mut update = None;
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--thermostat" => host = Some(value()?),
            "--password" => password = Some(value()?),
            "--interval" => {
                interval = value()?
                    .parse()
                    .map_err(|_| "--interval needs whole seconds")?
            }
            "--png" => png = Some(value()?),
            "--status-file" => status_file = Some(value()?),
            "--history" => history.push(value()?),
            "--record" => record = Some(value()?),
            "--plot" => plot = Some(value()?.parse().map_err(|_| "--plot needs a zone number")?),
            "--day" => day = true,
            "--humidity" => humidity = true,
            "--update" => {
                update = match value()?.as_str() {
                    "installing" => Some(-2),
                    v => Some(
                        v.parse()
                            .map_err(|_| "--update needs a percent or installing")?,
                    ),
                }
            }
            "--rssi" => {
                rssi = match value()?.as_str() {
                    "none" => None,
                    v => Some(
                        v.parse()
                            .map_err(|_| "--rssi needs dBm, e.g. -62, or none")?,
                    ),
                }
            }
            "--dark" => dark = true,
            _ => return Err(format!("unknown argument {a}")),
        }
    }
    Ok(Args {
        host: host.ok_or("--thermostat HOST[:PORT] is required")?,
        password,
        interval: Duration::from_secs(interval),
        png,
        status_file,
        history,
        record,
        plot,
        day,
        humidity,
        rssi,
        update,
        dark,
    })
}

/// The readings in log files, oldest file first.
fn load_history(files: &[String]) -> Result<History, String> {
    let mut history = History::new();
    for path in files {
        let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        let good = Sample::decode_records(&bytes, |s| {
            history.push(s);
        });
        if good < bytes.len() {
            eprintln!(
                "{path}: {} bytes at the end don't decode; ignored",
                bytes.len() - good
            );
        }
    }
    Ok(history)
}

/// Keep a fetched reading: into the history, and appended to the --record file.
fn keep(history: &mut History, record: Option<&str>, status: &Status) -> Result<(), String> {
    let Some(sample) = Sample::from_status(status) else {
        return Ok(()); // the thermostat has no time yet
    };
    if let Some(path) = record {
        let mut buf = [0u8; history::MAX_RECORD];
        let n = sample.encode_record(&mut buf);
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(&buf[..n]))
            .map_err(|e| format!("{path}: {e}"))?;
    }
    history.push(sample);
    Ok(())
}

/// One request to the thermostat; returns the status code and body.
fn exchange(host: &str, request: &[u8]) -> Result<(u16, Vec<u8>), Failure> {
    let target = if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:80")
    };
    let addr = target
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .ok_or(Failure::Unreachable)?;
    let mut sock = TcpStream::connect_timeout(&addr, TIMEOUT).map_err(|_| Failure::Unreachable)?;
    let _ = sock.set_read_timeout(Some(TIMEOUT));
    sock.write_all(request).map_err(|_| Failure::Unreachable)?;
    let mut reply = Vec::new();
    sock.read_to_end(&mut reply)
        .map_err(|_| Failure::Unreachable)?;
    let (code, body) = client::parse_reply(&reply).ok_or(Failure::Unreachable)?;
    Ok((code, body.to_vec()))
}

fn fetch_status(host: &str) -> Result<Status, Failure> {
    let mut req = String::new();
    client::status_request(&mut req, host).unwrap();
    match exchange(host, req.as_bytes())? {
        (200, body) => status::parse(&body).map_err(|_| Failure::BadStatus),
        (code, _) => Err(Failure::Http(code)),
    }
}

fn boost(host: &str, password: &str, zone: u8, on: bool) -> Result<(), Failure> {
    let mut body = String::new();
    client::boost_body(&mut body, zone, on).unwrap();
    let mut req = String::new();
    client::boost_head(&mut req, host, password, body.len()).unwrap();
    req.push_str(&body);
    match exchange(host, req.as_bytes())? {
        (200, _) => Ok(()),
        (code, _) => Err(Failure::Http(code)),
    }
}

/// The last status read and the latest fetch's failure.
#[derive(Default)]
struct Shown {
    last: Option<Status>,
    failure: Option<Failure>,
}

impl Shown {
    fn update(&mut self, fetched: Result<Status, Failure>) {
        match fetched {
            Ok(s) => (self.last, self.failure) = (Some(s), None),
            Err(f) => self.failure = Some(f),
        }
    }
}

fn render_png(args: &Args, path: &str) -> Result<(), String> {
    use slint::platform::software_renderer::{
        MinimalSoftwareWindow, RepaintBufferType, Rgb565Pixel,
    };

    struct Headless(Rc<MinimalSoftwareWindow>);
    impl slint::platform::Platform for Headless {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));
    slint::platform::set_platform(Box::new(Headless(window.clone()))).map_err(|e| e.to_string())?;
    let ui = AppWindow::new().map_err(|e| e.to_string())?;
    let mut history = load_history(&args.history)?;
    let mut shown = Shown::default();
    let fetched = match &args.status_file {
        Some(path) => {
            let body = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            status::parse(&body).map_err(|_| Failure::BadStatus)
        }
        None => fetch_status(&args.host),
    };
    if let Ok(status) = &fetched {
        keep(&mut history, args.record.as_deref(), status)?;
    }
    shown.update(fetched);
    dashboard_ui::show(
        &ui,
        &args.host,
        shown.last.as_ref(),
        shown.failure,
        &history,
    );
    if let Some(zone) = args.plot {
        ui.set_plot_zone(zone as i32);
    }
    ui.set_plot_day(args.day);
    ui.set_humidity_open(args.humidity);
    ui.set_wifi_bars(dashboard_core::view::wifi_bars(args.rssi));
    match args.update {
        Some(-2) => ui.set_update_installing(true),
        Some(p) => ui.set_update_percent(p),
        None => {}
    }
    ui.set_dark(args.dark);
    ui.show().map_err(|e| e.to_string())?;

    let mut pixels = vec![Rgb565Pixel(0); (WIDTH * HEIGHT) as usize];
    slint::platform::update_timers_and_animations();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, WIDTH as usize);
    });
    // RGB565 to RGB888, as the panel would show it.
    let rgb: Vec<u8> = pixels
        .iter()
        .flat_map(|p| {
            let v = p.0;
            let (r, g, b) = ((v >> 11) & 0x1F, (v >> 5) & 0x3F, v & 0x1F);
            [
                (r << 3 | r >> 2) as u8,
                (g << 2 | g >> 4) as u8,
                (b << 3 | b >> 2) as u8,
            ]
        })
        .collect();
    let file = std::fs::File::create(path).map_err(|e| format!("{path}: {e}"))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), WIDTH, HEIGHT);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()
        .and_then(|mut w| w.write_image_data(&rgb))
        .map_err(|e| e.to_string())?;
    match shown.failure {
        None => Ok(()),
        Some(f) => Err(format!("rendered, but the status fetch failed: {f:?}")),
    }
}

fn run_window(args: Args) -> Result<(), String> {
    let ui = AppWindow::new().map_err(|e| e.to_string())?;
    let mut history = load_history(&args.history)?;
    dashboard_ui::show(&ui, &args.host, None, None, &history);
    if let Some(zone) = args.plot {
        ui.set_plot_zone(zone as i32);
    }
    ui.set_plot_day(args.day);
    ui.set_humidity_open(args.humidity);
    ui.set_wifi_bars(dashboard_core::view::wifi_bars(args.rssi));
    ui.set_dark(args.dark);

    // A message makes the poller fetch at once (after a boost) instead of waiting for the interval.
    let (refresh, wake) = mpsc::channel::<()>();
    {
        let (weak, host, interval) = (ui.as_weak(), args.host.clone(), args.interval);
        let record = args.record.clone();
        std::thread::spawn(move || {
            let mut shown = Shown::default();
            loop {
                let fetched = fetch_status(&host);
                if let Ok(status) = &fetched
                    && let Err(e) = keep(&mut history, record.as_deref(), status)
                {
                    eprintln!("dashboard-desktop: {e}");
                }
                shown.update(fetched);
                let (last, failure, host) = (shown.last.clone(), shown.failure, host.clone());
                let (weak, history) = (weak.clone(), history.clone());
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        dashboard_ui::show(&ui, &host, last.as_ref(), failure, &history);
                    }
                });
                if let Err(mpsc::RecvTimeoutError::Disconnected) = wake.recv_timeout(interval) {
                    return;
                }
            }
        });
    }

    let (weak, host, password) = (ui.as_weak(), args.host.clone(), args.password.clone());
    ui.on_boost(move |zone, on| {
        let Some(password) = password.clone() else {
            if let Some(ui) = weak.upgrade() {
                ui.set_status_text("Boost needs the thermostat password (--password)".into());
            }
            return;
        };
        let (host, refresh, weak) = (host.clone(), refresh.clone(), weak.clone());
        std::thread::spawn(move || {
            let result = boost(&host, &password, zone as u8, on);
            if let Err(f) = result {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_status_text(format!("Boost failed: {f:?}").into());
                    }
                });
            }
            let _ = refresh.send(());
        });
    });
    ui.run().map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    let result = parse_args().and_then(|args| match args.png.clone() {
        Some(path) => render_png(&args, &path),
        None => run_window(args),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("dashboard-desktop: {e}");
            ExitCode::FAILURE
        }
    }
}
