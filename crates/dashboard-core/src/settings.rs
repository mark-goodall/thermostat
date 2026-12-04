//! The dashboard's settings and their flash encoding.
//!
//! Records are tag-length-value (`tag u8 | len u16 LE | value`), as the thermostat's settings, so
//! fields can be added later and old records still decode. They are stored with
//! [`thermostat_core::store::RecordLog`] under the magic [`MAGIC`].

use heapless::String;
use thermostat_core::auth::PasswordHash;

use crate::screen::ScreenMode;

/// Record magic in the settings partition.
pub const MAGIC: [u8; 4] = *b"DSH1";

pub type Str32 = String<32>;
pub type Str64 = String<64>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// mDNS name (`<hostname>.local`) and DHCP hostname.
    pub hostname: Str32,
    pub wifi_ssid: Str32,
    /// WPA2 PSK derived from the passphrase and SSID; the passphrase is never stored.
    pub wifi_psk: Option<[u8; 32]>,
    /// `None` until first-time setup has chosen the dashboard's admin password.
    pub admin_hash: Option<PasswordHash>,
    /// Which thermostat to show: its hostname (`thermostat`, found by mDNS as `thermostat.local`)
    /// or `a.b.c.d[:port]`. Empty until chosen.
    pub thermostat: Str64,
    /// The thermostat's admin password, sent (HTTP Basic) only with Boost. Stored as it is.
    pub thermostat_password: Str64,
    /// Dark colours on the screen.
    pub dark: bool,
    /// Backlight brightness while lit, in percent ([`MIN_BRIGHTNESS`] to 100).
    pub brightness: u8,
    /// When the screen is lit without a tap.
    pub screen: ScreenMode,
}

/// Dimmest backlight setting: low enough for a dark room, but still readable.
pub const MIN_BRIGHTNESS: u8 = 5;

impl Default for Settings {
    fn default() -> Self {
        Self {
            hostname: String::try_from("dashboard").unwrap(),
            wifi_ssid: String::new(),
            wifi_psk: None,
            admin_hash: None,
            thermostat: String::new(),
            thermostat_password: String::new(),
            dark: false,
            brightness: 100,
            screen: ScreenMode::AlwaysOn,
        }
    }
}

mod tag {
    pub const HOSTNAME: u8 = 1;
    pub const WIFI_SSID: u8 = 2;
    pub const WIFI_PSK: u8 = 3;
    pub const ADMIN_HASH: u8 = 4;
    pub const THERMOSTAT: u8 = 5;
    pub const THERMOSTAT_PASSWORD: u8 = 6;
    pub const DARK: u8 = 7;
    pub const BRIGHTNESS: u8 = 8;
    pub const SCREEN: u8 = 9;
}

/// Largest encoded record.
pub const MAX_ENCODED: usize =
    9 * 3 + 32 + 32 + 32 + PasswordHash::ENCODED_LEN + 64 + 64 + 1 + 1 + 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    Truncated,
    BadValue,
}

impl Settings {
    pub fn is_provisioned(&self) -> bool {
        self.admin_hash.is_some()
    }

    /// Encode into `buf` (at least [`MAX_ENCODED`] bytes); returns the length.
    pub fn encode(&self, buf: &mut [u8]) -> usize {
        let mut pos = 0;
        let mut field = |tag: u8, value: &[u8]| {
            buf[pos] = tag;
            buf[pos + 1..pos + 3].copy_from_slice(&(value.len() as u16).to_le_bytes());
            buf[pos + 3..pos + 3 + value.len()].copy_from_slice(value);
            pos += 3 + value.len();
        };
        field(tag::HOSTNAME, self.hostname.as_bytes());
        field(tag::WIFI_SSID, self.wifi_ssid.as_bytes());
        if let Some(psk) = &self.wifi_psk {
            field(tag::WIFI_PSK, psk);
        }
        if let Some(h) = &self.admin_hash {
            field(tag::ADMIN_HASH, &h.to_bytes());
        }
        field(tag::THERMOSTAT, self.thermostat.as_bytes());
        field(
            tag::THERMOSTAT_PASSWORD,
            self.thermostat_password.as_bytes(),
        );
        field(tag::DARK, &[self.dark as u8]);
        field(tag::BRIGHTNESS, &[self.brightness]);
        field(tag::SCREEN, &self.screen.to_bytes());
        pos
    }

    /// Decode a record; unknown tags (from newer firmware) are skipped.
    pub fn decode(mut data: &[u8]) -> Result<Self, DecodeError> {
        let mut s = Settings::default();
        while !data.is_empty() {
            if data.len() < 3 {
                return Err(DecodeError::Truncated);
            }
            let t = data[0];
            let len = u16::from_le_bytes([data[1], data[2]]) as usize;
            let v = data.get(3..3 + len).ok_or(DecodeError::Truncated)?;
            data = &data[3 + len..];
            fn text<const N: usize>(v: &[u8]) -> Result<String<N>, DecodeError> {
                let s = core::str::from_utf8(v).map_err(|_| DecodeError::BadValue)?;
                String::try_from(s).map_err(|_| DecodeError::BadValue)
            }
            match t {
                tag::HOSTNAME => s.hostname = text(v)?,
                tag::WIFI_SSID => s.wifi_ssid = text(v)?,
                tag::WIFI_PSK => {
                    s.wifi_psk = Some(v.try_into().map_err(|_| DecodeError::BadValue)?)
                }
                tag::ADMIN_HASH => {
                    s.admin_hash = Some(PasswordHash::from_bytes(v).ok_or(DecodeError::BadValue)?)
                }
                tag::THERMOSTAT => s.thermostat = text(v)?,
                tag::THERMOSTAT_PASSWORD => s.thermostat_password = text(v)?,
                tag::DARK => match v {
                    [b @ (0 | 1)] => s.dark = *b == 1,
                    _ => return Err(DecodeError::BadValue),
                },
                tag::BRIGHTNESS => match v {
                    [b @ MIN_BRIGHTNESS..=100] => s.brightness = *b,
                    _ => return Err(DecodeError::BadValue),
                },
                tag::SCREEN => s.screen = ScreenMode::from_bytes(v).ok_or(DecodeError::BadValue)?,
                _ => {}
            }
        }
        Ok(s)
    }

    /// The WiFi PSK as 64 hex digits, the form esp-radio takes a raw PSK in.
    pub fn wifi_psk_hex(&self) -> Option<String<64>> {
        self.wifi_psk
            .map(|psk| thermostat_core::hex::encode::<64>(&psk))
    }
}

/// Where to find the thermostat, from the `thermostat` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target<'a> {
    /// A literal address.
    Address([u8; 4], u16),
    /// A hostname to resolve with mDNS (`<name>.local`), port 80.
    Mdns(&'a str),
}

/// Parse the `thermostat` setting: `a.b.c.d[:port]`, or a hostname with or without `.local`.
/// `None` if it is empty or not a usable name.
pub fn target(setting: &str) -> Option<Target<'_>> {
    let setting = setting.trim();
    if let Some((addr, port)) = thermostat_core::remote::parse_server(setting) {
        return Some(Target::Address(addr, port));
    }
    let name = setting.strip_suffix(".local").unwrap_or(setting);
    let valid = !name.is_empty()
        && name.len() <= 63
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.starts_with('-');
    valid.then_some(Target::Mdns(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Settings {
        Settings {
            hostname: String::try_from("hall-dashboard").unwrap(),
            wifi_ssid: String::try_from("Engi").unwrap(),
            wifi_psk: Some([7; 32]),
            admin_hash: Some(PasswordHash {
                salt: [1; 16],
                iterations: 10_000,
                hash: [2; 32],
            }),
            thermostat: String::try_from("thermostat").unwrap(),
            thermostat_password: String::try_from("s3cr\u{e9}t").unwrap(),
            dark: true,
            brightness: 40,
            screen: ScreenMode::Scheduled {
                on: 7 * 60,
                off: 23 * 60,
            },
        }
    }

    #[test]
    fn records_from_before_the_screen_settings_decode_with_defaults() {
        // As 0.1.5 wrote them: tags 1 to 6 only.
        let mut buf = [0u8; MAX_ENCODED];
        let n = full().encode(&mut buf);
        let old = &buf[..n - (4 + 4 + 8)];
        let s = Settings::decode(old).unwrap();
        assert_eq!(s.thermostat_password, full().thermostat_password);
        assert_eq!(
            (s.dark, s.brightness, s.screen),
            (false, 100, ScreenMode::AlwaysOn)
        );
        assert_eq!(
            Settings::decode(&[8, 1, 0, 101]),
            Err(DecodeError::BadValue)
        );
    }

    #[test]
    fn round_trip() {
        let mut buf = [0u8; MAX_ENCODED];
        for s in [Settings::default(), full()] {
            let n = s.encode(&mut buf);
            assert_eq!(Settings::decode(&buf[..n]).unwrap(), s);
        }
    }

    #[test]
    fn longest_values_fit_and_unknown_tags_are_skipped() {
        let s = Settings {
            hostname: String::try_from("h".repeat(32).as_str()).unwrap(),
            wifi_ssid: String::try_from("s".repeat(32).as_str()).unwrap(),
            thermostat: String::try_from("t".repeat(64).as_str()).unwrap(),
            thermostat_password: String::try_from("p".repeat(64).as_str()).unwrap(),
            ..full()
        };
        let mut buf = [0u8; MAX_ENCODED + 8];
        let n = s.encode(&mut buf);
        assert!(n <= MAX_ENCODED);
        // A field from newer firmware.
        buf[n..n + 5].copy_from_slice(&[99, 2, 0, 0xAB, 0xCD]);
        assert_eq!(Settings::decode(&buf[..n + 5]).unwrap(), s);
        const { assert!(MAX_ENCODED <= thermostat_core::store::RecordLog::MAX_PAYLOAD) };
    }

    #[test]
    fn decode_errors() {
        assert_eq!(
            Settings::decode(&[1, 5, 0, b'a']),
            Err(DecodeError::Truncated)
        );
        assert_eq!(
            Settings::decode(&[3, 2, 0, 1, 2]),
            Err(DecodeError::BadValue)
        ); // short PSK
        assert_eq!(
            Settings::decode(&[1, 1, 0, 0xFF]),
            Err(DecodeError::BadValue)
        ); // not UTF-8
    }

    #[test]
    fn targets() {
        assert_eq!(
            target("192.168.88.95"),
            Some(Target::Address([192, 168, 88, 95], 80))
        );
        assert_eq!(
            target("192.168.88.95:8080"),
            Some(Target::Address([192, 168, 88, 95], 8080))
        );
        assert_eq!(target("thermostat"), Some(Target::Mdns("thermostat")));
        assert_eq!(
            target(" thermostat.local "),
            Some(Target::Mdns("thermostat"))
        );
        assert_eq!(target(""), None);
        assert_eq!(target("bad name"), None);
        assert_eq!(target("-x"), None);
    }
}
