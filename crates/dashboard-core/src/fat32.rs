//! Formats a block device (the SD card) as one FAT32 partition, for a card the FAT driver can't
//! read: no MBR, an exFAT or GPT card, or a damaged file system.
//!
//! The layout follows Microsoft's FAT specification (fatgen103): an MBR with one LBA FAT32
//! partition (type 0x0C) starting at 4 MiB, as SD cards are laid out; cluster sizes from the
//! specification's table; and the data area aligned to 4 MiB, the SD erase-block boundary.
//! The MBR is written last, so a format cut short leaves a card that is formatted again next time.

extern crate alloc;

use alloc::vec::Vec;

use embedded_sdmmc::{Block, BlockDevice, BlockIdx};

/// Where the partition, and the data area, start: 4 MiB in 512-byte blocks.
const ALIGN: u32 = 8192;
const MIN_RESERVED: u32 = 32;
/// FAT32 needs at least this many clusters (fewer would be read as FAT16).
const MIN_CLUSTERS: u32 = 65525;
const MAX_CLUSTERS: u32 = 0x0FFF_FFF5;
/// Blocks written per command while clearing the FATs.
const CHUNK: usize = 64;
pub const LABEL: &[u8; 11] = b"THERMODASH ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub partition_start: u32,
    pub partition_blocks: u32,
    pub blocks_per_cluster: u32,
    pub reserved: u32,
    pub fat_blocks: u32,
    pub clusters: u32,
}

impl Layout {
    /// The layout for a card of `total_blocks`, or `None` if it is too small for FAT32 (under
    /// about 40 MiB) or too large (over 2 TiB).
    pub fn for_card(total_blocks: u64) -> Option<Layout> {
        let total = u32::try_from(total_blocks).ok()?;
        let partition_blocks = total.checked_sub(ALIGN)?;
        // fatgen103's table for FAT32, by volume size in 512-byte sectors.
        let blocks_per_cluster = match partition_blocks {
            ..=532_480 => 1,
            532_481..=16_777_216 => 8,
            16_777_217..=33_554_432 => 16,
            33_554_433..=67_108_864 => 32,
            _ => 64,
        };
        // fatgen103's FAT size, slightly generous.
        let per_fat_block = 256 * blocks_per_cluster + 2;
        let fat_blocks = (partition_blocks - MIN_RESERVED).div_ceil(per_fat_block / 2);
        // Pad the reserved area so the data area starts on a 4 MiB boundary of the card.
        let used = ALIGN + MIN_RESERVED + 2 * fat_blocks;
        let reserved = MIN_RESERVED + used.next_multiple_of(ALIGN) - used;
        let data = partition_blocks.checked_sub(reserved + 2 * fat_blocks)?;
        let clusters = data / blocks_per_cluster;
        if !(MIN_CLUSTERS..=MAX_CLUSTERS).contains(&clusters)
            || (clusters + 2).div_ceil(128) > fat_blocks
            || reserved > u16::MAX as u32
        {
            return None;
        }
        Some(Layout {
            partition_start: ALIGN,
            partition_blocks,
            blocks_per_cluster,
            reserved,
            fat_blocks,
            clusters,
        })
    }

    fn fat_start(&self) -> u32 {
        self.partition_start + self.reserved
    }

    fn data_start(&self) -> u32 {
        self.fat_start() + 2 * self.fat_blocks
    }
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn mbr(l: &Layout) -> Block {
    let mut b = Block::new();
    let c = &mut b.contents;
    let entry = &mut c[446..462];
    entry[0] = 0x00; // not bootable
    entry[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // CHS unused: LBA only
    entry[4] = 0x0C; // FAT32, LBA
    entry[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    put32(entry, 8, l.partition_start);
    put32(entry, 12, l.partition_blocks);
    c[510..512].copy_from_slice(&[0x55, 0xAA]);
    b
}

fn boot_sector(l: &Layout, volume_id: u32) -> Block {
    let mut b = Block::new();
    let c = &mut b.contents;
    c[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    c[3..11].copy_from_slice(b"MSWIN4.1");
    put16(c, 11, 512); // bytes per sector
    c[13] = l.blocks_per_cluster as u8;
    put16(c, 14, l.reserved as u16);
    c[16] = 2; // FATs
    // Root entries, 16-bit total sectors and FAT size: 0 on FAT32.
    c[21] = 0xF8; // fixed media
    put16(c, 24, 63); // sectors per track
    put16(c, 26, 255); // heads
    put32(c, 28, l.partition_start); // hidden sectors
    put32(c, 32, l.partition_blocks);
    put32(c, 36, l.fat_blocks);
    // Flags 0 (FATs mirrored), version 0.0.
    put32(c, 44, 2); // root directory cluster
    put16(c, 48, 1); // FSInfo sector
    put16(c, 50, 6); // backup boot sector
    c[64] = 0x80; // drive number
    c[66] = 0x29; // extended boot signature: the next three fields are valid
    put32(c, 67, volume_id);
    c[71..82].copy_from_slice(LABEL);
    c[82..90].copy_from_slice(b"FAT32   ");
    c[510..512].copy_from_slice(&[0x55, 0xAA]);
    b
}

fn fs_info(l: &Layout) -> Block {
    let mut b = Block::new();
    let c = &mut b.contents;
    put32(c, 0, 0x4161_5252);
    put32(c, 484, 0x6141_7272);
    put32(c, 488, l.clusters - 1); // free: all but the root directory's
    put32(c, 492, 3); // next free
    put32(c, 508, 0xAA55_0000);
    b
}

/// Write the file system; `progress` is called between writes (to feed a watchdog). Clearing the
/// FATs is most of the work: 2 x 4 bytes per cluster, about 8 MiB for a 32 GB card.
pub fn format<D: BlockDevice>(
    dev: &D,
    layout: &Layout,
    volume_id: u32,
    mut progress: impl FnMut(),
) -> Result<(), D::Error> {
    let l = layout;
    let mut zeros: Vec<Block> = Vec::new();
    zeros.resize_with(CHUNK, Block::new);

    // Both FATs: clear, with the reserved entries and the root directory's end-of-chain first.
    let mut first = Block::new();
    put32(&mut first.contents, 0, 0x0FFF_FFF8);
    put32(&mut first.contents, 4, 0x0FFF_FFFF);
    put32(&mut first.contents, 8, 0x0FFF_FFFF);
    for fat in 0..2 {
        let start = l.fat_start() + fat * l.fat_blocks;
        dev.write(core::slice::from_ref(&first), BlockIdx(start))?;
        let mut at = 1;
        while at < l.fat_blocks {
            let n = (l.fat_blocks - at).min(CHUNK as u32);
            dev.write(&zeros[..n as usize], BlockIdx(start + at))?;
            at += n;
            progress();
        }
    }

    // The root directory (cluster 2): empty but for the volume label.
    let mut root = Block::new();
    root.contents[0..11].copy_from_slice(LABEL);
    root.contents[11] = 0x08; // volume label
    dev.write(core::slice::from_ref(&root), BlockIdx(l.data_start()))?;
    for i in 1..l.blocks_per_cluster {
        dev.write(&zeros[..1], BlockIdx(l.data_start() + i))?;
    }

    // Boot sector and FSInfo, and their backups at 6 and 7.
    let boot = boot_sector(l, volume_id);
    let info = fs_info(l);
    for base in [0, 6] {
        dev.write(
            &[boot.clone(), info.clone()],
            BlockIdx(l.partition_start + base),
        )?;
    }
    // Sector 2 of each boot record: only its signature (fatgen103).
    let mut third = Block::new();
    third.contents[510..512].copy_from_slice(&[0x55, 0xAA]);
    dev.write(
        core::slice::from_ref(&third),
        BlockIdx(l.partition_start + 2),
    )?;
    dev.write(
        core::slice::from_ref(&third),
        BlockIdx(l.partition_start + 8),
    )?;
    progress();

    dev.write(core::slice::from_ref(&mbr(l)), BlockIdx(0))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;
    use embedded_sdmmc::{BlockCount, Mode, TimeSource, Timestamp, VolumeIdx, VolumeManager};

    const MIB: u64 = 1 << 20;

    struct RamDisk(RefCell<std::vec::Vec<u8>>);

    #[derive(Debug)]
    struct NoError;
    impl core::fmt::Display for NoError {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("no error")
        }
    }
    impl core::error::Error for NoError {}

    impl BlockDevice for RamDisk {
        type Error = NoError;
        fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), NoError> {
            let d = self.0.borrow();
            for (i, b) in blocks.iter_mut().enumerate() {
                let at = (start.0 as usize + i) * 512;
                b.contents.copy_from_slice(&d[at..at + 512]);
            }
            Ok(())
        }
        fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), NoError> {
            let mut d = self.0.borrow_mut();
            for (i, b) in blocks.iter().enumerate() {
                let at = (start.0 as usize + i) * 512;
                d[at..at + 512].copy_from_slice(&b.contents);
            }
            Ok(())
        }
        fn num_blocks(&self) -> Result<BlockCount, NoError> {
            Ok(BlockCount((self.0.borrow().len() / 512) as u32))
        }
    }

    struct Clock;
    impl TimeSource for Clock {
        fn get_timestamp(&self) -> Timestamp {
            Timestamp::from_calendar(2026, 12, 3, 12, 0, 0).unwrap()
        }
    }

    #[test]
    fn layouts() {
        // Too small, then the smallest that fits.
        assert_eq!(Layout::for_card(32 * MIB / 512), None);
        let small = Layout::for_card(64 * MIB / 512).unwrap();
        assert_eq!(small.blocks_per_cluster, 1);
        // A "32 GB" SDHC card (Samsung EVO: 62,333,952 blocks): 16 KiB clusters.
        let card = Layout::for_card(62_333_952).unwrap();
        assert_eq!(card.blocks_per_cluster, 32);
        for l in [small, card] {
            assert_eq!(l.data_start() % ALIGN, 0);
            assert!((l.clusters + 2).div_ceil(128) <= l.fat_blocks);
            assert!(
                l.data_start() + l.clusters * l.blocks_per_cluster <= ALIGN + l.partition_blocks
            );
        }
        // 64 GB: 32 KiB clusters, and still within FAT32's cluster count.
        assert_eq!(
            Layout::for_card(124_735_488).unwrap().blocks_per_cluster,
            64
        );
    }

    #[test]
    fn formatted_card_mounts_and_keeps_files() {
        let disk = RamDisk(RefCell::new(std::vec![0xA5; (96 * MIB) as usize]));
        let layout = Layout::for_card(disk.num_blocks().unwrap().0 as u64).unwrap();
        let mut calls = 0;
        format(&disk, &layout, 0x1234_5678, || calls += 1).unwrap();
        assert!(calls > 1);

        let vm = VolumeManager::new(disk, Clock);
        let volume = vm.open_volume(VolumeIdx(0)).unwrap();
        let root = volume.open_root_dir().unwrap();
        root.make_dir_in_dir("LOG").unwrap();
        let log = root.open_dir("LOG").unwrap();
        let file = log
            .open_file_in_dir("20261203.PB", Mode::ReadWriteCreateOrAppend)
            .unwrap();
        file.write(b"hello").unwrap();
        file.close().unwrap();
        let file = log
            .open_file_in_dir("20261203.PB", Mode::ReadWriteCreateOrAppend)
            .unwrap();
        file.write(b" world").unwrap();
        file.close().unwrap();
        let file = log.open_file_in_dir("20261203.PB", Mode::ReadOnly).unwrap();
        let mut buf = [0u8; 32];
        let n = file.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello world");
        drop((file, log, root, volume));

        if let Some(path) = std::env::var_os("FAT32_IMAGE_OUT") {
            // For checking with dosfstools: FAT32_IMAGE_OUT=card.img cargo test ..., then
            // dd if=card.img of=part.img bs=512 skip=8192 (the partition) and fsck.fat -n part.img.
            let (disk, _) = vm.free();
            std::fs::write(path, &*disk.0.borrow()).unwrap();
        }
    }
}
