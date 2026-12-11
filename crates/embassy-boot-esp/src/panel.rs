//! The dashboard's panel (JC3248W535: AXS15231B over QSPI) from the ESP32-S3 bootloader, to draw
//! the swap's progress bar (layout in [`crate::progress`]).
//!
//! The panel was set up by the app before it restarted and keeps its picture and settings across
//! the reset; only the ESP32-S3's side is set up here: the backlight, the pins and SPI2. SPI2 is
//! programmed through the PAC as esp-hal's driver does it on the S3 (`spi/master`, version 3):
//! 40 MHz (80 MHz APB halved), mode 0, MSB first, command and address on one line and pixels on
//! four, 64 bytes a transaction from the peripheral's buffer. CS is a plain GPIO held low for a
//! whole pixel write, as the app's driver does.

use esp32s3_pac as pac;

use crate::progress::{self, ROWS, WIDTH};

const BACKLIGHT: usize = 1;
const CS: usize = 45;
/// (GPIO, GPIO-matrix output signal): SCK, then D0-D3.
const SPI_PINS: [(usize, u16); 5] = [
    (47, 101), // FSPICLK
    (21, 103), // FSPID: D0
    (48, 102), // FSPIQ: D1
    (40, 105), // FSPIWP: D2
    (39, 104), // FSPIHD: D3
];
/// GPIO-matrix output select for the pin's own GPIO_OUT bit.
const GPIO_OUT: u16 = 256;
/// The SPI peripheral's data buffer (W0-W15).
const BUF: usize = 64;

const CMD_CASET: u8 = 0x2A;
const CMD_RASET: u8 = 0x2B;
const CMD_RAMWR: u8 = 0x2C;

fn gpio() -> &'static pac::gpio::RegisterBlock {
    unsafe { &*pac::GPIO::ptr() }
}

fn spi() -> &'static pac::spi2::RegisterBlock {
    unsafe { &*pac::SPI2::ptr() }
}

/// Route `pin` to output `signal` through the GPIO matrix, always driven.
fn output(pin: usize, signal: u16) {
    let io_mux = unsafe { &*pac::IO_MUX::ptr() };
    // MCU_SEL 1: the GPIO-matrix function, on every S3 pad.
    io_mux
        .gpio(pin)
        .modify(|_, w| unsafe { w.mcu_sel().bits(1) });
    gpio()
        .func_out_sel_cfg(pin)
        .write(|w| unsafe { w.out_sel().bits(signal).oen_sel().set_bit() });
    if pin < 32 {
        gpio().enable_w1ts().write(|w| unsafe { w.bits(1 << pin) });
    } else {
        gpio()
            .enable1_w1ts()
            .write(|w| unsafe { w.bits(1 << (pin - 32)) });
    }
}

fn set(pin: usize, high: bool) {
    let g = gpio();
    let bit = 1 << (pin % 32);
    match (pin < 32, high) {
        (true, true) => {
            g.out_w1ts().write(|w| unsafe { w.bits(bit) });
        }
        (true, false) => {
            g.out_w1tc().write(|w| unsafe { w.bits(bit) });
        }
        (false, true) => {
            g.out1_w1ts().write(|w| unsafe { w.bits(bit) });
        }
        (false, false) => {
            g.out1_w1tc().write(|w| unsafe { w.bits(bit) });
        }
    }
}

/// Backlight on, pins routed, SPI2 clocked and configured.
pub fn init() {
    set(CS, true);
    output(CS, GPIO_OUT);
    set(BACKLIGHT, true);
    output(BACKLIGHT, GPIO_OUT);
    for (pin, signal) in SPI_PINS {
        output(pin, signal);
    }

    let system = unsafe { &*pac::SYSTEM::ptr() };
    system
        .perip_clk_en0()
        .modify(|_, w| w.spi2_clk_en().set_bit());
    system.perip_rst_en0().modify(|_, w| w.spi2_rst().set_bit());
    system
        .perip_rst_en0()
        .modify(|_, w| w.spi2_rst().clear_bit());

    let s = spi();
    // Clocked from APB (80 MHz), halved: CLKCNT_L 1, CLKCNT_H 0, CLKCNT_N 1, CLKDIV_PRE 0.
    s.clk_gate().modify(|_, w| {
        w.clk_en()
            .set_bit()
            .mst_clk_active()
            .set_bit()
            .mst_clk_sel()
            .set_bit()
    });
    s.clock().write(|w| unsafe { w.bits(1 | 1 << 12) });
    // Mode 0, MSB first, nothing inverted; no hardware CS.
    s.ctrl().write(|w| unsafe { w.bits(0) });
    s.misc().write(|w| unsafe { w.bits(0) });
    s.slave().write(|w| unsafe { w.bits(0) });
}

/// One transaction: an optional 8-bit command and 24-bit address on one line, then `data` (at
/// most [`BUF`] bytes) on one line or four.
fn transfer(command: Option<(u8, u32)>, data: &[u8], quad: bool) {
    let s = spi();
    s.ctrl().write(|w| unsafe { w.bits(0) });
    s.user().write(|w| {
        w.usr_command().bit(command.is_some());
        w.usr_addr().bit(command.is_some());
        w.usr_mosi().set_bit();
        w.fwrite_quad().bit(quad);
        w.sio().bit(!quad);
        w.cs_hold().set_bit()
    });
    if let Some((cmd, addr)) = command {
        s.user2().write(|w| unsafe {
            w.usr_command_bitlen().bits(7);
            w.usr_command_value().bits(cmd as u16)
        });
        s.user1().write(|w| unsafe { w.usr_addr_bitlen().bits(23) });
        s.addr().write(|w| unsafe { w.bits(addr << 8) });
    }
    s.ms_dlen()
        .write(|w| unsafe { w.ms_data_bitlen().bits(data.len() as u32 * 8 - 1) });
    for (i, word) in data.chunks(4).enumerate() {
        let mut b = [0u8; 4];
        b[..word.len()].copy_from_slice(word);
        s.w(i).write(|w| w.buf().set(u32::from_le_bytes(b)));
    }
    // Sync the registers into the SPI clock domain, then go and wait.
    s.cmd().modify(|_, w| w.update().set_bit());
    while s.cmd().read().update().bit_is_set() {}
    s.dma_int_clr().write(|w| w.trans_done().clear_bit_by_one());
    s.cmd().modify(|_, w| w.usr().set_bit());
    while s.cmd().read().usr().bit_is_set() {}
}

/// A register write: opcode 0x02, address `cmd << 8`, the payload on one line.
fn command(cmd: u8, payload: &[u8]) {
    set(CS, false);
    transfer(Some((0x02, (cmd as u32) << 8)), payload, false);
    set(CS, true);
}

/// Redraw the strip with `filled` columns of the bar filled: native rows `0..ROWS`, from (0, 0),
/// where the panel always starts a pixel write.
pub fn draw(filled: usize) {
    command(
        CMD_CASET,
        &[0, 0, (WIDTH - 1 >> 8) as u8, (WIDTH - 1) as u8],
    );
    command(CMD_RASET, &[0, 0, 0x01, 0xDF]); // rows 0-479
    set(CS, false);
    let mut chunk = [0u8; BUF];
    let mut used = 0;
    let mut first = true;
    for row in 0..ROWS {
        for col in 0..WIDTH {
            let [hi, lo] = progress::pixel(row, col, filled).to_be_bytes();
            chunk[used] = hi;
            chunk[used + 1] = lo;
            used += 2;
            if used == BUF {
                // The first chunk goes with the pixel opcode and RAMWR, which restarts the write
                // at (0, 0); the rest follow as plain quad data.
                let cmd = first.then_some((0x32, (CMD_RAMWR as u32) << 8));
                transfer(cmd, &chunk, true);
                first = false;
                used = 0;
            }
        }
    }
    set(CS, true);
}
