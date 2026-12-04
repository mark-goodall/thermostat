//! The touch controller's interrupt, TP_INT, on GPIO 3 (through a 0 Ω link on the JC3248W535).
//!
//! The controller pulls it low once per touch report, about 60 times a second while a finger is
//! down, and leaves it high at rest (measured: one falling edge at each press, none between
//! touches). A task waits for the falling edge and signals the screen loop, which then reads the
//! controller; it keeps reading while a finger is down, since the release only shows as empty
//! reads after the pulses stop. With no finger down there are no I2C reads at all.

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use esp_hal::gpio::{Input, InputConfig, Pull};

/// Set at each falling edge; the screen loop takes it.
pub static TOUCHED: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// Falling edges seen, for `/api/status`.
pub static INTERRUPTS: AtomicU32 = AtomicU32::new(0);

#[embassy_executor::task]
pub async fn task(pin: esp_hal::peripherals::GPIO3<'static>) {
    // Pulled up here as well; the controller drives it low.
    let mut int = Input::new(pin, InputConfig::default().with_pull(Pull::Up));
    loop {
        int.wait_for_falling_edge().await;
        INTERRUPTS.fetch_add(1, Ordering::Relaxed);
        TOUCHED.signal(());
    }
}
