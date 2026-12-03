//! Driver for the AXS15231B LCD controller connected over QSPI.
//!
//! Targets boards like the Guition JC3248W535 (ESP32-S3, 3.5" 320x480 IPS).
//! The controller speaks a QSPI variant of MIPI DCS:
//!
//! - register/command writes: opcode `0x02`, 24-bit address `cmd << 8`, payload on 1 data line
//! - pixel data: opcode `0x32`, 24-bit address `0x003C00` (RAMWR continue), payload on 4 data lines
//!
//! The driver takes an already-configured half-duplex [`Spi`] bus (SCK, SIO0..SIO3, CS)
//! and implements [`embedded_graphics_core::draw_target::DrawTarget`] for `Rgb565`.

#![no_std]

pub mod touch;

use embedded_graphics_core::{
    Pixel,
    draw_target::DrawTarget,
    geometry::{Dimensions, OriginDimensions, Size},
    pixelcolor::{
        Rgb565,
        raw::{RawData, RawU16},
    },
    primitives::Rectangle,
};
use esp_hal::{
    Blocking, DriverMode,
    dma::DmaTxBuf,
    gpio::Output,
    spi::{
        Error as SpiError,
        master::{Address, Command, DataMode, SpiDma},
    },
};

/// Native (rotation 0) width in pixels.
pub const WIDTH: u16 = 320;
/// Native (rotation 0) height in pixels.
pub const HEIGHT: u16 = 480;

/// Pixel data is streamed in DMA transactions of this size. The SPI DMA `tx`
/// buffer passed to [`SpiDmaBus`] must be at least this large (the ESP32-S3
/// SPI peripheral caps a single transaction below 32 KB, so 16 KB keeps a
/// comfortable margin while making per-transaction overhead negligible).
pub const DMA_CHUNK: usize = 16 * 1024;

/// Stack-allocated pattern buffer size used by solid fills.
const FILL_CHUNK: usize = 2048;

const CMD_SWRESET: u8 = 0x01;
const CMD_SLPOUT: u8 = 0x11;
const CMD_INVON: u8 = 0x21;
const CMD_DISPON: u8 = 0x29;
const CMD_CASET: u8 = 0x2A;
const CMD_RASET: u8 = 0x2B;
const CMD_RAMWR: u8 = 0x2C;
const CMD_MADCTL: u8 = 0x36;

/// Display rotation relative to the native portrait orientation.
///
/// The AXS15231B ignores the row/column-swap bits of `MADCTL`, so rotation is
/// done in software: public coordinates are transformed to panel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    /// Portrait, 320x480.
    #[default]
    Deg0,
    /// Landscape, 480x320.
    Deg90,
    /// Portrait upside down, 320x480.
    Deg180,
    /// Landscape upside down, 480x320.
    Deg270,
}

impl Rotation {
    fn is_landscape(self) -> bool {
        matches!(self, Rotation::Deg90 | Rotation::Deg270)
    }

    /// Maps a point from rotated (public) coordinates to native panel coordinates.
    fn transform_point(self, x: u16, y: u16) -> (u16, u16) {
        match self {
            Rotation::Deg0 => (x, y),
            Rotation::Deg90 => (y, HEIGHT - 1 - x),
            Rotation::Deg180 => (WIDTH - 1 - x, HEIGHT - 1 - y),
            Rotation::Deg270 => (WIDTH - 1 - y, x),
        }
    }

    /// Maps a rectangle from rotated (public) coordinates to native panel coordinates.
    fn transform_rect(self, x: u16, y: u16, w: u16, h: u16) -> (u16, u16, u16, u16) {
        match self {
            Rotation::Deg0 => (x, y, w, h),
            Rotation::Deg90 => (y, HEIGHT - x - w, h, w),
            Rotation::Deg180 => (WIDTH - x - w, HEIGHT - y - h, w, h),
            Rotation::Deg270 => (WIDTH - y - h, x, h, w),
        }
    }
}

/// Driver configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Config {
    rotation: Rotation,
    color_inversion: bool,
}

impl Config {
    /// Sets the display rotation.
    pub fn with_rotation(mut self, rotation: Rotation) -> Self {
        self.rotation = rotation;
        self
    }

    /// Enables color inversion (DCS `INVON`). Flip this if colors show up inverted.
    pub fn with_color_inversion(mut self, inversion: bool) -> Self {
        self.color_inversion = inversion;
        self
    }
}

/// Driver error.
#[derive(Debug)]
pub enum Error {
    /// An error on the underlying SPI bus.
    Spi(SpiError),
}

impl From<SpiError> for Error {
    fn from(e: SpiError) -> Self {
        Error::Spi(e)
    }
}

/// AXS15231B display driver over a half-duplex QSPI bus with DMA.
///
/// Generic over the esp-hal driver mode: `Axs15231b<'d, Blocking>` exposes a
/// synchronous API, `Axs15231b<'d, Async>` (cargo feature `async`) exposes the
/// same methods as `async fn`s that suspend while the DMA transfer runs —
/// ready for embassy.
///
/// Chip select is driven manually: the panel requires CS to stay asserted
/// across a whole pixel burst (command + many data chunks), which the
/// per-transaction hardware CS cannot express.
pub struct Axs15231b<'d, Dm: DriverMode = Blocking> {
    /// `None` only transiently while a transfer owns the peripheral.
    spi: Option<SpiDma<'d, Dm>>,
    tx_buf: Option<DmaTxBuf>,
    chunk: usize,
    cs: Output<'d>,
    config: Config,
}

impl<'d, Dm: DriverMode> Axs15231b<'d, Dm> {
    /// Creates the driver from a half-duplex DMA SPI (SCK and SIO0..SIO3
    /// assigned, mode 0, **no** hardware CS — call `.with_dma(...)` on the
    /// [`esp_hal::spi::master::Spi`], plus `.into_async()` for the async
    /// driver), a DMA `tx` buffer (ideally [`DMA_CHUNK`] bytes) and the CS
    /// pin as a GPIO output (initially high).
    ///
    /// Call `init` before drawing.
    pub fn new(spi: SpiDma<'d, Dm>, tx_buf: DmaTxBuf, cs: Output<'d>, config: Config) -> Self {
        let chunk = tx_buf.capacity().min(DMA_CHUNK);
        Self {
            spi: Some(spi),
            tx_buf: Some(tx_buf),
            chunk,
            cs,
            config,
        }
    }

    /// Changes the rotation at runtime (software transform, no panel command).
    pub fn set_rotation(&mut self, rotation: Rotation) {
        self.config.rotation = rotation;
    }

    /// Screen size honoring the configured rotation: (width, height).
    pub fn dimensions(&self) -> (u16, u16) {
        if self.config.rotation.is_landscape() {
            (HEIGHT, WIDTH)
        } else {
            (WIDTH, HEIGHT)
        }
    }
}

/// The SPI phases of one panel operation: register writes go out as opcode
/// 0x02 + `cmd << 8` with single-line payload; the first pixel chunk as
/// opcode 0x32 + `RAMWRC << 8` with quad payload; continuation chunks as raw
/// quad data with no command/address phase.
fn op_phases(pixel_data: bool, first: bool, cmd: u8) -> (DataMode, Command, Address) {
    if !pixel_data {
        (
            DataMode::Single,
            Command::_8Bit(0x02, DataMode::Single),
            Address::_24Bit(u32::from(cmd) << 8, DataMode::Single),
        )
    } else if first {
        // RAMWR via the pixel opcode: this is what latches the CASET window
        // origin into the write pointer (a plain 0x02-path RAMWR does not).
        (
            DataMode::Quad,
            Command::_8Bit(0x32, DataMode::Single),
            Address::_24Bit(u32::from(CMD_RAMWR) << 8, DataMode::Single),
        )
    } else {
        (DataMode::Quad, Command::None, Address::None)
    }
}

fn window_bytes(a0: u16, a1: u16) -> [u8; 4] {
    [(a0 >> 8) as u8, a0 as u8, (a1 >> 8) as u8, a1 as u8]
}

fn fill_pattern(color: Rgb565) -> [u8; FILL_CHUNK] {
    let [hi, lo] = RawU16::from(color).into_inner().to_be_bytes();
    let mut chunk = [0u8; FILL_CHUNK];
    for p in chunk.chunks_exact_mut(2) {
        p[0] = hi;
        p[1] = lo;
    }
    chunk
}

/// Generates the driver methods for one driver mode. The blocking and async
/// bodies are identical except for `async`/`.await`, passed in as the last
/// two arguments.
macro_rules! impl_axs15231b {
    ($mode:ty, $delay_trait:path $(, $async:tt, $await:tt)?) => {
        impl<'d> Axs15231b<'d, $mode> {
            /// One SPI operation: copies `data` into the DMA buffer, runs the
            /// transfer and waits for completion. `data` must fit the buffer.
            $($async)? fn write_op(
                &mut self,
                data_mode: DataMode,
                cmd: Command,
                address: Address,
                data: &[u8],
            ) -> Result<(), Error> {
                let spi = self.spi.take().expect("driver invariant: spi present");
                let mut buf = self.tx_buf.take().expect("driver invariant: buffer present");
                buf.as_mut_slice()[..data.len()].copy_from_slice(data);
                // esp-hal 1.2 renamed 1.1's buffer-taking `half_duplex_write` to `_buffer`.
                match spi.half_duplex_write_buffer(data_mode, cmd, address, 0, data.len(), buf) {
                    Ok(transfer) => {
                        $(let mut transfer = transfer; transfer.wait_for_done().$await;)?
                        let (spi, buf) = transfer.wait();
                        self.spi = Some(spi);
                        self.tx_buf = Some(buf);
                        Ok(())
                    }
                    Err((e, spi, buf)) => {
                        self.spi = Some(spi);
                        self.tx_buf = Some(buf);
                        Err(e.into())
                    }
                }
            }

            /// Register/command write (opcode 0x02 path).
            $($async)? fn write_cmd(&mut self, cmd: u8, data: &[u8]) -> Result<(), Error> {
                let (m, c, a) = op_phases(false, false, cmd);
                self.cs.set_low();
                let result = self.write_op(m, c, a, data)$(.$await)?;
                self.cs.set_high();
                result
            }

            /// Streams pixel bytes to GRAM in a single CS-asserted burst.
            /// Each chunk must fit the DMA `tx` buffer.
            $($async)? fn stream_pixels<'a, I>(&mut self, chunks: I) -> Result<(), Error>
            where
                I: IntoIterator<Item = &'a [u8]>,
            {
                self.cs.set_low();
                let mut first = true;
                let mut result = Ok(());
                for chunk in chunks {
                    let (m, c, a) = op_phases(true, first, 0);
                    result = self.write_op(m, c, a, chunk)$(.$await)?;
                    if result.is_err() {
                        break;
                    }
                    first = false;
                }
                self.cs.set_high();
                result
            }

            /// Sets the drawing window; pixel data follows via
            /// `stream_pixels`, whose first chunk issues `RAMWR` (which is
            /// what latches the window origin).
            $($async)? fn set_window(&mut self, x0: u16, y0: u16, x1: u16, y1: u16) -> Result<(), Error> {
                self.write_cmd(CMD_CASET, &window_bytes(x0, x1))$(.$await)??;
                self.write_cmd(CMD_RASET, &window_bytes(y0, y1))$(.$await)?
            }

            /// Resets (software reset) and initializes the panel, leaving the
            /// display on.
            pub $($async)? fn init(&mut self, delay: &mut impl $delay_trait) -> Result<(), Error> {
                self.write_cmd(CMD_SWRESET, &[])$(.$await)??;
                delay.delay_ms(150)$(.$await)?;

                for (cmd, data) in INIT_SEQUENCE {
                    self.write_cmd(*cmd, data)$(.$await)??;
                }

                self.write_cmd(CMD_MADCTL, &[0x00])$(.$await)??;
                if self.config.color_inversion {
                    self.write_cmd(CMD_INVON, &[])$(.$await)??;
                }

                self.write_cmd(CMD_SLPOUT, &[0x00])$(.$await)??;
                delay.delay_ms(200)$(.$await)?;
                self.write_cmd(CMD_DISPON, &[0x00])$(.$await)??;
                delay.delay_ms(100)$(.$await)?;
                // The vendor init sequence primes GRAM writes with four zero bytes.
                self.write_cmd(CMD_RAMWR, &[0x00, 0x00, 0x00, 0x00])$(.$await)?
            }

            /// Turns the display output on (DCS `DISPON`).
            pub $($async)? fn display_on(&mut self) -> Result<(), Error> {
                self.write_cmd(CMD_DISPON, &[0x00])$(.$await)?
            }

            /// Turns the display output off (DCS `DISPOFF`).
            pub $($async)? fn display_off(&mut self) -> Result<(), Error> {
                self.write_cmd(0x28, &[0x00])$(.$await)?
            }

            /// Sends a full [`FrameBuffer`] to the panel and clears its dirty
            /// marker. The full-screen window is the one the controller
            /// always honors.
            pub $($async)? fn flush(&mut self, fb: &mut FrameBuffer<'_>) -> Result<(), Error> {
                fb.take_dirty();
                self.blit(0, 0, WIDTH, HEIGHT, fb.data())$(.$await)?
            }

            /// Partial refresh: sends the native row prefix `0..=dirty_max`
            /// of the [`FrameBuffer`] and clears the dirty marker. A no-op
            /// when nothing changed since the last flush.
            ///
            /// This panel variant ignores the window origin (`CASET` x0 and
            /// `RASET` both), so arbitrary rectangles cannot be addressed;
            /// what does work is that `RAMWR` restarts sequential row
            /// streaming from (0,0), which can be cut short. Updates whose
            /// dirty rows sit close to native row 0 are therefore cheap.
            pub $($async)? fn flush_dirty(&mut self, fb: &mut FrameBuffer<'_>) -> Result<(), Error> {
                let Some((_, y1)) = fb.take_dirty() else {
                    return Ok(());
                };
                self.set_window(0, 0, WIDTH - 1, HEIGHT - 1)$(.$await)??;
                let len = usize::from(y1 + 1) * usize::from(WIDTH) * 2;
                self.stream_pixels(fb.data()[..len].chunks(self.chunk))$(.$await)?
            }

            /// Blits raw big-endian RGB565 bytes into the given window, in
            /// **native panel coordinates** (320x480 portrait, row-major)
            /// regardless of the configured rotation. `data` must hold exactly
            /// `w * h * 2` bytes. See the window quirk note on `fill_rect`.
            pub $($async)? fn blit(
                &mut self,
                x: u16,
                y: u16,
                w: u16,
                h: u16,
                data: &[u8],
            ) -> Result<(), Error> {
                debug_assert_eq!(data.len(), usize::from(w) * usize::from(h) * 2);
                if w == 0 || h == 0 {
                    return Ok(());
                }
                self.set_window(x, y, x + w - 1, y + h - 1)$(.$await)??;
                self.stream_pixels(data.chunks(self.chunk))$(.$await)?
            }

            /// Fills the whole screen with one color.
            pub $($async)? fn fill(&mut self, color: Rgb565) -> Result<(), Error> {
                let (w, h) = self.dimensions();
                self.fill_rect(0, 0, w, h, color)$(.$await)?
            }

            /// Fills a rectangle with one color, in rotated (public)
            /// coordinates. The rectangle must lie within the screen.
            ///
            /// **Panel quirk**: the AXS15231B only honors the drawing window
            /// reliably when it spans full native height (`RASET` 0..479);
            /// other row ranges are mis-positioned by the controller. Prefer
            /// drawing into a [`FrameBuffer`] and calling `flush`.
            pub $($async)? fn fill_rect(
                &mut self,
                x: u16,
                y: u16,
                w: u16,
                h: u16,
                color: Rgb565,
            ) -> Result<(), Error> {
                if w == 0 || h == 0 {
                    return Ok(());
                }
                let (x, y, w, h) = self.config.rotation.transform_rect(x, y, w, h);
                self.set_window(x, y, x + w - 1, y + h - 1)$(.$await)??;

                let chunk = fill_pattern(color);
                let total = usize::from(w) * usize::from(h) * 2;
                let full_chunks = total / FILL_CHUNK;
                let tail = total % FILL_CHUNK;
                self.stream_pixels(
                    core::iter::repeat_n(&chunk[..], full_chunks)
                        .chain((tail > 0).then_some(&chunk[..tail])),
                )$(.$await)?
            }
        }
    };
}

impl_axs15231b!(Blocking, embedded_hal::delay::DelayNs);

#[cfg(feature = "async")]
impl_axs15231b!(
    esp_hal::Async,
    embedded_hal_async::delay::DelayNs,
    async,
    await
);

/// An RGB565 (big-endian) framebuffer in native panel layout with software
/// rotation, implementing [`DrawTarget`]. Draw into it with `embedded-graphics`
/// and push it to the panel with [`Axs15231b::flush`].
///
/// The backing storage is caller-provided (e.g. a `Vec` allocated in PSRAM)
/// and must be exactly [`FrameBuffer::BYTE_LEN`] bytes.
pub struct FrameBuffer<'b> {
    data: &'b mut [u8],
    rotation: Rotation,
    /// Dirty native row range (inclusive), tracked since the last flush.
    /// Rows only: this panel variant ignores the window *origin* entirely
    /// (both `CASET` x0 and `RASET`) — writes always render from physical
    /// (0,0). What does work is sequential streaming: `RAMWR` resets the
    /// write pointer to (0,0) and rows then fill in order, so a partial
    /// refresh sends the row prefix `0..=dirty_max` and stops early.
    dirty: Option<(u16, u16)>,
}

impl<'b> FrameBuffer<'b> {
    /// Required backing-buffer length in bytes (320 * 480 * 2).
    pub const BYTE_LEN: usize = WIDTH as usize * HEIGHT as usize * 2;

    /// Wraps `data` (must be exactly [`Self::BYTE_LEN`] bytes long).
    /// The buffer starts fully dirty, so the first flush sends everything.
    pub fn new(data: &'b mut [u8], rotation: Rotation) -> Self {
        assert_eq!(data.len(), Self::BYTE_LEN);
        Self {
            data,
            rotation,
            dirty: Some((0, HEIGHT - 1)),
        }
    }

    /// Widens the dirty row range to include `y0..=y1` (native rows).
    fn mark_dirty(&mut self, y0: u16, y1: u16) {
        self.dirty = Some(match self.dirty {
            None => (y0, y1),
            Some((a, b)) => (a.min(y0), b.max(y1)),
        });
    }

    /// The dirty native row range, if any drawing happened since the last
    /// flush.
    pub fn dirty(&self) -> Option<(u16, u16)> {
        self.dirty
    }

    /// Clears and returns the dirty range (used by the flush paths).
    pub fn take_dirty(&mut self) -> Option<(u16, u16)> {
        self.dirty.take()
    }

    /// Changes the rotation used for subsequent drawing.
    pub fn set_rotation(&mut self, rotation: Rotation) {
        self.rotation = rotation;
    }

    /// Raw framebuffer contents (native layout, big-endian RGB565).
    pub fn data(&self) -> &[u8] {
        self.data
    }

    /// Buffer size honoring the configured rotation: (width, height).
    pub fn dimensions(&self) -> (u16, u16) {
        if self.rotation.is_landscape() {
            (HEIGHT, WIDTH)
        } else {
            (WIDTH, HEIGHT)
        }
    }

    /// Sets one pixel, in rotated (public) coordinates. Out-of-bounds is a no-op.
    pub fn set_pixel(&mut self, x: u16, y: u16, color: Rgb565) {
        let (w, h) = self.dimensions();
        if x >= w || y >= h {
            return;
        }
        let (xp, yp) = self.rotation.transform_point(x, y);
        let idx = (usize::from(yp) * usize::from(WIDTH) + usize::from(xp)) * 2;
        let [hi, lo] = RawU16::from(color).into_inner().to_be_bytes();
        self.data[idx] = hi;
        self.data[idx + 1] = lo;
        self.mark_dirty(yp, yp);
    }

    /// Fills the whole buffer with one color.
    pub fn fill(&mut self, color: Rgb565) {
        let [hi, lo] = RawU16::from(color).into_inner().to_be_bytes();
        for p in self.data.chunks_exact_mut(2) {
            p[0] = hi;
            p[1] = lo;
        }
        self.mark_dirty(0, HEIGHT - 1);
    }
}

impl OriginDimensions for FrameBuffer<'_> {
    fn size(&self) -> Size {
        let (w, h) = self.dimensions();
        Size::new(u32::from(w), u32::from(h))
    }
}

impl DrawTarget for FrameBuffer<'_> {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(point, color) in pixels {
            if point.x >= 0 && point.y >= 0 {
                self.set_pixel(point.x as u16, point.y as u16, color);
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Self::Color) -> Result<(), Self::Error> {
        let clipped = area.intersection(&self.bounding_box());
        if clipped.is_zero_sized() {
            return Ok(());
        }
        // Transform once and fill contiguous native rows — much faster than
        // per-pixel writes, especially with the buffer in PSRAM.
        let (x, y, w, h) = self.rotation.transform_rect(
            clipped.top_left.x as u16,
            clipped.top_left.y as u16,
            clipped.size.width as u16,
            clipped.size.height as u16,
        );
        let [hi, lo] = RawU16::from(color).into_inner().to_be_bytes();
        for row in y..y + h {
            let start = (usize::from(row) * usize::from(WIDTH) + usize::from(x)) * 2;
            for p in self.data[start..start + usize::from(w) * 2].chunks_exact_mut(2) {
                p[0] = hi;
                p[1] = lo;
            }
        }
        self.mark_dirty(y, y + h - 1);
        Ok(())
    }

    fn clear(&mut self, color: Self::Color) -> Result<(), Self::Error> {
        self.fill(color);
        Ok(())
    }
}

/// Vendor init sequence for the 320x480 panel ("type 1" in Arduino_GFX),
/// as used by the JC3248W535. Register meanings are not publicly documented.
#[rustfmt::skip]
const INIT_SEQUENCE: &[(u8, &[u8])] = &[
    (0xA0, &[
        0xC0, 0x10, 0x00, 0x02, 0x00, 0x00, 0x04, 0x3F, 0x20, 0x05,
        0x3F, 0x3F, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]),
    (0xA2, &[
        0x30, 0x3C, 0x24, 0x14, 0xD0, 0x20, 0xFF, 0xE0, 0x40, 0x19,
        0x80, 0x80, 0x80, 0x20, 0xF9, 0x10, 0x02, 0xFF, 0xFF, 0xF0,
        0x90, 0x01, 0x32, 0xA0, 0x91, 0xE0, 0x20, 0x7F, 0xFF, 0x00,
        0x5A,
    ]),
    (0xD0, &[
        0xE0, 0x40, 0x51, 0x24, 0x08, 0x05, 0x10, 0x01, 0x20, 0x15,
        0xC2, 0x42, 0x22, 0x22, 0xAA, 0x03, 0x10, 0x12, 0x60, 0x14,
        0x1E, 0x51, 0x15, 0x00, 0x8A, 0x20, 0x00, 0x03, 0x3A, 0x12,
    ]),
    (0xA3, &[
        0xA0, 0x06, 0xAA, 0x00, 0x08, 0x02, 0x0A, 0x04, 0x04, 0x04,
        0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x00,
        0x55, 0x55,
    ]),
    (0xC1, &[
        0x31, 0x04, 0x02, 0x02, 0x71, 0x05, 0x24, 0x55, 0x02, 0x00,
        0x41, 0x00, 0x53, 0xFF, 0xFF, 0xFF, 0x4F, 0x52, 0x00, 0x4F,
        0x52, 0x00, 0x45, 0x3B, 0x0B, 0x02, 0x0D, 0x00, 0xFF, 0x40,
    ]),
    (0xC3, &[
        0x00, 0x00, 0x00, 0x50, 0x03, 0x00, 0x00, 0x00, 0x01, 0x80,
        0x01,
    ]),
    (0xC4, &[
        0x00, 0x24, 0x33, 0x80, 0x00, 0xEA, 0x64, 0x32, 0xC8, 0x64,
        0xC8, 0x32, 0x90, 0x90, 0x11, 0x06, 0xDC, 0xFA, 0x00, 0x00,
        0x80, 0xFE, 0x10, 0x10, 0x00, 0x0A, 0x0A, 0x44, 0x50,
    ]),
    (0xC5, &[
        0x18, 0x00, 0x00, 0x03, 0xFE, 0x3A, 0x4A, 0x20, 0x30, 0x10,
        0x88, 0xDE, 0x0D, 0x08, 0x0F, 0x0F, 0x01, 0x3A, 0x4A, 0x20,
        0x10, 0x10, 0x00,
    ]),
    (0xC6, &[
        0x05, 0x0A, 0x05, 0x0A, 0x00, 0xE0, 0x2E, 0x0B, 0x12, 0x22,
        0x12, 0x22, 0x01, 0x03, 0x00, 0x3F, 0x6A, 0x18, 0xC8, 0x22,
    ]),
    (0xC7, &[
        0x50, 0x32, 0x28, 0x00, 0xA2, 0x80, 0x8F, 0x00, 0x80, 0xFF,
        0x07, 0x11, 0x9C, 0x67, 0xFF, 0x24, 0x0C, 0x0D, 0x0E, 0x0F,
    ]),
    (0xC9, &[0x33, 0x44, 0x44, 0x01]),
    (0xCF, &[
        0x2C, 0x1E, 0x88, 0x58, 0x13, 0x18, 0x56, 0x18, 0x1E, 0x68,
        0x88, 0x00, 0x65, 0x09, 0x22, 0xC4, 0x0C, 0x77, 0x22, 0x44,
        0xAA, 0x55, 0x08, 0x08, 0x12, 0xA0, 0x08,
    ]),
    (0xD5, &[
        0x40, 0x8E, 0x8D, 0x01, 0x35, 0x04, 0x92, 0x74, 0x04, 0x92,
        0x74, 0x04, 0x08, 0x6A, 0x04, 0x46, 0x03, 0x03, 0x03, 0x03,
        0x82, 0x01, 0x03, 0x00, 0xE0, 0x51, 0xA1, 0x00, 0x00, 0x00,
    ]),
    (0xD6, &[
        0x10, 0x32, 0x54, 0x76, 0x98, 0xBA, 0xDC, 0xFE, 0x93, 0x00,
        0x01, 0x83, 0x07, 0x07, 0x00, 0x07, 0x07, 0x00, 0x03, 0x03,
        0x03, 0x03, 0x03, 0x03, 0x00, 0x84, 0x00, 0x20, 0x01, 0x00,
    ]),
    (0xD7, &[
        0x03, 0x01, 0x0B, 0x09, 0x0F, 0x0D, 0x1E, 0x1F, 0x18, 0x1D,
        0x1F, 0x19, 0x40, 0x8E, 0x04, 0x00, 0x20, 0xA0, 0x1F,
    ]),
    (0xD8, &[
        0x02, 0x00, 0x0A, 0x08, 0x0E, 0x0C, 0x1E, 0x1F, 0x18, 0x1D,
        0x1F, 0x19,
    ]),
    (0xD9, &[
        0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F,
        0x1F, 0x1F,
    ]),
    (0xDD, &[
        0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F, 0x1F,
        0x1F, 0x1F,
    ]),
    (0xDF, &[0x44, 0x73, 0x4B, 0x69, 0x00, 0x0A, 0x02, 0x90]),
    (0xE0, &[
        0x3B, 0x28, 0x10, 0x16, 0x0C, 0x06, 0x11, 0x28, 0x5C, 0x21,
        0x0D, 0x35, 0x13, 0x2C, 0x33, 0x28, 0x0D,
    ]),
    (0xE1, &[
        0x37, 0x28, 0x10, 0x16, 0x0B, 0x06, 0x11, 0x28, 0x5C, 0x21,
        0x0D, 0x35, 0x14, 0x2C, 0x33, 0x28, 0x0F,
    ]),
    (0xE2, &[
        0x3B, 0x07, 0x12, 0x18, 0x0E, 0x0D, 0x17, 0x35, 0x44, 0x32,
        0x0C, 0x14, 0x14, 0x36, 0x3A, 0x2F, 0x0D,
    ]),
    (0xE3, &[
        0x37, 0x07, 0x12, 0x18, 0x0E, 0x0D, 0x17, 0x35, 0x44, 0x32,
        0x0C, 0x14, 0x14, 0x36, 0x32, 0x2F, 0x0F,
    ]),
    (0xE4, &[
        0x3B, 0x07, 0x12, 0x18, 0x0E, 0x0D, 0x17, 0x39, 0x44, 0x2E,
        0x0C, 0x14, 0x14, 0x36, 0x3A, 0x2F, 0x0D,
    ]),
    (0xE5, &[
        0x37, 0x07, 0x12, 0x18, 0x0E, 0x0D, 0x17, 0x39, 0x44, 0x2E,
        0x0C, 0x14, 0x14, 0x36, 0x3A, 0x2F, 0x0F,
    ]),
    (0xA4, &[
        0x85, 0x85, 0x95, 0x82, 0xAF, 0xAA, 0xAA, 0x80, 0x10, 0x30,
        0x40, 0x40, 0x20, 0xFF, 0x60, 0x30,
    ]),
    (0xA4, &[0x85, 0x85, 0x95, 0x85]),
    (0xBB, &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
];
