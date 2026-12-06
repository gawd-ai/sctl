//! The remembered protocol (ADR-016 decision 5.4): `<state_dir>/obd.link`,
//! `{"v": 1, "baud", "protocol", "adapter_serial", "vin"}`.
//!
//! It is written whole (a temporary file, a sync, a rename, owner-readable
//! only) and only when a field changes, so the adapter's memory is written
//! once per vehicle, not once per run. A file that does not parse is
//! absent. It is dropped only for another VIN; another adapter's run
//! replaces it with its own.

use std::io::Read as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::guard::Protocol;

/// The pin's file under the agent's state directory.
pub const FILE: &str = "obd.link";
/// The pin's format.
pub const VERSION: u32 = 1;
/// A pin file is a few hundred bytes; more is not one.
const MAX_BYTES: u64 = 4096;

/// What a run remembers of the vehicle and the adapter it read it through.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub v: u32,
    /// The adapter's speed, tried first by the next run.
    pub baud: u32,
    /// The protocol the vehicle answered on, 1 to 9.
    pub protocol: u8,
    /// The adapter's serial string; `None` for an adapter that has none,
    /// which pins as none.
    pub adapter_serial: Option<String>,
    /// The vehicle's VIN; `None` for a vehicle that does not offer `0902`,
    /// which matches only a pin with none.
    pub vin: Option<String>,
}

impl Pin {
    pub fn new(
        baud: u32,
        protocol: Protocol,
        adapter_serial: Option<String>,
        vin: Option<String>,
    ) -> Self {
        Self {
            v: VERSION,
            baud,
            protocol: protocol.number(),
            adapter_serial,
            vin,
        }
    }

    /// The pinned protocol. A pin read from its file always has one.
    pub fn protocol(&self) -> Option<Protocol> {
        Protocol::from_number(self.protocol)
    }

    /// Whether this pin is one the reader would write.
    fn is_sound(&self) -> bool {
        self.v == VERSION
            && self.protocol().is_some()
            && super::ftdi::divisor(self.baud).is_some()
            && self
                .vin
                .as_deref()
                .is_none_or(|vin| super::pids::is_vin(vin.as_bytes()))
    }
}

/// The pin under `dir`, or `None` when there is none or it does not parse:
/// a file that is not a regular file, is too long, is not the format, or
/// names what the reader would not write.
pub fn read(dir: &Path) -> Option<Pin> {
    let path = dir.join(FILE);
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(&path)
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_BYTES {
        return None;
    }
    let pin: Pin = serde_json::from_str(&text).ok()?;
    pin.is_sound().then_some(pin)
}

/// Write `pin` under `dir`, only when it differs from `before` (the pin the
/// run read). True when it wrote.
pub fn store(dir: &Path, before: Option<&Pin>, pin: &Pin) -> std::io::Result<bool> {
    if before == Some(pin) {
        return Ok(false);
    }
    let text = serde_json::to_vec(pin).map_err(std::io::Error::other)?;
    crate::util::write_synced(&dir.join(FILE), &text)?;
    Ok(true)
}

/// Drop the pin: another vehicle answered.
pub fn remove(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("sctl-obd-pin-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn pin() -> Pin {
        Pin::new(
            38_400,
            Protocol::P6,
            Some("FAKE0001".into()),
            Some("0FTEST0VEH0000001".into()),
        )
    }

    #[test]
    fn a_pin_is_written_whole_and_read_back() {
        let s = Scratch::new("round");
        assert_eq!(read(&s.0), None);
        assert!(store(&s.0, None, &pin()).unwrap());
        assert_eq!(read(&s.0), Some(pin()));
        let text = std::fs::read_to_string(s.0.join(FILE)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({
                "v": 1, "baud": 38_400, "protocol": 6,
                "adapter_serial": "FAKE0001", "vin": "0FTEST0VEH0000001"
            })
        );
        // No adapter serial and no VIN pin as none.
        let bare = Pin::new(9600, Protocol::P9, None, None);
        assert!(store(&s.0, Some(&pin()), &bare).unwrap());
        assert_eq!(read(&s.0), Some(bare));
        remove(&s.0).unwrap();
        assert_eq!(read(&s.0), None);
        remove(&s.0).unwrap();
    }

    /// Only when a field changes: a pin equal to the one read is not
    /// written again.
    #[test]
    fn a_pin_is_written_only_when_a_field_changes() {
        let s = Scratch::new("changes");
        assert!(store(&s.0, None, &pin()).unwrap());
        // The same pin, laid out otherwise: a write would put it back on
        // one line.
        let pretty = serde_json::to_string_pretty(&pin()).unwrap();
        std::fs::write(s.0.join(FILE), &pretty).unwrap();
        assert!(!store(&s.0, Some(&pin()), &pin()).unwrap());
        assert_eq!(std::fs::read_to_string(s.0.join(FILE)).unwrap(), pretty);
        let faster = Pin {
            baud: 115_200,
            ..pin()
        };
        assert!(store(&s.0, Some(&pin()), &faster).unwrap());
        assert_eq!(read(&s.0), Some(faster));
    }

    #[test]
    fn a_file_that_does_not_parse_is_absent() {
        let s = Scratch::new("bad");
        let path = s.0.join(FILE);
        let good = serde_json::to_value(pin()).unwrap();
        let mut cases: Vec<String> = vec![
            String::new(),
            "not json".into(),
            "{}".into(),
            "[1]".into(),
            " ".repeat(5000),
        ];
        for (key, value) in [
            ("v", serde_json::json!(2)),
            ("protocol", serde_json::json!(0)),
            ("protocol", serde_json::json!(10)),
            ("protocol", serde_json::json!("6")),
            ("baud", serde_json::json!(0)),
            ("vin", serde_json::json!("0FTEST0VEH000000O")),
            ("vin", serde_json::json!("SHORT")),
            ("extra", serde_json::json!(1)),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            cases.push(bad.to_string());
        }
        for text in cases {
            std::fs::write(&path, &text).unwrap();
            assert_eq!(read(&s.0), None, "{text}");
        }
        // A directory at the name is no pin either.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(read(&s.0), None);
    }
}
