//! Reads the thermostat's status every minute, and sends Boost presses (then reads at once). Each
//! reading is logged to the SD card and kept for the zones' two-hour plots.

use core::fmt::Write as _;

use dashboard_core::client;
use dashboard_core::status::{self, Status};
use dashboard_core::view::Failure;
use embassy_net::Stack;
use embassy_net::tcp::TcpSocket;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use heapless::String;

use crate::device::Handle;
use crate::sd::Log;
use dashboard_core::history::Sample;

const INTERVAL: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(10);
/// The thermostat's status is about 1.1 KiB.
const REPLY_MAX: usize = 4096;

/// One request/response; returns the HTTP status and the body length in `reply`.
async fn exchange(
    stack: Stack<'static>,
    to: ([u8; 4], u16),
    request: &[u8],
    reply: &mut [u8],
) -> Result<(u16, core::ops::Range<usize>), Failure> {
    let mut rx = [0u8; 1536];
    let mut tx = [0u8; 512];
    let mut sock = TcpSocket::new(stack, &mut rx, &mut tx);
    sock.set_timeout(Some(TIMEOUT));
    let endpoint = (embassy_net::Ipv4Address::from(to.0), to.1);
    with_timeout(TIMEOUT, sock.connect(endpoint))
        .await
        .map_err(|_| Failure::Unreachable)?
        .map_err(|_| Failure::Unreachable)?;
    let result = async {
        thermostat_core::http::write_all(&mut sock, request)
            .await
            .map_err(|_| Failure::Unreachable)?;
        let mut n = 0;
        loop {
            match sock.read(&mut reply[n..]).await {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(_) => return Err(Failure::Unreachable),
            }
            if n == reply.len() {
                return Err(Failure::BadStatus); // larger than any status
            }
        }
        let (code, body) = client::parse_reply(&reply[..n]).ok_or(Failure::Unreachable)?;
        let start = body.as_ptr() as usize - reply.as_ptr() as usize;
        Ok((code, start..start + body.len()))
    };
    let result = with_timeout(TIMEOUT, result)
        .await
        .unwrap_or(Err(Failure::Unreachable));
    sock.close();
    let _ = with_timeout(Duration::from_secs(1), sock.flush()).await;
    result
}

fn destination(dev: Handle) -> Option<(([u8; 4], u16), String<64>)> {
    dev.with(|d| {
        let to = dashboard_core::web::resolve(&d.settings.thermostat, &d.discovered)?;
        Some((to, d.settings.thermostat.clone()))
    })
}

async fn read_status(stack: Stack<'static>, dev: Handle) -> Result<Status, Failure> {
    let (to, host) = destination(dev).ok_or(Failure::Unreachable)?;
    let mut request: String<160> = String::new();
    let _ = client::status_request(&mut request, &host);
    let mut reply = [0u8; REPLY_MAX];
    match exchange(stack, to, request.as_bytes(), &mut reply).await? {
        (200, body) => status::parse(&reply[body]).map_err(|_| Failure::BadStatus),
        (code, _) => Err(Failure::Http(code)),
    }
}

async fn boost(stack: Stack<'static>, dev: Handle, zone: u8, on: bool) -> Result<(), Failure> {
    let (to, host) = destination(dev).ok_or(Failure::Unreachable)?;
    let password = dev.with(|d| d.settings.thermostat_password.clone());
    let mut body: String<24> = String::new();
    let _ = client::boost_body(&mut body, zone, on);
    let mut request: String<512> = String::new();
    let _ = client::boost_head(&mut request, &host, &password, body.len());
    let _ = request.write_str(&body);
    let mut reply = [0u8; 512];
    match exchange(stack, to, request.as_bytes(), &mut reply).await? {
        (200, _) => Ok(()),
        (code, _) => Err(Failure::Http(code)),
    }
}

/// How long to keep looking for a thermostat named in the settings (by mDNS) before showing it as
/// unreachable: the first browse answers a second or two after the network comes up.
const FIND_FOR: Duration = Duration::from_secs(30);

/// Keep a reading: on the card, and in the two hours the plots show. The first reading with a
/// time also brings back the last two hours from the card.
fn record(dev: Handle, log: &mut Option<Log>, loaded: &mut bool, status: &Status) {
    let Some(sample) = Sample::from_status(status) else {
        return; // the thermostat has no time yet
    };
    crate::clock::set(sample.time);
    if !*loaded {
        *loaded = true;
        if let Some(log) = log.as_mut() {
            let started = Instant::now();
            let history = log.load(sample.time);
            log::info!(
                "sd: {} readings from the last two hours in {} ms",
                history.len(),
                started.elapsed().as_millis()
            );
            dev.with(|d| d.history = history);
        }
    }
    if let Some(log) = log.as_mut() {
        if let Err(e) = log.append(&sample) {
            log.failures += 1;
            log::warn!("sd: writing a reading failed: {e:?}");
        }
        dev.with(|d| d.sd = log.describe());
    }
    dev.with(|d| d.history.push(sample));
}

#[embassy_executor::task]
pub async fn task(stack: Stack<'static>, dev: Handle, mut log: Option<Log>) {
    let mut loaded = false;
    let mut unresolved_since: Option<Instant> = None;
    loop {
        // Wait for an address (polled: link_monitor is the stack's one config waiter).
        while stack.config_v4().is_none() {
            Timer::after(Duration::from_secs(1)).await;
        }
        if dev.with(|d| d.settings.thermostat.is_empty()) {
            Timer::after(Duration::from_secs(2)).await;
            continue;
        }
        if destination(dev).is_none() {
            // Not found by mDNS yet: look again shortly rather than in a minute.
            if unresolved_since.get_or_insert_with(Instant::now).elapsed() < FIND_FOR {
                Timer::after(Duration::from_secs(2)).await;
                continue;
            }
        } else {
            unresolved_since = None;
        }
        if let Some((zone, on)) = dev.with(|d| d.boost_request.take()) {
            match boost(stack, dev, zone, on).await {
                Ok(()) => log::info!("boost zone {zone} {}", if on { "on" } else { "off" }),
                Err(e) => {
                    log::warn!("boost zone {zone} failed: {e:?}");
                    dev.with(|d| d.fetched(Err(e)));
                    // Show the failure until the next regular read.
                    wait_for_next(dev).await;
                    continue;
                }
            }
        }
        let started = Instant::now();
        let result = read_status(stack, dev).await;
        match &result {
            Ok(s) => log::info!(
                "status: {} zone(s) in {} ms",
                s.zones.len(),
                started.elapsed().as_millis()
            ),
            Err(e) => log::warn!("status read failed: {e:?}"),
        }
        if let Ok(status) = &result {
            record(dev, &mut log, &mut loaded, status);
        }
        dev.with(|d| d.fetched(result));
        wait_for_next(dev).await;
    }
}

/// Until the next minute, or sooner when Boost is pressed, the thermostat setting changes, or a
/// thermostat that couldn't be found turns up on mDNS.
async fn wait_for_next(dev: Handle) {
    let setting = dev.with(|d| d.settings.thermostat.clone());
    let was_found = destination(dev).is_some();
    let until = Instant::now() + INTERVAL;
    while Instant::now() < until {
        if dev.with(|d| d.boost_request.is_some() || d.settings.thermostat != setting)
            || (!was_found && destination(dev).is_some())
        {
            return;
        }
        Timer::after(Duration::from_millis(250)).await;
    }
}
