//! Flash layouts.
//!
//! Thermostat (ESP32, 4 MiB):
//!
//! | offset   | size     | contents                                      |
//! |----------|----------|-----------------------------------------------|
//! | 0x1000   | 0x7000   | second-stage bootloader (embassy-boot-esp)    |
//! | 0x8000   | 0x1000   | partition table                               |
//! | 0x9000   | 0x2000   | embassy-boot swap state                       |
//! | 0x10000  | 0x10000  | settings records (32 KiB) + schedules (32 KiB) |
//! | 0x20000  | 0x1C0000 | active application (executes in place)       |
//! | 0x1E0000 | 0x1C1000 | DFU: staged update / previous image after swap |
//! | 0x3A1000 | 0x5F000  | spare                                         |
//!
//! Dashboard (ESP32-S3, 16 MiB; the S3's ROM loads the bootloader from 0x0):
//!
//! | offset   | size     | contents                                      |
//! |----------|----------|-----------------------------------------------|
//! | 0x0      | 0x8000   | second-stage bootloader (embassy-boot-esp)    |
//! | 0x8000   | 0x1000   | partition table                               |
//! | 0x9000   | 0x7000   | embassy-boot swap state                       |
//! | 0x10000  | 0x10000  | settings records                              |
//! | 0x20000  | 0x600000 | active application (executes in place)       |
//! | 0x620000 | 0x601000 | DFU: staged update / previous image after swap |
//! | 0xC21000 | 0x3DF000 | spare                                         |

use embassy_boot_esp::partition::{self as p, Partition};
use thermostat_core::settings::{SETTINGS_SUBTYPE, SETTINGS_TYPE};

use crate::chip::Chip;

pub struct Layout {
    pub bootloader_offset: u32,
    pub flash_size: u32,
    pub partitions: Vec<Partition>,
}

impl Layout {
    /// The layout for the firmware on `chip`: the thermostat on the ESP32, the dashboard on the S3.
    pub fn for_chip(chip: Chip) -> Layout {
        match chip {
            Chip::Esp32 => Layout {
                bootloader_offset: 0x1000,
                flash_size: 4 * 1024 * 1024,
                partitions: vec![
                    Partition::new("bootstate", p::TYPE_BOOT, p::SUBTYPE_STATE, 0x9000, 0x2000),
                    Partition::new(
                        "settings",
                        SETTINGS_TYPE,
                        SETTINGS_SUBTYPE,
                        0x10000,
                        0x10000,
                    ),
                    Partition::new("active", p::TYPE_APP, p::SUBTYPE_FACTORY, 0x20000, 0x1C0000),
                    Partition::new("dfu", p::TYPE_BOOT, p::SUBTYPE_DFU, 0x1E0000, 0x1C1000),
                ],
            },
            Chip::Esp32s3 => Layout {
                bootloader_offset: 0x0,
                flash_size: 16 * 1024 * 1024,
                partitions: vec![
                    // 28 KiB: the swap journal needs (2 + 4 * 1536 pages) * 4 B = 24 KiB for 6 MiB.
                    Partition::new("bootstate", p::TYPE_BOOT, p::SUBTYPE_STATE, 0x9000, 0x7000),
                    Partition::new(
                        "settings",
                        SETTINGS_TYPE,
                        SETTINGS_SUBTYPE,
                        0x10000,
                        0x10000,
                    ),
                    Partition::new("active", p::TYPE_APP, p::SUBTYPE_FACTORY, 0x20000, 0x600000),
                    Partition::new("dfu", p::TYPE_BOOT, p::SUBTYPE_DFU, 0x620000, 0x601000),
                ],
            },
        }
    }

    pub fn find(&self, label: &str) -> Partition {
        self.partitions
            .iter()
            .find(|p| p.label() == label)
            .cloned()
            .unwrap()
    }

    pub fn active(&self) -> Partition {
        self.find("active")
    }

    pub fn table_bin(&self) -> Vec<u8> {
        use md5::{Digest, Md5};
        let mut entries = Vec::new();
        for part in &self.partitions {
            let mut e = [0u8; p::ENTRY_LEN];
            part.write(&mut e);
            entries.extend_from_slice(&e);
        }
        let md5: [u8; 16] = Md5::digest(&entries).into();
        let table = p::encode(&self.partitions, Some(md5));
        p::BootPartitions::from_table(&table).expect("layout satisfies embassy-boot constraints");
        table
    }
}

/// The thermostat's partitions, for provisioning (which only handles the thermostat).
pub fn partitions() -> Vec<Partition> {
    Layout::for_chip(Chip::Esp32).partitions
}
