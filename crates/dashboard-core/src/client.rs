//! Requests the dashboard sends to the thermostat, and reading its replies.
//!
//! Plain HTTP/1.0 with `Connection: close`, as the thermostat serves it: the
//! caller writes the request, reads until the thermostat closes, then parses.

use core::fmt::{self, Write};

pub use thermostat_core::remote::parse_reply;

/// The thermostat's admin user; its web UI has no other.
pub const USER: &str = "admin";

/// `GET /api/status` (public on the thermostat, no credentials).
pub fn status_request(w: &mut impl Write, host: &str) -> fmt::Result {
    write!(
        w,
        "GET /api/status HTTP/1.0\r\nHost: {host}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    )
}

/// The form body for `POST /api/boost`: boost `zone` for an hour, or cancel its boost.
pub fn boost_body(w: &mut impl Write, zone: u8, on: bool) -> fmt::Result {
    write!(w, "zone={zone}&on={}", if on { 1 } else { 0 })
}

/// The head of `POST /api/boost`, authenticated as the thermostat's admin with HTTP Basic.
pub fn boost_head(w: &mut impl Write, host: &str, password: &str, body_len: usize) -> fmt::Result {
    write!(
        w,
        "POST /api/boost HTTP/1.0\r\nHost: {host}\r\nAuthorization: Basic "
    )?;
    base64_encode(
        w,
        USER.as_bytes()
            .iter()
            .chain(b":")
            .chain(password.as_bytes())
            .copied(),
    )?;
    write!(
        w,
        "\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
    )
}

/// Standard base64 with padding.
pub fn base64_encode(w: &mut impl Write, bytes: impl Iterator<Item = u8>) -> fmt::Result {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = bytes.peekable();
    while bytes.peek().is_some() {
        let mut chunk = [0u8; 3];
        let mut n = 0;
        while n < 3 {
            match bytes.next() {
                Some(b) => {
                    chunk[n] = b;
                    n += 1;
                }
                None => break,
            }
        }
        let v = (chunk[0] as u32) << 16 | (chunk[1] as u32) << 8 | chunk[2] as u32;
        for i in 0..4 {
            if i <= n {
                w.write_char(ALPHABET[(v >> (18 - 6 * i) & 0x3F) as usize] as char)?;
            } else {
                w.write_char('=')?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;
    use thermostat_core::codec::base64;

    #[test]
    fn base64_matches_known_values_and_round_trips() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("admin:secret", "YWRtaW46c2VjcmV0"),
        ] {
            let mut out = String::new();
            base64_encode(&mut out, plain.bytes()).unwrap();
            assert_eq!(out, encoded);
            let mut back = [0u8; 32];
            let n = base64::decode(&out, &mut back).unwrap();
            assert_eq!(&back[..n], plain.as_bytes());
        }
    }

    #[test]
    fn requests() {
        let mut head = String::new();
        status_request(&mut head, "thermostat.local").unwrap();
        assert_eq!(
            head,
            "GET /api/status HTTP/1.0\r\nHost: thermostat.local\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        );

        let mut body = String::new();
        boost_body(&mut body, 1, true).unwrap();
        assert_eq!(body, "zone=1&on=1");
        let mut head = String::new();
        boost_head(&mut head, "thermostat.local", "secret", body.len()).unwrap();
        assert!(head.starts_with("POST /api/boost HTTP/1.0\r\nHost: thermostat.local\r\n"));
        assert!(head.contains("\r\nAuthorization: Basic YWRtaW46c2VjcmV0\r\n"));
        assert!(head.ends_with("Content-Length: 11\r\nConnection: close\r\n\r\n"));

        let mut body = String::new();
        boost_body(&mut body, 0, false).unwrap();
        assert_eq!(body, "zone=0&on=0");
    }

    #[test]
    fn replies() {
        assert_eq!(
            parse_reply(b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}"),
            Some((200, &b"{\"ok\":true}"[..]))
        );
        assert_eq!(
            parse_reply(b"HTTP/1.0 401 Unauthorized\r\n\r\nunauthorized").map(|r| r.0),
            Some(401)
        );
        assert_eq!(parse_reply(b"garbage"), None);
    }
}
