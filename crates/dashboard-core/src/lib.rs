//! Hardware-independent parts of the dashboard firmware.
//!
//! The dashboard is an ESP32-S3 touch display that shows a thermostat's zones
//! (from the readings the thermostat publishes to it) and can boost a zone.
//! Everything here builds for the host as well as the device, so it is tested
//! with `cargo test`.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "std")]
extern crate std;

pub mod charts;
pub mod client;
pub mod fat32;
pub mod history;
pub mod plot;
pub mod powerdown;
pub mod publish;
pub mod screen;
pub mod settings;
pub mod status;
pub mod view;
pub mod web;
