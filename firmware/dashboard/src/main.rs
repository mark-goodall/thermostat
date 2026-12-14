//! Dashboard firmware for the JC3248W535 (ESP32-S3, 16 MB flash, 8 MB PSRAM).
//!
//! Shows a thermostat's zones (from the readings it publishes each minute to `POST /publish`: the
//! dashboard is its home server) on the touch screen, and boosts a zone from its Boost button. Tapping a
//! zone's dial shows its last two hours (or day), logged to the SD card and read back after a
//! restart. Settings (WiFi, which thermostat, passwords) are on the web
//! UI; updates go over HTTP like the thermostat's.
//!
//! Boot flow: the embassy-boot-esp bootloader has already swapped in any staged update. If this
//! image runs on trial, it confirms itself once the network has been up for 10 s; if it crashes or
//! hangs first, the watchdog resets the chip and the bootloader rolls back to the previous image.
#![no_std]
#![no_main]

extern crate alloc;

mod clock;
mod device;
mod fetch;
mod mdns;
mod memory;
mod net;
mod screen;
mod sd;
mod touch_int;
mod web;

use core::cell::RefCell;

use dashboard_core::settings::{self, Settings};
use dashboard_core::view::UpdateProgress;
use dashboard_ui::slint::ComponentHandle;
use embassy_boot_esp::partition::{self, BootPartitions};
use embassy_embedded_hal::flash::partition::BlockingPartition;
use embassy_executor::Spawner;
use embassy_futures::select::{Either3, select3};
use embassy_sync::blocking_mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::clock::CpuClock;
use esp_hal::timer::timg::{MwdtStage, TimerGroup};
use esp_storage::FlashStorage;
use static_cell::StaticCell;
use thermostat_core::platform::BootState;
use thermostat_core::settings::{SETTINGS_SUBTYPE, SETTINGS_TYPE};
use thermostat_core::store::RecordLog;

use device::{Device, Flash, Handle, Shared, VERSION};

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    esp_println::println!("\n!! panic: {info}\n!! resetting");
    esp_hal::system::software_reset()
}

/// A trial image confirms itself after the network has been up this long.
const CONFIRM_AFTER: Duration = Duration::from_secs(10);
const WATCHDOG_TIMEOUT: esp_hal::time::Duration = esp_hal::time::Duration::from_secs(15);
/// The screen loop's pace while a finger is down or something animates.
const FRAME: Duration = Duration::from_millis(20);
/// Its longest sleep otherwise: it still feeds the watchdog and follows the screen schedule.
const IDLE_PASS: Duration = Duration::from_secs(1);

/// The Rust heap: PSRAM first, internal RAM only when PSRAM is full. With esp-alloc's own global
/// allocator, Slint and the rest filled the 96 KB of internal RAM first and fragmented it; the WiFi
/// driver, which must allocate its frame buffers (about 1.7 KB each) there, then found no block big
/// enough and stopped sending and receiving for about 3 minutes at a time (measured: ~6 KB free
/// but every 1.7 KB allocation failing for the whole outage).
struct PsramFirst;

unsafe impl core::alloc::GlobalAlloc for PsramFirst {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        let heap = &esp_alloc::HEAP;
        let p = unsafe { heap.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout) };
        if p.is_null() {
            unsafe { heap.alloc_caps(Default::default(), layout) }
        } else {
            p
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        unsafe { core::alloc::GlobalAlloc::dealloc(&esp_alloc::HEAP, ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: PsramFirst = PsramFirst;

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();
    // 80 MHz, the lowest WiFi allows. Measured against 240 MHz: idle supply current 0.08 A from
    // 0.11 A; a small redraw 23-25 ms from 18-20 ms, a full one 242 ms from 113 ms (drawing into
    // the PSRAM frame is the bound); sending a frame 27 ms either way (SPI runs off APB).
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::_80MHz));
    // Internal RAM, for the WiFi driver's buffers (C `malloc`, which takes the first region with
    // room) and esp-rtos's tasks; Rust allocations go to PSRAM first, see [`PsramFirst`].
    esp_alloc::heap_allocator!(size: 96 * 1024);
    // Octal or quad PSRAM, detected; its whole size becomes a second heap region.
    esp_alloc::psram_allocator!(peripherals.PSRAM, esp_hal::psram);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0, peripherals.FROM_CPU_INTR0);
    let mut wdt = timg0.wdt;
    wdt.set_timeout(MwdtStage::Stage0, WATCHDOG_TIMEOUT);
    wdt.enable();
    log::info!("dashboard {VERSION} starting");

    static FLASH: StaticCell<Flash> = StaticCell::new();
    let flash: &'static Flash = FLASH.init(Mutex::new(RefCell::new(FlashStorage::new(
        peripherals.FLASH,
    ))));
    let mut table = [0u8; partition::TABLE_LEN];
    flash
        .lock(|f| partition::read_table(&mut *f.borrow_mut(), &mut table))
        .expect("read partition table");
    let parts = BootPartitions::from_table(&table).expect("boot partitions");
    let settings_part =
        partition::find(&table, SETTINGS_TYPE, SETTINGS_SUBTYPE).expect("settings partition");

    let mut settings_flash =
        BlockingPartition::new(flash, settings_part.offset, settings_part.size);
    let mut loaded = None;
    let store = RecordLog::load(
        &mut settings_flash,
        settings::MAGIC,
        |p| match Settings::decode(p) {
            Ok(s) => {
                loaded = Some(s);
                true
            }
            Err(_) => false,
        },
    )
    .expect("settings partition");
    let settings = match loaded {
        Some(s) => {
            log::info!(
                "settings: name '{}', wifi '{}', thermostat '{}'",
                s.hostname,
                s.wifi_ssid,
                s.thermostat
            );
            s
        }
        None => {
            log::info!("no stored settings; using defaults");
            Settings::default()
        }
    };

    static ALIGNED: StaticCell<embassy_boot::AlignedBuffer<4>> = StaticCell::new();
    let aligned = &mut ALIGNED.init(embassy_boot::AlignedBuffer([0; 4])).0;
    let updater = embassy_boot_esp::Updater::new(
        flash,
        &parts,
        aligned,
        embassy_boot_esp::image::CHIP_ESP32S3,
        &embassy_boot_esp::image::ESP32S3,
    );

    // Before the network: formatting a new card takes seconds, with the watchdog fed throughout.
    let sd_log = sd::start(
        sd::Pins {
            spi: peripherals.SPI3,
            cs: peripherals.GPIO10,
            mosi: peripherals.GPIO11,
            sck: peripherals.GPIO12,
            miso: peripherals.GPIO13,
        },
        &mut || wdt.feed(),
    );

    static DEVICE: StaticCell<Shared> = StaticCell::new();
    let dev = Handle(DEVICE.init(Mutex::new(RefCell::new(Device::new(
        settings,
        store,
        settings_flash,
        updater,
        sd_log,
    )))));
    let boot = dev.with(|d| d.boot);
    log::info!("boot state: {}", boot.as_str());
    if dev.with(|d| !d.settings.is_provisioned()) {
        log::info!("not provisioned: open the web UI to set the admin password");
    }

    let stack = net::start(&spawner, peripherals.WIFI, dev).await;
    spawner.spawn(mdns::task(stack, dev).unwrap());
    spawner.spawn(memory::task().unwrap());
    spawner.spawn(fetch::task(stack, dev).unwrap());
    spawner.spawn(touch_int::task(peripherals.GPIO3).unwrap());
    for _ in 0..web::TASKS {
        spawner.spawn(web::task(stack, dev).unwrap());
    }

    let mut screen = screen::Screen::new(screen::Pins {
        spi: peripherals.SPI2,
        dma: peripherals.DMA_CH0,
        cs: peripherals.GPIO45,
        sck: peripherals.GPIO47,
        d0: peripherals.GPIO21,
        d1: peripherals.GPIO48,
        d2: peripherals.GPIO40,
        d3: peripherals.GPIO39,
        backlight: peripherals.GPIO1,
        ledc: peripherals.LEDC,
        i2c: peripherals.I2C0,
        sda: peripherals.GPIO4,
        scl: peripherals.GPIO8,
    })
    .await;
    let ui = dashboard_ui::AppWindow::new().expect("ui");
    ui.on_boost(move |zone, on| {
        log::info!(
            "boost pressed: zone {zone} {}",
            if on { "on" } else { "off" }
        );
        dev.with(|d| d.boost_request = Some((zone as u8, on)));
    });
    ui.show().expect("show");

    // The screen, and the supervisor jobs the thermostat runs in its own loop.
    let mut shown_generation = None;
    let mut shown_dark: Option<bool> = None;
    let mut touch_pending = false;
    let (mut passes, mut pass_window) = (0u32, Instant::now());
    let mut up_since: Option<Instant> = None;
    let mut confirmed = boot == BootState::Booted;
    loop {
        wdt.feed();
        let generation = dev.with(|d| d.status_generation);
        if shown_generation != Some(generation) {
            shown_generation = Some(generation);
            dev.with(|d| {
                let host =
                    dashboard_core::view::thermostat_name(&d.settings.thermostat, &d.publisher)
                        .unwrap_or("No readings yet: see the web UI");
                dashboard_ui::show(&ui, host, d.shown.as_ref(), d.failure, &d.history);
            });
        }
        let bars = dashboard_core::view::wifi_bars(dev.with(|d| d.rssi));
        if ui.get_wifi_bars() != bars {
            ui.set_wifi_bars(bars);
        }
        // A firmware update covers the screen, lit, until it restarts (the frame drawn last stays
        // on the panel while the bootloader swaps the update in).
        let update = dev.with(|d| d.update_progress());
        let (percent, installing) = match update {
            Some(UpdateProgress::Receiving(p)) => (p as i32, false),
            Some(UpdateProgress::Installing) => (100, true),
            None => (-1, false),
        };
        if ui.get_update_percent() != percent || ui.get_update_installing() != installing {
            ui.set_update_percent(percent);
            ui.set_update_installing(installing);
        }
        dashboard_ui::slint::platform::update_timers_and_animations();
        // Read the touch controller when TP_INT has fired, and while a finger is down (its release
        // only shows as empty reads); otherwise leave the I2C bus alone.
        if core::mem::take(&mut touch_pending)
            || touch_int::TOUCHED.try_take().is_some()
            || screen.finger_down()
        {
            screen.poll_touch();
        }

        // Lit by its schedule, or for 30 s after a touch; at the brightness set, in the colours set.
        let (mode, brightness, dark) =
            dev.with(|d| (d.settings.screen, d.settings.brightness, d.settings.dark));
        if ui.get_dark() != dark {
            ui.set_dark(dark);
        }
        // Once the palette has actually switched (Slint applies it a little later), repaint
        // everything: a partial repaint left the old background at the frame's edges.
        let dark_shown = ui.get_dark_shown();
        if shown_dark != Some(dark_shown) {
            if shown_dark.is_some() {
                screen.redraw_all();
            }
            shown_dark = Some(dark_shown);
        }
        let lit = update.is_some()
            || dashboard_core::screen::lit(
                mode,
                clock::minute_of_day(),
                Instant::now().as_millis(),
                screen.last_touch_ms(),
            );
        if screen.lit() && !lit {
            // Back to the dials, for whoever wakes it next.
            ui.set_plot_zone(-1);
            ui.set_humidity_open(false);
        }
        screen.update(if lit { brightness } else { 0 });

        if !confirmed {
            if stack.config_v4().is_some() {
                if up_since.get_or_insert_with(Instant::now).elapsed() >= CONFIRM_AFTER {
                    match dev.with(|d| d.confirm_boot()) {
                        Ok(()) => log::info!("image confirmed"),
                        Err(e) => log::error!("confirming image failed: {e:?}"),
                    }
                    confirmed = true;
                }
            } else {
                up_since = None;
            }
        }
        if dev.with(|d| d.reboot_requested) {
            log::info!("rebooting");
            // Give the HTTP response time to leave.
            Timer::after(Duration::from_millis(700)).await;
            esp_hal::system::software_reset();
        }
        // Sleep until there is something to do: a touch, a new status or settings (SCREEN_WAKE),
        // Slint's next timer, the woken screen's timeout; frame by frame only while a finger is
        // down or something animates; and at least once a second, for the watchdog and the
        // screen schedule.
        let mut sleep = IDLE_PASS;
        if screen.finger_down() || ui.window().has_active_animations() {
            sleep = FRAME;
        }
        if let Some(d) = dashboard_ui::slint::platform::duration_until_next_timer_update() {
            sleep = sleep.min(Duration::from_micros(d.as_micros() as u64));
        }
        if lit
            && !mode.on_by_default(clock::minute_of_day())
            && let Some(touched) = screen.last_touch_ms()
        {
            let off_at = touched + dashboard_core::screen::IDLE_MS;
            sleep = sleep.min(Duration::from_millis(
                off_at.saturating_sub(Instant::now().as_millis()),
            ));
        }
        passes += 1;
        if pass_window.elapsed() >= Duration::from_secs(60) {
            log::info!("screen loop: {passes} passes in the last minute");
            (passes, pass_window) = (0, Instant::now());
        }
        match select3(
            Timer::after(sleep),
            touch_int::TOUCHED.wait(),
            device::SCREEN_WAKE.wait(),
        )
        .await
        {
            Either3::Second(()) => touch_pending = true,
            Either3::First(()) | Either3::Third(()) => {}
        }
    }
}
