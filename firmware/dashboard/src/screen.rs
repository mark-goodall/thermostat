//! The JC3248W535's panel and touch, driven by Slint.
//!
//! Pins (from the axs15231b driver, which was developed on this board): QSPI CS 45, SCK 47,
//! D0-D3 21/48/40/39, backlight 1 (active high); touch I2C SDA 4, SCL 8, reset 12, address 0x3B.
//!
//! The panel is 320x480 portrait and can neither rotate nor take partial windows, so Slint renders
//! the 480x320 landscape UI rotated straight into a full 320x480 frame in PSRAM (big-endian RGB565,
//! the panel's byte order), and the whole frame is sent after each redraw (~25 ms at 40 MHz).

extern crate alloc;

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use axs15231b::touch::{Axs15231bTouch, TouchEvent};
use axs15231b::{Axs15231b, Rotation};
use dashboard_ui::BigEndianRgb565;
use dashboard_ui::slint::platform::software_renderer::{
    MinimalSoftwareWindow, RenderingRotation, RepaintBufferType,
};
use dashboard_ui::slint::platform::{PointerEventButton, WindowEvent};
use dashboard_ui::slint::{LogicalPosition, PhysicalSize};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::dma::DmaTxBuf;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::i2c::master::I2c;
use esp_hal::spi::Mode;
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::time::Rate;

/// Touch diagnostics, reported in `/api/status`: events read, failed reads, and the last
/// event's position (x << 16 | y, in the UI's landscape coordinates).
pub static TOUCH_EVENTS: AtomicU32 = AtomicU32::new(0);
pub static TOUCH_ERRORS: AtomicU32 = AtomicU32::new(0);
pub static LAST_TOUCH: AtomicU32 = AtomicU32::new(u32::MAX);

/// The panel, natively (portrait).
const PANEL_WIDTH: usize = axs15231b::WIDTH as usize;
const PANEL_HEIGHT: usize = axs15231b::HEIGHT as usize;

/// The peripherals the screen needs.
pub struct Pins<'d> {
    pub spi: esp_hal::peripherals::SPI2<'d>,
    pub dma: esp_hal::peripherals::DMA_CH0<'d>,
    pub cs: esp_hal::peripherals::GPIO45<'d>,
    pub sck: esp_hal::peripherals::GPIO47<'d>,
    pub d0: esp_hal::peripherals::GPIO21<'d>,
    pub d1: esp_hal::peripherals::GPIO48<'d>,
    pub d2: esp_hal::peripherals::GPIO40<'d>,
    pub d3: esp_hal::peripherals::GPIO39<'d>,
    pub backlight: esp_hal::peripherals::GPIO1<'d>,
    pub i2c: esp_hal::peripherals::I2C0<'d>,
    pub sda: esp_hal::peripherals::GPIO4<'d>,
    pub scl: esp_hal::peripherals::GPIO8<'d>,
    pub touch_reset: esp_hal::peripherals::GPIO12<'d>,
}

pub struct Screen {
    display: Axs15231b<'static, esp_hal::Blocking>,
    touch: Axs15231bTouch<I2c<'static, esp_hal::Blocking>>,
    _backlight: Output<'static>,
    frame: Vec<BigEndianRgb565>,
    pub window: Rc<MinimalSoftwareWindow>,
}

/// Slint's view of the device: one window, and time from embassy.
struct Platform {
    window: Rc<MinimalSoftwareWindow>,
}

impl dashboard_ui::slint::platform::Platform for Platform {
    fn create_window_adapter(
        &self,
    ) -> Result<
        Rc<dyn dashboard_ui::slint::platform::WindowAdapter>,
        dashboard_ui::slint::PlatformError,
    > {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> core::time::Duration {
        core::time::Duration::from_micros(Instant::now().as_micros())
    }

    fn debug_log(&self, arguments: core::fmt::Arguments) {
        log::info!("slint: {arguments}");
    }
}

impl Screen {
    /// Bring up the panel, backlight and touch, and install the Slint platform. Call before
    /// creating any Slint component.
    pub async fn new(p: Pins<'static>) -> Screen {
        // Blocking: a frame blocks for its send time. The async driver waits on DMA/SPI interrupts,
        // and under esp-rtos 0.4 on this chip such wake-ups were lost until a later timer interrupt.
        let spi = Spi::new(
            p.spi,
            SpiConfig::default()
                .with_frequency(Rate::from_mhz(40))
                .with_mode(Mode::_0),
        )
        .expect("spi config")
        .with_sck(p.sck)
        .with_sio0(p.d0)
        .with_sio1(p.d1)
        .with_sio2(p.d2)
        .with_sio3(p.d3)
        .with_dma(p.dma);
        // Internal RAM, as DMA needs; pixels are copied in from the PSRAM frame chunk by chunk.
        let tx: DmaTxBuf = esp_hal::dma_tx_buffer!(axs15231b::DMA_CHUNK).expect("dma buffer");
        // CS is driven by the driver as a plain GPIO (the controller needs it held across phases).
        let cs = Output::new(p.cs, Level::High, OutputConfig::default());
        let mut display = Axs15231b::new(spi, tx, cs, axs15231b::Config::default());
        display
            .init(&mut esp_hal::delay::Delay::new())
            .expect("panel init");

        // Touch controller: reset low 200 ms, then high 200 ms before the first read.
        let mut reset = Output::new(p.touch_reset, Level::Low, OutputConfig::default());
        Timer::after(Duration::from_millis(200)).await;
        reset.set_high();
        Timer::after(Duration::from_millis(200)).await;
        core::mem::forget(reset); // keep it driven high
        // Blocking I2C: a touch read is ~0.5 ms. The async driver's completion wake-up was lost under
        // esp-rtos 0.4 on this chip (the task only resumed at the next timer interrupt).
        let i2c = I2c::new(
            p.i2c,
            esp_hal::i2c::master::Config::default().with_frequency(Rate::from_khz(400)),
        )
        .expect("i2c config")
        .with_sda(p.sda)
        .with_scl(p.scl);
        // Landscape, as the UI: touch coordinates arrive in Slint's logical space. Deg270 matches
        // Slint's RenderingRotation::Rotate90 (measured: with Deg90, taps came out rotated 180°,
        // top-left reading as (465, 306)).
        let touch = Axs15231bTouch::new(i2c, Rotation::Deg270);

        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        window.set_size(PhysicalSize::new(dashboard_ui::WIDTH, dashboard_ui::HEIGHT));
        dashboard_ui::slint::platform::set_platform(Box::new(Platform {
            window: window.clone(),
        }))
        .expect("slint platform");

        Screen {
            display,
            touch,
            // Backlight on once the panel shows something sensible.
            _backlight: Output::new(p.backlight, Level::High, OutputConfig::default()),
            frame: vec![BigEndianRgb565::default(); PANEL_WIDTH * PANEL_HEIGHT],
            window,
        }
    }

    /// Feed touch to Slint. Returns whether a touch event arrived.
    pub fn poll_touch(&mut self) -> bool {
        let event = match self.touch.update() {
            Ok(Some(e)) => e,
            Ok(None) => return false,
            Err(e) => {
                TOUCH_ERRORS.fetch_add(1, Ordering::Relaxed);
                log::warn!("touch read failed: {e:?}");
                return false;
            }
        };
        let (kind, p) = match event {
            TouchEvent::Down(p) => ("down", p),
            TouchEvent::Move(p) => ("move", p),
            TouchEvent::Up(p) => ("up", p),
        };
        TOUCH_EVENTS.fetch_add(1, Ordering::Relaxed);
        LAST_TOUCH.store((p.x as u32) << 16 | p.y as u32, Ordering::Relaxed);
        if matches!(event, TouchEvent::Move(_)) {
            log::debug!("touch {kind} at {},{}", p.x, p.y);
        } else {
            log::info!("touch {kind} at {},{}", p.x, p.y);
        }
        let at = |p: axs15231b::touch::TouchPoint| LogicalPosition::new(p.x as f32, p.y as f32);
        let event = match event {
            TouchEvent::Down(p) => WindowEvent::PointerPressed {
                position: at(p),
                button: PointerEventButton::Left,
            },
            TouchEvent::Move(p) => WindowEvent::PointerMoved { position: at(p) },
            TouchEvent::Up(p) => WindowEvent::PointerReleased {
                position: at(p),
                button: PointerEventButton::Left,
            },
        };
        let released = matches!(event, WindowEvent::PointerReleased { .. });
        self.window.dispatch_event_with_result(event).ok();
        if released {
            // No hover on a touch screen: leave nothing highlighted under the finger.
            self.window
                .dispatch_event_with_result(WindowEvent::PointerExited)
                .ok();
        }
        true
    }

    /// Redraw if Slint has changes, and send the frame. Returns whether it drew.
    pub fn render(&mut self) -> bool {
        let frame = &mut self.frame;
        let drew = self.window.draw_if_needed(|renderer| {
            renderer.set_rendering_rotation(RenderingRotation::Rotate90);
            renderer.render(frame, PANEL_WIDTH);
        });
        if drew {
            let bytes = BigEndianRgb565::as_bytes(&self.frame);
            if let Err(e) = self
                .display
                .blit(0, 0, PANEL_WIDTH as u16, PANEL_HEIGHT as u16, bytes)
            {
                log::warn!("panel write failed: {e:?}");
            }
        }
        drew
    }
}
