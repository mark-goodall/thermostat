//! Chip-independent half of the bootloader: run embassy-boot and pick the
//! image to start. The ESP32 specific half (ROM flash access, MMU, jump) lives
//! in [`crate::bootloader`].

use core::cell::RefCell;

use embassy_boot::{BootLoader, BootLoaderConfig, State};
use embassy_embedded_hal::flash::partition::BlockingPartition;
use embassy_sync::blocking_mutex::{Mutex, raw::RawMutex};
use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};

use crate::image::{self, ImageError, ImageInfo, MemoryMap};
use crate::partition::BootPartitions;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootError {
    Flash,
}

pub struct Prepared {
    /// What embassy-boot did: plain boot, swapped in an update, or reverted.
    pub state: State,
    /// The active image, or why it cannot be started.
    pub image: Result<ImageInfo, ImageError>,
    /// Bytes of the active partition a swap or revert moved (see [`swap_size`]); `None` when
    /// there was neither.
    pub swapped: Option<u32>,
}

/// embassy-boot's page: its erase size (4 KiB on both chips).
const PAGE: u32 = 4096;
/// The swap-length record: the last [`RECORD_SLOTS`] 8-byte slots of the state partition.
const RECORD_SLOTS: u32 = 4;
const SLOT_LEN: u32 = 8;
const ERASED: [u8; 8] = [0xFF; 8];

/// How much of the active partition an update's swap (and a revert of it) moves, in bytes.
///
/// embassy-boot swaps as many pages as the active partition it is given, so it is given one just
/// large enough for the new image (a 1.6 MB image in a 6 MiB slot swaps in a quarter of the
/// time). Pages beyond it are never touched by the swap, so a revert still restores the whole of
/// the old image, however long.
///
/// The size must be the same on every boot of one swap, including one resumed after a power cut,
/// so it is recorded in the state partition before the first page moves: in the last 32 bytes,
/// clear of embassy-boot's magic and progress words, and erased with them when an update is
/// staged, confirmed or reverted. A slot holds the page count and its complement (a torn write
/// shows as a mismatch, and the next free slot is used). With no record but progress already
/// made (a swap started by a bootloader that swapped the whole partition), or no valid image in
/// DFU, the whole partition is swapped, as before.
pub fn swap_size<F: NorFlash>(
    dfu: &mut F,
    state: &mut F,
    active_size: u32,
) -> Result<u32, F::Error> {
    let full_pages = active_size / PAGE;
    let records = state.capacity() as u32 - RECORD_SLOTS * SLOT_LEN;
    // embassy-boot's magic, progress-validity and 4 progress words a page, 4 bytes each.
    if (2 + 4 * full_pages) * 4 > records {
        return Ok(active_size); // no room for a record in this layout
    }
    let mut slot = [0u8; SLOT_LEN as usize];
    let mut free = None;
    for i in 0..RECORD_SLOTS {
        state.read(records + i * SLOT_LEN, &mut slot)?;
        let pages = u32::from_le_bytes(slot[..4].try_into().unwrap());
        let check = u32::from_le_bytes(slot[4..].try_into().unwrap());
        if pages == !check && (1..=full_pages).contains(&pages) {
            return Ok(pages * PAGE);
        }
        if slot == ERASED && free.is_none() {
            free = Some(i);
        }
    }
    // No record: the swap must not have started (progress word 0 is still erased).
    let mut progress = [0u8; 4];
    state.read(2 * 4, &mut progress)?;
    let mut head = [0u8; image::HEADER_LEN];
    dfu.read(0, &mut head)?;
    let pages = match image::Header::parse(&head) {
        Ok(h) if progress == [0xFF; 4] => h.total_len().div_ceil(PAGE).clamp(1, full_pages),
        _ => return Ok(active_size),
    };
    if let Some(i) = free {
        slot[..4].copy_from_slice(&pages.to_le_bytes());
        slot[4..].copy_from_slice(&(!pages).to_le_bytes());
        state.write(records + i * SLOT_LEN, &slot)?;
        Ok(pages * PAGE)
    } else {
        Ok(active_size) // every slot torn: nowhere to record it
    }
}

/// Run embassy-boot's swap/revert logic, then validate the active image.
///
/// Only flash errors fail outright. An invalid image is reported in
/// [`Prepared::image`] together with the boot state, so the caller can decide
/// between resetting (a bad trial image reverts on the next boot) and waiting
/// for a reflash.
///
/// The full SHA-256 check runs after a swap or revert (the image has just
/// been copied page by page). On a normal boot only the structure is checked, which keeps
/// boot time short; the image was hashed before it was accepted for update.
pub fn prepare<M: RawMutex, F: NorFlash>(
    flash: &Mutex<M, RefCell<F>>,
    parts: &BootPartitions,
    aligned: &mut [u8],
    chip: u8,
    map: &MemoryMap,
    always_verify: bool,
) -> Result<Prepared, BootError> {
    let loader = |active_size: u32| {
        BootLoader::new(BootLoaderConfig {
            active: BlockingPartition::new(flash, parts.active.offset, active_size),
            dfu: BlockingPartition::new(flash, parts.dfu.offset, parts.dfu.size),
            state: BlockingPartition::new(flash, parts.state.offset, parts.state.size),
        })
    };
    let found = loader(parts.active.size)
        .read_state(aligned)
        .map_err(|_| BootError::Flash)?;
    let swap_size = if found == State::Swap {
        swap_size(
            &mut BlockingPartition::new(flash, parts.dfu.offset, parts.dfu.size),
            &mut BlockingPartition::new(flash, parts.state.offset, parts.state.size),
            parts.active.size,
        )
        .map_err(|_| BootError::Flash)?
    } else {
        parts.active.size
    };
    let mut bl = loader(swap_size);
    let mut state = bl.prepare_boot(aligned).map_err(|_| BootError::Flash)?;
    // prepare_boot reports the state it found (Swap) even when it went on to
    // revert an unconfirmed image; the state partition tells the two apart.
    if state == State::Swap
        && bl.read_state(aligned).map_err(|_| BootError::Flash)? == State::Revert
    {
        state = State::Revert;
    }

    let mut active = BlockingPartition::new(flash, parts.active.offset, parts.active.size);
    let mut head = [0u8; image::HEADER_LEN + image::MAX_SEGMENTS * image::SEGMENT_ENTRY_LEN];
    active.read(0, &mut head).map_err(|_| BootError::Flash)?;
    // Pages were just copied around: hash the whole image before running it.
    let verify = always_verify || matches!(state, State::Swap | State::Revert);
    let image = image::inspect(&head, parts.active.size, chip, map).and_then(|info| {
        if verify {
            image::verify(&info.header, aligned, |off, b| active.read(off, b))?;
        }
        Ok(info)
    });
    Ok(Prepared {
        state,
        image,
        swapped: (found == State::Swap).then_some(swap_size),
    })
}
