//! The dashboard's screen (`ui/dashboard.slint`) and how a thermostat status fills it.
//!
//! Built with feature `mcu` for the ESP32-S3 or `desktop` for a window on a PC; both use Slint's
//! software renderer.

#![cfg_attr(not(feature = "desktop"), no_std)]

extern crate alloc;

use alloc::rc::Rc;
use alloc::vec::Vec;

use dashboard_core::status::Status;
use dashboard_core::view::{self, Failure};
pub use slint;
use slint::platform::software_renderer::{PremultipliedRgbaColor, Rgb565Pixel, TargetPixel};
use slint::{ModelRc, SharedString, VecModel};

slint::include_modules!();

/// The screen's size in landscape, as the UI is laid out.
pub const WIDTH: u32 = 480;
pub const HEIGHT: u32 = 320;

/// An RGB565 pixel stored most significant byte first, the AXS15231B panel's byte order, so a
/// frame rendered into these can be sent to the panel as it is.
#[repr(transparent)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct BigEndianRgb565(pub u16);

impl BigEndianRgb565 {
    fn native(self) -> Rgb565Pixel {
        Rgb565Pixel(u16::from_be(self.0))
    }

    fn from_native(p: Rgb565Pixel) -> Self {
        Self(p.0.to_be())
    }

    /// The pixels as the bytes the panel takes.
    pub fn as_bytes(pixels: &[Self]) -> &[u8] {
        // SAFETY: repr(transparent) over u16; any u16 is two valid bytes.
        unsafe { core::slice::from_raw_parts(pixels.as_ptr().cast(), pixels.len() * 2) }
    }
}

impl TargetPixel for BigEndianRgb565 {
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let mut p = self.native();
        p.blend(color);
        *self = Self::from_native(p);
    }

    fn from_rgb(red: u8, green: u8, blue: u8) -> Self {
        Self::from_native(Rgb565Pixel::from_rgb(red, green, blue))
    }
}

/// Fill the screen from the last status read (kept on screen after a failed fetch) and the latest
/// fetch's failure, if it failed.
pub fn show(ui: &AppWindow, host: &str, last: Option<&Status>, failure: Option<Failure>) {
    let states: Vec<State> = last
        .map(|status| {
            status
                .zones
                .iter()
                .map(|z| State {
                    index: z.index as i32,
                    name: SharedString::from(z.name.as_str()),
                    temperature: z.temperature.unwrap_or(0.0),
                    set_point: z.setpoint.unwrap_or(0.0),
                    has_reading: z.temperature.is_some() && z.setpoint.is_some(),
                    temperature_text: SharedString::from(
                        view::temperature_text(z.temperature).as_str(),
                    ),
                    set_point_text: SharedString::from(view::temperature_text(z.setpoint).as_str()),
                    state: SharedString::from(view::state_text(z).as_str()),
                    boosting: z.boost_remaining_s.is_some(),
                })
                .collect()
        })
        .unwrap_or_default();
    ui.set_thermostats(ModelRc::from(Rc::new(VecModel::from(states))));
    ui.set_status_text(SharedString::from(
        view::status_line(host, last, failure).as_str(),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn big_endian_pixels_match_slint_rgb565() {
        let color = PremultipliedRgbaColor {
            red: 0x80,
            green: 0x40,
            blue: 0xC0,
            alpha: 0x90,
        };
        for start in [0x0000u16, 0xFFFF, 0xF800, 0x07E0, 0x1234] {
            let mut native = Rgb565Pixel(start);
            native.blend(color);
            let mut big = BigEndianRgb565(start.to_be());
            big.blend(color);
            assert_eq!(big.0, native.0.to_be());
            assert_eq!(BigEndianRgb565::as_bytes(&[big]), native.0.to_be_bytes());
        }
        assert_eq!(
            BigEndianRgb565::as_bytes(&[BigEndianRgb565::from_rgb(255, 0, 0)]),
            [0xF8, 0x00]
        );
    }
}
