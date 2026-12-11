//! The swap's progress bar on the dashboard's panel (JC3248W535, AXS15231B), drawn by the
//! bootloader.
//!
//! The panel only takes pixels from its first native row (it ignores the window origin; a pixel
//! write restarts at 0,0), so the bootloader rewrites native rows `0..ROWS` each time: a strip
//! along the left edge of the landscape screen. The bar is native rows 4-19 by columns 8-311 on a
//! black background; native column 0 is the bottom of the landscape screen, so it fills upwards.
//! The app's "Installing update" screen draws the same strip empty, in the same colours, before
//! restarting. Only this layout and the colours live here; the bootloader does the pin wiggling.

/// Native panel width, the length of a row, in pixels.
pub const WIDTH: usize = 320;
/// Rows rewritten each time.
pub const ROWS: usize = 24;
const BAR_ROWS: core::ops::Range<usize> = 4..20;
const BAR_COLS: core::ops::Range<usize> = 8..312;

/// RGB565 colours.
pub const BACKGROUND: u16 = 0x0000; // #000000
pub const TRACK: u16 = 0x39C7; // #3A3A3A
pub const FILL: u16 = 0xFAE0; // #FF5C00

/// Columns of the bar filled for `done` of `total` (clamped).
pub fn filled(done: u32, total: u32) -> usize {
    let len = BAR_COLS.len() as u64;
    (len * done.min(total) as u64 / total.max(1) as u64) as usize
}

/// The colour of native pixel (`row`, `col`) of the strip with `filled` bar columns.
pub fn pixel(row: usize, col: usize, filled: usize) -> u16 {
    if !BAR_ROWS.contains(&row) || !BAR_COLS.contains(&col) {
        BACKGROUND
    } else if col - BAR_COLS.start < filled {
        FILL
    } else {
        TRACK
    }
}

/// Counts the swap's flash erases (two a page: one in each partition) and says when the bar has
/// grown by a column, so it is redrawn about 300 times however long the swap is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counter {
    pub done: u32,
    pub total: u32,
    drawn: usize,
}

impl Counter {
    pub fn new(total: u32) -> Self {
        Self {
            done: 0,
            total,
            drawn: 0,
        }
    }

    /// One more erase; the bar's new length when it should be redrawn.
    pub fn erased(&mut self) -> Option<usize> {
        self.done += 1;
        let now = filled(self.done, self.total);
        (now != self.drawn).then(|| {
            self.drawn = now;
            now
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_and_fill() {
        assert_eq!(
            (filled(0, 10), filled(5, 10), filled(10, 10), filled(11, 10)),
            (0, 152, 304, 304)
        );
        assert_eq!(filled(3, 0), 0);
        // Background outside the bar, the fill from the bottom (column 8) up.
        assert_eq!(pixel(0, 100, 304), BACKGROUND);
        assert_eq!(pixel(4, 7, 304), BACKGROUND);
        assert_eq!(pixel(19, 311, 304), FILL);
        assert_eq!(pixel(20, 100, 304), BACKGROUND);
        assert_eq!((pixel(10, 8, 1), pixel(10, 9, 1)), (FILL, TRACK));
        // #FF5C00 and #3A3A3A in RGB565.
        let rgb565 = |r: u16, g: u16, b: u16| (r >> 3) << 11 | (g >> 2) << 5 | b >> 3;
        assert_eq!(
            (FILL, TRACK),
            (rgb565(0xFF, 0x5C, 0), rgb565(0x3A, 0x3A, 0x3A))
        );
    }

    #[test]
    fn redrawn_once_a_column() {
        let mut c = Counter::new(2 * 400); // a 400-page swap
        let redraws = (0..900)
            .filter_map(|_| c.erased())
            .collect::<std::vec::Vec<_>>();
        assert_eq!(redraws.len(), 304);
        assert_eq!(redraws.last(), Some(&304));
        let mut small = Counter::new(2 * 10);
        assert_eq!((0..20).filter_map(|_| small.erased()).count(), 20);
    }
}
