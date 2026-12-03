//! ELF handling: the ROM-loadable bootloader image and the application image.

use anyhow::{Context, Result, bail};
use object::{Object, ObjectSegment};

use crate::chip::Chip;

pub struct Elf {
    pub entry: u32,
    /// Loadable segments with file contents: (address, bytes).
    pub segments: Vec<(u32, Vec<u8>)>,
}

/// Loadable segments, trimmed to the sections with contents they hold.
///
/// A program header can start or end with sections that have no contents (NOBITS). esp-hal's
/// ESP32-S3 linker script starts the IROM segment with `.rotext_dummy`, 64 KiB of address space
/// that keeps code off the MMU entries the read-only data (DROM) uses: the S3 has one MMU table
/// for both buses. Loading the segment whole would map those entries for code too, so they are
/// trimmed off, as ESP-IDF's elf2image does by working from sections.
pub fn read_elf(path: &std::path::Path) -> Result<Elf> {
    use object::{ObjectSection, SectionKind};

    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let file = object::File::parse(&*data)?;
    // Address ranges of sections with contents in the file.
    let with_data: Vec<(u64, u64)> = file
        .sections()
        .filter(|s| {
            s.size() > 0 && s.kind() != SectionKind::UninitializedData && s.file_range().is_some()
        })
        .map(|s| (s.address(), s.address() + s.size()))
        .collect();
    let mut segments = Vec::new();
    for seg in file.segments() {
        let bytes = seg.data()?;
        if bytes.is_empty() {
            continue;
        }
        let (start, end) = (seg.address(), seg.address() + bytes.len() as u64);
        let inside: Vec<_> = with_data
            .iter()
            .filter(|&&(a, b)| a >= start && b <= end)
            .collect();
        let (Some(first), Some(last)) = (
            inside.iter().map(|r| r.0).min(),
            inside.iter().map(|r| r.1).max(),
        ) else {
            continue;
        };
        let trimmed = &bytes[(first - start) as usize..(last - start) as usize];
        segments.push((first as u32, trimmed.to_vec()));
    }
    Ok(Elf {
        entry: file.entry() as u32,
        segments,
    })
}

/// Build a ROM-loadable bootloader image (esp_image_header_t format).
pub fn rom_image(elf: &Elf, flash_size: u32, chip: Chip) -> Result<Vec<u8>> {
    let size_code = match flash_size >> 20 {
        1 => 0,
        2 => 1,
        4 => 2,
        8 => 3,
        16 => 4,
        _ => bail!("unsupported flash size"),
    };
    let mut out = vec![
        0xE9,
        elf.segments.len() as u8,
        2,                // SPI mode: DIO
        (size_code << 4), // 40 MHz
    ];
    out.extend_from_slice(&elf.entry.to_le_bytes());
    out.extend_from_slice(&[0xEE, 0, 0, 0]); // WP pin unused, default pin drive
    out.extend_from_slice(&(chip.image_chip() as u16).to_le_bytes()); // chip id
    out.push(0); // min chip revision (legacy)
    out.extend_from_slice(&0u16.to_le_bytes()); // min chip revision
    out.extend_from_slice(&chip.max_revision().to_le_bytes()); // max chip revision
    out.extend_from_slice(&[0; 4]);
    // The ESP32-S3's ROM checks an appended SHA-256 (it warns, then boots anyway, without one).
    // The ESP32's image stays as it was.
    let hash_appended = chip == Chip::Esp32s3;
    out.push(hash_appended as u8);
    let mut checksum = 0xEFu8;
    for (addr, data) in &elf.segments {
        let mut data = data.clone();
        data.resize(data.len().div_ceil(4) * 4, 0);
        out.extend_from_slice(&addr.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        checksum = data.iter().fold(checksum, |c, b| c ^ b);
        out.extend_from_slice(&data);
    }
    while out.len() % 16 != 15 {
        out.push(0);
    }
    out.push(checksum);
    if hash_appended {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(&out);
        out.extend_from_slice(&digest);
    }
    Ok(out)
}

pub fn app_image(elf: &Elf, version: &str, chip: Chip) -> Result<Vec<u8>> {
    use embassy_boot_esp::image;
    let img = image::build(
        chip.image_chip(),
        chip.memory_map(),
        elf.entry,
        version,
        &elf.segments,
    )
    .map_err(|e| anyhow::anyhow!("cannot build app image: {e:?}"))?;
    // Run the bootloader's own checks now (e.g. the S3's shared-MMU rule), so an image it would
    // refuse fails the build instead of the boot.
    image::inspect(&img, img.len() as u32, chip.image_chip(), chip.memory_map())
        .map_err(|e| anyhow::anyhow!("built app image fails the bootloader's checks: {e:?}"))?;
    Ok(img)
}
