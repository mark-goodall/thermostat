//! When the screen is lit: always, never unless tapped, or between two times of day. Outside its
//! on-times a tap wakes it until it has been left alone for [`IDLE_MS`].

/// How long a woken screen stays on after the last touch.
pub const IDLE_MS: u64 = 30_000;

/// Minutes since local midnight.
pub type Minute = u16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenMode {
    #[default]
    AlwaysOn,
    /// Off unless tapped.
    TapToWake,
    /// On from `on` until `off` (local time; may run past midnight); tap to wake otherwise.
    /// Equal times mean always on.
    Scheduled { on: Minute, off: Minute },
}

impl ScreenMode {
    /// Whether the screen is on without a tap, at local time `now` (`None` before the thermostat
    /// has told us the time: then it is on, so a scheduled screen isn't dark all day without NTP).
    pub fn on_by_default(&self, now: Option<Minute>) -> bool {
        match *self {
            ScreenMode::AlwaysOn => true,
            ScreenMode::TapToWake => false,
            ScreenMode::Scheduled { on, off } => {
                let Some(now) = now else { return true };
                match on.cmp(&off) {
                    core::cmp::Ordering::Equal => true,
                    core::cmp::Ordering::Less => (on..off).contains(&now),
                    core::cmp::Ordering::Greater => now >= on || now < off,
                }
            }
        }
    }

    /// The settings encoding: mode, then the two times (little-endian minutes).
    pub fn to_bytes(self) -> [u8; 5] {
        let (mode, on, off) = match self {
            ScreenMode::AlwaysOn => (0, 0, 0),
            ScreenMode::TapToWake => (1, 0, 0),
            ScreenMode::Scheduled { on, off } => (2, on, off),
        };
        let [a, b] = on.to_le_bytes();
        let [c, d] = off.to_le_bytes();
        [mode, a, b, c, d]
    }

    pub fn from_bytes(v: &[u8]) -> Option<Self> {
        let &[mode, a, b, c, d] = v else { return None };
        let (on, off) = (u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]));
        match mode {
            0 => Some(ScreenMode::AlwaysOn),
            1 => Some(ScreenMode::TapToWake),
            2 if on < 1440 && off < 1440 => Some(ScreenMode::Scheduled { on, off }),
            _ => None,
        }
    }
}

/// `HH:MM` (as an HTML time input sends it) to minutes since midnight.
pub fn parse_hh_mm(s: &str) -> Option<Minute> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (u16, u16) = (h.parse().ok()?, m.get(..2)?.parse().ok()?);
    (h < 24 && m < 60 && s.len() == 5).then_some(h * 60 + m)
}

/// Whether the screen is lit: by default (see [`ScreenMode::on_by_default`]), or because it was
/// touched less than [`IDLE_MS`] ago. Times are from any monotonic millisecond clock.
pub fn lit(mode: ScreenMode, now: Option<Minute>, now_ms: u64, last_touch_ms: Option<u64>) -> bool {
    mode.on_by_default(now) || last_touch_ms.is_some_and(|t| now_ms.saturating_sub(t) < IDLE_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: ScreenMode = ScreenMode::Scheduled {
        on: 7 * 60,
        off: 23 * 60,
    };
    const NIGHT: ScreenMode = ScreenMode::Scheduled {
        on: 22 * 60,
        off: 6 * 60 + 30,
    };

    #[test]
    fn schedules() {
        assert!(!DAY.on_by_default(Some(6 * 60 + 59)));
        assert!(DAY.on_by_default(Some(7 * 60)));
        assert!(DAY.on_by_default(Some(22 * 60 + 59)));
        assert!(!DAY.on_by_default(Some(23 * 60)));
        // Past midnight.
        assert!(NIGHT.on_by_default(Some(23 * 60)));
        assert!(NIGHT.on_by_default(Some(0)));
        assert!(!NIGHT.on_by_default(Some(6 * 60 + 30)));
        assert!(!NIGHT.on_by_default(Some(12 * 60)));
        // Equal times, no time yet, and the fixed modes.
        assert!(ScreenMode::Scheduled { on: 60, off: 60 }.on_by_default(Some(0)));
        assert!(DAY.on_by_default(None));
        assert!(ScreenMode::AlwaysOn.on_by_default(None));
        assert!(!ScreenMode::TapToWake.on_by_default(None));
    }

    #[test]
    fn a_tap_wakes_for_thirty_seconds() {
        let off = Some(3 * 60); // 03:00, outside DAY
        assert!(!lit(DAY, off, 100_000, None));
        assert!(lit(DAY, off, 100_000, Some(100_000)));
        assert!(lit(DAY, off, 129_999, Some(100_000)));
        assert!(!lit(DAY, off, 130_000, Some(100_000)));
        assert!(lit(ScreenMode::TapToWake, None, 5_000, Some(0)));
        assert!(lit(DAY, Some(12 * 60), 1_000_000, None));
    }

    #[test]
    fn encoding_and_times() {
        for m in [ScreenMode::AlwaysOn, ScreenMode::TapToWake, DAY, NIGHT] {
            assert_eq!(ScreenMode::from_bytes(&m.to_bytes()), Some(m));
        }
        assert_eq!(ScreenMode::from_bytes(&[2, 0xA0, 0x05, 0, 0]), None); // 1440
        assert_eq!(ScreenMode::from_bytes(&[3, 0, 0, 0, 0]), None);
        assert_eq!(ScreenMode::from_bytes(&[0]), None);
        assert_eq!(parse_hh_mm("07:30"), Some(450));
        assert_eq!(parse_hh_mm("23:59"), Some(1439));
        for bad in ["24:00", "7:30", "07:60", "", "07-30", "07:3x"] {
            assert_eq!(parse_hh_mm(bad), None, "{bad}");
        }
    }
}
