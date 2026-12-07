//! A byte-level fake of an FTDI-based ELM327 adapter and the car behind it,
//! behind the same [`Transport`] the usbfs device implements: the FTDI and
//! ELM layers run against it unchanged, so `probe`, `read` and `dtc` are
//! tested end to end with no device.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::ftdi::{baud_request, divisor, Transport, EP_IN, EP_OUT};

/// What the fake saw, kept after the session has consumed it.
#[derive(Default, Debug)]
pub struct Seen {
    /// Every line written to the adapter, without its `\r`, at any speed.
    pub lines: Vec<String>,
    /// Every vendor request: `(request, value, index)`.
    pub vendor: Vec<(u8, u16, u16)>,
}

/// The protocol the adapter keeps in its own memory, which outlives a run
/// as the adapter does (it stays powered from the port): whether it is
/// automatic, and its number. `ATSP0` makes it automatic with none found
/// (`A0`); a request the vehicle answers while it is so makes it the
/// vehicle's, still automatic (`A6`); `ATSPn` sets `n` by hand (`6`).
/// Tests chain runs through one, as through one adapter.
#[derive(Clone, Debug)]
pub struct Memory(Arc<Mutex<(bool, u8)>>);

impl Default for Memory {
    /// An adapter that has only ever searched: automatic, none found.
    fn default() -> Self {
        Self::holding(true, 0)
    }
}

impl Memory {
    pub fn holding(automatic: bool, protocol: u8) -> Self {
        Self(Arc::new(Mutex::new((automatic, protocol))))
    }

    /// What `ATDPN` reads.
    pub fn reads(&self) -> String {
        let (automatic, protocol) = *self.0.lock().unwrap();
        format!("{}{protocol}", if automatic { "A" } else { "" })
    }

    fn get(&self) -> (bool, u8) {
        *self.0.lock().unwrap()
    }

    fn set(&self, automatic: bool, protocol: u8) {
        *self.0.lock().unwrap() = (automatic, protocol);
    }
}

/// Whether an answer holds a line of the vehicle's (hex, or a numbered
/// frame of a longer answer): a search that brings one has found the
/// protocol.
fn holds_data(answer: &str) -> bool {
    answer.split(['\r', '\n']).any(|line| {
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        !compact.is_empty() && compact.bytes().all(|b| b.is_ascii_hexdigit() || b == b':')
    })
}

pub struct FakeAdapter {
    /// The speed the adapter's UART runs at.
    speed: u32,
    /// The protocol the vehicle answers on, 1 to 9.
    car: u8,
    memory: Memory,
    /// The car's answers, by command; a command with several answers gives
    /// them in turn and then repeats the last.
    script: HashMap<String, (Vec<String>, usize)>,
    max_packet: usize,
    current: Option<u32>,
    echo: bool,
    /// Noise left in the adapter's line buffer by a line sent at the wrong
    /// speed: the next line at the right speed arrives garbled and is
    /// answered `?`, as the vLinker did on TRD-12's bench. That line, the
    /// flush line among them, clears it. The flush line's own `?` is
    /// modelled, not recorded: nothing here shows how an adapter treats DEL
    /// (one that ignores it would read an empty line and repeat its last
    /// command). TRD-13 section 5.2 checks it on hardware.
    garbled: bool,
    /// The last command the adapter took, which a lone carriage return
    /// repeats.
    last: Option<String>,
    line: Vec<u8>,
    rx: VecDeque<u8>,
    seen: Arc<Mutex<Seen>>,
}

impl FakeAdapter {
    pub fn new(speed: u32) -> Self {
        Self {
            speed,
            car: 6,
            memory: Memory::default(),
            script: HashMap::new(),
            // Small packets, so an answer spans several and status bytes
            // fall in the middle of it.
            max_packet: 16,
            current: None,
            echo: true,
            garbled: false,
            last: None,
            line: Vec::new(),
            rx: VecDeque::new(),
            seen: Arc::default(),
        }
    }

    /// Answer `command` with `answers` (lines separated by `\r`, no prompt).
    pub fn answer(mut self, command: &str, answers: &[&str]) -> Self {
        self.script.insert(
            command.to_string(),
            (answers.iter().map(ToString::to_string).collect(), 0),
        );
        self
    }

    pub fn seen(&self) -> Arc<Mutex<Seen>> {
        self.seen.clone()
    }

    /// The vehicle answers on protocol `protocol` (6 unless said).
    pub fn on_protocol(mut self, protocol: u8) -> Self {
        self.car = protocol;
        self
    }

    /// The adapter's memory, shared with `memory`: a run after this one
    /// given the same finds what this one left.
    pub fn with_memory(mut self, memory: &Memory) -> Self {
        self.memory = memory.clone();
        self
    }

    /// The answer to `command`: the script's when it has one, else what an
    /// ELM327 says to its setup and to `ATDPN` from its memory, else `?`
    /// (the flush line included). A request sent on a protocol set by hand
    /// that is not the vehicle's gets the error that protocol's bus gives.
    fn respond(&mut self, command: &str) -> String {
        match command {
            "ATZ" => self.echo = true,
            "ATE0" => self.echo = false,
            _ => {}
        }
        let request = !command.is_empty()
            && !command.starts_with("AT")
            && command.bytes().all(|b| b.is_ascii_hexdigit());
        let (automatic, held) = self.memory.get();
        if request && !automatic && held != self.car {
            return match held {
                6..=9 => "CAN ERROR",
                3..=5 => "BUS INIT: ...ERROR",
                _ => "NO DATA",
            }
            .into();
        }
        let answer = if let Some((answers, next)) = self.script.get_mut(command) {
            let i = (*next).min(answers.len() - 1);
            *next += 1;
            answers[i].clone()
        } else {
            match command {
                "ATZ" => "\r\rELM327 v1.5".into(),
                "ATE0" | "ATL0" | "ATS0" | "ATH0" | "ATSP0" => "OK".into(),
                "ATDPN" => self.memory.reads(),
                c if c.len() == 5
                    && c.starts_with("ATSP")
                    && matches!(c.as_bytes()[4], b'1'..=b'9') =>
                {
                    "OK".into()
                }
                _ => "?".into(),
            }
        };
        match command.strip_prefix("ATSP") {
            Some("0") if answer == "OK" => self.memory.set(true, 0),
            Some(digit) if answer == "OK" => {
                if let Ok(n) = digit.parse::<u8>() {
                    self.memory.set(false, n);
                }
            }
            _ if request && automatic && holds_data(&answer) => self.memory.set(true, self.car),
            _ => {}
        }
        answer
    }

    fn take_line(&mut self, line: &str) {
        self.seen.lock().unwrap().lines.push(line.to_string());
        if self.current != Some(self.speed) {
            // At the wrong speed the adapter reads noise and answers it at
            // its own: noise here, and no prompt.
            self.rx.extend([0xF0, 0x0F, 0xFE, 0x80]);
            self.garbled = true;
            return;
        }
        // A lone carriage return repeats the last command, as an ELM327
        // does, a request of the vehicle included. It is recorded above as
        // an empty line, which no test allows.
        let command = if line.is_empty() {
            self.last.clone().unwrap_or_default()
        } else {
            line.to_string()
        };
        let echo = self.echo;
        let answer = if std::mem::take(&mut self.garbled) {
            "?".to_string()
        } else {
            self.respond(&command)
        };
        if answer != "?" {
            self.last = Some(command);
        }
        if echo {
            self.rx.extend(line.bytes());
            self.rx.push_back(b'\r');
        }
        self.rx.extend(answer.bytes());
        self.rx.extend(b"\r\r>");
    }
}

impl Transport for FakeAdapter {
    fn vendor_out(&mut self, request: u8, value: u16, index: u16) -> io::Result<()> {
        self.seen
            .lock()
            .unwrap()
            .vendor
            .push((request, value, index));
        match (request, value) {
            (3, _) => {
                self.current = [9600, 19_200, 38_400, 57_600, 115_200, 230_400, 500_000]
                    .into_iter()
                    .find(|b| divisor(*b).map(|d| baud_request(d, false)) == Some((value, index)));
            }
            (0, 1) => self.rx.clear(),
            _ => {}
        }
        Ok(())
    }

    fn bulk_in(&mut self, endpoint: u8, buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
        assert_eq!(endpoint, EP_IN);
        // At most two packets per transfer, each with its two status bytes.
        let mut n = 0;
        for _ in 0..2 {
            if n + self.max_packet > buf.len() {
                break;
            }
            buf[n] = 0x01;
            buf[n + 1] = 0x60;
            n += 2;
            let take = self.rx.len().min(self.max_packet - 2);
            for _ in 0..take {
                buf[n] = self.rx.pop_front().unwrap_or(0);
                n += 1;
            }
            if take < self.max_packet - 2 {
                break;
            }
        }
        Ok(n)
    }

    fn bulk_out(&mut self, endpoint: u8, data: &[u8], _timeout: Duration) -> io::Result<usize> {
        assert_eq!(endpoint, EP_OUT);
        for b in data {
            if *b == b'\r' {
                let line = String::from_utf8_lossy(&self.line).into_owned();
                self.line.clear();
                self.take_line(&line);
            } else {
                self.line.push(*b);
            }
        }
        Ok(data.len())
    }

    fn max_packet(&self) -> usize {
        self.max_packet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rx_text(fake: &mut FakeAdapter) -> String {
        String::from_utf8_lossy(&fake.rx.drain(..).collect::<Vec<u8>>()).into_owned()
    }

    /// Send `line` and its `\r` at the fake's own speed; what came back.
    fn say(fake: &mut FakeAdapter, line: &str) -> String {
        fake.bulk_out(EP_OUT, format!("{line}\r").as_bytes(), Duration::ZERO)
            .unwrap();
        rx_text(fake)
    }

    /// The fake behaves as an ELM327 where the reader's safety rests on it:
    /// a lone carriage return repeats the last command (and is recorded),
    /// a wrong speed leaves noise the next line pays for, and the flush line
    /// is refused and clears it.
    #[test]
    fn the_fake_repeats_on_a_lone_carriage_return_and_keeps_a_wrong_speed_s_noise() {
        let mut fake = FakeAdapter::new(38_400)
            .answer("ATE0", &["OK"])
            .answer("010D", &["410D32"]);
        fake.current = Some(38_400);
        fake.bulk_out(EP_OUT, b"ATE0\r010D\r", Duration::ZERO)
            .unwrap();
        let _ = rx_text(&mut fake);
        fake.bulk_out(EP_OUT, b"\r", Duration::ZERO).unwrap();
        assert_eq!(rx_text(&mut fake), "410D32\r\r>");
        assert_eq!(fake.seen().lock().unwrap().lines, ["ATE0", "010D", ""]);

        fake.current = Some(9600);
        fake.bulk_out(EP_OUT, b"ATZ\r", Duration::ZERO).unwrap();
        assert!(!rx_text(&mut fake).contains('>'));
        fake.current = Some(38_400);
        fake.bulk_out(EP_OUT, b"\x7f\x7f\r", Duration::ZERO)
            .unwrap();
        assert_eq!(rx_text(&mut fake), "?\r\r>");
        fake.bulk_out(EP_OUT, b"ATZ\r", Duration::ZERO).unwrap();
        assert!(rx_text(&mut fake).contains("ELM327"));
    }

    /// The adapter's memory as `ATDPN` reads it: `ATSP0` makes it automatic
    /// with none found, an answered request while it is so makes it the
    /// vehicle's (still automatic), `ATSPn` sets it by hand; a second fake
    /// given the same memory finds it, and a request on a protocol set by
    /// hand that is not the vehicle's gets that bus's error.
    #[test]
    fn the_fake_keeps_the_adapter_s_protocol_across_runs() {
        let memory = Memory::default();
        let mut fake = FakeAdapter::new(38_400)
            .answer("0100", &["SEARCHING...\r4100BE3EB813"])
            .with_memory(&memory);
        fake.current = Some(38_400);
        say(&mut fake, "ATE0");
        assert_eq!(say(&mut fake, "ATDPN"), "A0\r\r>");
        assert_eq!(say(&mut fake, "ATSP0"), "OK\r\r>");
        assert_eq!(say(&mut fake, "ATDPN"), "A0\r\r>");
        say(&mut fake, "0100");
        assert_eq!(say(&mut fake, "ATDPN"), "A6\r\r>");

        let mut next = FakeAdapter::new(38_400).with_memory(&memory);
        next.current = Some(38_400);
        say(&mut next, "ATE0");
        assert_eq!(say(&mut next, "ATDPN"), "A6\r\r>");
        assert_eq!(say(&mut next, "ATSP6"), "OK\r\r>");
        assert_eq!(memory.reads(), "6");

        let mut other_car = FakeAdapter::new(38_400)
            .on_protocol(3)
            .answer("0902", &["490201"])
            .with_memory(&memory);
        other_car.current = Some(38_400);
        say(&mut other_car, "ATE0");
        assert_eq!(say(&mut other_car, "0902"), "CAN ERROR\r\r>");
        assert_eq!(memory.reads(), "6");
    }
}
