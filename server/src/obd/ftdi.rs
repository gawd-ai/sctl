//! The FTDI USB serial chip, spoken to through its vendor requests and bulk
//! endpoints (FTDI AN232B-05 for the baud divisor; the request numbers are
//! the ones every FTDI driver uses).

use std::io;
use std::time::Duration;

use super::guard::Command;

/// What the FTDI layer needs from a USB device: vendor requests out with no
/// data stage, and bulk transfers. The usbfs device implements it, and the
/// tests' fake adapter does too.
pub trait Transport {
    /// A vendor request to the device (`bmRequestType` 0x40), no data stage.
    fn vendor_out(&mut self, request: u8, value: u16, index: u16) -> io::Result<()>;
    /// One bulk IN transfer into `buf`; `Ok(0)` when nothing came in time.
    fn bulk_in(&mut self, endpoint: u8, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
    /// One bulk OUT transfer; the bytes the device took.
    fn bulk_out(&mut self, endpoint: u8, data: &[u8], timeout: Duration) -> io::Result<usize>;
    /// The bulk IN endpoint's packet size, which status bytes are counted by.
    fn max_packet(&self) -> usize;
}

/// The vendor id every chip here carries.
pub const VENDOR: u16 = 0x0403;

/// One supported chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chip {
    pub product: u16,
    pub name: &'static str,
    /// More than one port: the baud request carries the port in its index.
    pub multi_port: bool,
}

/// The supported list (TRD-12 2.1).
pub const CHIPS: [Chip; 5] = [
    Chip {
        product: 0x6001,
        name: "FT232R",
        multi_port: false,
    },
    Chip {
        product: 0x6010,
        name: "FT2232",
        multi_port: true,
    },
    Chip {
        product: 0x6011,
        name: "FT4232H",
        multi_port: true,
    },
    Chip {
        product: 0x6014,
        name: "FT232H",
        multi_port: false,
    },
    Chip {
        product: 0x6015,
        name: "FT-X",
        multi_port: false,
    },
];

pub fn chip(vendor: u16, product: u16) -> Option<Chip> {
    if vendor != VENDOR {
        return None;
    }
    CHIPS.iter().copied().find(|c| c.product == product)
}

/// Port A: the interface index a vendor request names on every chip.
pub const PORT_A: u16 = 1;
pub const EP_IN: u8 = 0x81;
pub const EP_OUT: u8 = 0x02;

const REQ_RESET: u8 = 0;
const REQ_MODEM_CTRL: u8 = 1;
const REQ_FLOW_CTRL: u8 = 2;
const REQ_BAUD: u8 = 3;
const REQ_DATA: u8 = 4;
const REQ_LATENCY: u8 = 9;

const RESET_SIO: u16 = 0;
const PURGE_RX: u16 = 1;
const PURGE_TX: u16 = 2;
/// DTR and RTS on: the state in the low byte, the mask in the high byte.
const DTR_RTS_ON: u16 = 0x0303;
/// 8 data bits, no parity, one stop bit.
const DATA_8N1: u16 = 0x0008;
const LATENCY_MS: u16 = 16;

/// The 3 MHz base clock's encoded divisor for `baud`: the integer part in
/// the low 14 bits, the eighths as a fraction code whose two low bits sit
/// in bits 14 and 15 and whose high bit in bit 16. `None` when the rate is
/// out of the chip's reach.
pub fn divisor(baud: u32) -> Option<u32> {
    // The fraction code for 0/8, 1/8, ... 7/8.
    const CODE: [u32; 8] = [0, 3, 2, 4, 1, 5, 6, 7];
    if baud == 0 {
        return None;
    }
    // In eighths, rounded to the nearest.
    let mut eighths = (24_000_000 + baud / 2) / baud;
    // Below 1 is out of reach; between 1 and 2 only 1 and 1.5 exist,
    // encoded as 0 and 1.
    match eighths {
        0..=7 => return None,
        8..=9 => return Some(0),
        10..=13 => return Some(1),
        14..=15 => eighths = 16,
        _ => {}
    }
    let integer = eighths >> 3;
    if integer > 0x3FFF {
        return None;
    }
    let code = CODE[(eighths & 7) as usize];
    Some(integer | ((code & 3) << 14) | ((code >> 2) << 16))
}

/// The `(value, index)` of the baud request for an encoded divisor: on a
/// multi-port chip the index carries the divisor's high bits in its high
/// byte and the port in its low byte.
pub fn baud_request(encoded: u32, multi_port: bool) -> (u16, u16) {
    let value = (encoded & 0xFFFF) as u16;
    let high = (encoded >> 16) as u16;
    let index = if multi_port {
        (high << 8) | PORT_A
    } else {
        high
    };
    (value, index)
}

/// Append the payload of one bulk IN transfer to `out`: every packet of
/// `max_packet` bytes starts with two modem-status bytes, which are not
/// data. A transfer may hold several packets; only the last may be short.
pub fn strip_status(transfer: &[u8], max_packet: usize, out: &mut Vec<u8>) {
    for packet in transfer.chunks(max_packet.max(3)) {
        if let Some(payload) = packet.get(2..) {
            out.extend_from_slice(payload);
        }
    }
}

/// The chip on a transport, set up as a serial port.
pub struct Ftdi<T: Transport> {
    transport: T,
    chip: Chip,
}

impl<T: Transport> Ftdi<T> {
    pub fn new(transport: T, chip: Chip) -> Self {
        Self { transport, chip }
    }

    pub fn chip(&self) -> Chip {
        self.chip
    }

    #[cfg(test)]
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Reset the chip and set it to `baud`, 8N1, no flow control, DTR and
    /// RTS on, the latency timer at 16 ms, both buffers purged.
    pub fn configure(&mut self, baud: u32) -> io::Result<()> {
        let t = &mut self.transport;
        t.vendor_out(REQ_RESET, RESET_SIO, PORT_A)?;
        t.vendor_out(REQ_MODEM_CTRL, DTR_RTS_ON, PORT_A)?;
        t.vendor_out(REQ_FLOW_CTRL, 0, PORT_A)?;
        t.vendor_out(REQ_DATA, DATA_8N1, PORT_A)?;
        t.vendor_out(REQ_LATENCY, LATENCY_MS, PORT_A)?;
        self.set_baud(baud)
    }

    pub fn set_baud(&mut self, baud: u32) -> io::Result<()> {
        let encoded = divisor(baud).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("baud {baud} is out of reach"),
            )
        })?;
        let (value, index) = baud_request(encoded, self.chip.multi_port);
        self.transport.vendor_out(REQ_BAUD, value, index)?;
        self.purge()
    }

    pub fn purge(&mut self) -> io::Result<()> {
        self.transport.vendor_out(REQ_RESET, PURGE_RX, PORT_A)?;
        self.transport.vendor_out(REQ_RESET, PURGE_TX, PORT_A)
    }

    /// Write one command: the only path by which bytes reach the adapter,
    /// and it takes only what the allow-list built.
    pub fn send(&mut self, command: &Command) -> io::Result<()> {
        let wire = command.wire();
        let mut sent = 0;
        while sent < wire.len() {
            let n = self
                .transport
                .bulk_out(EP_OUT, &wire[sent..], Duration::from_secs(1))?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the adapter took no bytes",
                ));
            }
            sent += n;
        }
        Ok(())
    }

    /// Write bytes as they come, for `sctl obd bridge` only: the transparent
    /// bench bridge passes whatever its client sends, so this path is NOT
    /// read only. Nothing else calls it; `send` stays the allow-list's path.
    pub fn send_raw(&mut self, data: &[u8]) -> io::Result<()> {
        let mut sent = 0;
        while sent < data.len() {
            let n = self
                .transport
                .bulk_out(EP_OUT, &data[sent..], Duration::from_secs(1))?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the adapter took no bytes",
                ));
            }
            sent += n;
        }
        Ok(())
    }

    /// One bulk IN transfer, its payload appended to `out`; the number of
    /// payload bytes.
    pub fn read(&mut self, out: &mut Vec<u8>, timeout: Duration) -> io::Result<usize> {
        let max_packet = self.transport.max_packet().max(8);
        let mut buf = vec![0u8; max_packet * 8];
        let n = self.transport.bulk_in(EP_IN, &mut buf, timeout)?;
        let before = out.len();
        strip_status(&buf[..n], max_packet, out);
        Ok(out.len() - before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divisors_match_the_datasheet() {
        // FTDI AN232B-05, 3 MHz base: 9600 is 312.5, 38400 78.125, 115200
        // 26 and 500000 6.
        assert_eq!(divisor(9600), Some(0x4138));
        assert_eq!(divisor(38400), Some(0xC04E));
        assert_eq!(divisor(115_200), Some(0x001A));
        assert_eq!(divisor(500_000), Some(0x0006));
        // 2 MHz and 3 MHz are the two special codes.
        assert_eq!(divisor(3_000_000), Some(0));
        assert_eq!(divisor(2_000_000), Some(1));
        // A fraction whose code has its high bit set lands in bit 16:
        // 230400 is 13.02 (13), 460800 is 6.51 (6.5, code 1).
        assert_eq!(divisor(460_800), Some(0x4006));
        // 3e6 / 0.375 fraction: 3e6/(10 + 3/8) = 289157 -> code 4.
        assert_eq!(divisor(289_157), Some(0x1_000A));
        assert_eq!(divisor(0), None);
        assert_eq!(divisor(4_000_000), None);
        assert_eq!(divisor(100), None);
    }

    #[test]
    fn the_baud_request_names_the_port_only_on_a_multi_port_chip() {
        assert_eq!(baud_request(0xC04E, false), (0xC04E, 0));
        assert_eq!(baud_request(0x1_000A, false), (0x000A, 1));
        assert_eq!(baud_request(0xC04E, true), (0xC04E, 0x0001));
        assert_eq!(baud_request(0x1_000A, true), (0x000A, 0x0101));
    }

    #[test]
    fn status_bytes_are_stripped_across_packet_boundaries() {
        let mut out = Vec::new();
        // Two full packets of 8 and a short one: each starts with 2 status
        // bytes.
        let transfer = [
            0x01, 0x60, b'E', b'L', b'M', b'3', b'2', b'7', //
            0x01, 0x60, b' ', b'v', b'1', b'.', b'5', b'\r', //
            0x01, 0x60, b'>',
        ];
        strip_status(&transfer, 8, &mut out);
        assert_eq!(out, b"ELM327 v1.5\r>");
        // A status-only packet carries nothing.
        out.clear();
        strip_status(&[0x01, 0x60], 64, &mut out);
        assert!(out.is_empty());
        strip_status(&[], 64, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn the_supported_list() {
        for p in [0x6001, 0x6010, 0x6011, 0x6014, 0x6015] {
            assert!(chip(0x0403, p).is_some(), "{p:04x}");
        }
        assert!(chip(0x0403, 0x6016).is_none());
        assert!(chip(0x1a86, 0x6015).is_none());
    }
}
