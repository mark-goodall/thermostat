//! The JC3248W535's panel and touch, driven by Slint.
//!
//! Pins (from the axs15231b driver, which was developed on this board): QSPI CS 45, SCK 47,
//! D0-D3 21/48/40/39, backlight 1 (active high); touch I2C SDA 4, SCL 8, address 0x3B, interrupt
//! TP_INT on GPIO 3 (see `touch_int`; the controller is read only after it fires). The
//! driver's examples reset the touch controller from GPIO 12, but on this board that is the SD
//! card's clock; the controller works without the reset.
//!
//! The panel is 320x480 portrait and can neither rotate nor take partial windows, so Slint renders
//! the 480x320 landscape UI rotated straight into a full 320x480 frame in PSRAM (big-endian RGB565,
//! the panel's byte order), and the whole frame is sent after each redraw (~25 ms at 40 MHz).
//!
//! The backlight is dimmed by PWM (LEDC, 20 kHz). While it is off, nothing is drawn or sent, and
//! a touch only wakes the screen: the press that wakes it reaches no button.

extern crate alloc;

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use axs15231b::touch::{Axs15231bTouch, TouchEvent};
use axs15231b::{Axs15231b, Rotation};
use dashboard_ui::BigEndianRgb565;
use dashboard_ui::slint::platform::software_renderer::{
    MinimalSoftwareWindow, RenderingRotation, RepaintBufferType,
};
use dashboard_ui::slint::platform::{PointerEventButton, WindowEvent};
use dashboard_ui::slint::{LogicalPosition, PhysicalSize};
use embassy_time::Instant;
use esp_hal::dma::DmaTxBuf;
use esp_hal::gpio::DriveMode;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::i2c::master::I2c;
use esp_hal::ledc::channel::{self, Channel, ChannelIFace};
use esp_hal::ledc::timer::{self, Timer, TimerIFace};
use esp_hal::ledc::{LSGlobalClkSource, Ledc, LowSpeed};
use esp_hal::spi::Mode;
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::time::Rate;
use static_cell::StaticCell;

/// Touch diagnostics, reported in `/api/status`: events read, failed reads, and the last
/// event's position (x << 16 | y, in the UI's landscape coordinates).
pub static TOUCH_EVENTS: AtomicU32 = AtomicU32::new(0);
pub static TOUCH_ERRORS: AtomicU32 = AtomicU32::new(0);
/// Reads of the touch controller: none while nobody touches the screen.
pub static TOUCH_READS: AtomicU32 = AtomicU32::new(0);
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
    pub ledc: esp_hal::peripherals::LEDC<'d>,
    pub i2c: esp_hal::peripherals::I2C0<'d>,
    pub sda: esp_hal::peripherals::GPIO4<'d>,
    pub scl: esp_hal::peripherals::GPIO8<'d>,
}

pub struct Screen {
    display: Axs15231b<'static, esp_hal::Blocking>,
    touch: Axs15231bTouch<I2c<'static, esp_hal::Blocking>>,
    backlight: Channel<'static, LowSpeed>,
    /// The backlight's duty now, in percent (0: off).
    duty: u8,
    /// When the panel was last touched, which keeps a woken screen lit.
    last_touch: Option<Instant>,
    /// Ignore touch until the finger lifts: the press that woke the screen.
    swallowing: bool,
    /// Repaint the whole frame next time, not just what Slint marks dirty.
    redraw_all: bool,
    frame: Vec<BigEndianRgb565>,
    pub window: Rc<MinimalSoftwareWindow>,
}

/// The backlight's duty in percent (0: off), for `/api/status`.
pub static BACKLIGHT: AtomicU8 = AtomicU8::new(0);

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

        // Backlight PWM, off until the first frame is on the panel (see `set_backlight`). 20 kHz
        // is above hearing and flicker; 10 bits leave room for 1 % steps.
        let mut ledc = Ledc::new(p.ledc);
        ledc.set_global_slow_clock(LSGlobalClkSource::APBClk);
        static TIMER: StaticCell<Timer<'static, LowSpeed>> = StaticCell::new();
        let timer = TIMER.init(ledc.timer::<LowSpeed>(timer::Number::Timer0));
        timer
            .configure(timer::config::Config {
                duty: timer::config::Duty::Duty10Bit,
                clock_source: timer::LSClockSource::APBClk,
                frequency: Rate::from_khz(20),
            })
            .expect("backlight timer");
        let mut backlight = ledc.channel(channel::Number::Channel0, p.backlight);
        backlight
            .configure(channel::config::Config {
                timer: &*timer,
                duty_pct: 0,
                drive_mode: DriveMode::PushPull,
            })
            .expect("backlight channel");

        Screen {
            display,
            touch,
            backlight,
            duty: 0,
            last_touch: None,
            swallowing: false,
            redraw_all: false,
            frame: vec![BigEndianRgb565::default(); PANEL_WIDTH * PANEL_HEIGHT],
            window,
        }
    }

    /// Whether the backlight is on.
    pub fn lit(&self) -> bool {
        self.duty > 0
    }

    /// When the panel was last touched (by `Instant`, in milliseconds since start).
    pub fn last_touch_ms(&self) -> Option<u64> {
        self.last_touch.map(|t| t.as_millis())
    }

    /// Set the backlight: `percent` of full, or 0 for off.
    fn set_backlight(&mut self, percent: u8) {
        if percent != self.duty {
            if let Err(e) = self.backlight.set_duty(percent.min(100)) {
                log::warn!("backlight: {e:?}");
                return;
            }
            log::info!("backlight {percent}%");
            self.duty = percent;
            BACKLIGHT.store(percent, Ordering::Relaxed);
        }
    }

    /// Whether a finger is down, as far as the touch driver knows: keep reading until it lifts.
    pub fn finger_down(&self) -> bool {
        self.touch.state().pressed
    }

    /// Read the touch controller and feed what it reports to Slint. Returns whether a touch event
    /// arrived. Called after TP_INT fires, and while a finger is down.
    pub fn poll_touch(&mut self) -> bool {
        TOUCH_READS.fetch_add(1, Ordering::Relaxed);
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
        self.last_touch = Some(Instant::now());
        // A press on a dark screen only wakes it; the rest of that touch is ignored too.
        if matches!(event, TouchEvent::Down(_)) && !self.lit() {
            self.swallowing = true;
        }
        if self.swallowing {
            if matches!(event, TouchEvent::Up(_)) {
                self.swallowing = false;
            }
            return true;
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

    /// Show the screen at `backlight` percent, or turn it off (0). While lit, Slint's changes are
    /// drawn and sent first, so the backlight never comes on over a stale frame; while off, nothing
    /// is drawn (the changes wait). Returns whether it drew.
    pub fn update(&mut self, backlight: u8) -> bool {
        if backlight == 0 {
            self.set_backlight(0);
            return false;
        }
        let drew = self.render();
        self.set_backlight(backlight);
        drew
    }

    /// Repaint the whole frame on the next update, rather than only what Slint marks as changed.
    pub fn redraw_all(&mut self) {
        self.redraw_all = true;
        self.window.request_redraw();
    }

    /// Redraw if Slint has changes, and send the frame. Returns whether it drew.
    fn render(&mut self) -> bool {
        let frame = &mut self.frame;
        let all = core::mem::take(&mut self.redraw_all);
        let started = Instant::now();
        let drew = self.window.draw_if_needed(|renderer| {
            renderer.set_rendering_rotation(RenderingRotation::Rotate90);
            if all {
                // A new buffer: everything is painted. Back to partial repaints afterwards.
                renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
            }
            renderer.render(frame, PANEL_WIDTH);
            if all {
                renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
            }
        });
        if drew {
            let drawn = Instant::now();
            let bytes = BigEndianRgb565::as_bytes(&self.frame);
            if let Err(e) = self
                .display
                .blit(0, 0, PANEL_WIDTH as u16, PANEL_HEIGHT as u16, bytes)
            {
                log::warn!("panel write failed: {e:?}");
            }
            log::debug!(
                "frame: drawn in {} ms, sent in {} ms",
                (drawn - started).as_millis(),
                drawn.elapsed().as_millis()
            );
        }
        drew
    }
}
