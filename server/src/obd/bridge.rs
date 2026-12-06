//! `sctl obd bridge`: a transparent byte bridge between the adapter and one
//! TCP connection the agent dials out, for a bench spike (a diagnostic tool on
//! a remote computer reaching the adapter through a relay that splices the two
//! connections). Every byte either side sends reaches the other, so this path
//! is NOT read only: it is not ADR-015's allow-list and never runs by itself.
//! It holds the adapter, under the same lock as every `sctl obd` run, until
//! the connection closes or nothing has passed for the idle limit.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::ftdi::{Chip, Ftdi, Transport};

/// The vLinker FS answered at this speed on the bench; `--baud` overrides it.
pub const DEFAULT_BAUD: u32 = 115_200;
/// How long the bridge stays up with nothing passing either way.
pub const DEFAULT_IDLE: Duration = Duration::from_mins(30);
/// How long one poll of the adapter waits for bytes.
const POLL: Duration = Duration::from_millis(5);

/// Why the bridge ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    PeerClosed,
    Idle,
}

impl Ended {
    fn code(self) -> &'static str {
        match self {
            Ended::PeerClosed => "peer_closed",
            Ended::Idle => "idle",
        }
    }
}

/// The counts of one bridge run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub to_adapter: u64,
    pub from_adapter: u64,
}

/// Resolve `addr` (`host:port`) to its first address.
pub fn resolve(addr: &str) -> io::Result<SocketAddr> {
    addr.to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "the address resolved to nothing"))
}

/// Write all of `data` to a non-blocking stream, waiting briefly while its
/// buffer is full.
fn write_all_nb(stream: &mut TcpStream, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match stream.write(data) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "the peer took no bytes",
                ))
            }
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Pump bytes between `stream` and the adapter until the peer closes or
/// nothing passes for `idle`.
pub fn pump<T: Transport>(
    ftdi: &mut Ftdi<T>,
    stream: &mut TcpStream,
    idle: Duration,
) -> io::Result<(Ended, Counts)> {
    stream.set_nonblocking(true)?;
    let mut counts = Counts::default();
    let mut up = [0u8; 512];
    let mut down = Vec::with_capacity(512);
    let mut last = Instant::now();
    loop {
        match stream.read(&mut up) {
            Ok(0) => return Ok((Ended::PeerClosed, counts)),
            Ok(n) => {
                ftdi.send_raw(&up[..n])?;
                counts.to_adapter += n as u64;
                last = Instant::now();
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
        down.clear();
        if ftdi.read(&mut down, POLL)? > 0 {
            write_all_nb(stream, &down)?;
            counts.from_adapter += down.len() as u64;
            last = Instant::now();
        }
        if last.elapsed() >= idle {
            return Ok((Ended::Idle, counts));
        }
    }
}

/// `sctl obd bridge`: configure the adapter, dial `addr`, pump. The JSON
/// says how it ended and what passed.
pub fn run<T: Transport>(
    transport: T,
    chip: Chip,
    baud: Option<u32>,
    addr: &str,
    idle: Duration,
    mut out: Map<String, Value>,
) -> (Value, i32) {
    let baud = baud.unwrap_or(DEFAULT_BAUD);
    let mut ftdi = Ftdi::new(transport, chip);
    let fail = |mut out: Map<String, Value>, code: &str, detail: String| {
        out.insert("ok".into(), json!(false));
        out.insert("error".into(), json!(code));
        out.insert("detail".into(), json!(detail));
        (Value::Object(out), 1)
    };
    if let Err(e) = ftdi.configure(baud) {
        return fail(out, "transport", e.to_string());
    }
    out.insert("baud".into(), json!(baud));
    let target = match resolve(addr) {
        Ok(a) => a,
        Err(e) => return fail(out, "connect_failed", format!("{addr}: {e}")),
    };
    let mut stream = match TcpStream::connect_timeout(&target, Duration::from_secs(15)) {
        Ok(s) => s,
        Err(e) => return fail(out, "connect_failed", format!("{target}: {e}")),
    };
    let _ = stream.set_nodelay(true);
    out.insert("connected".into(), json!(target.to_string()));
    let started = Instant::now();
    match pump(&mut ftdi, &mut stream, idle) {
        Ok((ended, counts)) => {
            out.insert("ok".into(), json!(true));
            out.insert("ended".into(), json!(ended.code()));
            out.insert("bytes_to_adapter".into(), json!(counts.to_adapter));
            out.insert("bytes_from_adapter".into(), json!(counts.from_adapter));
            out.insert("secs".into(), json!(started.elapsed().as_secs()));
            (Value::Object(out), 0)
        }
        Err(e) => {
            out.insert("secs".into(), json!(started.elapsed().as_secs()));
            fail(out, "transport", e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obd::fake::FakeAdapter;
    use crate::obd::ftdi::CHIPS;
    use std::net::TcpListener;

    fn ft_x() -> Chip {
        *CHIPS.iter().find(|c| c.product == 0x6015).expect("FT-X")
    }

    /// A client on the far side of the relay types `ATZ`, the bridge carries
    /// it to the adapter and the adapter's answer back, then the client
    /// closes and the bridge ends `peer_closed`.
    #[test]
    fn carries_bytes_both_ways_until_the_peer_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let client = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(b"ATZ\r").unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 256];
            while !got.contains(&b'>') {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "the bridge closed early");
                got.extend_from_slice(&buf[..n]);
            }
            String::from_utf8_lossy(&got).to_string()
        });
        let adapter = FakeAdapter::new(115_200);
        let (v, code) = run(
            adapter,
            ft_x(),
            None,
            &addr,
            Duration::from_secs(10),
            Map::new(),
        );
        let answer = client.join().unwrap();
        assert!(answer.contains("ELM327"), "{answer}");
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["ended"], json!("peer_closed"));
        assert_eq!(v["bytes_to_adapter"], json!(4));
        assert!(v["bytes_from_adapter"].as_u64().unwrap() > 4);
    }

    #[test]
    fn ends_idle_when_nothing_passes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let keep = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(600));
            drop(s);
        });
        let (v, code) = run(
            FakeAdapter::new(115_200),
            ft_x(),
            None,
            &addr,
            Duration::from_millis(200),
            Map::new(),
        );
        keep.join().unwrap();
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["ended"], json!("idle"));
    }

    #[test]
    fn a_refused_connection_fails_before_anything_passes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let (v, code) = run(
            FakeAdapter::new(115_200),
            ft_x(),
            None,
            &addr,
            DEFAULT_IDLE,
            Map::new(),
        );
        assert_eq!(code, 1);
        assert_eq!(v["error"], json!("connect_failed"));
    }
}
