//! The SD card: logs each thermostat reading, and gives back the last day after a restart.
//!
//! The card is on SPI: CS 10, MOSI 11, SCK 12, MISO 13 (found by probing: CMD0 answered "idle" on
//! these pins). It runs at 400 kHz to start up, then 20 MHz. A card the FAT driver can't read (no
//! partition table, exFAT, a damaged file system) is formatted FAT32; a card that doesn't answer
//! is left alone. Writes are blocking: a reading is about 30 bytes a minute.

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write as _;

use dashboard_core::fat32;
use dashboard_core::history::{self, History, Sample, Stamp};
use embassy_time::Instant;
use embedded_hal_bus::spi::ExclusiveDevice;
use embedded_sdmmc::sdcard::spi::AcquireOpts;
use embedded_sdmmc::{
    Error, Mode, RawDirectory, RawVolume, SdCard, SdCardError, TimeSource, Timestamp, VolumeIdx,
    VolumeManager,
};
use esp_hal::Blocking;
use esp_hal::delay::Delay;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::spi::master::{Config, Spi};
use esp_hal::time::Rate;
use heapless::String;

type Card = SdCard<ExclusiveDevice<Spi<'static, Blocking>, Output<'static>, Delay>, Delay>;
type Volumes = VolumeManager<Card, Clock, 2, 2, 1>;
type SdError = Error<SdCardError>;

pub struct Pins {
    pub spi: esp_hal::peripherals::SPI3<'static>,
    pub cs: esp_hal::peripherals::GPIO10<'static>,
    pub mosi: esp_hal::peripherals::GPIO11<'static>,
    pub sck: esp_hal::peripherals::GPIO12<'static>,
    pub miso: esp_hal::peripherals::GPIO13<'static>,
}

/// File times from the thermostat's clock (local time, as FAT keeps it).
pub struct Clock;

impl TimeSource for Clock {
    fn get_timestamp(&self) -> Timestamp {
        let now = crate::clock::now();
        let fallback = Timestamp::from_calendar(1980, 1, 1, 0, 0, 0).unwrap();
        let Some(now) = now else {
            return fallback;
        };
        let (y, mo, d) = now.local_date();
        let (h, mi, s) = now.local_time_of_day();
        Timestamp::from_calendar(y as u16, mo as u8, d as u8, h as u8, mi as u8, s as u8)
            .unwrap_or(fallback)
    }
}

pub struct Log {
    volumes: Volumes,
    // Open for as long as the log is: the card stays in the dashboard.
    _volume: RawVolume,
    dir: RawDirectory,
    /// "SDHC 31.9 GB" and so on, for the status page.
    card: String<24>,
    pub written: u32,
    pub failures: u32,
}

/// What [`start`] found, for the status page when there is no log.
pub type Absent = String<64>;

/// Bring up the card and its file system (formatting it if unreadable). `feed` is called during a
/// format, which takes seconds on a large card, to keep the watchdog quiet.
pub fn start(p: Pins, feed: &mut dyn FnMut()) -> Result<Log, Absent> {
    let mut spi = Spi::new(p.spi, Config::default().with_frequency(Rate::from_khz(400)))
        .expect("sd spi config")
        .with_sck(p.sck)
        .with_mosi(p.mosi)
        .with_miso(p.miso);
    let cs = Output::new(p.cs, Level::High, OutputConfig::default());
    // At least 74 clocks with CS high before the first command, as the SD specification asks.
    let _ = spi.write(&[0xFF; 10]);
    let device = ExclusiveDevice::new(spi, cs, Delay::new()).expect("sd cs");
    // CRC off: the fitted card refuses CMD59 (CRC on), and SPI mode doesn't require it.
    let card = SdCard::new_with_options(
        device,
        Delay::new(),
        AcquireOpts {
            use_crc: false,
            acquire_retries: 50,
        },
    );
    let bytes = card.num_bytes().map_err(|e| {
        log::warn!("sd: no card ({e:?})");
        absent("no card")
    })?;
    card.spi(|d| {
        d.bus_mut()
            .apply_config(&Config::default().with_frequency(Rate::from_mhz(20)))
    })
    .expect("sd spi speed");
    let mut name: String<24> = String::new();
    use embedded_sdmmc::embedded_sdmmc_types::sdcard::CardType;
    let kind = match card.get_card_type() {
        Some(CardType::SD1) => "SDSC v1",
        Some(CardType::SD2) => "SDSC",
        Some(CardType::SdhcSdxc) => "SDHC/SDXC",
        None => "SD",
    };
    let _ = write!(
        name,
        "{kind} {}.{} GB",
        bytes / 1_000_000_000,
        bytes / 100_000_000 % 10
    );
    log::info!("sd: {name} ({} blocks)", bytes / 512);

    let volumes: Volumes = VolumeManager::new_with_limits(card, Clock, 0);
    let volume = match volumes.open_raw_volume(VolumeIdx(0)) {
        Ok(v) => v,
        Err(Error::FormatError(why)) => {
            log::warn!("sd: not readable as FAT ({why}); formatting it FAT32");
            let layout = fat32::Layout::for_card(bytes / 512).ok_or_else(|| {
                log::warn!("sd: card size not supported for FAT32");
                absent("card size not supported")
            })?;
            let started = Instant::now();
            let id = esp_hal::rng::Rng::new().random();
            volumes
                .device(|card| fat32::format(card, &layout, id, &mut *feed))
                .map_err(|e| {
                    log::warn!("sd: format failed: {e:?}");
                    absent("format failed")
                })?;
            log::info!(
                "sd: formatted in {} ms: {} clusters of {} KiB",
                started.elapsed().as_millis(),
                layout.clusters,
                layout.blocks_per_cluster / 2
            );
            volumes.open_raw_volume(VolumeIdx(0)).map_err(|e| {
                log::warn!("sd: formatted card won't open: {e:?}");
                absent("unreadable after format")
            })?
        }
        Err(e) => {
            log::warn!("sd: cannot read the card: {e:?}");
            return Err(absent("read error"));
        }
    };
    let dir = open_log_dir(&volumes, volume).map_err(|e| {
        log::warn!("sd: cannot open {}: {e:?}", history::DIR);
        absent("cannot open the log directory")
    })?;
    Ok(Log {
        volumes,
        _volume: volume,
        dir,
        card: name,
        written: 0,
        failures: 0,
    })
}

fn absent(why: &str) -> Absent {
    String::try_from(why).unwrap_or_default()
}

fn open_log_dir(volumes: &Volumes, volume: RawVolume) -> Result<RawDirectory, SdError> {
    let root = volumes.open_root_dir(volume)?;
    let dir = match volumes.open_dir(root, history::DIR) {
        Ok(d) => Ok(d),
        Err(Error::NotFound) => volumes
            .make_dir_in_dir(root, history::DIR)
            .and_then(|()| volumes.open_dir(root, history::DIR)),
        Err(e) => Err(e),
    };
    volumes.close_dir(root)?;
    dir
}

impl Log {
    /// Append a reading to its day's file.
    pub fn append(&mut self, sample: &Sample) -> Result<(), SdError> {
        let mut record = [0u8; history::MAX_RECORD];
        let n = sample.encode_record(&mut record);
        let name = history::file_name(sample.time.local_date());
        // Not ReadWriteCreateOrAppend: embedded-sdmmc 0.10 takes any error while looking the file
        // up (a failed read from this card) as "not there" and creates a second file of the same
        // name. Here only a real NotFound creates it; any other error fails this append.
        let mode = match self.volumes.find_directory_entry(self.dir, name.as_str()) {
            Ok(_) => Mode::ReadWriteAppend,
            Err(Error::NotFound) => Mode::ReadWriteCreate,
            Err(e) => return Err(e),
        };
        let file = self
            .volumes
            .open_file_in_dir(self.dir, name.as_str(), mode)?;
        // One write, then close: the file's length only grows once the whole record is on the card.
        let written = self.volumes.write(file, &record[..n]);
        let closed = self.volumes.close_file(file);
        written.and(closed)?;
        self.written += 1;
        Ok(())
    }

    /// The readings of the window ending at `latest`, from the card.
    pub fn load(&mut self, latest: Stamp) -> History {
        let mut history = History::new();
        let oldest = latest.utc.saturating_sub(history::WINDOW_S);
        for name in history::window_files(latest) {
            let bytes = match self.read_file(name.as_str()) {
                Ok(b) => b,
                Err(Error::NotFound) => continue,
                Err(e) => {
                    log::warn!("sd: reading {name}: {e:?}");
                    continue;
                }
            };
            let good = Sample::decode_records(&bytes, |s| {
                if s.time.utc >= oldest && s.time.utc <= latest.utc {
                    history.push(s);
                }
            });
            if good < bytes.len() {
                log::warn!(
                    "sd: {name}: {} bytes at the end don't decode",
                    bytes.len() - good
                );
            }
        }
        history
    }

    /// The log files and their sizes, by name (so by date).
    pub fn files(&mut self) -> Vec<(String<12>, u32)> {
        let mut files = Vec::new();
        let listed = self.volumes.iterate_dir(self.dir, |e| {
            if !e.attributes.is_directory() && !e.attributes.is_volume() {
                let mut name = String::new();
                let _ = write!(name, "{}", e.name);
                files.push((name, e.size));
            }
            core::ops::ControlFlow::Continue(())
        });
        if let Err(e) = listed {
            log::warn!("sd: listing {}: {e:?}", history::DIR);
        }
        files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        files
    }

    /// Up to `buf.len()` bytes of log file `name` from `offset`; 0 at the end.
    pub fn read_at(&mut self, name: &str, offset: u32, buf: &mut [u8]) -> Result<usize, SdError> {
        let file = self
            .volumes
            .open_file_in_dir(self.dir, name, Mode::ReadOnly)?;
        let result = (|| -> Result<usize, SdError> {
            self.volumes.file_seek_from_start(file, offset)?;
            let mut at = 0;
            while at < buf.len() {
                match self.volumes.read(file, &mut buf[at..])? {
                    0 => break,
                    n => at += n,
                }
            }
            Ok(at)
        })();
        let closed = self.volumes.close_file(file);
        let n = result?;
        closed?;
        Ok(n)
    }

    fn read_file(&mut self, name: &str) -> Result<Vec<u8>, SdError> {
        let file = self
            .volumes
            .open_file_in_dir(self.dir, name, Mode::ReadOnly)?;
        let result = (|| -> Result<Vec<u8>, SdError> {
            let mut bytes = alloc::vec![0u8; self.volumes.file_length(file)? as usize];
            let mut at = 0;
            while at < bytes.len() {
                match self.volumes.read(file, &mut bytes[at..])? {
                    0 => break,
                    n => at += n,
                }
            }
            bytes.truncate(at);
            Ok(bytes)
        })();
        let closed = self.volumes.close_file(file);
        let bytes = result?;
        closed?;
        Ok(bytes)
    }

    /// For the status page.
    pub fn describe(&self) -> String<64> {
        let mut s = String::new();
        let _ = write!(s, "{}, {} readings logged", self.card, self.written);
        if self.failures > 0 {
            let _ = write!(s, ", {} failed", self.failures);
        }
        s
    }
}
