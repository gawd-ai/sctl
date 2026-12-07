//! The allow-list (ADR-015 decision 3, its command list ADR-016
//! decision 7's): the only bytes that can reach the adapter.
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

/// A protocol the pin sets by hand (ADR-016 decision 7): 1 to 9, the
/// OBD-II car protocols, 7 and 9 (29-bit CAN) included. `A` (J1939) and
/// the user protocols `B` and `C` are not here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// SAE J1850 PWM.
    P1,
    /// SAE J1850 VPW.
    P2,
    /// ISO 9141-2.
    P3,
    /// ISO 14230-4 KWP, 5 baud init.
    P4,
    /// ISO 14230-4 KWP, fast init.
    P5,
    /// ISO 15765-4 CAN, 11 bit, 500 kbit/s.
    P6,
    /// ISO 15765-4 CAN, 29 bit, 500 kbit/s.
    P7,
    /// ISO 15765-4 CAN, 11 bit, 250 kbit/s.
    P8,
    /// ISO 15765-4 CAN, 29 bit, 250 kbit/s.
    P9,
}

impl Protocol {
    pub const ALL: [Protocol; 9] = [
        Protocol::P1,
        Protocol::P2,
        Protocol::P3,
        Protocol::P4,
        Protocol::P5,
        Protocol::P6,
        Protocol::P7,
        Protocol::P8,
        Protocol::P9,
    ];

    /// Its number, 1 to 9, as `ATDPN` and `ATSPn` write it.
    pub fn number(self) -> u8 {
        match self {
            Protocol::P1 => 1,
            Protocol::P2 => 2,
            Protocol::P3 => 3,
            Protocol::P4 => 4,
            Protocol::P5 => 5,
            Protocol::P6 => 6,
            Protocol::P7 => 7,
            Protocol::P8 => 8,
            Protocol::P9 => 9,
        }
    }

    pub fn from_number(n: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.number() == n)
    }

    /// The protocol an `ATDPN` digit names, when it is one of 1 to 9.
    pub fn from_digit(digit: char) -> Option<Self> {
        let n = u8::try_from(digit.to_digit(10)?).ok()?;
        Self::from_number(n)
    }
}

/// The interface's own commands, the whole list (ADR-016 decision 7).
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
    /// `ATSP1` to `ATSP9`: the protocol the pin names, set by hand (ADR-016
    /// decision 7). The adapter saves it in its memory, so it is sent only
    /// when the pin and the adapter differ.
    ProtocolSet(Protocol),
    /// The flush line (ADR-016 decision 7): two DEL bytes (`0x7F`), a line
    /// the adapter refuses, sent before `ATZ` to end what its line buffer
    /// holds. It reaches nothing beyond the adapter.
    Flush,
}

impl At {
    pub const ALL: [At; 20] = [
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
        At::ProtocolSet(Protocol::P1),
        At::ProtocolSet(Protocol::P2),
        At::ProtocolSet(Protocol::P3),
        At::ProtocolSet(Protocol::P4),
        At::ProtocolSet(Protocol::P5),
        At::ProtocolSet(Protocol::P6),
        At::ProtocolSet(Protocol::P7),
        At::ProtocolSet(Protocol::P8),
        At::ProtocolSet(Protocol::P9),
        At::Flush,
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
            At::ProtocolSet(p) => match p {
                Protocol::P1 => "ATSP1",
                Protocol::P2 => "ATSP2",
                Protocol::P3 => "ATSP3",
                Protocol::P4 => "ATSP4",
                Protocol::P5 => "ATSP5",
                Protocol::P6 => "ATSP6",
                Protocol::P7 => "ATSP7",
                Protocol::P8 => "ATSP8",
                Protocol::P9 => "ATSP9",
            },
            At::Flush => "\u{7f}\u{7f}",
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

    /// `09 00`: the vehicle information PIDs the vehicle offers, its
    /// bitmap. Asked only to learn whether a vehicle that answered no VIN
    /// offers `09 02` at all.
    pub fn info_pids() -> Self {
        Self {
            kind: Kind::Request {
                service: 0x09,
                args: [0x00, 0],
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

    /// ADR-016 decision 7, enumerated: kept, ATZ, ATE0, ATL0, ATS0, ATH0,
    /// ATSP0, ATI, AT@1, ATRV and ATDPN; added, ATSP1 to ATSP9 and the
    /// flush line. Nothing else.
    #[test]
    fn the_at_list_is_exactly_adr_016_decision_7() {
        let texts: Vec<&str> = At::ALL.iter().map(|a| a.text()).collect();
        assert_eq!(
            texts,
            [
                "ATZ",
                "ATE0",
                "ATL0",
                "ATS0",
                "ATH0",
                "ATSP0",
                "ATI",
                "AT@1",
                "ATRV",
                "ATDPN",
                "ATSP1",
                "ATSP2",
                "ATSP3",
                "ATSP4",
                "ATSP5",
                "ATSP6",
                "ATSP7",
                "ATSP8",
                "ATSP9",
                "\u{7f}\u{7f}"
            ]
        );
        let numbers: Vec<u8> = Protocol::ALL.iter().map(|p| p.number()).collect();
        assert_eq!(numbers, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        for p in Protocol::ALL {
            assert_eq!(Protocol::from_number(p.number()), Some(p));
            assert_eq!(At::ProtocolSet(p).text(), format!("ATSP{}", p.number()));
        }
        for digit in ['0', 'A', 'a', 'B', 'C', 'Z'] {
            assert_eq!(Protocol::from_digit(digit), None, "{digit}");
        }
        assert_eq!(Protocol::from_digit('7'), Some(Protocol::P7));
        // Nothing that changes headers, sends raw frames, listens, writes the
        // adapter's stored parameters, or sets J1939 or a user protocol.
        for forbidden in [
            "ATSH7E0",
            "ATSPA",
            "ATSPB",
            "ATSPC",
            "ATSP10",
            "ATSPA6",
            "ATTP6",
            "ATH1",
            "ATMA",
            "ATCSM1",
            "ATAMC",
            "ATAMT",
            "ATPP",
            "AT@3",
            "ATM1",
            "ATCRA7E8",
            "ATWS",
            "ATD",
            "\u{7f}",
            "\u{7f}\u{7f}\u{7f}",
            "",
        ] {
            assert!(!is_allowed_text(forbidden), "{forbidden:?}");
        }
    }

    /// An ELM327 answers a lone carriage return by repeating its last
    /// command, a request of the vehicle included: no command is one.
    #[test]
    fn no_command_s_wire_form_is_a_carriage_return_alone() {
        let mut every: Vec<Command> = At::ALL.iter().map(|a| Command::at(*a)).collect();
        every.extend((0..=255u8).map(Command::current));
        every.extend(Codes::ALL.map(Command::codes));
        every.push(Command::vin());
        for command in every {
            let wire = command.wire();
            assert_ne!(wire, b"\r", "{command:?}");
            assert!(wire.len() >= 3, "{command:?}");
            assert_eq!(wire.last(), Some(&b'\r'));
            assert!(!wire[..wire.len() - 1].contains(&b'\r'), "{command:?}");
        }
        assert_eq!(Command::at(At::Flush).wire(), [0x7F, 0x7F, b'\r']);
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
