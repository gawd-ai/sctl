//! The ELM327 dialogue: a command and `\r` out, the answer in until the
//! `>` prompt or the command's deadline, typed errors, and multi-frame
//! answers joined into messages.

use std::time::{Duration, Instant};

use super::ftdi::{Ftdi, Transport};
use super::guard::{At, Command};

/// The interface's other error words, a closed set (ADR-016 decision 8):
/// each is a code, and none is kept as the adapter's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterWord {
    /// `BUS BUSY`.
    BusBusy,
    /// `DATA ERROR`.
    DataError,
    /// `FB ERROR`.
    FbError,
    /// `LV RESET`.
    LvReset,
    /// `RX ERROR`.
    RxError,
    /// `ACT ALERT`.
    ActAlert,
    /// `ERR` and two digits, the interface's internal errors.
    ErrNn,
}

impl AdapterWord {
    pub fn code(self) -> &'static str {
        match self {
            AdapterWord::BusBusy => "bus_busy",
            AdapterWord::DataError => "data_error",
            AdapterWord::FbError => "fb_error",
            AdapterWord::LvReset => "lv_reset",
            AdapterWord::RxError => "rx_error",
            AdapterWord::ActAlert => "act_alert",
            AdapterWord::ErrNn => "err_nn",
        }
    }
}

/// What failed in an answer that is neither a value nor an error word: a
/// code, never the answer's bytes, which can hold a VIN (ADR-016
/// decision 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Garbled {
    /// A line that is neither hex, a frame of a longer answer nor its
    /// length.
    UnparsedLine,
    /// A longer answer's frame that is missing or out of its place.
    MissingFrame,
    /// Fewer bytes than the answer's length, or the value, needs.
    BadLength,
    /// An answer that parses, to something other than what was asked.
    OtherAnswer,
    /// Nothing before the prompt.
    Empty,
}

impl Garbled {
    pub fn code(self) -> &'static str {
        match self {
            Garbled::UnparsedLine => "unparsed_line",
            Garbled::MissingFrame => "missing_frame",
            Garbled::BadLength => "bad_length",
            Garbled::OtherAnswer => "other_answer",
            Garbled::Empty => "empty",
        }
    }
}

/// What did not come back as a value. No variant holds the adapter's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElmError {
    /// `NO DATA`: the car did not answer this request.
    NoData,
    /// `SEARCHING...` and nothing after it.
    Searching,
    /// `UNABLE TO CONNECT`: no protocol answered.
    UnableToConnect,
    /// `BUS INIT: ...ERROR`.
    BusInit,
    /// `CAN ERROR`.
    CanError,
    /// `BUS ERROR`.
    BusError,
    /// `BUFFER FULL`.
    BufferFull,
    /// `?`: the interface did not take the command.
    Unknown,
    /// `STOPPED`: the request was interrupted.
    Stopped,
    /// Another error word of the interface.
    Adapter(AdapterWord),
    /// No `>` before the deadline.
    NoPrompt,
    /// An answer that is neither a value nor a known error.
    Garbled(Garbled),
    /// The USB transfer failed: the system's error, never the adapter's.
    Transport(String),
}

impl ElmError {
    pub fn code(&self) -> &'static str {
        match self {
            ElmError::NoData => "no_data",
            ElmError::Searching => "searching",
            ElmError::UnableToConnect => "unable_to_connect",
            ElmError::BusInit => "bus_init_error",
            ElmError::CanError => "can_error",
            ElmError::BusError => "bus_error",
            ElmError::BufferFull => "buffer_full",
            ElmError::Unknown => "unknown_command",
            ElmError::Stopped => "stopped",
            ElmError::Adapter(_) => "adapter_error",
            ElmError::NoPrompt => "no_prompt",
            ElmError::Garbled(_) => "garbled",
            ElmError::Transport(_) => "transport",
        }
    }

    /// A bus error: `CAN ERROR`, `BUS ERROR` or `BUFFER FULL`, which ends a
    /// run (ADR-016 decision 6).
    pub fn is_bus_error(&self) -> bool {
        matches!(
            self,
            ElmError::CanError | ElmError::BusError | ElmError::BufferFull
        )
    }

    /// The closed code under `code` (the error word, or what failed in a
    /// garbled answer), for the JSON.
    pub fn detail(&self) -> Option<&'static str> {
        match self {
            ElmError::Adapter(word) => Some(word.code()),
            ElmError::Garbled(what) => Some(what.code()),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ElmError {
    fn from(e: std::io::Error) -> Self {
        ElmError::Transport(e.to_string())
    }
}

/// The per-command deadlines.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// `ATZ`.
    pub reset: Duration,
    /// Every other AT command.
    pub at: Duration,
    /// A request of the car.
    pub request: Duration,
    /// The first request after `ATSP0`, while the interface searches.
    pub search: Duration,
    /// The longest one bulk read waits.
    pub poll: Duration,
    /// The flush line's answer, read and dropped.
    pub flush: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            reset: Duration::from_secs(3),
            at: Duration::from_secs(3),
            request: Duration::from_secs(5),
            search: Duration::from_secs(15),
            poll: Duration::from_millis(250),
            flush: Duration::from_millis(250),
        }
    }
}

/// Bytes in, the answer out once the prompt arrives.
#[derive(Default)]
pub struct PromptReader {
    buf: Vec<u8>,
}

impl PromptReader {
    /// Take one chunk; the answer before `>` once it has come.
    pub fn push(&mut self, chunk: &[u8]) -> Option<String> {
        self.buf.extend_from_slice(chunk);
        let at = self.buf.iter().position(|b| *b == b'>')?;
        let answer: Vec<u8> = self.buf[..at].iter().copied().filter(|b| *b != 0).collect();
        self.buf.drain(..=at);
        Some(String::from_utf8_lossy(&answer).into_owned())
    }

    /// What came without a prompt.
    pub fn partial(&self) -> String {
        String::from_utf8_lossy(&self.buf).into_owned()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }
}

/// The answer's lines, the echo of `command` dropped.
pub fn lines(answer: &str, command: &str) -> Vec<String> {
    answer
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != command)
        .map(str::to_string)
        .collect()
}

/// The typed error a line is, if it is one.
pub fn error_of(line: &str) -> Option<ElmError> {
    let l = line.trim().trim_start_matches('<').to_ascii_uppercase();
    let l = l.as_str();
    Some(match l {
        "NO DATA" => ElmError::NoData,
        "SEARCHING..." => ElmError::Searching,
        "UNABLE TO CONNECT" => ElmError::UnableToConnect,
        "CAN ERROR" => ElmError::CanError,
        "BUS ERROR" => ElmError::BusError,
        "BUFFER FULL" => ElmError::BufferFull,
        "?" => ElmError::Unknown,
        "STOPPED" => ElmError::Stopped,
        _ if l.starts_with("BUS INIT") && l.contains("ERROR") => ElmError::BusInit,
        "BUS BUSY" => ElmError::Adapter(AdapterWord::BusBusy),
        "DATA ERROR" => ElmError::Adapter(AdapterWord::DataError),
        "FB ERROR" => ElmError::Adapter(AdapterWord::FbError),
        "LV RESET" => ElmError::Adapter(AdapterWord::LvReset),
        "RX ERROR" => ElmError::Adapter(AdapterWord::RxError),
        "ACT ALERT" => ElmError::Adapter(AdapterWord::ActAlert),
        _ if l.starts_with("ERR") && l.len() == 5 && l[3..].bytes().all(|b| b.is_ascii_digit()) => {
            ElmError::Adapter(AdapterWord::ErrNn)
        }
        _ => return None,
    })
}

/// Lines that say the interface is working, not what the car said.
fn is_status(line: &str) -> bool {
    let l = line.to_ascii_uppercase();
    l == "SEARCHING..." || (l.starts_with("BUS INIT") && !l.contains("ERROR"))
}

fn hex_bytes(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// One multi-frame message being joined: its length and its frames by
/// line index.
struct Multi {
    len: usize,
    frames: Vec<(u8, Vec<u8>)>,
}

impl Multi {
    fn join(mut self) -> Result<Vec<u8>, ElmError> {
        if self.frames.len() <= 16 {
            self.frames.sort_by_key(|f| f.0);
        }
        let mut out = Vec::with_capacity(self.len);
        for (i, (index, data)) in self.frames.into_iter().enumerate() {
            if usize::from(index) != i % 16 {
                return Err(ElmError::Garbled(Garbled::MissingFrame));
            }
            out.extend_from_slice(&data);
        }
        if out.len() < self.len {
            return Err(ElmError::Garbled(Garbled::BadLength));
        }
        out.truncate(self.len);
        Ok(out)
    }
}

/// The messages in a request's answer (spaces and headers off), each from
/// its service byte on. A CAN answer longer than one frame comes as its
/// length in three hex digits, then `0:`, `1:` ... lines, joined here by
/// their indices. Error words are typed errors, never values; status lines
/// (`SEARCHING...`, `BUS INIT: ...OK`) are dropped.
///
/// A bus error word anywhere in the answer is the answer, whatever else it
/// holds (data, another error word, a line that does not parse): nothing in
/// it is taken, and the run ends on it (ADR-016 decision 6). `BUFFER FULL`
/// in particular follows the lines that fit in the adapter's buffer.
pub fn messages(lines: &[String]) -> Result<Vec<Vec<u8>>, ElmError> {
    if let Some(e) = lines
        .iter()
        .filter_map(|l| error_of(l))
        .find(ElmError::is_bus_error)
    {
        return Err(e);
    }
    let mut out = Vec::new();
    let mut error = None;
    let mut searching = false;
    let mut multi: Option<Multi> = None;
    for line in lines {
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        if is_status(line) {
            searching |= line.eq_ignore_ascii_case("SEARCHING...");
            continue;
        }
        if let Some(e) = error_of(line) {
            error.get_or_insert(e);
            continue;
        }
        if compact.len() == 3 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Some(m) = multi.take() {
                out.push(m.join()?);
            }
            let len = usize::from_str_radix(&compact, 16).unwrap_or(0);
            multi = Some(Multi {
                len,
                frames: Vec::new(),
            });
            continue;
        }
        if let Some((index, data)) = compact.split_once(':') {
            let index = u8::from_str_radix(index, 16)
                .ok()
                .filter(|i| *i < 16)
                .ok_or(ElmError::Garbled(Garbled::UnparsedLine))?;
            let data = hex_bytes(data).ok_or(ElmError::Garbled(Garbled::UnparsedLine))?;
            // A frame with no length before it: the answer's start is
            // missing.
            let m = multi
                .as_mut()
                .ok_or(ElmError::Garbled(Garbled::MissingFrame))?;
            m.frames.push((index, data));
            continue;
        }
        if let Some(m) = multi.take() {
            out.push(m.join()?);
        }
        out.push(hex_bytes(&compact).ok_or(ElmError::Garbled(Garbled::UnparsedLine))?);
    }
    if let Some(m) = multi.take() {
        out.push(m.join()?);
    }
    if !out.is_empty() {
        return Ok(out);
    }
    Err(error.unwrap_or(if searching {
        ElmError::Searching
    } else {
        ElmError::Garbled(Garbled::Empty)
    }))
}

/// The interface's identity from its answer to `ATZ` or `ATI`.
pub fn identity(lines: &[String]) -> Option<String> {
    lines.iter().find(|l| l.contains("ELM327")).cloned()
}

/// The interface on a chip.
pub struct Elm<T: Transport> {
    ftdi: Ftdi<T>,
    timing: Timing,
    reader: PromptReader,
    /// `ATSP0` was sent and no request has answered since: the next one
    /// waits for the search.
    searching: bool,
}

impl<T: Transport> Elm<T> {
    pub fn new(ftdi: Ftdi<T>, timing: Timing) -> Self {
        Self {
            ftdi,
            timing,
            reader: PromptReader::default(),
            searching: false,
        }
    }

    pub fn ftdi(&mut self) -> &mut Ftdi<T> {
        &mut self.ftdi
    }

    /// Read and drop what the chip holds, until a read brings nothing: the
    /// noise of a speed that did not answer.
    pub fn drain(&mut self) {
        self.reader.clear();
        let mut chunk = Vec::new();
        for _ in 0..32 {
            chunk.clear();
            match self.ftdi.read(&mut chunk, self.timing.poll) {
                Ok(n) if n > 0 => {}
                _ => break,
            }
        }
    }

    /// The flush line (ADR-016 decision 5.5): what the adapter's line buffer
    /// holds (a wrong speed's noise) ends with a line the adapter refuses,
    /// and its answer is read to the prompt or `timing.flush` and dropped.
    /// It replaces a lone carriage return, which an ELM327 answers by
    /// repeating its last command; nothing reaches the vehicle, provided the
    /// adapter refuses DEL rather than dropping it or erasing with it, which
    /// is unverified on hardware until TRD-13 section 5.2's bench check.
    pub fn flush(&mut self) {
        let _ = self.exchange(&Command::at(At::Flush), self.timing.flush);
        self.reader.clear();
    }

    /// Send `command` and read its answer to the prompt.
    fn exchange(&mut self, command: &Command, deadline: Duration) -> Result<String, ElmError> {
        self.reader.clear();
        self.ftdi.send(command)?;
        let end = Instant::now() + deadline;
        let mut chunk = Vec::new();
        loop {
            let now = Instant::now();
            if now >= end {
                // What came without a prompt is the adapter's: dropped.
                self.reader.clear();
                return Err(ElmError::NoPrompt);
            }
            chunk.clear();
            self.ftdi
                .read(&mut chunk, (end - now).min(self.timing.poll))?;
            if let Some(answer) = self.reader.push(&chunk) {
                return Ok(answer);
            }
        }
    }

    /// An AT command's answer lines; a typed error when it is one.
    pub fn at(&mut self, at: At) -> Result<Vec<String>, ElmError> {
        let deadline = if at == At::Reset {
            self.timing.reset
        } else {
            self.timing.at
        };
        let command = Command::at(at);
        let answer = self.exchange(&command, deadline)?;
        let lines = lines(&answer, at.text());
        if let Some(e) = lines.iter().find_map(|l| error_of(l)) {
            return Err(e);
        }
        if at == At::ProtocolAuto {
            self.searching = true;
        }
        Ok(lines)
    }

    /// `ATZ`: the interface's identity when it answers as an ELM327.
    pub fn reset(&mut self) -> Result<Option<String>, ElmError> {
        let lines = self.at(At::Reset)?;
        Ok(identity(&lines))
    }

    /// Echo, linefeeds, spaces and headers off; the command that failed,
    /// and why. The protocol is not set here: `safety::identify` chooses it
    /// once the bus is identified (ADR-016 decision 5).
    pub fn setup(&mut self) -> Result<(), (At, ElmError)> {
        for at in [At::EchoOff, At::LinefeedsOff, At::SpacesOff, At::HeadersOff] {
            let lines = self.at(at).map_err(|e| (at, e))?;
            if !lines.iter().any(|l| l.eq_ignore_ascii_case("OK")) {
                return Err((at, ElmError::Garbled(Garbled::OtherAnswer)));
            }
        }
        Ok(())
    }

    /// A request of the car: its answer's messages.
    pub fn request(&mut self, command: &Command) -> Result<Vec<Vec<u8>>, ElmError> {
        let deadline = if self.searching {
            self.timing.search.max(self.timing.request)
        } else {
            self.timing.request
        };
        let answer = self.exchange(command, deadline)?;
        let result = messages(&lines(&answer, &command.text()));
        if result.is_ok() {
            self.searching = false;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ls(text: &str) -> Vec<String> {
        lines(text, "")
    }

    #[test]
    fn the_prompt_reader_joins_chunks_until_the_prompt() {
        let mut r = PromptReader::default();
        assert_eq!(r.push(b"\r\rELM3"), None);
        assert_eq!(r.push(b"27 v1."), None);
        assert_eq!(r.push(b"5\r\r"), None);
        assert_eq!(r.push(b">").as_deref(), Some("\r\rELM327 v1.5\r\r"));
        // A prompt in the middle of a chunk, the rest kept.
        assert_eq!(r.push(b"OK\r\r>41").as_deref(), Some("OK\r\r"));
        assert_eq!(r.partial(), "41");
        r.clear();
        // NUL bytes some interfaces send are dropped.
        assert_eq!(r.push(b"\0OK\0\r>").as_deref(), Some("OK\r"));
    }

    #[test]
    fn the_echo_is_dropped() {
        assert_eq!(lines("ATE0\rOK\r\r", "ATE0"), ["OK"]);
        assert_eq!(lines("010D\r410D32\r\r", "010D"), ["410D32"]);
    }

    #[test]
    fn every_error_answer_is_typed() {
        let cases = [
            ("NO DATA", ElmError::NoData),
            ("SEARCHING...", ElmError::Searching),
            ("UNABLE TO CONNECT", ElmError::UnableToConnect),
            ("BUS INIT: ...ERROR", ElmError::BusInit),
            ("BUS INIT:...ERROR", ElmError::BusInit),
            ("CAN ERROR", ElmError::CanError),
            ("?", ElmError::Unknown),
            ("STOPPED", ElmError::Stopped),
            ("BUS ERROR", ElmError::BusError),
            ("BUFFER FULL", ElmError::BufferFull),
            ("BUS BUSY", ElmError::Adapter(AdapterWord::BusBusy)),
            ("<DATA ERROR", ElmError::Adapter(AdapterWord::DataError)),
            ("FB ERROR", ElmError::Adapter(AdapterWord::FbError)),
            ("LV RESET", ElmError::Adapter(AdapterWord::LvReset)),
            ("RX ERROR", ElmError::Adapter(AdapterWord::RxError)),
            ("ACT ALERT", ElmError::Adapter(AdapterWord::ActAlert)),
            ("ERR94", ElmError::Adapter(AdapterWord::ErrNn)),
        ];
        for (text, error) in cases {
            assert_eq!(error_of(text), Some(error.clone()), "{text}");
            assert_eq!(messages(&ls(text)), Err(error), "{text}");
        }
        assert_eq!(error_of("410D32"), None);
        assert_eq!(error_of("BUS INIT: ...OK"), None);
        // Each is a code; nothing of the adapter's text is kept.
        for (text, code, detail) in [
            ("BUS BUSY", "adapter_error", Some("bus_busy")),
            ("ERR94", "adapter_error", Some("err_nn")),
            ("BUS ERROR", "bus_error", None),
            ("BUFFER FULL", "buffer_full", None),
        ] {
            let e = error_of(text).unwrap();
            assert_eq!((e.code(), e.detail()), (code, detail), "{text}");
            assert!(!format!("{e:?}").contains("94"), "{e:?}");
        }
    }

    /// A bus error word is the answer whatever else the answer holds: data
    /// before or after it, another error word, or a line that does not
    /// parse (ADR-016 decision 6). Nothing in such an answer is taken.
    #[test]
    fn a_bus_error_word_is_the_answer_whatever_else_it_holds() {
        for (text, error) in [
            ("410D32\rCAN ERROR", ElmError::CanError),
            ("410D32\rBUFFER FULL", ElmError::BufferFull),
            ("BUS ERROR\r410D32", ElmError::BusError),
            ("4100BE3EB813\rCAN ERROR", ElmError::CanError),
            ("SEARCHING...\r4100BE3EB813\rCAN ERROR", ElmError::CanError),
            ("NO DATA\rCAN ERROR", ElmError::CanError),
            ("STOPPED\rBUFFER FULL", ElmError::BufferFull),
            ("BUS BUSY\rBUS ERROR", ElmError::BusError),
            ("41 0X\rBUS ERROR", ElmError::BusError),
            ("1:53543056454830\rCAN ERROR", ElmError::CanError),
            (
                "014\r0:49020130465445\r1:53543056454830\rBUFFER FULL",
                ElmError::BufferFull,
            ),
            // Several: the first.
            ("CAN ERROR\rBUFFER FULL", ElmError::CanError),
        ] {
            assert_eq!(messages(&ls(text)), Err(error), "{text:?}");
        }
    }

    #[test]
    fn status_lines_are_dropped_and_searching_alone_is_an_error() {
        assert_eq!(
            messages(&ls("SEARCHING...\r4100BE3EB813\r")),
            Ok(vec![vec![0x41, 0x00, 0xBE, 0x3E, 0xB8, 0x13]])
        );
        assert_eq!(
            messages(&ls("BUS INIT: ...OK\r410D32\r")),
            Ok(vec![vec![0x41, 0x0D, 0x32]])
        );
        assert_eq!(
            messages(&ls("SEARCHING...\rUNABLE TO CONNECT\r")),
            Err(ElmError::UnableToConnect)
        );
        assert_eq!(messages(&ls("")), Err(ElmError::Garbled(Garbled::Empty)));
    }

    #[test]
    fn one_line_per_ecu() {
        assert_eq!(
            messages(&ls("4100BE3EB813\r4100 80 08 00 01\r")),
            Ok(vec![
                vec![0x41, 0x00, 0xBE, 0x3E, 0xB8, 0x13],
                vec![0x41, 0x00, 0x80, 0x08, 0x00, 0x01]
            ])
        );
        assert_eq!(
            messages(&ls("41ZZ\r")),
            Err(ElmError::Garbled(Garbled::UnparsedLine))
        );
        // Three hex digits are a longer answer's length, and no frame came.
        assert_eq!(
            messages(&ls("410\r")),
            Err(ElmError::Garbled(Garbled::BadLength))
        );
    }

    #[test]
    fn a_multi_frame_vin_is_joined_by_its_line_indices() {
        // 20 bytes: 49 02 01 and 17 characters (a made-up VIN whose first
        // character, 0, begins no maker's identifier).
        let answer = "014\r0:49020130465445\r1:53543056454830\r2:30303030303155\r";
        let m = messages(&ls(answer)).unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].len(), 20);
        assert_eq!(&m[0][..3], &[0x49, 0x02, 0x01]);
        assert_eq!(&m[0][3..], b"0FTEST0VEH0000001");
        // Frames out of order are put back in order by their index.
        let shuffled = "014\r2:30303030303155\r0:49020130465445\r1:53543056454830\r";
        assert_eq!(messages(&ls(shuffled)).unwrap(), m);
        // With spaces on, the same.
        let spaced =
            "014\r0: 49 02 01 30 46 54 45\r1: 53 54 30 56 45 48 30\r2: 30 30 30 30 30 31 55\r";
        assert_eq!(messages(&ls(spaced)).unwrap(), m);
    }

    #[test]
    fn a_multi_frame_answer_with_a_missing_frame_is_garbled() {
        let answer = "014\r0:49020130465445\r2:30303030303155\r";
        assert_eq!(
            messages(&ls(answer)),
            Err(ElmError::Garbled(Garbled::MissingFrame))
        );
        let orphan = "1:53543056454830\r";
        assert_eq!(
            messages(&ls(orphan)),
            Err(ElmError::Garbled(Garbled::MissingFrame))
        );
        // Every frame, and fewer bytes than the length says.
        let short = "018\r0:49020130465445\r1:53543056454830\r2:30303030303155\r";
        assert_eq!(
            messages(&ls(short)),
            Err(ElmError::Garbled(Garbled::BadLength))
        );
    }

    #[test]
    fn multi_frame_codes_on_can() {
        // 43, a count of 4, four codes: 10 bytes over two frames.
        let answer = "00A\r0:43040133030101\r1:13C10000000000\r";
        let m = messages(&ls(answer)).unwrap();
        assert_eq!(
            m,
            [vec![
                0x43, 0x04, 0x01, 0x33, 0x03, 0x01, 0x01, 0x13, 0xC1, 0x00
            ]]
        );
        assert_eq!(
            super::super::pids::codes(&m[0][1..], true),
            ["P0133", "P0301", "P0113", "U0100"]
        );
    }

    #[test]
    fn identity_is_the_elm327_line() {
        assert_eq!(
            identity(&ls("\r\rELM327 v1.5\r\r")).as_deref(),
            Some("ELM327 v1.5")
        );
        assert_eq!(identity(&ls("\u{fffd}\u{fffd}x\r")), None);
    }
}
