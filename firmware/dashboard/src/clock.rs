//! The time of day, from the thermostat: the dashboard has no clock of its own, so each status read
//! sets it, and it runs on from there.

use core::cell::Cell;

use critical_section::Mutex;
use dashboard_core::history::Stamp;
use embassy_time::Instant;

/// The thermostat's last reported time and when it arrived.
static LAST: Mutex<Cell<Option<(Stamp, Instant)>>> = Mutex::new(Cell::new(None));

pub fn set(stamp: Stamp) {
    critical_section::with(|cs| LAST.borrow(cs).set(Some((stamp, Instant::now()))));
}

/// Now, or `None` before the thermostat has given a time.
pub fn now() -> Option<Stamp> {
    let (stamp, at) = critical_section::with(|cs| LAST.borrow(cs).get())?;
    Some(Stamp {
        utc: stamp.utc + at.elapsed().as_secs() as u32,
        ..stamp
    })
}

/// Local minutes since midnight.
pub fn minute_of_day() -> Option<u16> {
    let (h, m, _) = now()?.local_time_of_day();
    Some((h * 60 + m) as u16)
}
