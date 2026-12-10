//! End-to-end update cycle on a simulated NOR flash: stage an image with the
//! app-side updater, let the bootloader logic swap it in, then confirm or revert.

use core::cell::RefCell;

use embassy_boot::State;
use embassy_boot_esp::boot;
use embassy_boot_esp::image::{self, CHIP_ESP32, ESP32, Header, ImageError};
use embassy_boot_esp::partition::{self, BootPartitions, Partition};
use embassy_boot_esp::{BootStatus, UpdateError, Updater};
use embassy_sync::blocking_mutex::{Mutex, raw::NoopRawMutex};
use embedded_storage::nor_flash::{
    ErrorType, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};

const SIZE: usize = 0x100000;

/// NOR semantics: erase sets 0xFF, writes can only clear bits. `power` counts down the erases and
/// writes left before a simulated power cut: that one fails (a write half done, an erase not at
/// all), as does everything after it until it is cleared. The last field counts the erases and
/// writes done.
struct MemFlash(Vec<u8>, Option<usize>, usize);

impl MemFlash {
    /// Whether this operation still has power.
    fn powered(&mut self) -> bool {
        self.2 += 1;
        match &mut self.1 {
            None => true,
            Some(0) => false,
            Some(n) => {
                *n -= 1;
                true
            }
        }
    }
}

#[derive(Debug)]
struct FlashErr;
impl NorFlashError for FlashErr {
    fn kind(&self) -> NorFlashErrorKind {
        NorFlashErrorKind::Other
    }
}
impl ErrorType for MemFlash {
    type Error = FlashErr;
}
impl ReadNorFlash for MemFlash {
    const READ_SIZE: usize = 4;
    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), FlashErr> {
        assert_eq!(offset % 4, 0);
        bytes.copy_from_slice(&self.0[offset as usize..offset as usize + bytes.len()]);
        Ok(())
    }
    fn capacity(&self) -> usize {
        self.0.len()
    }
}
impl NorFlash for MemFlash {
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = 4096;
    fn erase(&mut self, from: u32, to: u32) -> Result<(), FlashErr> {
        assert_eq!(from % 4096, 0);
        assert_eq!(to % 4096, 0);
        if !self.powered() {
            return Err(FlashErr);
        }
        self.0[from as usize..to as usize].fill(0xFF);
        Ok(())
    }
    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), FlashErr> {
        assert_eq!(offset % 4, 0);
        assert_eq!(bytes.len() % 4, 0);
        let powered = self.powered();
        let done = if powered {
            bytes.len()
        } else {
            bytes.len() / 2
        };
        for (d, s) in self.0[offset as usize..].iter_mut().zip(&bytes[..done]) {
            *d &= *s;
        }
        if powered { Ok(()) } else { Err(FlashErr) }
    }
}

fn table() -> Vec<u8> {
    partition::encode(
        &[
            Partition::new(
                "bootstate",
                partition::TYPE_BOOT,
                partition::SUBTYPE_STATE,
                0x9000,
                0x2000,
            ),
            Partition::new(
                "active",
                partition::TYPE_APP,
                partition::SUBTYPE_FACTORY,
                0x10000,
                0x60000,
            ),
            Partition::new(
                "dfu",
                partition::TYPE_BOOT,
                partition::SUBTYPE_DFU,
                0x70000,
                0x61000,
            ),
        ],
        None,
    )
}

fn make_image(version: &str, fill: u8) -> Vec<u8> {
    image::build(
        CHIP_ESP32,
        &ESP32,
        0x4008_0400,
        version,
        &[
            (0x3F40_0020, vec![fill; 5000]),
            (0x400D_0020, vec![fill; 9000]),
            (0x4008_0000, vec![fill; 2000]),
        ],
    )
    .unwrap()
}

struct Device {
    flash: Mutex<NoopRawMutex, RefCell<MemFlash>>,
    parts: BootPartitions,
}

#[repr(align(32))]
struct Aligned([u8; 4096]);

impl Device {
    fn new(initial: &[u8]) -> Self {
        let mut mem = vec![0xFF; SIZE];
        let t = table();
        mem[0x8000..0x8000 + t.len()].copy_from_slice(&t);
        let parts = BootPartitions::from_table(&t).unwrap();
        mem[parts.active.offset as usize..][..initial.len()].copy_from_slice(initial);
        Self {
            flash: Mutex::new(RefCell::new(MemFlash(mem, None, 0))),
            parts,
        }
    }

    fn boot(&self) -> Result<(State, String), ImageError> {
        self.try_boot().expect("flash error")
    }

    /// A boot that may lose power (see [`Device::power_cut_after`]): `Err` if it did.
    fn try_boot(&self) -> Result<Result<(State, String), ImageError>, boot::BootError> {
        let mut buf = Aligned([0; 4096]);
        let p = boot::prepare(
            &self.flash,
            &self.parts,
            &mut buf.0,
            CHIP_ESP32,
            &ESP32,
            false,
        )?;
        Ok(p.image
            .map(|i| (p.state, i.header.version_str().to_string())))
    }

    /// Lose power after this many more flash erases and writes; `None` restores it.
    fn power_cut_after(&self, ops: Option<usize>) {
        self.flash.lock(|f| f.borrow_mut().1 = ops);
    }

    /// Boot, losing power after `ops` erases and writes, then boot again with power; returns the
    /// second boot's result.
    fn boot_through_power_cut(&self, ops: usize) -> (State, String) {
        self.power_cut_after(Some(ops));
        let first = self.try_boot();
        self.power_cut_after(None);
        match first {
            Ok(done) => done.unwrap(), // finished within `ops`
            Err(_) => self.boot().unwrap(),
        }
    }

    fn mem(&self, from: u32, len: usize) -> Vec<u8> {
        self.flash
            .lock(|f| f.borrow().0[from as usize..][..len].to_vec())
    }

    fn updater<'a>(&'a self, buf: &'a mut [u8]) -> Updater<'a, NoopRawMutex, MemFlash> {
        Updater::new(&self.flash, &self.parts, buf, CHIP_ESP32, &ESP32)
    }

    fn upload(&self, img: &[u8], chunk: usize) -> Result<(), UpdateError> {
        let mut buf = Aligned([0; 4096]);
        let mut up = self.updater(&mut buf.0[..4]);
        up.begin(img.len() as u32)?;
        for (i, c) in img.chunks(chunk).enumerate() {
            up.write((i * chunk) as u32, c)?;
        }
        up.finish().map(|_| ())
    }

    fn upload_checked(
        &self,
        img: &[u8],
        accept: impl FnOnce(&Header) -> bool,
    ) -> Result<(), UpdateError> {
        let mut buf = Aligned([0; 4096]);
        let mut up = self.updater(&mut buf.0[..4]);
        up.begin(img.len() as u32)?;
        up.write(0, img)?;
        up.finish_checked(accept).map(|_| ())
    }

    fn status(&self) -> BootStatus {
        let mut buf = [0u8; 4];
        self.updater(&mut buf).status().unwrap()
    }

    fn confirm(&self) {
        let mut buf = [0u8; 4];
        self.updater(&mut buf).mark_booted().unwrap();
    }
}

#[test]
fn update_confirm_cycle() {
    let dev = Device::new(&make_image("1.0.0", 0x11));
    assert_eq!(dev.boot().unwrap(), (State::Boot, "1.0.0".into()));

    dev.upload(&make_image("2.0.0", 0x22), 1000).unwrap();
    assert_eq!(dev.boot().unwrap(), (State::Swap, "2.0.0".into()));
    assert_eq!(dev.status(), BootStatus::Trial);
    dev.confirm();
    assert_eq!(dev.boot().unwrap(), (State::Boot, "2.0.0".into()));
    assert_eq!(dev.status(), BootStatus::Booted);
}

#[test]
fn unconfirmed_update_reverts() {
    let dev = Device::new(&make_image("1.0.0", 0x11));
    dev.upload(&make_image("2.0.0", 0x22), 4096).unwrap();
    assert_eq!(dev.boot().unwrap().1, "2.0.0");
    // No mark_booted: the next reset goes back to the old image.
    assert_eq!(dev.boot().unwrap(), (State::Revert, "1.0.0".into()));
    assert_eq!(dev.status(), BootStatus::Reverted);
    // A reverted device accepts a new update.
    dev.upload(&make_image("3.0.0", 0x33), 777).unwrap();
    assert_eq!(dev.boot().unwrap().1, "3.0.0");
}

#[test]
fn corrupt_upload_is_rejected() {
    let dev = Device::new(&make_image("1.0.0", 0x11));
    let mut img = make_image("2.0.0", 0x22);
    let n = img.len();
    img[n / 2] ^= 1;
    assert_eq!(
        dev.upload(&img, 1000),
        Err(UpdateError::Image(ImageError::HashMismatch))
    );
    assert_eq!(dev.boot().unwrap(), (State::Boot, "1.0.0".into()));
}

#[test]
fn refused_image_is_not_staged() {
    let dev = Device::new(&make_image("1.0.0", 0x11));
    assert_eq!(
        dev.upload_checked(&make_image("2.0.0@dual", 0x22), |h| !h
            .version_str()
            .contains('@')),
        Err(UpdateError::Rejected)
    );
    assert_eq!(dev.boot().unwrap(), (State::Boot, "1.0.0".into()));
    dev.upload_checked(&make_image("2.0.0", 0x22), |_| true)
        .unwrap();
    assert_eq!(dev.boot().unwrap().1, "2.0.0");
}

#[test]
fn trial_image_cannot_be_updated() {
    let dev = Device::new(&make_image("1.0.0", 0x11));
    dev.upload(&make_image("2.0.0", 0x22), 1000).unwrap();
    dev.boot().unwrap();
    assert_eq!(
        dev.upload(&make_image("3.0.0", 0x33), 1000),
        Err(UpdateError::NotBooted)
    );
}

#[test]
fn out_of_order_chunks_rejected() {
    let dev = Device::new(&make_image("1.0.0", 0x11));
    let mut buf = [0u8; 4];
    let mut up = dev.updater(&mut buf);
    up.begin(5000).unwrap();
    up.write(0, &[0; 100]).unwrap();
    assert_eq!(up.write(200, &[0; 100]), Err(UpdateError::Sequence));
}

/// An image of about `kib` KiB (most of it one flash segment).
fn sized_image(version: &str, fill: u8, kib: usize) -> Vec<u8> {
    image::build(
        CHIP_ESP32,
        &ESP32,
        0x4008_0400,
        version,
        &[
            (0x3F40_0020, vec![fill; 1000]),
            (0x400D_0020, vec![fill; kib * 1024]),
            (0x4008_0000, vec![fill; 2000]),
        ],
    )
    .unwrap()
}

const PAGE: u32 = 4096;

/// Flash erases and writes in the swap and in the revert of `new` over `old`.
fn ops_to_finish(old: &[u8], new: &[u8]) -> (usize, usize) {
    let dev = Device::new(old);
    dev.upload(new, 4096).unwrap();
    let ops = || dev.flash.lock(|f| f.borrow().2);
    let before = ops();
    assert_eq!(dev.boot().unwrap().0, State::Swap);
    let swapped = ops();
    assert_eq!(dev.boot().unwrap().0, State::Revert);
    (swapped - before, ops() - swapped)
}

#[test]
fn swap_moves_only_the_new_image() {
    // The old image fills most of the 96-page slot; the new one about a third of it.
    let old = sized_image("1.0.0", 0x11, 150);
    let new = make_image("2.0.0", 0x22);
    let pages = (new.len() as u32).div_ceil(PAGE);
    assert!(
        pages < 40 && old.len() > 60 * PAGE as usize,
        "{pages}, {}",
        old.len()
    );
    let dev = Device::new(&old);
    let active = dev.parts.active.offset;
    let tail_before = dev.mem(active + pages * PAGE, old.len() - (pages * PAGE) as usize);
    dev.upload(&new, 1000).unwrap();
    assert_eq!(dev.boot().unwrap(), (State::Swap, "2.0.0".into()));
    // Beyond the new image the old one is as it was.
    assert_eq!(
        dev.mem(active + pages * PAGE, tail_before.len()),
        tail_before
    );
    // No confirmation: the revert brings back all of the longer old image (boot hashes it).
    assert_eq!(dev.boot().unwrap(), (State::Revert, "1.0.0".into()));
    assert_eq!(dev.mem(active, old.len()), old);

    // And the other way round: a long image over a short one.
    let dev = Device::new(&new);
    dev.upload(&old, 1000).unwrap();
    assert_eq!(dev.boot().unwrap().1, "1.0.0");
    dev.confirm();
    assert_eq!(dev.boot().unwrap(), (State::Boot, "1.0.0".into()));
}

#[test]
fn swap_time_follows_the_image_not_the_slot() {
    // Each page copy is an erase, a page write and a progress write, two copies a page: so the
    // new image's pages, not the slot's 96.
    let new = make_image("2.0.0", 0x22);
    let pages = new.len().div_ceil(PAGE as usize);
    let (swap, revert) = ops_to_finish(&sized_image("1.0.0", 0x11, 150), &new);
    // Plus the swap-length record, and the revert's closing state erase and magic.
    assert_eq!(swap, pages * 6 + 1);
    assert_eq!(revert, pages * 6 + 3);
}

#[test]
fn power_cut_anywhere_in_a_swap_or_revert() {
    let old = sized_image("1.0.0", 0x11, 30);
    let new = sized_image("2.0.0", 0x22, 18);
    let (swap_ops, revert_ops) = ops_to_finish(&old, &new);
    for cut in 0..=swap_ops {
        let dev = Device::new(&old);
        dev.upload(&new, 4096).unwrap();
        assert_eq!(
            dev.boot_through_power_cut(cut),
            (State::Swap, "2.0.0".into()),
            "swap cut after {cut}"
        );
        // A second cut, in the revert.
        let reverted = dev.boot_through_power_cut(cut.min(revert_ops));
        assert_eq!(
            reverted,
            (State::Revert, "1.0.0".into()),
            "revert cut after {cut}"
        );
        assert_eq!(dev.mem(dev.parts.active.offset, old.len()), old);
    }
}

#[test]
fn a_swap_begun_by_the_old_bootloader_finishes_whole() {
    // The old bootloader swapped the whole slot and kept no record; it lost power part way.
    let old = sized_image("1.0.0", 0x11, 150);
    let new = make_image("2.0.0", 0x22);
    for cut in [1, 7, 40, 95] {
        let dev = Device::new(&old);
        dev.upload(&new, 4096).unwrap();
        dev.power_cut_after(Some(cut));
        {
            let p = &dev.parts;
            let mut bl = embassy_boot::BootLoader::new(embassy_boot::BootLoaderConfig {
                active: embassy_embedded_hal::flash::partition::BlockingPartition::new(
                    &dev.flash,
                    p.active.offset,
                    p.active.size,
                ),
                dfu: embassy_embedded_hal::flash::partition::BlockingPartition::new(
                    &dev.flash,
                    p.dfu.offset,
                    p.dfu.size,
                ),
                state: embassy_embedded_hal::flash::partition::BlockingPartition::new(
                    &dev.flash,
                    p.state.offset,
                    p.state.size,
                ),
            });
            let mut buf = Aligned([0; 4096]);
            assert!(
                bl.prepare_boot(&mut buf.0).is_err(),
                "cut {cut} came too late"
            );
        }
        dev.power_cut_after(None);
        // The new bootloader carries on with the whole slot: the new image runs, and the old one
        // comes back whole.
        assert_eq!(
            dev.boot().unwrap(),
            (State::Swap, "2.0.0".into()),
            "cut {cut}"
        );
        assert_eq!(
            dev.boot().unwrap(),
            (State::Revert, "1.0.0".into()),
            "cut {cut}"
        );
    }
}

#[test]
fn blank_flash_reports_bad_image() {
    let dev = Device::new(&[]);
    assert_eq!(dev.boot().err(), Some(ImageError::BadMagic));
}
