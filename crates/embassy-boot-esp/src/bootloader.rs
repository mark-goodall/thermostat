//! Second-stage bootloader runtime for the ESP32 and ESP32-S3 (feature `esp32` or `esp32s3`).
//!
//! Runs from IRAM/DRAM regions that the application never loads into (the same
//! ones ESP-IDF's bootloader uses) on the ROM's stack. It uses only mask-ROM
//! routines (plus the ROM patches shipped in `esp-rom-sys`) for flash, cache
//! and UART, so it needs no HAL. The chip-specific parts (watchdogs, flash
//! size, cache/MMU set-up and the jump to the app) are in [`chip`].

use core::cell::RefCell;
use core::fmt::{self, Write};

use embassy_boot::State;
use embassy_sync::blocking_mutex::{Mutex, raw::NoopRawMutex};
use embedded_storage::nor_flash::{
    ErrorType, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};
use esp_rom_sys::rom::spiflash::{
    esp_rom_spiflash_erase_sector, esp_rom_spiflash_read, esp_rom_spiflash_unlock,
    esp_rom_spiflash_write,
};

use crate::boot;
use crate::image::{ImageInfo, MMU_PAGE, SegmentKind};
use crate::partition::{self, BootPartitions};

#[cfg(all(feature = "esp32", feature = "esp32s3"))]
compile_error!("embassy-boot-esp: enable only one of the `esp32` and `esp32s3` features");
#[cfg(not(any(feature = "esp32", feature = "esp32s3")))]
compile_error!(
    "embassy-boot-esp: the `bootloader` feature needs a chip feature, `esp32` or `esp32s3`"
);

// ROM routines with the same name and behaviour on both chips.
unsafe extern "C" {
    fn uart_tx_one_char(c: u8) -> i32;
    fn uart_tx_flush(uart: u8);
    fn software_reset() -> !;
    fn ets_delay_us(us: u32);
}

/// The ROM's description of the SPI flash chip (`esp_rom_spiflash_chip_t`).
#[repr(C)]
struct RomFlashChip {
    device_id: u32,
    chip_size: u32,
    block_size: u32,
    sector_size: u32,
    page_size: u32,
    status_mask: u32,
}

pub struct Config {
    /// Size of the SPI flash chip in bytes.
    pub flash_size: u32,
    /// Hash the active image on every boot, not only after a swap.
    pub always_verify: bool,
    /// Draw the swap's progress on the dashboard's panel (feature `bootloader-s3-panel`; see
    /// [`crate::progress`]).
    pub swap_progress: bool,
}

/// Console output through the ROM UART routine (UART0, as set up by the ROM).
pub struct RomUart;

impl Write for RomUart {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            unsafe { uart_tx_one_char(b) };
        }
        Ok(())
    }
}

#[macro_export]
macro_rules! bl_println {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = writeln!($crate::bootloader::RomUart, $($arg)*);
    }};
}
use bl_println as println;

/// Whole-chip flash access through the ROM SPI flash routines.
pub struct RomFlash {
    size: u32,
}

#[derive(Debug)]
pub struct RomFlashError(pub i32);

impl NorFlashError for RomFlashError {
    fn kind(&self) -> NorFlashErrorKind {
        NorFlashErrorKind::Other
    }
}

impl ErrorType for RomFlash {
    type Error = RomFlashError;
}

const BOUNCE_WORDS: usize = 64;

fn check(rc: i32) -> Result<(), RomFlashError> {
    if rc == 0 {
        Ok(())
    } else {
        Err(RomFlashError(rc))
    }
}

impl ReadNorFlash for RomFlash {
    const READ_SIZE: usize = 4;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        // The ROM wants word-aligned buffers; go through a bounce buffer.
        let mut bounce = [0u32; BOUNCE_WORDS];
        for (i, chunk) in bytes.chunks_mut(BOUNCE_WORDS * 4).enumerate() {
            let len = (chunk.len() + 3) & !3;
            let at = offset + (i * BOUNCE_WORDS * 4) as u32;
            check(unsafe { esp_rom_spiflash_read(at, bounce.as_mut_ptr(), len as u32) })?;
            let src =
                unsafe { core::slice::from_raw_parts(bounce.as_ptr() as *const u8, chunk.len()) };
            chunk.copy_from_slice(src);
        }
        Ok(())
    }

    fn capacity(&self) -> usize {
        self.size as usize
    }
}

impl NorFlash for RomFlash {
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = 4096;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        for sector in from / 4096..to / 4096 {
            check(unsafe { esp_rom_spiflash_erase_sector(sector) })?;
            swap_progress();
        }
        Ok(())
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        let mut bounce = [0u32; BOUNCE_WORDS];
        for (i, chunk) in bytes.chunks(BOUNCE_WORDS * 4).enumerate() {
            let dst = unsafe {
                core::slice::from_raw_parts_mut(bounce.as_mut_ptr() as *mut u8, chunk.len())
            };
            dst.copy_from_slice(chunk);
            let at = offset + (i * BOUNCE_WORDS * 4) as u32;
            check(unsafe { esp_rom_spiflash_write(at, bounce.as_ptr(), chunk.len() as u32) })?;
        }
        Ok(())
    }
}

fn reg_write(addr: u32, val: u32) {
    unsafe { core::ptr::write_volatile(addr as *mut u32, val) }
}

fn reg_clear_bits(addr: u32, bits: u32) {
    unsafe {
        core::ptr::write_volatile(
            addr as *mut u32,
            core::ptr::read_volatile(addr as *const u32) & !bits,
        )
    }
}

#[allow(dead_code)] // only the ESP32-S3 sets bits
fn reg_set_bits(addr: u32, bits: u32) {
    unsafe {
        core::ptr::write_volatile(
            addr as *mut u32,
            core::ptr::read_volatile(addr as *const u32) | bits,
        )
    }
}

/// Write key for the timer-group and RTC watchdog protect registers (both chips).
const WDT_KEY: u32 = 0x50D8_3AA1;

#[cfg(feature = "esp32")]
mod chip {
    //! ESP32: per-CPU cache MMUs set up through the ROM's `cache_flash_mmu_set`.

    use super::*;
    use crate::image::{CHIP_ESP32, ESP32, MemoryMap};

    pub const CHIP: u8 = CHIP_ESP32;
    pub const MAP: &MemoryMap = &ESP32;

    unsafe extern "C" {
        fn Cache_Read_Disable_rom(cpu: u32);
        fn Cache_Flush_rom(cpu: u32);
        fn Cache_Read_Enable_rom(cpu: u32);
        fn cache_flash_mmu_set_rom(
            cpu: u32,
            pid: u32,
            vaddr: u32,
            paddr: u32,
            psize: u32,
            num: u32,
        ) -> u32;
        fn mmu_init(cpu: u32);
        static mut g_rom_flashchip: RomFlashChip;
    }

    /// The ROM arms the RTC and TIMG0 watchdogs in "flash boot" mode. A swap can
    /// take tens of seconds, so turn them off; the application configures its own.
    pub fn disable_watchdogs() {
        for timg in [0x3FF5_F000, 0x3FF6_0000] {
            reg_write(timg + 0x64, WDT_KEY); // WDTWPROTECT
            reg_write(timg + 0x48, 0); // WDTCONFIG0
            reg_write(timg + 0x64, 0);
        }
        const RTC_CNTL: u32 = 0x3FF4_8000;
        reg_write(RTC_CNTL + 0xA4, WDT_KEY);
        reg_write(RTC_CNTL + 0x8C, 0);
        reg_write(RTC_CNTL + 0xA4, 0);
    }

    /// Tell the ROM flash routines how big the chip is (they refuse addresses beyond it).
    pub unsafe fn set_flash_size(size: u32) {
        unsafe { (*(&raw mut g_rom_flashchip)).chip_size = size };
    }

    /// Map flash segments, copy RAM segments and jump to the entry point.
    ///
    /// # Safety
    /// `info` must describe a validated image located at flash `base`.
    pub unsafe fn start(info: &ImageInfo, base: u32) -> ! {
        unsafe {
            for cpu in 0..2 {
                Cache_Read_Disable_rom(cpu);
                Cache_Flush_rom(cpu);
                mmu_init(cpu);
            }
            for seg in info.segments() {
                let paddr = base + seg.offset;
                match seg.kind {
                    SegmentKind::Flash => {
                        let vstart = seg.vaddr & !(MMU_PAGE - 1);
                        let pstart = paddr & !(MMU_PAGE - 1);
                        let pages = ((seg.vaddr % MMU_PAGE) + seg.len).div_ceil(MMU_PAGE);
                        for cpu in 0..2 {
                            let rc = cache_flash_mmu_set_rom(cpu, 0, vstart, pstart, 64, pages);
                            if rc != 0 {
                                println!("mmu map {:#x} failed: {}", vstart, rc);
                                halt("mmu");
                            }
                        }
                    }
                    SegmentKind::Ram => load_ram(paddr, seg.vaddr, seg.len),
                }
            }
            // Unmask the cache regions the app uses: IRAM0 (bit 0), DRAM1 (bit 3), DROM0 (bit 4).
            const MASK: u32 = (1 << 0) | (1 << 3) | (1 << 4);
            reg_clear_bits(0x3FF0_0044, MASK); // DPORT_PRO_CACHE_CTRL1
            reg_clear_bits(0x3FF0_005C, MASK); // DPORT_APP_CACHE_CTRL1
            // Only the PRO CPU cache: the APP CPU cache memory overlaps our own IRAM.
            Cache_Read_Enable_rom(0);
            jump(info.header.entry)
        }
    }

    /// Where to write a RAM segment: IRAM and DRAM addresses are both written directly.
    pub fn write_address(vaddr: u32) -> u32 {
        vaddr
    }
}

#[cfg(feature = "esp32s3")]
mod chip {
    //! ESP32-S3: one 512-entry MMU table for both flash buses, written directly; the sequence is
    //! ESP-IDF's `set_cache_and_start_app` (v5.4, bootloader_utility.c) with its HAL inlined.

    use super::*;
    use crate::image::{CHIP_ESP32S3, ESP32S3, MemoryMap};

    pub const CHIP: u8 = CHIP_ESP32S3;
    pub const MAP: &MemoryMap = &ESP32S3;

    unsafe extern "C" {
        /// Both return the cache's autoload setting, which the enable call takes back.
        fn Cache_Disable_ICache() -> u32;
        fn Cache_Disable_DCache() -> u32;
        fn Cache_Enable_ICache(autoload: u32);
        fn Cache_Enable_DCache(autoload: u32);
        fn Cache_Invalidate_ICache_All();
        fn Cache_Invalidate_DCache_All();
        /// Points at the ROM's flash state, which starts with its `esp_rom_spiflash_chip_t`.
        static mut rom_spiflash_legacy_data: *mut RomFlashChip;
    }

    const MMU_TABLE: u32 = 0x600C_5000; // DR_REG_MMU_TABLE
    const MMU_ENTRIES: u32 = 512;
    const MMU_INVALID: u32 = 1 << 14; // entry value: not mapped (flash pages are 0 | page number)
    const MMU_VADDR_MASK: u32 = 0x01FF_FFFF;
    const EXTMEM: u32 = 0x600C_4000;
    const DCACHE_CTRL1: u32 = EXTMEM + 0x04; // bits 0/1 shut core 0/1's data bus
    const ICACHE_CTRL1: u32 = EXTMEM + 0x64; // bits 0/1 shut core 0/1's instruction bus
    const IROM: (u32, u32) = (0x4200_0000, 0x4400_0000);

    /// The ROM arms the RTC watchdog and TIMG0's in "flash boot" mode, and the super watchdog
    /// (SWD) always runs. A swap can take tens of seconds, so turn the first two off and let the
    /// SWD feed itself, as ESP-IDF's bootloader does; the application configures its own.
    pub fn disable_watchdogs() {
        for timg in [0x6001_F000, 0x6002_0000] {
            reg_write(timg + 0x64, WDT_KEY); // TIMG_WDTWPROTECT
            reg_write(timg + 0x48, 0); // TIMG_WDTCONFIG0
            reg_write(timg + 0x64, 0);
        }
        const RTC_CNTL: u32 = 0x6000_8000;
        reg_write(RTC_CNTL + 0xB0, WDT_KEY); // RTC_CNTL_WDTWPROTECT
        reg_write(RTC_CNTL + 0x98, 0); // RTC_CNTL_WDTCONFIG0
        reg_write(RTC_CNTL + 0xB0, 0);
        const SWD_KEY: u32 = 0x8F1D_312A;
        reg_write(RTC_CNTL + 0xB8, SWD_KEY); // RTC_CNTL_SWD_WPROTECT
        reg_set_bits(RTC_CNTL + 0xB4, 1 << 31); // RTC_CNTL_SWD_CONF: SWD_AUTO_FEED_EN
        reg_write(RTC_CNTL + 0xB8, 0);
    }

    /// Tell the ROM flash routines how big the chip is (they refuse addresses beyond it).
    pub unsafe fn set_flash_size(size: u32) {
        unsafe { (*rom_spiflash_legacy_data).chip_size = size };
    }

    fn mmu_entry(index: u32) -> *mut u32 {
        (MMU_TABLE + index * 4) as *mut u32
    }

    /// Map flash segments, copy RAM segments and jump to the entry point.
    ///
    /// # Safety
    /// `info` must describe a validated image located at flash `base`.
    pub unsafe fn start(info: &ImageInfo, base: u32) -> ! {
        unsafe {
            let i_autoload = Cache_Disable_ICache();
            let d_autoload = Cache_Disable_DCache();
            for i in 0..MMU_ENTRIES {
                mmu_entry(i).write_volatile(MMU_INVALID);
            }
            for seg in info.segments() {
                let paddr = base + seg.offset;
                match seg.kind {
                    SegmentKind::Flash => {
                        let first = (seg.vaddr & MMU_VADDR_MASK) / MMU_PAGE;
                        let pages = ((seg.vaddr % MMU_PAGE) + seg.len).div_ceil(MMU_PAGE);
                        let page = paddr / MMU_PAGE;
                        for n in 0..pages {
                            let entry = mmu_entry(first + n);
                            let old = entry.read_volatile();
                            // inspect() rules this out; never silently remap a page in use.
                            if old & MMU_INVALID == 0 && old != page + n {
                                println!("mmu entry {} already maps page {:#x}", first + n, old);
                                halt("mmu");
                            }
                            entry.write_volatile(page + n);
                        }
                        // Open the bus the segment is on, for both cores.
                        let bus = if seg.vaddr >= IROM.0 && seg.vaddr < IROM.1 {
                            ICACHE_CTRL1
                        } else {
                            DCACHE_CTRL1
                        };
                        reg_clear_bits(bus, 0b11);
                    }
                    SegmentKind::Ram => load_ram(paddr, seg.vaddr, seg.len),
                }
            }
            Cache_Enable_ICache(i_autoload);
            Cache_Enable_DCache(d_autoload);
            // Nothing the ROM cached from flash may be served for the new mapping.
            Cache_Invalidate_ICache_All();
            Cache_Invalidate_DCache_All();
            // The ROM's flash reads leave SPI1 in user mode with dummy cycles on (USER.USR_DUMMY).
            // The hardware read-ID command honours them and loses the ID's first 4 bits, so
            // esp-storage, which sizes the flash that way, saw 0 bytes (read 0x860184 for
            // 0x184068). Turn them off; the ROM's read/write routines set their own each call.
            const SPI1_USER: u32 = 0x6000_2018;
            reg_clear_bits(SPI1_USER, 1 << 29);
            jump(info.header.entry)
        }
    }

    /// Where to write a RAM segment. IRAM only takes 32-bit stores, and the ROM's flash read may
    /// store bytes, so IRAM segments are written through internal SRAM's DRAM alias where it has
    /// one (IRAM 0x4037_8000.. is DRAM 0x3FC8_8000..); RTC memory is written directly.
    pub fn write_address(vaddr: u32) -> u32 {
        const IRAM_ALIAS: (u32, u32) = (0x4037_8000, 0x403E_0000);
        const IRAM_TO_DRAM: u32 = 0x4037_8000 - 0x3FC8_8000;
        if vaddr >= IRAM_ALIAS.0 && vaddr < IRAM_ALIAS.1 {
            vaddr - IRAM_TO_DRAM
        } else {
            vaddr
        }
    }
}

/// Copy a RAM segment from flash.
///
/// # Safety
/// `vaddr..vaddr + len` must be RAM the image may load into (checked by `inspect()`).
unsafe fn load_ram(paddr: u32, vaddr: u32, len: u32) {
    // inspect() guarantees word alignment and an allowed range.
    let rc = unsafe { esp_rom_spiflash_read(paddr, chip::write_address(vaddr) as *mut u32, len) };
    if rc != 0 {
        halt("flash read failed while loading");
    }
}

/// Hand over to the application with the FPU (coprocessor 0) enabled, as ESP-IDF's bootloader
/// does: esp-hal's interrupt entry saves FPU state and takes a Coprocessor0Disabled exception
/// otherwise.
///
/// # Safety
/// The application must be loaded and mapped, with `entry` its entry point.
unsafe fn jump(entry: u32) -> ! {
    unsafe {
        uart_tx_flush(0);
        core::arch::asm!("wsr.cpenable {0}", "rsync", in(reg) 1u32);
        let entry: extern "C" fn() -> ! = core::mem::transmute(entry as usize);
        entry()
    }
}

/// The swap's progress, counted in flash erases, while it is drawn on a panel.
static mut PROGRESS: Option<crate::progress::Counter> = None;

/// After each sector erase: grow the bar on the panel when it has gained a column.
fn swap_progress() {
    // SAFETY: single-threaded; only touched here and in `run`.
    let progress = unsafe { &mut *(&raw mut PROGRESS) };
    if let Some(filled) = progress.as_mut().and_then(|p| p.erased()) {
        #[cfg(feature = "bootloader-s3-panel")]
        crate::panel::draw(filled);
        #[cfg(not(feature = "bootloader-s3-panel"))]
        let _ = filled;
    }
}

#[repr(align(32))]
struct Aligned([u8; 4096]);
static mut SCRATCH: Aligned = Aligned([0; 4096]);
static mut TABLE: [u8; partition::TABLE_LEN] = [0; partition::TABLE_LEN];

/// Prepare and start the application. Never returns.
pub fn run(config: Config) -> ! {
    chip::disable_watchdogs();
    unsafe {
        chip::set_flash_size(config.flash_size);
        esp_rom_spiflash_unlock();
    }
    println!("\nembassy-boot-esp {}", env!("CARGO_PKG_VERSION"));

    let flash = Mutex::<NoopRawMutex, _>::new(RefCell::new(RomFlash {
        size: config.flash_size,
    }));
    // SAFETY: single-threaded, these statics are only used here.
    let (table_ptr, scratch_ptr) = (&raw mut TABLE, &raw mut SCRATCH);
    let (table, scratch) = unsafe { (&mut *table_ptr, &mut (*scratch_ptr).0) };

    if flash
        .lock(|f| partition::read_table(&mut *f.borrow_mut(), table))
        .is_err()
    {
        halt("cannot read partition table");
    }
    let parts = match BootPartitions::from_table(table) {
        Ok(p) => p,
        Err(e) => {
            println!("partition table: {:?}", e);
            halt("no usable boot partitions");
        }
    };
    println!(
        "active {:#x}+{:#x} dfu {:#x}+{:#x} state {:#x}+{:#x}",
        parts.active.offset,
        parts.active.size,
        parts.dfu.offset,
        parts.dfu.size,
        parts.state.offset,
        parts.state.size
    );

    // embassy-boot's swap magic (0xF0 in each byte of the first word): a swap or revert is due.
    let mut magic = [0u8; 4];
    let swap_due = flash
        .lock(|f| f.borrow_mut().read(parts.state.offset, &mut magic))
        .is_ok()
        && magic == [0xF0; 4];
    #[cfg(feature = "bootloader-s3-panel")]
    if swap_due && config.swap_progress {
        use embassy_embedded_hal::flash::partition::BlockingPartition;
        // The swap's length (recorded now if it isn't yet; `boot::prepare` reads the same) gives
        // its erases: one in each partition a page.
        let size = boot::swap_size(
            &mut BlockingPartition::new(&flash, parts.dfu.offset, parts.dfu.size),
            &mut BlockingPartition::new(&flash, parts.state.offset, parts.state.size),
            parts.active.size,
        );
        if let Ok(size) = size {
            crate::panel::init();
            crate::panel::draw(0);
            unsafe { *(&raw mut PROGRESS) = Some(crate::progress::Counter::new(2 * size / 4096)) };
            println!("swap progress on the panel: {} erases", 2 * size / 4096);
        }
    }
    #[cfg(not(feature = "bootloader-s3-panel"))]
    let _ = (swap_due, config.swap_progress);

    let prepared = match boot::prepare(
        &flash,
        &parts,
        scratch,
        chip::CHIP,
        chip::MAP,
        config.always_verify,
    ) {
        Ok(p) => p,
        Err(_) => halt("flash error while preparing boot"),
    };
    if let Some(bytes) = prepared.swapped {
        println!(
            "swap: {} KiB of the {} KiB slot",
            bytes / 1024,
            parts.active.size / 1024
        );
    }
    let state = match prepared.state {
        State::Boot => "boot",
        State::Swap => "swapped (trial)",
        State::Revert => "reverted",
        State::DfuDetach => "dfu-detach",
    };
    match prepared.image {
        Ok(info) => {
            println!(
                "state: {}, image {} entry {:#x}",
                state,
                info.header.version_str(),
                info.header.entry
            );
            unsafe { chip::start(&info, parts.active.offset) }
        }
        Err(e) => {
            println!("state: {}, active image invalid: {:?}", state, e);
            if prepared.state == State::Swap {
                // The trial image is broken; the next boot reverts it.
                println!("resetting to revert");
                unsafe {
                    uart_tx_flush(0);
                    software_reset()
                }
            }
            halt("no bootable image; flash one over serial")
        }
    }
}

/// Report an unrecoverable error periodically and reset after a while, so a
/// device that lost its image keeps telling anyone listening on the serial port.
pub fn halt(msg: &str) -> ! {
    for _ in 0..12 {
        println!("bootloader halted: {}", msg);
        unsafe { ets_delay_us(5_000_000) };
    }
    unsafe {
        uart_tx_flush(0);
        software_reset()
    }
}
