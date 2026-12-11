//! Home server link (see `thermostat_core::remote`): POST the zones' state to
//! the publish path every minute and GET the off windows from the schedule
//! path every 5 minutes (each minute after a failure, so a board that restarts
//! while the server is down picks its windows up as soon as it is back).
//!
//! Readings the server doesn't take are queued (up to `remote::MAX_QUEUED`, the
//! oldest dropped first) and sent, oldest first, once the server takes them again.
//!
//! Buffers come from the heap for the length of a request, so the task itself
//! adds little to the statically allocated RAM.

use alloc::vec;

use embassy_net::Stack;
use embassy_net::tcp::TcpSocket;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::Write as _;
use thermostat_core::clock::TimeZone;
use thermostat_core::platform::Platform as _;
use thermostat_core::remote::{self, Error, error, parse_reply, parse_windows, request_head};

use crate::device::Handle;

const TIMEOUT: Duration = Duration::from_secs(10);
/// Largest reply read (head and body).
const MAX_REPLY: usize = 4096;

/// How long an address found by mDNS is used before it is looked up again (sooner when a
/// connection to it fails).
const LOOKUP_FOR: Duration = Duration::from_secs(10 * 60);
/// How long to wait for an mDNS answer.
const LOOKUP_WAIT: Duration = Duration::from_secs(3);

/// The server's address and port: as set, or looked up by mDNS for a name.
async fn server_address(dev: Handle, server: &str) -> Result<([u8; 4], u16), &'static str> {
    let (name, port) = match remote::parse_target(server).ok_or("bad server address")? {
        remote::Server::Address(ip, port) => return Ok((ip, port)),
        remote::Server::Mdns(name, port) => (name, port),
    };
    let known = dev.with(|d| {
        let l = &mut d.server_lookup;
        if !l.name.eq_ignore_ascii_case(name) {
            l.name = heapless::String::try_from(name).unwrap_or_default();
            l.addr = None;
        }
        l.addr
    });
    if let Some((ip, at)) = known
        && at.elapsed() < LOOKUP_FOR
    {
        return Ok((ip, port));
    }
    let asked = Instant::now();
    crate::mdns::RESOLVE.signal(());
    while asked.elapsed() < LOOKUP_WAIT {
        Timer::after(Duration::from_millis(100)).await;
        if let Some((ip, at)) = dev.with(|d| d.server_lookup.addr)
            && at >= asked
        {
            return Ok((ip, port));
        }
    }
    // No answer: an address heard before is still worth a try.
    known
        .map(|(ip, _)| (ip, port))
        .ok_or("cannot find the server's name on the network")
}

/// One request; returns the status code and the reply (head included, see
/// [`parse_reply`]) or a description of what went wrong.
async fn request(
    stack: Stack<'static>,
    dev: Handle,
    server: &str,
    method: &str,
    path: &str,
    key: &str,
    body: Option<&str>,
) -> Result<(u16, alloc::vec::Vec<u8>), &'static str> {
    let (ip, port) = server_address(dev, server).await?;
    let mut rx = vec![0u8; 1024];
    let mut tx = vec![0u8; 1024];
    let mut sock = TcpSocket::new(stack, &mut rx, &mut tx);
    sock.set_timeout(Some(TIMEOUT));
    let addr = embassy_net::Ipv4Address::new(ip[0], ip[1], ip[2], ip[3]);
    match with_timeout(TIMEOUT, sock.connect((addr, port))).await {
        Ok(Ok(())) => {}
        _ => {
            // Maybe it moved (DHCP): look the name up afresh next time.
            dev.with(|d| d.server_lookup.addr = None);
            return Err("cannot connect");
        }
    }
    let mut head = alloc::string::String::new();
    request_head(&mut head, method, path, server, key, body.map(str::len))
        .map_err(|_| "request too long")?;
    let sent = async {
        sock.write_all(head.as_bytes()).await?;
        if let Some(b) = body {
            sock.write_all(b.as_bytes()).await?;
        }
        sock.flush().await
    };
    sent.await.map_err(|_| "connection lost while sending")?;
    let mut reply = vec![0u8; MAX_REPLY];
    let mut len = 0;
    loop {
        if len == reply.len() {
            sock.abort();
            return Err("reply too long");
        }
        match sock.read(&mut reply[len..]).await {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(_) => return Err("connection lost while reading"),
        }
    }
    sock.close();
    reply.truncate(len);
    let (status, _) = parse_reply(&reply).ok_or("not an HTTP reply")?;
    Ok((status, reply))
}

/// Whatever a request reports, as one line for the status page and the log.
fn failure(what: &str, r: &Result<(u16, alloc::vec::Vec<u8>), &'static str>) -> Error {
    match r {
        Ok((status, _)) => error(format_args!("{what}: HTTP {status}")),
        Err(e) => error(format_args!("{what}: {e}")),
    }
}

/// Record a failed fetch (logged when it differs from the last); the windows
/// already fetched stay in force.
fn note_schedule_error(d: &mut crate::device::Device, e: Error) {
    if d.remote.schedule_error.as_ref() != Some(&e) {
        log::warn!("remote: {e}; keeping {} window(s)", d.remote.windows.len());
    }
    d.remote.schedule_error = Some(e);
}

#[embassy_executor::task]
pub async fn task(stack: Stack<'static>, mut dev: Handle) {
    // When the schedule is next due (None = now).
    let mut fetch_due: Option<Instant> = None;
    // Publish bodies not yet taken by the server, oldest first (at most MAX_QUEUED, ~300 B each).
    let mut queue: alloc::collections::VecDeque<alloc::string::String> =
        alloc::collections::VecDeque::new();
    loop {
        stack.wait_config_up().await;
        let (server, publish_path, schedule_path, key) = dev.with(|d| {
            let s = &d.settings;
            (
                s.server.clone(),
                s.publish_path.clone(),
                s.schedule_path.clone(),
                s.api_key.clone(),
            )
        });
        if server.is_empty() || schedule_path.is_empty() {
            // Nothing to fetch: forget windows from an earlier server.
            dev.with(|d| {
                if server.is_empty() {
                    d.remote = Default::default();
                } else {
                    d.remote.windows.clear();
                    d.remote.fetched_at = None;
                    d.remote.schedule_error = None;
                }
            });
            fetch_due = None;
        }
        if server.is_empty() {
            queue.clear();
            Timer::after(Duration::from_millis(remote::PUBLISH_MS)).await;
            continue;
        }

        if !schedule_path.is_empty() && fetch_due.is_none_or(|t| Instant::now() >= t) {
            let r = request(stack, dev, &server, "GET", &schedule_path, &key, None).await;
            let parsed = match &r {
                Ok((200, reply)) => {
                    let now = dev.with(|d| d.clock.unix_s(Instant::now().as_micros()));
                    let body = parse_reply(reply).map_or(&[][..], |(_, b)| b);
                    Some(
                        core::str::from_utf8(body)
                            .map_err(|_| "schedule: reply is not UTF-8")
                            .and_then(|b| {
                                parse_windows(b, now.unwrap_or(i64::MIN))
                                    .map_err(|_| "schedule: reply not understood")
                                    .map(|w| (w, now))
                            }),
                    )
                }
                _ => None,
            };
            let ok = matches!(parsed, Some(Ok(_)));
            // Fetched before NTP set the clock: windows that already ended
            // were kept and no fetch time is shown, so fetch again soon.
            let timed = matches!(parsed, Some(Ok((_, Some(_)))));
            dev.with(|d| match parsed {
                Some(Ok((windows, now))) => {
                    if windows != d.remote.windows {
                        log::info!("remote: {} off window(s)", windows.len());
                    }
                    d.remote.windows = windows;
                    d.remote.fetched_at = now;
                    d.remote.schedule_error = None;
                }
                Some(Err(e)) => note_schedule_error(d, error(format_args!("{e}"))),
                None => note_schedule_error(d, failure("schedule", &r)),
            });
            if ok {
                crate::heating::RECHECK.signal(());
            }
            let wait = if timed {
                remote::SCHEDULE_MS
            } else {
                remote::PUBLISH_MS
            };
            fetch_due = Some(Instant::now() + Duration::from_millis(wait));
        }

        if !publish_path.is_empty() {
            // Built before the request so the status snapshot is not kept
            // across the awaits (it would sit in the task's static state).
            // Nothing is published until NTP has set the clock.
            let body = {
                let st = dev.status();
                st.unix_time.and_then(|now| {
                    // A window just fetched counts even before the heating
                    // loop has acted on it.
                    let off = st.output_disabled
                        || st.scheduled_off
                        || remote::active(&st.remote.windows, now).is_some();
                    let mut body = alloc::string::String::new();
                    dev.with(|d| {
                        let tz = TimeZone::parse(&d.settings.timezone).unwrap_or(TimeZone::UTC);
                        remote::publish_json(
                            &mut body,
                            &d.settings,
                            &tz.local(now),
                            &st.zones,
                            &st.readings,
                            off,
                        )
                    })
                    .ok()
                    .map(|()| body)
                })
            };
            if let Some(body) = body {
                if queue.len() == remote::MAX_QUEUED {
                    queue.pop_front();
                    log::warn!("remote: queue full; oldest reading dropped");
                }
                queue.push_back(body);
            }
            // Oldest first; stop at the first that isn't taken, so a server that's down costs one
            // timeout a minute and readings arrive in order.
            while let Some(body) = queue.front() {
                let r = request(stack, dev, &server, "POST", &publish_path, &key, Some(body)).await;
                let outcome = remote::outcome(r.as_ref().ok().map(|(status, _)| *status));
                if outcome != remote::Outcome::Retry {
                    queue.pop_front();
                }
                let ok = outcome == remote::Outcome::Sent;
                dev.with(|d| {
                    if ok {
                        d.remote.publish_error = None;
                    } else {
                        let e = failure("publish", &r);
                        if d.remote.publish_error.as_ref() != Some(&e) {
                            log::warn!("remote: {e}");
                        }
                        d.remote.publish_error = Some(e);
                    }
                    d.remote.published_ok = Some(ok);
                    d.remote.queued = queue.len() as u8;
                });
                if outcome == remote::Outcome::Retry {
                    break;
                }
            }
        } else {
            queue.clear();
        }
        Timer::after(Duration::from_millis(remote::PUBLISH_MS)).await;
    }
}
