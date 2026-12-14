//! Internal RAM, watched for `/api/status` (`memory`). The WiFi driver allocates its frame
//! buffers (about 1.7 KB each) from the 96 KB internal heap; when that heap was short or
//! fragmented, the driver stopped sending and receiving for minutes at a time (see `PsramFirst` in
//! main.rs). Reported: the internal heap's free bytes now, its least since the start, and how often
//! a buffer-sized internal allocation failed since the start; and both per minute for the last
//! [`MINUTES`] minutes, oldest first.

use core::alloc::{GlobalAlloc, Layout};
use core::fmt::Write as _;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use critical_section::Mutex;
use embassy_time::{Duration, Instant, Timer};
use esp_alloc::{HEAP, MemoryCapability};

/// About a WiFi driver frame buffer (a 1500-byte frame plus the driver's headers).
const WIFI_BUF: usize = 1700;
const SAMPLE_EVERY: Duration = Duration::from_millis(100);
pub const MINUTES: usize = 15;

/// Least free and failed allocations: since the start, and this minute.
static FREE_MIN: AtomicU32 = AtomicU32::new(u32::MAX);
static FAILS: AtomicU32 = AtomicU32::new(0);
static MINUTE_FREE_MIN: AtomicU32 = AtomicU32::new(u32::MAX);
static MINUTE_FAILS: AtomicU32 = AtomicU32::new(0);

/// The last minutes, oldest first: (least free, failed allocations).
static HISTORY: Mutex<core::cell::RefCell<heapless::Deque<(u32, u32), MINUTES>>> =
    Mutex::new(core::cell::RefCell::new(heapless::Deque::new()));

fn internal_free() -> u32 {
    HEAP.free_caps(MemoryCapability::Internal.into()) as u32
}

/// Sample the internal heap: its free bytes, and whether a WiFi buffer could be had now.
fn sample() {
    let free = internal_free();
    FREE_MIN.fetch_min(free, Relaxed);
    MINUTE_FREE_MIN.fetch_min(free, Relaxed);
    let layout = Layout::from_size_align(WIFI_BUF, 4).unwrap();
    let p = unsafe { HEAP.alloc_caps(MemoryCapability::Internal.into(), layout) };
    if p.is_null() {
        FAILS.fetch_add(1, Relaxed);
        MINUTE_FAILS.fetch_add(1, Relaxed);
    } else {
        unsafe { HEAP.dealloc(p, layout) };
    }
}

#[embassy_executor::task]
pub async fn task() {
    let mut minute = Instant::now();
    loop {
        Timer::after(SAMPLE_EVERY).await;
        sample();
        if minute.elapsed() >= Duration::from_secs(60) {
            minute = Instant::now();
            let m = (
                MINUTE_FREE_MIN.swap(u32::MAX, Relaxed),
                MINUTE_FAILS.swap(0, Relaxed),
            );
            critical_section::with(|cs| {
                let mut h = HISTORY.borrow_ref_mut(cs);
                if h.is_full() {
                    h.pop_front();
                }
                let _ = h.push_back(m);
            });
        }
    }
}

/// The figures as a JSON object.
pub fn json() -> heapless::String<512> {
    let mut s = heapless::String::new();
    let _ = write!(
        s,
        "{{\"internal_free\":{},\"internal_free_min\":{},\"internal_alloc_fails\":{}",
        internal_free(),
        FREE_MIN.load(Relaxed),
        FAILS.load(Relaxed)
    );
    critical_section::with(|cs| {
        let h = HISTORY.borrow_ref(cs);
        let _ = s.push_str(",\"minutes_free_min\":[");
        for (i, (free, _)) in h.iter().enumerate() {
            let _ = write!(s, "{}{free}", if i > 0 { "," } else { "" });
        }
        let _ = s.push_str("],\"minutes_alloc_fails\":[");
        for (i, (_, fails)) in h.iter().enumerate() {
            let _ = write!(s, "{}{fails}", if i > 0 { "," } else { "" });
        }
        let _ = s.push_str("]}");
    });
    s
}
