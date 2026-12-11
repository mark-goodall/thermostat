//! Shared device state: settings, sessions, updater, the thermostat status, the SD card log and
//! what the network has found. Tasks reach it through [`Handle`]; all run on one executor, so a
//! `NoopRawMutex` suffices and each access borrows the device briefly.

use core::cell::RefCell;

use dashboard_core::history::History;
use dashboard_core::publish::Published;
use dashboard_core::settings::Settings;
use dashboard_core::status::Status;
use dashboard_core::view::Failure;
use dashboard_core::view::UpdateProgress;
use dashboard_core::web::{DeviceStatus, Discovered, Platform};
use embassy_boot_esp::updater::{BootStatus, UpdateError, Updater};
use embassy_embedded_hal::flash::partition::BlockingPartition;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant};
use esp_storage::FlashStorage;
use heapless::{String, Vec};
use thermostat_core::auth::Sessions;
use thermostat_core::platform::{BootState, Ota, OtaError, image_board};
use thermostat_core::store::{RecordLog, StoreError};

use crate::sd::Log;

pub const VERSION: &str = match option_env!("DASHBOARD_VERSION") {
    Some(v) => v,
    None => "dev",
};
/// Images built for this board carry `@dashboard` in their version (`xtask build --board dashboard`).
pub const BOARD: &str = "dashboard";
/// An update that has been silent this long no longer blocks a new one.
const OTA_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Wakes the screen loop when something it shows or acts on changes: a new status, saved
/// settings, a reboot request. Otherwise it sleeps (see `main`).
pub static SCREEN_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

pub type Flash = Mutex<NoopRawMutex, RefCell<FlashStorage<'static>>>;
pub type SettingsFlash = BlockingPartition<'static, NoopRawMutex, FlashStorage<'static>>;

pub struct Device {
    pub settings: Settings,
    store: RecordLog,
    settings_flash: SettingsFlash,
    sessions: Sessions,
    rng: esp_hal::rng::Rng,
    updater: Updater<'static, NoopRawMutex, FlashStorage<'static>>,
    pub boot: BootState,
    ota_activity: Option<Instant>,
    /// The update being received (bytes in all, bytes so far; 0 in all when none), and whether
    /// one has been staged, for the screen.
    update_len: u32,
    update_done: u32,
    update_staged: bool,
    pub network: String<48>,
    /// The WiFi signal in dBm, read every 10 s while connected.
    pub rssi: Option<i32>,
    /// What the screen shows (the last reading published, or a status read after Boost), and
    /// why it may be out of date.
    pub shown: Option<Status>,
    pub failure: Option<Failure>,
    /// Bumped whenever `shown`/`failure` change, so the screen knows to refresh.
    pub status_generation: u32,
    /// Readings published since the start, when the last came, and the thermostat that sent it.
    pub published: u32,
    pub last_published: Option<Instant>,
    pub publisher: String<64>,
    /// The last day of readings, for the zones' plots.
    pub history: History,
    /// The SD card log, if there is a card; and whether the last day has been read back from it.
    log: Option<Log>,
    log_loaded: bool,
    /// The SD card log's state, for the status page.
    pub sd: String<64>,
    pub discovered: Vec<Discovered, 8>,
    /// A Boost press waiting for the fetch task: (zone, on).
    pub boost_request: Option<(u8, bool)>,
    pub reboot_requested: bool,
}

impl Device {
    pub fn new(
        settings: Settings,
        store: RecordLog,
        settings_flash: SettingsFlash,
        mut updater: Updater<'static, NoopRawMutex, FlashStorage<'static>>,
        log: Result<Log, String<64>>,
    ) -> Self {
        let boot = match updater.status() {
            Ok(BootStatus::Booted) => BootState::Booted,
            Ok(BootStatus::Trial) => BootState::Trial,
            Ok(BootStatus::Reverted) => BootState::Reverted,
            _ => BootState::Unknown,
        };
        Self {
            settings,
            store,
            settings_flash,
            sessions: Sessions::new(),
            rng: esp_hal::rng::Rng::new(),
            updater,
            boot,
            ota_activity: None,
            update_len: 0,
            update_done: 0,
            update_staged: false,
            network: String::try_from("starting").unwrap(),
            rssi: None,
            shown: None,
            failure: None,
            status_generation: 0,
            published: 0,
            last_published: None,
            publisher: String::new(),
            history: History::new(),
            sd: match &log {
                Ok(l) => l.describe(),
                Err(why) => why.clone(),
            },
            log: log.ok(),
            log_loaded: false,
            discovered: Vec::new(),
            boost_request: None,
            reboot_requested: false,
        }
    }

    /// Confirm a trial image so the bootloader keeps it.
    pub fn confirm_boot(&mut self) -> Result<(), UpdateError> {
        if matches!(self.boot, BootState::Trial | BootState::Reverted) {
            self.updater.mark_booted()?;
            self.boot = BootState::Booted;
        }
        Ok(())
    }

    /// What the screen shows of a firmware update: receiving it (until it goes quiet for
    /// [`OTA_IDLE_TIMEOUT`]), or restarting to install it.
    pub fn update_progress(&self) -> Option<UpdateProgress> {
        if self.update_staged && self.reboot_requested {
            return Some(UpdateProgress::Installing);
        }
        let receiving = self.update_len > 0
            && self
                .ota_activity
                .is_some_and(|t| t.elapsed() < OTA_IDLE_TIMEOUT);
        receiving.then(|| {
            UpdateProgress::Receiving(
                (self.update_done as u64 * 100 / self.update_len as u64).min(100) as u8,
            )
        })
    }

    /// The access point's signal (dBm), `None` while not connected; the screen is woken only when
    /// its bars change.
    pub fn set_rssi(&mut self, rssi: Option<i32>) {
        let before = dashboard_core::view::wifi_bars(self.rssi);
        self.rssi = rssi;
        if dashboard_core::view::wifi_bars(rssi) != before {
            SCREEN_WAKE.signal(());
        }
    }

    pub fn set_network(&mut self, s: &str) {
        self.network.clear();
        let _ = self.network.push_str(&s[..s.len().min(48)]);
    }

    pub fn random_u64(&mut self) -> u64 {
        (self.rng.random() as u64) << 32 | self.rng.random() as u64
    }

    /// Record a fetch result: a new status, or a failure (the last status stays shown).
    pub fn fetched(&mut self, result: Result<Status, Failure>) {
        match result {
            Ok(s) => (self.shown, self.failure) = (Some(s), None),
            Err(f) => self.failure = Some(f),
        }
        self.status_generation = self.status_generation.wrapping_add(1);
        SCREEN_WAKE.signal(());
    }

    /// A reading the thermostat published: on the card, in the plots and on the screen. The first
    /// also sets the clock and brings back the last day from the card. Returns its number.
    pub fn record(&mut self, reading: Published) -> u32 {
        let sample = reading.sample.clone();
        crate::clock::set(sample.time);
        if let Some(log) = self.log.as_mut() {
            if !self.log_loaded {
                self.log_loaded = true;
                let started = Instant::now();
                self.history = log.load(sample.time);
                log::info!(
                    "sd: {} readings from the last day in {} ms",
                    self.history.len(),
                    started.elapsed().as_millis()
                );
            }
            if let Err(e) = log.append(&sample) {
                log.failures += 1;
                log::warn!("sd: writing a reading failed: {e:?}");
            }
            self.sd = log.describe();
        }
        self.history.push(sample);
        self.published = self.published.wrapping_add(1);
        self.last_published = Some(Instant::now());
        self.publisher = reading.thermostat.clone();
        let status = reading.status(self.shown.as_ref());
        self.fetched(Ok(status));
        self.published
    }

    /// A thermostat answered an mDNS browse; keep the newest address per hostname.
    pub fn discovered(&mut self, hostname: &str, address: [u8; 4]) {
        if let Some(d) = self
            .discovered
            .iter_mut()
            .find(|d| d.hostname.eq_ignore_ascii_case(hostname))
        {
            d.address = address;
        } else if let Ok(hostname) = String::try_from(hostname) {
            let _ = self.discovered.push(Discovered { hostname, address });
        }
    }
}

pub type Shared = Mutex<NoopRawMutex, RefCell<Device>>;

#[derive(Clone, Copy)]
pub struct Handle(pub &'static Shared);

impl Handle {
    pub fn with<R>(&self, f: impl FnOnce(&mut Device) -> R) -> R {
        self.0.lock(|d| f(&mut d.borrow_mut()))
    }
}

fn ota_error(e: UpdateError) -> OtaError {
    match e {
        UpdateError::Sequence => OtaError::Sequence,
        UpdateError::TooLarge => OtaError::TooLarge,
        UpdateError::Image(_) => OtaError::Invalid,
        UpdateError::Flash => OtaError::Flash,
        UpdateError::NotBooted => OtaError::NotConfirmed,
        UpdateError::Rejected => OtaError::WrongBoard,
    }
}

impl Ota for Handle {
    fn running_version(&self) -> &str {
        VERSION
    }

    fn ota_begin(&mut self, len: u32) -> Result<(), OtaError> {
        self.with(|d| {
            if d.ota_activity
                .is_some_and(|t| t.elapsed() < OTA_IDLE_TIMEOUT)
            {
                return Err(OtaError::Busy);
            }
            d.updater.begin(len).map_err(ota_error)?;
            d.ota_activity = Some(Instant::now());
            (d.update_len, d.update_done, d.update_staged) = (len, 0, false);
            SCREEN_WAKE.signal(());
            log::info!("update started ({len} bytes)");
            Ok(())
        })
    }

    fn ota_write(&mut self, offset: u32, data: &[u8]) -> Result<(), OtaError> {
        self.with(|d| {
            d.ota_activity = Some(Instant::now());
            d.updater.write(offset, data).map_err(ota_error)?;
            let before = d.update_progress();
            d.update_done = offset + data.len() as u32;
            if d.update_progress() != before {
                SCREEN_WAKE.signal(());
            }
            Ok(())
        })
    }

    fn ota_finish(&mut self) -> Result<String<32>, OtaError> {
        self.with(|d| {
            d.ota_activity = None;
            d.update_len = 0; // the receiving part is over, whatever the result
            SCREEN_WAKE.signal(());
            let header = d
                .updater
                .finish_checked(|h| {
                    let board = image_board(h.version_str());
                    if board != BOARD {
                        log::warn!(
                            "update {} is for the {board} board, not the {BOARD}",
                            h.version_str()
                        );
                    }
                    board == BOARD
                })
                .map_err(|e| {
                    log::warn!("update rejected: {e:?}");
                    ota_error(e)
                })?;
            log::info!(
                "update {} staged; swapped in on next boot",
                header.version_str()
            );
            d.update_staged = true;
            let mut v = String::new();
            let _ = v.push_str(header.version_str());
            Ok(v)
        })
    }

    fn ota_abort(&mut self) {
        self.with(|d| {
            d.ota_activity = None;
            d.update_len = 0;
            SCREEN_WAKE.signal(());
            d.updater.abort();
        })
    }
}

impl Platform for Handle {
    fn settings(&self) -> Settings {
        self.with(|d| d.settings.clone())
    }

    fn save_settings(&mut self, settings: &Settings) -> Result<(), StoreError> {
        self.with(|d| {
            let mut buf = [0u8; dashboard_core::settings::MAX_ENCODED];
            let n = settings.encode(&mut buf);
            d.store.save(&mut d.settings_flash, &buf[..n])?;
            d.settings.clone_from(settings);
            SCREEN_WAKE.signal(());
            Ok(())
        })
    }

    fn sessions<R>(&mut self, f: impl FnOnce(&mut Sessions) -> R) -> R {
        self.with(|d| f(&mut d.sessions))
    }

    fn random(&mut self, out: &mut [u8]) {
        self.with(|d| {
            for chunk in out.chunks_mut(4) {
                let r = d.rng.random().to_le_bytes();
                chunk.copy_from_slice(&r[..chunk.len()]);
            }
        })
    }

    fn now_ms(&self) -> u64 {
        Instant::now().as_millis()
    }

    fn status(&self) -> DeviceStatus {
        self.with(|d| DeviceStatus {
            uptime_s: Instant::now().as_secs(),
            network: d.network.clone(),
            rssi: d.rssi,
            shown: d.shown.clone(),
            failure: d.failure,
            published: d.published,
            publisher: d.publisher.clone(),
            heap_free: esp_alloc::HEAP.free(),
            touch_events: crate::screen::TOUCH_EVENTS.load(core::sync::atomic::Ordering::Relaxed),
            touch_errors: crate::screen::TOUCH_ERRORS.load(core::sync::atomic::Ordering::Relaxed),
            touch_interrupts: crate::touch_int::INTERRUPTS
                .load(core::sync::atomic::Ordering::Relaxed),
            touch_reads: crate::screen::TOUCH_READS.load(core::sync::atomic::Ordering::Relaxed),
            last_touch: match crate::screen::LAST_TOUCH.load(core::sync::atomic::Ordering::Relaxed)
            {
                u32::MAX => None,
                v => Some(((v >> 16) as u16, v as u16)),
            },
            sd: d.sd.clone(),
            plot_readings: d.history.len(),
            backlight: crate::screen::BACKLIGHT.load(core::sync::atomic::Ordering::Relaxed),
        })
    }

    fn discovered(&self) -> Vec<Discovered, 8> {
        self.with(|d| d.discovered.clone())
    }

    fn request_reboot(&mut self) {
        self.with(|d| d.reboot_requested = true);
        SCREEN_WAKE.signal(());
    }

    fn publish(&mut self, reading: Published) -> u32 {
        self.with(|d| d.record(reading))
    }

    fn now(&self) -> Option<dashboard_core::history::Stamp> {
        crate::clock::now()
    }

    fn with_history<R>(&self, f: impl FnOnce(&History) -> R) -> R {
        self.with(|d| f(&d.history))
    }

    fn log_files(&mut self) -> alloc::vec::Vec<(String<12>, u32)> {
        self.with(|d| d.log.as_mut().map(|l| l.files()).unwrap_or_default())
    }

    fn log_read(&mut self, name: &str, offset: u32, buf: &mut [u8]) -> Option<usize> {
        self.with(|d| {
            let log = d.log.as_mut()?;
            log.read_at(name, offset, buf)
                .map_err(|e| log::warn!("sd: reading {name}: {e:?}"))
                .ok()
        })
    }
}
