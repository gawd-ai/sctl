//! The allow-list (ADR-015 decision 3): the only bytes that can reach the
//! adapter.
//!
//! A [`Command`] has private fields and only the constructors here, so the
//! one function that writes to the adapter ([`super::ftdi::Ftdi::send`])
//! cannot be handed anything else: the interface's own setup and query
//! commands from a fixed list, and requests of the reading services. A
//! request of any other service, a raw frame or a header change cannot be
//! built.

/// The services the car may be asked: current data (`01`), freeze frame
/// (`02`), stored codes (`03`), pending codes (`07`), vehicle information
/// (`09`) and permanent codes (`0A`). Clearing codes (`04`), control of
/// on-board systems (`08`) and every manufacturer service are not here.
pub const SERVICES: [u8; 6] = [0x01, 0x02, 0x03, 0x07, 0x09, 0x0A];

/// The interface's own commands, the whole list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    /// `ATZ`: reset the interface.
    Reset,
    /// `ATE0`: echo off.
    EchoOff,
    /// `ATL0`: linefeeds off.
    LinefeedsOff,
    /// `ATS0`: spaces off.
    SpacesOff,
    /// `ATH0`: headers off.
    HeadersOff,
    /// `ATSP0`: protocol automatic.
    ProtocolAuto,
    /// `ATI`: the interface's identity.
    Identify,
    /// `AT@1`: the interface's description.
    Description,
    /// `ATRV`: the voltage at the connector.
    Voltage,
    /// `ATDPN`: the protocol in use, by number.
    ProtocolNumber,
}

impl At {
    pub const ALL: [At; 10] = [
        At::Reset,
        At::EchoOff,
        At::LinefeedsOff,
        At::SpacesOff,
        At::HeadersOff,
        At::ProtocolAuto,
        At::Identify,
        At::Description,
        At::Voltage,
        At::ProtocolNumber,
    ];

    pub fn text(self) -> &'static str {
        match self {
            At::Reset => "ATZ",
            At::EchoOff => "ATE0",
            At::LinefeedsOff => "ATL0",
            At::SpacesOff => "ATS0",
            At::HeadersOff => "ATH0",
            At::ProtocolAuto => "ATSP0",
            At::Identify => "ATI",
            At::Description => "AT@1",
            At::Voltage => "ATRV",
            At::ProtocolNumber => "ATDPN",
        }
    }
}

/// Why a request was not built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The service is not one of [`SERVICES`].
    Service(u8),
    /// The service is allowed, but not with these argument bytes.
    Shape { service: u8, args: usize },
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Service(s) => write!(f, "service {s:02X} is not a reading service"),
            Refused::Shape { service, args } => {
                write!(
                    f,
                    "service {service:02X} does not take {args} argument bytes"
                )
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    At(At),
    Request {
        service: u8,
        // At most two bytes: a PID, and for a freeze frame its frame number.
        args: [u8; 2],
        len: u8,
    },
}

/// One command for the adapter, built only from the allow-list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    kind: Kind,
}

impl Command {
    pub fn at(at: At) -> Self {
        Self { kind: Kind::At(at) }
    }

    /// A request of a reading service. `01` and `09` take one PID byte,
    /// `02` a PID and a frame number, `03`, `07` and `0A` nothing.
    pub fn request(service: u8, args: &[u8]) -> Result<Self, Refused> {
        let expected = match service {
            0x01 | 0x09 => 1,
            0x02 => 2,
            0x03 | 0x07 | 0x0A => 0,
            _ => return Err(Refused::Service(service)),
        };
        if args.len() != expected {
            return Err(Refused::Shape {
                service,
                args: args.len(),
            });
        }
        let mut stored = [0u8; 2];
        stored[..args.len()].copy_from_slice(args);
        Ok(Self {
            kind: Kind::Request {
                service,
                args: stored,
                len: expected as u8,
            },
        })
    }

    /// `01 <pid>`: current data.
    pub fn current(pid: u8) -> Self {
        Self {
            kind: Kind::Request {
                service: 0x01,
                args: [pid, 0],
                len: 1,
            },
        }
    }

    /// `09 02`: the VIN.
    pub fn vin() -> Self {
        Self {
            kind: Kind::Request {
                service: 0x09,
                args: [0x02, 0],
                len: 1,
            },
        }
    }

    /// `03`, `07` or `0A`: stored, pending or permanent codes.
    pub fn codes(which: Codes) -> Self {
        Self {
            kind: Kind::Request {
                service: which.service(),
                args: [0, 0],
                len: 0,
            },
        }
    }

    /// The AT command, when this is one.
    pub fn as_at(&self) -> Option<At> {
        match self.kind {
            Kind::At(at) => Some(at),
            Kind::Request { .. } => None,
        }
    }

    /// The service byte, when this is a request.
    pub fn service(&self) -> Option<u8> {
        match self.kind {
            Kind::At(_) => None,
            Kind::Request { service, .. } => Some(service),
        }
    }

    /// The command as the adapter reads it, without its `\r`.
    pub fn text(&self) -> String {
        match &self.kind {
            Kind::At(at) => at.text().to_string(),
            Kind::Request { service, args, len } => {
                let mut bytes = vec![*service];
                bytes.extend_from_slice(&args[..usize::from(*len)]);
                super::pids::hex(&bytes)
            }
        }
    }

    /// The bytes written to the adapter: the text and `\r`.
    pub(super) fn wire(&self) -> Vec<u8> {
        let mut bytes = self.text().into_bytes();
        bytes.push(b'\r');
        bytes
    }
}

/// The three code services.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codes {
    Stored,
    Pending,
    Permanent,
}

impl Codes {
    pub const ALL: [Codes; 3] = [Codes::Stored, Codes::Pending, Codes::Permanent];

    pub fn service(self) -> u8 {
        match self {
            Codes::Stored => 0x03,
            Codes::Pending => 0x07,
            Codes::Permanent => 0x0A,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Codes::Stored => "stored",
            Codes::Pending => "pending",
            Codes::Permanent => "permanent",
        }
    }
}

/// Whether `text` (without `\r`) is a command the allow-list can build:
/// what a test holds of every line that reached a fake adapter.
pub fn is_allowed_text(text: &str) -> bool {
    if At::ALL.iter().any(|a| a.text() == text) {
        return true;
    }
    if text.len() < 2
        || !text.len().is_multiple_of(2)
        || !text.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return false;
    }
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect();
    Command::request(bytes[0], &bytes[1..]).is_ok_and(|c| c.text() == text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_six_reading_services_build_over_all_256_service_bytes() {
        let mut built = Vec::new();
        for service in 0..=255u8 {
            let shapes: [&[u8]; 4] = [&[], &[0x00], &[0x0C, 0x00], &[0x01, 0x02, 0x03]];
            let any = shapes
                .iter()
                .filter(|args| Command::request(service, args).is_ok())
                .count();
            if SERVICES.contains(&service) {
                assert_eq!(any, 1, "service {service:02X} builds in exactly one shape");
                built.push(service);
            } else {
                assert_eq!(any, 0, "service {service:02X} must not build");
                assert_eq!(
                    Command::request(service, &[0x00]),
                    Err(Refused::Service(service))
                );
            }
        }
        assert_eq!(built, SERVICES);
    }

    #[test]
    fn clearing_codes_and_control_are_refused() {
        for service in [0x04u8, 0x08, 0x10, 0x11, 0x14, 0x22, 0x27, 0x2E, 0x31, 0x3E] {
            for args in [&[][..], &[0x00][..], &[0x00, 0x00][..]] {
                assert!(Command::request(service, args).is_err());
            }
        }
    }

    #[test]
    fn each_service_takes_only_its_own_shape() {
        assert!(Command::request(0x01, &[0x0C]).is_ok());
        assert!(Command::request(0x01, &[]).is_err());
        assert!(Command::request(0x01, &[0x0C, 0x00]).is_err());
        assert!(Command::request(0x02, &[0x0C, 0x00]).is_ok());
        assert!(Command::request(0x02, &[0x0C]).is_err());
        assert!(Command::request(0x03, &[]).is_ok());
        assert!(Command::request(0x03, &[0x00]).is_err());
        assert!(Command::request(0x07, &[]).is_ok());
        assert!(Command::request(0x0A, &[]).is_ok());
        assert!(Command::request(0x09, &[0x02]).is_ok());
        assert!(Command::request(0x09, &[]).is_err());
    }

    #[test]
    fn the_at_list_is_exactly_the_fixed_list() {
        let texts: Vec<&str> = At::ALL.iter().map(|a| a.text()).collect();
        assert_eq!(
            texts,
            ["ATZ", "ATE0", "ATL0", "ATS0", "ATH0", "ATSP0", "ATI", "AT@1", "ATRV", "ATDPN"]
        );
        // Nothing that changes headers, the protocol by hand, or sends raw
        // frames is in it.
        for forbidden in [
            "ATSH7E0", "ATSP6", "ATH1", "ATMA", "ATCRA7E8", "ATWS", "ATD",
        ] {
            assert!(!is_allowed_text(forbidden), "{forbidden}");
        }
    }

    #[test]
    fn the_wire_is_the_text_and_a_carriage_return() {
        assert_eq!(Command::at(At::Reset).wire(), b"ATZ\r");
        assert_eq!(Command::current(0x0C).wire(), b"010C\r");
        assert_eq!(Command::vin().wire(), b"0902\r");
        assert_eq!(Command::codes(Codes::Stored).wire(), b"03\r");
        assert_eq!(Command::codes(Codes::Pending).wire(), b"07\r");
        assert_eq!(Command::codes(Codes::Permanent).wire(), b"0A\r");
        assert_eq!(
            Command::request(0x02, &[0x0C, 0x00]).unwrap().wire(),
            b"020C00\r"
        );
    }

    #[test]
    fn every_built_command_reads_back_as_allowed() {
        for at in At::ALL {
            assert!(is_allowed_text(at.text()));
        }
        for pid in 0..=255u8 {
            assert!(is_allowed_text(&Command::current(pid).text()));
        }
        for c in Codes::ALL {
            assert!(is_allowed_text(&Command::codes(c).text()));
        }
        for refused in ["04", "0400", "0801", "", "0", "01", "010C00", "zz", "ATZ\r"] {
            assert!(!is_allowed_text(refused), "{refused:?}");
        }
    }
}
