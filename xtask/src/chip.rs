//! The chips the firmware runs on: the thermostat's ESP32 and the dashboard's ESP32-S3.

use embassy_boot_esp::image::{self, MemoryMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chip {
    Esp32,
    Esp32s3,
}

impl Chip {
    /// Rust target triple.
    pub fn triple(self) -> &'static str {
        match self {
            Chip::Esp32 => "xtensa-esp32-none-elf",
            Chip::Esp32s3 => "xtensa-esp32s3-none-elf",
        }
    }

    /// Name for espflash `--chip` and the bootloader's cargo feature.
    pub fn name(self) -> &'static str {
        match self {
            Chip::Esp32 => "esp32",
            Chip::Esp32s3 => "esp32s3",
        }
    }

    /// Chip id in both the ESP-IDF ROM image header and our app image header.
    pub fn image_chip(self) -> u8 {
        match self {
            Chip::Esp32 => image::CHIP_ESP32,
            Chip::Esp32s3 => image::CHIP_ESP32S3,
        }
    }

    pub fn memory_map(self) -> &'static MemoryMap {
        match self {
            Chip::Esp32 => &image::ESP32,
            Chip::Esp32s3 => &image::ESP32S3,
        }
    }

    /// Highest chip revision the ROM image header accepts (major * 100 + minor).
    pub fn max_revision(self) -> u16 {
        match self {
            Chip::Esp32 => 399,  // v3.99
            Chip::Esp32s3 => 99, // v0.99; the dashboard's board is v0.2
        }
    }

    pub fn from_image_chip(id: u8) -> Option<Chip> {
        [Chip::Esp32, Chip::Esp32s3]
            .into_iter()
            .find(|c| c.image_chip() == id)
    }
}
