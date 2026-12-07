//! What the car's answers mean: mode `01` values with their units, the
//! supported-PID bitmaps, the VIN (mode `09` PID `02`) and trouble codes
//! (SAE J1979).

/// One mode `01` value the CLI knows by name.
#[derive(Debug)]
pub struct Pid {
    pub pid: u8,
    pub name: &'static str,
    pub unit: &'static str,
    /// Data bytes the value needs.
    pub bytes: usize,
    decode: fn(&[u8]) -> f64,
}

fn a(d: &[u8]) -> f64 {
    f64::from(d[0])
}

fn ab(d: &[u8]) -> f64 {
    f64::from(u16::from_be_bytes([d[0], d[1]]))
}

fn abcd(d: &[u8]) -> f64 {
    f64::from(u32::from_be_bytes([d[0], d[1], d[2], d[3]]))
}

/// The values the CLI reads by name.
pub const PIDS: &[Pid] = &[
    Pid {
        pid: 0x04,
        name: "load",
        unit: "%",
        bytes: 1,
        decode: |d| a(d) * 100.0 / 255.0,
    },
    Pid {
        pid: 0x05,
        name: "coolant",
        unit: "C",
        bytes: 1,
        decode: |d| a(d) - 40.0,
    },
    Pid {
        pid: 0x0B,
        name: "intake_pressure",
        unit: "kPa",
        bytes: 1,
        decode: a,
    },
    Pid {
        pid: 0x0C,
        name: "rpm",
        unit: "rpm",
        bytes: 2,
        decode: |d| ab(d) / 4.0,
    },
    Pid {
        pid: 0x0D,
        name: "speed",
        unit: "km/h",
        bytes: 1,
        decode: a,
    },
    Pid {
        pid: 0x0F,
        name: "intake_temp",
        unit: "C",
        bytes: 1,
        decode: |d| a(d) - 40.0,
    },
    Pid {
        pid: 0x10,
        name: "maf",
        unit: "g/s",
        bytes: 2,
        decode: |d| ab(d) / 100.0,
    },
    Pid {
        pid: 0x11,
        name: "throttle",
        unit: "%",
        bytes: 1,
        decode: |d| a(d) * 100.0 / 255.0,
    },
    Pid {
        pid: 0x1F,
        name: "run_time",
        unit: "s",
        bytes: 2,
        decode: ab,
    },
    Pid {
        pid: 0x21,
        name: "distance_mil",
        unit: "km",
        bytes: 2,
        decode: ab,
    },
    Pid {
        pid: 0x2F,
        name: "fuel",
        unit: "%",
        bytes: 1,
        decode: |d| a(d) * 100.0 / 255.0,
    },
    Pid {
        pid: 0x31,
        name: "distance_cleared",
        unit: "km",
        bytes: 2,
        decode: ab,
    },
    Pid {
        pid: 0x33,
        name: "baro",
        unit: "kPa",
        bytes: 1,
        decode: a,
    },
    Pid {
        pid: 0x42,
        name: "voltage",
        unit: "V",
        bytes: 2,
        decode: |d| ab(d) / 1000.0,
    },
    Pid {
        pid: 0x46,
        name: "ambient",
        unit: "C",
        bytes: 1,
        decode: |d| a(d) - 40.0,
    },
    Pid {
        pid: 0x5E,
        name: "fuel_rate",
        unit: "L/h",
        bytes: 2,
        decode: |d| ab(d) / 20.0,
    },
    Pid {
        pid: 0xA6,
        name: "odometer",
        unit: "km",
        bytes: 4,
        decode: |d| abcd(d) / 10.0,
    },
];

/// Bytes as upper-case hex, two digits each.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02X}");
        s
    })
}

pub fn by_name(name: &str) -> Option<&'static Pid> {
    PIDS.iter().find(|p| p.name == name)
}

pub fn by_pid(pid: u8) -> Option<&'static Pid> {
    PIDS.iter().find(|p| p.pid == pid)
}

/// A name the CLI knows, or a PID as two hex digits (`0C`, `0x0C`).
pub fn parse(arg: &str) -> Option<u8> {
    if let Some(p) = by_name(&arg.to_ascii_lowercase()) {
        return Some(p.pid);
    }
    let hex = arg
        .strip_prefix("0x")
        .or_else(|| arg.strip_prefix("0X"))
        .unwrap_or(arg);
    if hex.len() == 2 {
        u8::from_str_radix(hex, 16).ok()
    } else {
        None
    }
}

/// Whether `pid` is one of the supported-PID bitmaps (`00`, `20`, ... `E0`).
pub fn is_bitmap(pid: u8) -> bool {
    pid.is_multiple_of(0x20)
}

/// Decode `data` (the bytes after `41 <pid>`). `None` when the CLI has no
/// decoder for `pid`; an error when the car sent too few bytes.
pub fn decode(pid: u8, data: &[u8]) -> Option<Result<f64, String>> {
    let p = by_pid(pid)?;
    if data.len() < p.bytes {
        return Some(Err(format!(
            "PID {pid:02X} needs {} data bytes, the car sent {}",
            p.bytes,
            data.len()
        )));
    }
    let v = (p.decode)(&data[..p.bytes]);
    Some(Ok((v * 1000.0).round() / 1000.0))
}

/// The PIDs a bitmap answer to `01 <base>` says the car offers: bit 7 of
/// the first byte is `base + 1`, bit 0 of the fourth `base + 0x20`.
pub fn supported(base: u8, bitmap: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, byte) in bitmap.iter().take(4).enumerate() {
        for bit in 0..8 {
            if byte & (0x80 >> bit) != 0 {
                let offset = i * 8 + bit + 1;
                if let Ok(pid) = u8::try_from(usize::from(base) + offset) {
                    out.push(pid);
                }
            }
        }
    }
    out
}

/// A trouble code from its two bytes: `P0133`, `C0300`, `B1000`, `U0100`.
pub fn dtc(a: u8, b: u8) -> String {
    let letter = ['P', 'C', 'B', 'U'][usize::from(a >> 6)];
    format!("{letter}{:X}{:X}{b:02X}", (a >> 4) & 0x03, a & 0x0F)
}

/// The codes in the data of one answer message (the bytes after its
/// service byte). On CAN the first byte counts the codes that follow; on
/// the older protocols each message carries three pairs, padded with
/// `00 00`.
pub fn codes(data: &[u8], can: bool) -> Vec<String> {
    let (pairs, count) = if can {
        match data.split_first() {
            Some((count, rest)) => (rest, Some(usize::from(*count))),
            None => (data, Some(0)),
        }
    } else {
        (data, None)
    };
    let mut out: Vec<String> = pairs
        .chunks_exact(2)
        .filter(|p| p[0] != 0 || p[1] != 0)
        .map(|p| dtc(p[0], p[1]))
        .collect();
    if let Some(n) = count {
        out.truncate(n);
    }
    out
}

/// Why no VIN was read from an answer.
#[derive(Debug, PartialEq, Eq)]
pub enum VinError {
    /// No `49 02` message in the answer.
    Absent,
    /// Not 17 characters of the VIN alphabet (no I, O or Q).
    Invalid { length: usize },
}

impl VinError {
    pub fn code(&self) -> &'static str {
        match self {
            VinError::Absent => "absent",
            VinError::Invalid { .. } => "invalid",
        }
    }
}

/// The VIN from the messages of an answer to `09 02`, each starting with
/// `49 02`. On CAN one joined message carries a count byte and the 17
/// characters; the older protocols send five messages numbered 1 to 5 of
/// four bytes each, the first padded with zeros.
pub fn vin(messages: &[Vec<u8>]) -> Result<String, VinError> {
    let mut parts: Vec<&Vec<u8>> = messages
        .iter()
        .filter(|m| m.len() >= 3 && m[0] == 0x49 && m[1] == 0x02)
        .collect();
    if parts.is_empty() {
        return Err(VinError::Absent);
    }
    let bytes: Vec<u8> = if let Some(whole) = parts.iter().find(|m| m.len() >= 3 + 17) {
        whole[3..].to_vec()
    } else {
        parts.sort_by_key(|m| m[2]);
        parts.dedup_by_key(|m| m[2]);
        parts.iter().flat_map(|m| m[3..].iter().copied()).collect()
    };
    let text: Vec<u8> = bytes.into_iter().skip_while(|b| *b == 0).collect();
    if is_vin(&text) {
        Ok(String::from_utf8_lossy(&text).into_owned())
    } else {
        Err(VinError::Invalid { length: text.len() })
    }
}

/// Whether `text` is 17 characters of the VIN alphabet (digits and capital
/// letters but I, O and Q).
pub fn is_vin(text: &[u8]) -> bool {
    text.len() == 17
        && text
            .iter()
            .all(|b| b.is_ascii_digit() || (b.is_ascii_uppercase() && !b"IOQ".contains(b)))
}

/// An `ATDPN` answer: whether the protocol is automatic (`A` first), and
/// its digit. `None` for anything else.
pub fn dpn(text: &str) -> Option<(bool, char)> {
    match text.trim().as_bytes() {
        [b'A', d] => Some((true, char::from(*d))),
        [d] => Some((false, char::from(*d))),
        _ => None,
    }
}

/// The protocol's name for an `ATDPN` digit, and whether it is CAN.
pub fn protocol(digit: char) -> Option<(&'static str, bool)> {
    Some(match digit.to_ascii_uppercase() {
        '0' => ("automatic", false),
        '1' => ("SAE J1850 PWM", false),
        '2' => ("SAE J1850 VPW", false),
        '3' => ("ISO 9141-2", false),
        '4' => ("ISO 14230-4 KWP (5 baud init)", false),
        '5' => ("ISO 14230-4 KWP (fast init)", false),
        '6' => ("ISO 15765-4 CAN (11 bit, 500 kbaud)", true),
        '7' => ("ISO 15765-4 CAN (29 bit, 500 kbaud)", true),
        '8' => ("ISO 15765-4 CAN (11 bit, 250 kbaud)", true),
        '9' => ("ISO 15765-4 CAN (29 bit, 250 kbaud)", true),
        'A' => ("SAE J1939 CAN (29 bit, 250 kbaud)", true),
        'B' => ("user 1 CAN", true),
        'C' => ("user 2 CAN", true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    fn value(pid: u8, data: &[u8]) -> f64 {
        decode(pid, data).unwrap().unwrap()
    }

    #[test]
    fn each_decoder_from_captured_answers() {
        // The data bytes after `41 <pid>`, as cars answer them.
        assert!(close(value(0x04, &[0x33]), 20.0));
        assert!(close(value(0x05, &[0x7B]), 83.0));
        assert!(close(value(0x0B, &[0x21]), 33.0));
        assert!(close(value(0x0C, &[0x1A, 0xF8]), 1726.0));
        assert!(close(value(0x0D, &[0x32]), 50.0));
        assert!(close(value(0x0F, &[0x3C]), 20.0));
        assert!(close(value(0x10, &[0x01, 0x90]), 4.0));
        assert!(close(value(0x11, &[0xFF]), 100.0));
        assert!(close(value(0x1F, &[0x01, 0x2C]), 300.0));
        assert!(close(value(0x21, &[0x00, 0x00]), 0.0));
        assert!(close(value(0x2F, &[0x80]), 50.196));
        assert!(close(value(0x31, &[0x12, 0x34]), 4660.0));
        assert!(close(value(0x33, &[0x64]), 100.0));
        assert!(close(value(0x42, &[0x37, 0x6E]), 14.19));
        assert!(close(value(0x46, &[0x28]), 0.0));
        assert!(close(value(0x5E, &[0x00, 0x64]), 5.0));
        assert!(close(value(0xA6, &[0x00, 0x1E, 0x84, 0x80]), 200_000.0));
    }

    #[test]
    fn a_short_answer_is_an_error_and_an_unknown_pid_has_no_decoder() {
        assert!(decode(0x0C, &[0x1A]).unwrap().is_err());
        assert!(decode(0xA6, &[0, 0, 0]).unwrap().is_err());
        assert!(decode(0x5C, &[0x10]).is_none());
    }

    #[test]
    fn names_and_hex_parse() {
        assert_eq!(parse("speed"), Some(0x0D));
        assert_eq!(parse("RPM"), Some(0x0C));
        assert_eq!(parse("coolant"), Some(0x05));
        assert_eq!(parse("fuel"), Some(0x2F));
        assert_eq!(parse("voltage"), Some(0x42));
        assert_eq!(parse("odometer"), Some(0xA6));
        assert_eq!(parse("0c"), Some(0x0C));
        assert_eq!(parse("0x5E"), Some(0x5E));
        assert_eq!(parse("123"), None);
        assert_eq!(parse("nonsense"), None);
        let mut names: Vec<&str> = PIDS.iter().map(|p| p.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), PIDS.len(), "names are unique");
    }

    #[test]
    fn supported_bitmaps() {
        // A common answer to 01 00: BE 3E B8 13.
        let pids = supported(0x00, &[0xBE, 0x3E, 0xB8, 0x13]);
        assert_eq!(
            pids,
            [
                0x01, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x11, 0x13, 0x14,
                0x15, 0x1C, 0x1F, 0x20
            ]
        );
        assert_eq!(supported(0x20, &[0x80, 0, 0, 0x01]), [0x21, 0x40]);
        assert_eq!(supported(0xE0, &[0, 0, 0, 0x01]), Vec::<u8>::new());
        assert!(is_bitmap(0x00) && is_bitmap(0x20) && is_bitmap(0xC0));
        assert!(!is_bitmap(0x0C));
    }

    #[test]
    fn codes_two_bytes_to_letter_and_four_digits() {
        assert_eq!(dtc(0x01, 0x33), "P0133");
        assert_eq!(dtc(0x41, 0x23), "C0123");
        assert_eq!(dtc(0x92, 0x34), "B1234");
        assert_eq!(dtc(0xC1, 0x00), "U0100");
        assert_eq!(dtc(0x3F, 0xFF), "P3FFF");
    }

    #[test]
    fn codes_on_can_count_and_on_older_protocols_pad() {
        assert_eq!(
            codes(&[0x02, 0x01, 0x33, 0x03, 0x01], true),
            ["P0133", "P0301"]
        );
        assert_eq!(codes(&[0x00], true), Vec::<String>::new());
        assert_eq!(codes(&[], true), Vec::<String>::new());
        assert_eq!(
            codes(&[0x01, 0x33, 0x00, 0x00, 0x00, 0x00], false),
            ["P0133"]
        );
        assert_eq!(
            codes(&[0x01, 0x33, 0x03, 0x01, 0xC1, 0x00], false),
            ["P0133", "P0301", "U0100"]
        );
    }

    // A made-up VIN with a valid shape, never a real vehicle's: its first
    // character, 0, begins no maker's identifier (ADR-016 decision 8).
    const VIN: &[u8; 17] = b"0FTEST0VEH0000001";

    #[test]
    fn vin_on_can_from_one_joined_message() {
        let mut m = vec![0x49, 0x02, 0x01];
        m.extend_from_slice(VIN);
        assert_eq!(vin(&[m]).unwrap(), "0FTEST0VEH0000001");
    }

    #[test]
    fn vin_on_older_protocols_from_five_numbered_messages() {
        let mut padded = vec![0u8, 0, 0];
        padded.extend_from_slice(VIN);
        let mut messages: Vec<Vec<u8>> = padded
            .chunks(4)
            .enumerate()
            .map(|(i, c)| {
                let mut m = vec![0x49, 0x02, i as u8 + 1];
                m.extend_from_slice(c);
                m
            })
            .collect();
        messages.reverse();
        assert_eq!(vin(&messages).unwrap(), "0FTEST0VEH0000001");
    }

    #[test]
    fn a_vin_of_the_wrong_length_or_letters_is_refused() {
        assert_eq!(vin(&[]), Err(VinError::Absent));
        assert_eq!(vin(&[vec![0x41, 0x00, 1, 2, 3, 4]]), Err(VinError::Absent));
        let mut short = vec![0x49, 0x02, 0x01];
        short.extend_from_slice(&VIN[..16]);
        assert_eq!(vin(&[short]), Err(VinError::Invalid { length: 16 }));
        let mut bad = vec![0x49, 0x02, 0x01];
        bad.extend_from_slice(b"0FTEST0VEH000000O");
        assert_eq!(vin(&[bad]), Err(VinError::Invalid { length: 17 }));
    }

    #[test]
    fn dpn_answers() {
        assert_eq!(dpn("A6"), Some((true, '6')));
        assert_eq!(dpn("7"), Some((false, '7')));
        assert_eq!(dpn(" 9 "), Some((false, '9')));
        assert_eq!(dpn("AUTO, ISO 15765-4"), None);
        assert_eq!(dpn(""), None);
        assert_eq!(dpn("A"), Some((false, 'A')));
    }

    #[test]
    fn protocol_digits() {
        assert_eq!(
            protocol('6'),
            Some(("ISO 15765-4 CAN (11 bit, 500 kbaud)", true))
        );
        assert_eq!(protocol('3'), Some(("ISO 9141-2", false)));
        assert_eq!(protocol('a').map(|p| p.1), Some(true));
        assert_eq!(protocol('Z'), None);
    }
}
