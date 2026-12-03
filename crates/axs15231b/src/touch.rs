//! Touch controller support (the AXS15231B integrates touch on I2C).
//!
//! On the JC3248W535: address `0x3B`, SDA=GPIO4, SCL=GPIO8, INT=GPIO11
//! (falling edge on touch), RST=GPIO12, 400 kHz.
//!
//! Generic over the `embedded-hal` (blocking) and `embedded-hal-async` I2C
//! traits, so it works with any HAL. Coordinates are reported in the same
//! rotated screen space the display driver draws in.
//!
//! # Layered API — plugging touch into a UI
//!
//! - [`Axs15231bTouch::read_point`] / [`read_point_async`](Axs15231bTouch::read_point_async)
//!   — one raw poll: `Option<TouchPoint>`.
//! - [`Axs15231bTouch::update`] / [`update_async`](Axs15231bTouch::update_async)
//!   — polls once and folds the result into press/move/release **events**
//!   ([`TouchEvent`]), for event-driven applications.
//! - [`Axs15231bTouch::state`] — the current [`TouchState`] snapshot
//!   (`pressed` + last known `position`). This is exactly the shape an LVGL
//!   pointer-indev read callback wants:
//!
//! ```ignore
//! // in your input-poll task / lv_indev read callback:
//! let _ = touch.update(); // or update_async().await
//! let s = touch.state();
//! // LVGL: state = if s.pressed { PRESSED } else { RELEASED };
//! //       point = s.position (LVGL expects the last point even when released)
//! ```
//!
//! [`TouchPoint`] converts into an `embedded_graphics` `Point` via `From`.

use crate::{HEIGHT, Rotation, WIDTH};
use embedded_graphics_core::geometry::Point;

/// The I2C address of the touch controller.
pub const I2C_ADDRESS: u8 = 0x3B;

/// Poll command: `{0xB5, 0xAB, 0xA5, 0x5A, 0x00, 0x00, len_h, len_l, 0, 0, 0}`
/// with `len` = the response length (8 bytes for a single touch point).
const READ_CMD: [u8; 11] = [
    0xB5, 0xAB, 0xA5, 0x5A, 0x00, 0x00, 0x00, 8, 0x00, 0x00, 0x00,
];

/// One touch point, in rotated (public) screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchPoint {
    pub x: u16,
    pub y: u16,
    /// Raw gesture code as reported by the controller (0 = none).
    pub gesture: u8,
}

impl From<TouchPoint> for Point {
    fn from(p: TouchPoint) -> Self {
        Point::new(i32::from(p.x), i32::from(p.y))
    }
}

/// Optional linear edge calibration, in **native** (portrait, pre-rotation)
/// coordinates: the controller's actually reported range is stretched onto
/// the full `0..=319` / `0..=479` span. Determine the bounds empirically by
/// dragging along the screen edges and reading the extreme raw values.
///
/// Cheap capacitive controllers typically clamp a pixel or two short of the
/// physical edge; without calibration those pixels are unreachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchCalibration {
    /// Smallest native X the controller actually reports.
    pub x_min: u16,
    /// Largest native X the controller actually reports.
    pub x_max: u16,
    /// Smallest native Y the controller actually reports.
    pub y_min: u16,
    /// Largest native Y the controller actually reports.
    pub y_max: u16,
}

impl TouchCalibration {
    /// Clamps `v` into `[min, max]` and rescales that span onto `0..=full-1`.
    fn scale(v: u16, min: u16, max: u16, full: u16) -> u16 {
        let v = v.clamp(min, max);
        (u32::from(v - min) * u32::from(full - 1) / u32::from(max - min)) as u16
    }

    fn apply(&self, xn: u16, yn: u16) -> (u16, u16) {
        (
            Self::scale(xn, self.x_min, self.x_max, WIDTH),
            Self::scale(yn, self.y_min, self.y_max, HEIGHT),
        )
    }
}

/// A press/move/release transition produced by [`Axs15231bTouch::update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchEvent {
    /// A finger just touched down.
    Down(TouchPoint),
    /// The finger moved while pressed (reported only when the position changed).
    Move(TouchPoint),
    /// The finger was lifted; carries the last known point.
    Up(TouchPoint),
}

/// Snapshot of the tracked touch state, shaped for UI-framework input
/// callbacks (LVGL pointer indev and similar).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchState {
    /// Is a finger currently down?
    pub pressed: bool,
    /// Last known position (kept after release, as pointer-style UIs expect).
    pub position: Option<TouchPoint>,
}

/// AXS15231B touch reader and state tracker over I2C.
pub struct Axs15231bTouch<I2C> {
    i2c: I2C,
    rotation: Rotation,
    state: TouchState,
    /// `Up` is reported only after this many consecutive empty polls — the
    /// controller intersperses empty frames during a drag, which would
    /// otherwise produce spurious release/press pairs.
    release_debounce: u8,
    misses: u8,
    calibration: Option<TouchCalibration>,
}

impl<I2C> Axs15231bTouch<I2C> {
    /// Creates the reader. `rotation` should match the display driver's so
    /// touch coordinates line up with what is drawn.
    ///
    /// Reset the controller first (RST low 200 ms, then high 200 ms) — see
    /// the JC3248W535 example, where RST is GPIO12.
    pub fn new(i2c: I2C, rotation: Rotation) -> Self {
        Self {
            i2c,
            rotation,
            state: TouchState::default(),
            release_debounce: 3,
            misses: 0,
            calibration: None,
        }
    }

    /// Enables edge calibration (off by default — raw controller coordinates
    /// are passed through untouched). `x_max` must be greater than `x_min`
    /// and `y_max` greater than `y_min`.
    pub fn with_calibration(mut self, calibration: TouchCalibration) -> Self {
        assert!(
            calibration.x_min < calibration.x_max && calibration.y_min < calibration.y_max,
            "invalid calibration bounds"
        );
        self.calibration = Some(calibration);
        self
    }

    /// Sets how many consecutive empty polls are required before `Up` is
    /// reported (default 3). Use 1 for no debouncing.
    pub fn with_release_debounce(mut self, polls: u8) -> Self {
        self.release_debounce = polls.max(1);
        self
    }

    /// Changes the rotation used for coordinate mapping.
    pub fn set_rotation(&mut self, rotation: Rotation) {
        self.rotation = rotation;
    }

    /// The current tracked state (`pressed` + last known position).
    /// Call [`Self::update`] (or the async variant) first to refresh it.
    pub fn state(&self) -> TouchState {
        self.state
    }

    /// Releases the I2C bus.
    pub fn release(self) -> I2C {
        self.i2c
    }

    /// Parses the 8-byte response; `None` when no finger is down.
    fn parse(&self, data: &[u8; 8]) -> Option<TouchPoint> {
        let num = data[1];
        if num == 0 || num > 2 {
            return None;
        }
        let xn = u16::from(data[2] & 0x0F) << 8 | u16::from(data[3]);
        let yn = u16::from(data[4] & 0x0F) << 8 | u16::from(data[5]);
        if xn >= WIDTH || yn >= HEIGHT {
            return None;
        }
        let (xn, yn) = match self.calibration {
            Some(cal) => cal.apply(xn, yn),
            None => (xn, yn),
        };
        // Native (portrait) -> rotated screen coordinates: the inverse of
        // Rotation::transform_point.
        let (x, y) = match self.rotation {
            Rotation::Deg0 => (xn, yn),
            Rotation::Deg90 => (HEIGHT - 1 - yn, xn),
            Rotation::Deg180 => (WIDTH - 1 - xn, HEIGHT - 1 - yn),
            Rotation::Deg270 => (yn, WIDTH - 1 - xn),
        };
        Some(TouchPoint {
            x,
            y,
            gesture: data[0],
        })
    }

    /// Folds one poll result into the tracked state, returning the edge event
    /// if this poll caused a transition.
    fn track(&mut self, point: Option<TouchPoint>) -> Option<TouchEvent> {
        match (self.state.pressed, point) {
            (false, Some(p)) => {
                self.misses = 0;
                self.state = TouchState {
                    pressed: true,
                    position: Some(p),
                };
                Some(TouchEvent::Down(p))
            }
            (true, Some(p)) => {
                self.misses = 0;
                let moved = self.state.position != Some(p);
                self.state.position = Some(p);
                moved.then_some(TouchEvent::Move(p))
            }
            (true, None) => {
                self.misses += 1;
                if self.misses < self.release_debounce {
                    return None;
                }
                self.misses = 0;
                self.state.pressed = false;
                self.state.position.map(TouchEvent::Up)
            }
            (false, None) => None,
        }
    }
}

impl<I2C: embedded_hal::i2c::I2c> Axs15231bTouch<I2C> {
    /// Polls the controller once. `Ok(None)` when no finger is down.
    /// Does not touch the tracked state — use [`Self::update`] for that.
    pub fn read_point(&mut self) -> Result<Option<TouchPoint>, I2C::Error> {
        let mut data = [0u8; 8];
        self.i2c.write(I2C_ADDRESS, &READ_CMD)?;
        self.i2c.read(I2C_ADDRESS, &mut data)?;
        Ok(self.parse(&data))
    }

    /// Polls once and updates the tracked state, returning the resulting
    /// press/move/release event, if any. Call this periodically (or after the
    /// INT pin fires) and read [`Self::state`] for polling-style consumers.
    pub fn update(&mut self) -> Result<Option<TouchEvent>, I2C::Error> {
        let point = self.read_point()?;
        Ok(self.track(point))
    }
}

#[cfg(feature = "async")]
impl<I2C: embedded_hal_async::i2c::I2c> Axs15231bTouch<I2C> {
    /// Polls the controller once. `Ok(None)` when no finger is down.
    /// Does not touch the tracked state — use [`Self::update_async`] for that.
    pub async fn read_point_async(&mut self) -> Result<Option<TouchPoint>, I2C::Error> {
        let mut data = [0u8; 8];
        self.i2c.write(I2C_ADDRESS, &READ_CMD).await?;
        self.i2c.read(I2C_ADDRESS, &mut data).await?;
        Ok(self.parse(&data))
    }

    /// Polls once and updates the tracked state, returning the resulting
    /// press/move/release event, if any.
    pub async fn update_async(&mut self) -> Result<Option<TouchEvent>, I2C::Error> {
        let point = self.read_point_async().await?;
        Ok(self.track(point))
    }
}
