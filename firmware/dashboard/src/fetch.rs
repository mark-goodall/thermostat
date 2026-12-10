//! Sends Boost presses to the thermostat, then reads its status at once so the screen shows the
//! Boost, and again each minute while a Boost counts down. Readings otherwise come from the
//! thermostat's publishes (`POST /publish`, see `Device::record`); nothing read here is logged.
//! This task also marks the readings missing once they stop.

use core::fmt::Write as _;

use dashboard_core::client;
use dashboard_core::status::{self, Status};
use dashboard_core::view::Failure;
use embassy_net::Stack;
use embassy_net::tcp::TcpSocket;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use heapless::String;

use crate::device::Handle;

/// How often a Boost counting down is read again.
const COUNTDOWN_READ: Duration = Duration::from_secs(60);
/// The thermostat publishes each minute; this long without a reading shows them as missing.
const SILENT_AFTER: Duration = Duration::from_secs(3 * 60);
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

#[embassy_executor::task]
pub async fn task(stack: Stack<'static>, dev: Handle) {
    // When a Boost counting down is next read.
    let mut countdown: Option<Instant> = None;
    loop {
        Timer::after(Duration::from_millis(250)).await;
        dev.with(|d| {
            let silent = d
                .last_published
                .is_some_and(|t| t.elapsed() >= SILENT_AFTER);
            if silent && d.failure.is_none() {
                log::warn!("no reading published for {} s", SILENT_AFTER.as_secs());
                d.fetched(Err(Failure::NoReadings));
            }
        });
        let press = dev.with(|d| d.boost_request.take());
        if press.is_none() && countdown.is_none_or(|t| Instant::now() < t) {
            continue;
        }
        countdown = None;
        if let Some((zone, on)) = press {
            // Not found by mDNS yet (just after the network came up): wait for it a little.
            let since = Instant::now();
            while destination(dev).is_none() && since.elapsed() < FIND_FOR {
                Timer::after(Duration::from_millis(500)).await;
            }
            match boost(stack, dev, zone, on).await {
                Ok(()) => log::info!("boost zone {zone} {}", if on { "on" } else { "off" }),
                Err(e) => {
                    log::warn!("boost zone {zone} failed: {e:?}");
                    // Shown until the next reading.
                    dev.with(|d| d.fetched(Err(e)));
                    continue;
                }
            }
        }
        let started = Instant::now();
        let result = read_status(stack, dev).await;
        match &result {
            Ok(s) => {
                log::info!(
                    "status: {} zone(s) in {} ms",
                    s.zones.len(),
                    started.elapsed().as_millis()
                );
                if s.zones.iter().any(|z| z.boost_remaining_s.is_some()) {
                    countdown = Some(Instant::now() + COUNTDOWN_READ);
                }
            }
            Err(e) => log::warn!("status read failed: {e:?}"),
        }
        dev.with(|d| d.fetched(result));
    }
}
