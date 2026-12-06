//! `sctl obd`: a vehicle's OBD-II read through a USB adapter the agent
//! drives itself (ADR-015, TRD-12).
//!
//! - [`config`]: what `[obd]` asks for (ADR-016 decision 2)
//! - [`usbfs`]: the adapter found in sysfs and driven through usbfs ioctls
//! - [`ftdi`]: the adapter's USB serial chip
//! - [`elm`]: the ELM327 dialogue
//! - [`guard`]: the allow-list, the only commands that can be written
//! - [`pids`]: what the answers mean
//!
//! One-shot like `sctl net`: one JSON object on stdout, exit 0 done, 1
//! failed (the object says why), 2 usage, 3 refused (the adapter is held
//! by another run or another program). Nothing listens.

pub mod bridge;
pub mod config;
pub mod elm;
#[cfg(test)]
mod fake;
pub mod ftdi;
pub mod guard;
pub mod pids;
pub mod usbfs;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};

use config::AdapterKey;
use elm::{Elm, ElmError, Timing};
use ftdi::{Chip, Ftdi, Transport};
use guard::{At, Codes, Command};

pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_REFUSED: i32 = 3;

/// The adapter's speeds, in the order they are tried.
pub const BAUDS: [u32; 3] = [38_400, 115_200, 9600];

/// The lock file under the agent's state directory.
pub const LOCK_FILE: &str = "obd.lock";

const SYSFS_USB: &str = "/sys/bus/usb/devices";
const PROC: &str = "/proc";
/// At most this many values per `read`.
const MAX_READS: usize = 32;

pub fn help() -> &'static str {
    "Read a vehicle's OBD-II through an FTDI-based ELM327 USB adapter

Usage:
  sctl obd probe [OPTIONS]
  sctl obd read <NAME|PID>... [OPTIONS]
  sctl obd dtc [OPTIONS]
  sctl obd bridge --connect <HOST:PORT> [--idle-secs N] [OPTIONS]

  probe   The adapter's identity, the voltage it reads, the protocol the
          car answers on, the VIN and the mode 01 PIDs the car offers
  read    Current values, decoded with their units, by name or as a mode 01
          PID in hex (0D, 0x0D). Names: load, coolant, intake_pressure, rpm,
          speed, intake_temp, maf, throttle, run_time, distance_mil, fuel,
          distance_cleared, baro, voltage, ambient, fuel_rate, odometer
  dtc     Stored, pending and permanent trouble codes
  bridge  A transparent bench bridge: dial HOST:PORT and pass bytes both ways
          between it and the adapter (default 115200 baud) until the peer
          closes or nothing passes for --idle-secs (default 1800). NOT read
          only: whatever the far side sends reaches the car

Options:
      --device <BBB/DDD>   The adapter's usbfs bus and device number (default:
                           the one supported adapter sysfs lists)
      --baud <N>           The adapter's speed (default: try 38400, 115200,
                           then 9600)
      --timeout-ms <N>     Deadline of one request of the car (default 5000;
                           the first, while the adapter searches protocols,
                           waits at least 15000)
      --config <PATH>      The agent's config, for its state directory, where
                           the lock file is (default: $SCTL_AGENT_CONFIG)

Read only: the adapter is sent only its own setup and query commands from a
fixed list, and the car only requests of services 01, 02, 03, 07, 09 and 0A.
One run at a time holds the adapter, under obd.lock in the agent's state
directory. A kernel driver bound to the adapter is detached for the run only
when no process holds its tty, and given back after.

Output: one JSON object. Exit 0 done, 1 failed (`error` says why:
no_adapter, several_adapters, unsupported_chip, open_failed, claim_failed,
no_prompt, setup_failed, no_car_answer, config_unreadable, lock_failed),
2 usage, 3 refused (`refused` is held or tty_held: another run or program
holds the adapter, and nothing was sent)."
}

/// What a run does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verb {
    Probe,
    Read(Vec<u8>),
    Dtc,
    /// The transparent bench bridge to `connect` (host:port), NOT read only.
    Bridge {
        connect: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub device: Option<(u16, u16)>,
    pub baud: Option<u32>,
    pub timeout_ms: Option<u64>,
    pub config: Option<String>,
    pub connect: Option<String>,
    pub idle_secs: Option<u64>,
}

fn value_of(
    iter: &mut std::slice::Iter<'_, String>,
    arg: &str,
    flag: &str,
) -> Result<String, String> {
    if let Some(v) = arg.strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
        return Ok(v.to_string());
    }
    iter.next()
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn parse_device(v: &str) -> Option<(u16, u16)> {
    let (bus, dev) = v.split_once('/')?;
    let bus: u16 = bus.parse().ok()?;
    let dev: u16 = dev.parse().ok()?;
    (bus > 0 && dev > 0 && bus < 1000 && dev < 1000).then_some((bus, dev))
}

/// Parse `sctl obd <verb> ...` (without `obd`). A usage error never
/// repeats more of an argument than its name.
pub fn parse(args: &[String]) -> Result<(Verb, Options), String> {
    let mut iter = args.iter();
    let verb = iter.next().map(String::as_str);
    let mut options = Options::default();
    let mut names = Vec::new();
    while let Some(arg) = iter.next() {
        let flag = arg.split('=').next().unwrap_or(arg);
        match flag {
            "--device" => {
                let v = value_of(&mut iter, arg, flag)?;
                options.device =
                    Some(parse_device(&v).ok_or("--device takes BBB/DDD, as usbfs numbers them")?);
            }
            "--baud" => {
                let v = value_of(&mut iter, arg, flag)?;
                let baud: u32 = v.parse().map_err(|_| "--baud takes a number")?;
                if ftdi::divisor(baud).is_none() {
                    return Err("--baud is out of the chip's reach".into());
                }
                options.baud = Some(baud);
            }
            "--timeout-ms" => {
                let v = value_of(&mut iter, arg, flag)?;
                let ms: u64 = v.parse().map_err(|_| "--timeout-ms takes a number")?;
                if !(100..=60_000).contains(&ms) {
                    return Err("--timeout-ms takes 100 to 60000".into());
                }
                options.timeout_ms = Some(ms);
            }
            "--config" => options.config = Some(value_of(&mut iter, arg, flag)?),
            "--connect" => options.connect = Some(value_of(&mut iter, arg, flag)?),
            "--idle-secs" => {
                let v = value_of(&mut iter, arg, flag)?;
                let secs: u64 = v.parse().map_err(|_| "--idle-secs takes a number")?;
                if !(10..=86_400).contains(&secs) {
                    return Err("--idle-secs takes 10 to 86400".into());
                }
                options.idle_secs = Some(secs);
            }
            _ if arg.starts_with('-') => {
                return Err(format!("unknown option {flag}"));
            }
            _ => names.push(arg.clone()),
        }
    }
    let verb = match verb {
        Some("probe" | "dtc") if !names.is_empty() => {
            return Err(format!("{} takes no arguments", verb.unwrap_or_default()));
        }
        Some("bridge") if !names.is_empty() => return Err("bridge takes no arguments".into()),
        Some("bridge") => Verb::Bridge {
            connect: options
                .connect
                .clone()
                .ok_or("bridge needs --connect <host:port>")?,
        },
        Some("probe") => Verb::Probe,
        Some("dtc") => Verb::Dtc,
        Some("read") => {
            if names.is_empty() {
                return Err("read needs at least one name or PID".into());
            }
            if names.len() > MAX_READS {
                return Err(format!("read takes at most {MAX_READS} names"));
            }
            let mut pids = Vec::new();
            for name in &names {
                let pid = pids::parse(name).ok_or_else(|| {
                    if name.len() <= 24
                        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        format!("unknown value {name}: a name from `sctl obd help` or a PID in hex")
                    } else {
                        "unknown value: a name from `sctl obd help` or a PID in hex".to_string()
                    }
                })?;
                if !pids.contains(&pid) {
                    pids.push(pid);
                }
            }
            Verb::Read(pids)
        }
        _ => return Err("sctl obd needs probe, read, dtc or bridge".into()),
    };
    Ok((verb, options))
}

/// Run `sctl obd <args>`; returns the exit code.
pub fn main(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None => {
            println!("{}", help());
            return EXIT_USAGE;
        }
        Some("-h" | "--help" | "help") => {
            println!("{}", help());
            return 0;
        }
        _ => {}
    }
    let (verb, options) = match parse(args) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{e}\n\n{}", help());
            return EXIT_USAGE;
        }
    };
    let (value, code) = run(&verb, &options);
    println!("{}", serde_json::to_string(&value).unwrap_or_default());
    code
}

/// A failed run: `error` and, unless it is null, `detail`. A detail is
/// the agent's own words or a code, never the adapter's text.
fn failed(mut out: Map<String, Value>, error: &str, detail: impl Into<Value>) -> (Value, i32) {
    out.insert("ok".into(), json!(false));
    out.insert("error".into(), json!(error));
    let detail = detail.into();
    if !detail.is_null() {
        out.insert("detail".into(), detail);
    }
    (Value::Object(out), EXIT_FAILED)
}

fn refused(mut out: Map<String, Value>, why: &str, detail: impl Into<Value>) -> (Value, i32) {
    out.insert("ok".into(), json!(false));
    out.insert("refused".into(), json!(why));
    out.insert("detail".into(), detail.into());
    (Value::Object(out), EXIT_REFUSED)
}

/// The agent's config, for its state directory and its `[obd]` section,
/// else the defaults.
fn agent_config(config: Option<&str>) -> Result<crate::config::Config, String> {
    let path = crate::net_tools::guard::config_path(
        config,
        std::env::var_os(crate::net_tools::AGENT_CONFIG_ENV),
    );
    let config = match path {
        Some(path) => {
            let text = std::fs::read_to_string(&path).map_err(|e| {
                format!(
                    "the agent's config {} cannot be read ({})",
                    path.display(),
                    e.kind()
                )
            })?;
            crate::config::Config::from_toml(&text).ok_or_else(|| {
                format!(
                    "the agent's config {} is not a config the agent reads",
                    path.display()
                )
            })?
        }
        None => crate::config::Config::from_toml("")
            .ok_or_else(|| "the default config does not parse".to_string())?,
    };
    Ok(config)
}

/// Why the lock was not taken.
#[derive(Debug)]
pub enum LockError {
    /// Another run holds it.
    Held,
    Io(std::io::Error),
}

/// Take `obd.lock` under `dir`, held until the returned value drops.
pub fn lock(dir: &Path) -> Result<nix::fcntl::Flock<File>, LockError> {
    std::fs::create_dir_all(dir).map_err(LockError::Io)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))
        .map_err(LockError::Io)?;
    nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock).map_err(
        |(_, errno)| {
            if errno == nix::errno::Errno::EWOULDBLOCK {
                LockError::Held
            } else {
                LockError::Io(std::io::Error::from(errno))
            }
        },
    )
}

/// Pick the adapter among what sysfs lists (ADR-016 decision 2): the one at
/// `--device`, else the one `[obd] adapter` names (by its serial string or
/// its port path), else the one supported adapter. Two or more are
/// `several_adapters`, and nothing is claimed.
fn pick(
    found: &[usbfs::Found],
    device: Option<(u16, u16)>,
    key: Option<&AdapterKey>,
    out: &mut Map<String, Value>,
) -> Result<(usbfs::Found, Chip), (&'static str, String)> {
    let candidates: Vec<&usbfs::Found> = match (device, key) {
        (Some((bus, dev)), _) => found
            .iter()
            .filter(|f| f.bus == bus && f.dev == dev)
            .collect(),
        (None, Some(AdapterKey::Serial(serial))) => found
            .iter()
            .filter(|f| f.serial.as_deref() == Some(serial.as_str()))
            .collect(),
        (None, Some(AdapterKey::Port(port))) => found.iter().filter(|f| f.name == *port).collect(),
        (None, None) => found
            .iter()
            .filter(|f| usbfs::classify(f.vendor, f.product) != usbfs::Kind::Other)
            .collect(),
    };
    let supported: Vec<(&usbfs::Found, Chip)> = candidates
        .iter()
        .filter_map(|f| match usbfs::classify(f.vendor, f.product) {
            usbfs::Kind::Supported(chip) => Some((*f, chip)),
            _ => None,
        })
        .collect();
    match supported.as_slice() {
        [(f, chip)] => Ok(((*f).clone(), *chip)),
        [] => {
            if let Some(f) = candidates.first() {
                out.insert("adapter".into(), adapter_json(f, None));
                let family = match usbfs::classify(f.vendor, f.product) {
                    usbfs::Kind::Unsupported(family) => family,
                    _ => "not a USB serial chip",
                };
                return Err((
                    "unsupported_chip",
                    format!(
                        "{} at {} is found and unsupported ({family})",
                        f.ids(),
                        f.node()
                    ),
                ));
            }
            Err((
                "no_adapter",
                match (device, key) {
                    (Some((bus, dev)), _) => format!("no USB device at {bus:03}/{dev:03}"),
                    (None, Some(AdapterKey::Serial(_))) => {
                        "no USB device has the serial string [obd] adapter names".to_string()
                    }
                    (None, Some(AdapterKey::Port(_))) => {
                        "no USB device at the port [obd] adapter names".to_string()
                    }
                    (None, None) => "no supported adapter on USB".to_string(),
                },
            ))
        }
        several => {
            let nodes: Vec<String> = several.iter().map(|(f, _)| f.node()).collect();
            out.insert("adapters".into(), json!(nodes));
            Err((
                "several_adapters",
                "more than one adapter: name one with --device or [obd] adapter".to_string(),
            ))
        }
    }
}

fn adapter_json(f: &usbfs::Found, chip: Option<Chip>) -> Value {
    json!({
        "device": f.node(),
        "port": f.name,
        "ids": f.ids(),
        "chip": chip.map(|c| c.name),
        "manufacturer": f.manufacturer,
        "product": f.product_name,
        "serial": f.serial,
    })
}

/// A run refused by the agent's `[obd]` section: its reason and field,
/// never a value of it (ADR-016 decision 2).
fn section_off(mut out: Map<String, Value>, off: config::Off) -> (Value, i32) {
    if let Some(field) = off.field() {
        out.insert("field".into(), json!(field));
    }
    failed(
        out,
        off.reason(),
        "the agent's [obd] section holds what the reader does not read",
    )
}

/// The bulk IN packet size when sysfs does not say: the high-speed chips
/// (FT232H, FT4232H, and an FT2232 from its H revision) use 512.
fn default_max_packet(f: &usbfs::Found) -> usize {
    match f.product {
        0x6011 | 0x6014 => 512,
        0x6010 if f.bcd_device.unwrap_or(0) >= 0x0700 => 512,
        _ => 64,
    }
}

fn run(verb: &Verb, options: &Options) -> (Value, i32) {
    let mut out = Map::new();
    let agent = match agent_config(options.config.as_deref()) {
        Ok(agent) => agent,
        Err(e) => return failed(out, "config_unreadable", e),
    };
    let dir = PathBuf::from(agent.server.state_dir());
    let section = agent.obd.as_ref();
    // The configured adapter, unless --device names one.
    let key = match (options.device, section) {
        (Some(_), _) | (None, None) => None,
        (None, Some(section)) => match config::adapter(section) {
            Ok(key) => key,
            Err(off) => return section_off(out, off),
        },
    };
    let _lock = match lock(&dir) {
        Ok(lock) => lock,
        Err(LockError::Held) => {
            return refused(out, "held", "another sctl obd run holds the adapter")
        }
        Err(LockError::Io(e)) => {
            return failed(
                out,
                "lock_failed",
                format!("{}: {e}", dir.join(LOCK_FILE).display()),
            )
        }
    };
    let found = usbfs::scan(Path::new(SYSFS_USB));
    let (adapter, chip) = match pick(&found, options.device, key.as_ref(), &mut out) {
        Ok(pair) => pair,
        Err((code, detail)) => return failed(out, code, detail),
    };
    let mut info = adapter_json(&adapter, Some(chip));
    let max_packet = adapter
        .max_packet
        .unwrap_or_else(|| default_max_packet(&adapter));
    let (mut usb, node) =
        match usbfs::UsbDevice::open(adapter.bus, adapter.dev, &usbfs::NODE_ROOTS, max_packet) {
            Ok(pair) => pair,
            Err(e) => {
                out.insert("adapter".into(), info);
                return failed(out, "open_failed", e.to_string());
            }
        };
    info["node"] = json!(node.display().to_string());
    match usb.claim(adapter.tty.as_deref(), Path::new(PROC)) {
        Ok(()) => {}
        Err(usbfs::ClaimError::TtyHeld { tty, pids }) => {
            out.insert("adapter".into(), info);
            out.insert("pids".into(), json!(pids));
            return refused(
                out,
                "tty_held",
                format!("/dev/{tty} is open in another process; nothing was detached"),
            );
        }
        Err(usbfs::ClaimError::Held) => {
            out.insert("adapter".into(), info);
            return refused(out, "held", "another program holds the adapter's interface");
        }
        Err(usbfs::ClaimError::Io(e)) => {
            out.insert("adapter".into(), info);
            return failed(out, "claim_failed", e.to_string());
        }
    }
    if let Some(driver) = usb.detached() {
        info["detached_driver"] = json!(driver);
    }
    out.insert("adapter".into(), info);
    let mut timing = Timing::default();
    if let Some(ms) = options.timeout_ms {
        timing.request = Duration::from_millis(ms);
    }
    if let Verb::Bridge { connect } = verb {
        let idle = options
            .idle_secs
            .map_or(bridge::DEFAULT_IDLE, Duration::from_secs);
        return bridge::run(usb, chip, options.baud, connect, idle, out);
    }
    session(usb, chip, verb, options.baud, timing, out)
}

/// Find the adapter's speed: the first of `bauds` at which `ATZ` answers as
/// an ELM327 before its prompt. At each speed the chip is set (which purges
/// its buffers), then the flush line ends what the adapter's own line buffer
/// holds, a wrong speed's noise, and then `ATZ` (ADR-016 decision 5.5).
fn connect<T: Transport>(
    elm: &mut Elm<T>,
    bauds: &[u32],
    out: &mut Map<String, Value>,
) -> Result<(u32, String), ElmError> {
    let mut tried = Vec::new();
    for &baud in bauds {
        elm.ftdi().set_baud(baud)?;
        elm.drain();
        elm.flush();
        match elm.reset() {
            Ok(Some(identity)) => return Ok((baud, identity)),
            Ok(None) => tried.push(json!({"baud": baud, "error": "not_elm327"})),
            Err(ElmError::Transport(e)) => return Err(ElmError::Transport(e)),
            Err(ElmError::Unknown) => {
                // A prompt at this speed, and `?` for ATZ after the flush: a
                // defect, said and never retried. The next speed is tried.
                tracing::warn!(baud, "obd: the adapter refused ATZ after the flush line");
                tried.push(json!({"baud": baud, "error": "unknown_command", "after_flush": true}));
            }
            Err(e) => tried.push(json!({"baud": baud, "error": e.code()})),
        }
    }
    // `tried` names each speed and how it failed.
    out.insert("tried".into(), json!(tried));
    Err(ElmError::NoPrompt)
}

/// An error as a code, and the closed code under it when there is one:
/// never the adapter's text (ADR-016 decision 8).
fn error_json(e: &ElmError) -> Value {
    match e.detail() {
        Some(d) => json!({"error": e.code(), "detail": d}),
        None => json!({"error": e.code()}),
    }
}

/// An answer that is not what the agent can read, as its code.
fn garbled(what: elm::Garbled) -> Value {
    error_json(&ElmError::Garbled(what))
}

/// The protocol from `ATDPN`: its number, name, whether the interface found
/// it automatically, and whether it is CAN.
fn protocol<T: Transport>(elm: &mut Elm<T>) -> (Value, Option<bool>) {
    match elm.at(At::ProtocolNumber) {
        Ok(lines) => {
            let text = lines.first().map(String::as_str).unwrap_or_default();
            let (auto, digit) = match text.as_bytes() {
                [b'A', d] => (true, char::from(*d)),
                [d] => (false, char::from(*d)),
                _ => return (garbled(elm::Garbled::UnparsedLine), None),
            };
            match pids::protocol(digit) {
                Some((name, can)) => (
                    json!({"number": digit.to_string(), "name": name, "automatic": auto}),
                    Some(can),
                ),
                None => (garbled(elm::Garbled::UnparsedLine), None),
            }
        }
        Err(e) => (error_json(&e), None),
    }
}

/// The mode 01 PIDs the car offers, every ECU's together, following the
/// bitmaps while each says the next exists.
fn supported<T: Transport>(elm: &mut Elm<T>) -> Result<Vec<u8>, ElmError> {
    let mut all = Vec::new();
    let mut base = 0x00u8;
    loop {
        let messages = match elm.request(&Command::current(base)) {
            Ok(m) => m,
            Err(e) if base == 0 => return Err(e),
            Err(_) => break,
        };
        let mut found = Vec::new();
        for m in &messages {
            if m.len() >= 6 && m[0] == 0x41 && m[1] == base {
                found.extend(pids::supported(base, &m[2..6]));
            }
        }
        if base == 0 && found.is_empty() {
            // An answer, with no bitmap for 0100 in it.
            return Err(ElmError::Garbled(elm::Garbled::OtherAnswer));
        }
        all.extend_from_slice(&found);
        let next = base.checked_add(0x20);
        match next {
            Some(next) if found.contains(&next) && next < 0xE0 => base = next,
            _ => break,
        }
    }
    all.sort_unstable();
    all.dedup();
    Ok(all)
}

fn hex_list(pids: &[u8]) -> Value {
    json!(pids.iter().map(|p| format!("{p:02X}")).collect::<Vec<_>>())
}

/// One mode 01 value, decoded, or why not.
fn read_one<T: Transport>(elm: &mut Elm<T>, pid: u8, offered: &[u8]) -> Value {
    let named = pids::by_pid(pid);
    let mut v = json!({"pid": format!("{pid:02X}")});
    if let Some(p) = named {
        v["name"] = json!(p.name);
    }
    if !offered.contains(&pid) && pid != 0 {
        v["ok"] = json!(false);
        v["error"] = json!("not_supported");
        return v;
    }
    let messages = match elm.request(&Command::current(pid)) {
        Ok(m) => m,
        Err(e) => {
            v["ok"] = json!(false);
            if let Value::Object(err) = error_json(&e) {
                for (k, val) in err {
                    v[k] = val;
                }
            }
            return v;
        }
    };
    let Some(data) = messages
        .iter()
        .find(|m| m.len() >= 2 && m[0] == 0x41 && m[1] == pid)
        .map(|m| &m[2..])
    else {
        v["ok"] = json!(false);
        v["error"] = json!("garbled");
        v["detail"] = json!(elm::Garbled::OtherAnswer.code());
        return v;
    };
    v["raw"] = json!(pids::hex(data));
    match pids::decode(pid, data) {
        Some(Ok(value)) => {
            v["ok"] = json!(true);
            v["value"] = json!(value);
            v["unit"] = json!(named.map(|p| p.unit));
        }
        Some(Err(_)) => {
            v["ok"] = json!(false);
            v["error"] = json!("garbled");
            v["detail"] = json!(elm::Garbled::BadLength.code());
        }
        None if pids::is_bitmap(pid) => {
            v["ok"] = json!(true);
            v["supported"] = hex_list(&pids::supported(pid, data));
        }
        None => {
            v["ok"] = json!(true);
        }
    }
    v
}

/// The codes of one service, every ECU's.
fn codes<T: Transport>(elm: &mut Elm<T>, which: Codes, can: Option<bool>) -> Value {
    let reply = which.service() + 0x40;
    match elm.request(&Command::codes(which)) {
        Ok(messages) => {
            let mut list = Vec::new();
            for m in messages.iter().filter(|m| m.first() == Some(&reply)) {
                // When ATDPN did not say: on CAN a message is its service
                // byte, a count and pairs (even); on the older protocols the
                // service byte and three pairs (odd).
                let is_can = can.unwrap_or(m.len() % 2 == 0);
                for code in pids::codes(&m[1..], is_can) {
                    if !list.contains(&code) {
                        list.push(code);
                    }
                }
            }
            json!({"codes": list})
        }
        Err(e) => error_json(&e),
    }
}

/// Everything after the adapter is claimed: find its speed, set it up, and
/// do `verb`. The transport is the usbfs device, or a fake in tests.
pub fn session<T: Transport>(
    transport: T,
    chip: Chip,
    verb: &Verb,
    baud: Option<u32>,
    timing: Timing,
    mut out: Map<String, Value>,
) -> (Value, i32) {
    let mut elm = Elm::new(Ftdi::new(transport, chip), timing);
    let first = baud.unwrap_or(BAUDS[0]);
    if let Err(e) = elm.ftdi().configure(first) {
        return failed(out, "transport", e.to_string());
    }
    let bauds: Vec<u32> = baud.map_or_else(|| BAUDS.to_vec(), |b| vec![b]);
    let (baud, identity) = match connect(&mut elm, &bauds, &mut out) {
        Ok(pair) => pair,
        Err(ElmError::Transport(e)) => return failed(out, "transport", e),
        Err(_) => return failed(out, "no_prompt", Value::Null),
    };
    out.insert("baud".into(), json!(baud));
    if let Err((at, e)) = elm.setup() {
        out.insert("interface".into(), json!({"id": identity}));
        let mut detail = error_json(&e);
        detail["at"] = json!(at.text());
        return failed(out, "setup_failed", detail);
    }
    let mut interface = json!({"id": identity});
    if *verb == Verb::Probe {
        if let Ok(lines) = elm.at(At::Identify) {
            if let Some(id) = elm::identity(&lines) {
                interface["id"] = json!(id);
            }
        }
        interface["description"] = match elm.at(At::Description) {
            Ok(lines) => json!(lines.join(" ")),
            Err(_) => Value::Null,
        };
        out.insert(
            "voltage".into(),
            match elm.at(At::Voltage) {
                Ok(lines) => {
                    let text = lines.first().cloned().unwrap_or_default();
                    match text.trim_end_matches(['V', 'v']).trim().parse::<f64>() {
                        Ok(v) => json!({"value": v, "unit": "V"}),
                        Err(_) => garbled(elm::Garbled::UnparsedLine),
                    }
                }
                Err(e) => error_json(&e),
            },
        );
    }
    out.insert("interface".into(), interface);

    // The first request: the interface searches the protocols for it.
    let offered = match supported(&mut elm) {
        Ok(p) => p,
        Err(e) => return failed(out, "no_car_answer", error_json(&e)),
    };
    let (protocol, can) = protocol(&mut elm);
    out.insert("protocol".into(), protocol);
    match verb {
        Verb::Probe => {
            out.insert("supported".into(), hex_list(&offered));
            match elm.request(&Command::vin()).map(|m| pids::vin(&m)) {
                Ok(Ok(vin)) => {
                    out.insert("vin".into(), json!(vin));
                }
                Ok(Err(e)) => {
                    out.insert("vin".into(), json!({"error": e.code()}));
                }
                Err(e) => {
                    out.insert("vin".into(), error_json(&e));
                }
            }
        }
        Verb::Read(list) => {
            let values: Vec<Value> = list
                .iter()
                .map(|pid| read_one(&mut elm, *pid, &offered))
                .collect();
            out.insert("values".into(), json!(values));
        }
        Verb::Dtc => {
            for which in Codes::ALL {
                out.insert(which.name().into(), codes(&mut elm, which, can));
            }
        }
        // `run` hands a bridge to `bridge::run` before a session starts.
        Verb::Bridge { .. } => return failed(out, "usage", "bridge runs without a session"),
    }
    out.insert("ok".into(), json!(true));
    (Value::Object(out), 0)
}

#[cfg(test)]
mod tests {
    use super::fake::FakeAdapter;
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    fn fast() -> Timing {
        Timing {
            reset: Duration::from_millis(40),
            at: Duration::from_millis(40),
            request: Duration::from_millis(40),
            search: Duration::from_millis(80),
            poll: Duration::from_millis(5),
            flush: Duration::from_millis(40),
        }
    }

    /// The flush line as the fake records it.
    const FLUSH: &str = "\u{7f}\u{7f}";

    const FT_X: Chip = ftdi::CHIPS[4];

    /// A car on CAN 11/500 behind an adapter at `speed`.
    fn can_car(speed: u32) -> FakeAdapter {
        FakeAdapter::new(speed)
            .answer("ATI", &["ELM327 v1.5"])
            .answer("AT@1", &["OBDII to RS232 Interpreter"])
            .answer("ATRV", &["12.6V"])
            // 0D, 0C, 05 and 20 among others; 20 says 21, 2F and 40; 40
            // says 42. No A6.
            .answer("0100", &["SEARCHING...\r4100BE3EB813", "4100BE3EB813"])
            .answer("0120", &["41208002 0001"])
            .answer("0140", &["414040000000"])
            .answer("ATDPN", &["A6"])
            .answer(
                "0902",
                &["014\r0:49020130465445\r1:53543056454830\r2:30303030303155"],
            )
            .answer("010D", &["410D32"])
            .answer("010C", &["410C1AF8"])
            .answer("0105", &["41057B"])
            .answer("012F", &["412F80"])
            .answer("0142", &["4142376E"])
            .answer("03", &["430201330301"])
            .answer("07", &["4700"])
            .answer("0A", &["NO DATA"])
    }

    fn every_line_allowed(seen: &fake::Seen) {
        assert!(!seen.lines.is_empty());
        for line in &seen.lines {
            assert!(guard::is_allowed_text(line), "{line:?} reached the adapter");
        }
    }

    fn run_fake(adapter: FakeAdapter, verb: &Verb, baud: Option<u32>) -> (Value, i32, Vec<String>) {
        let seen = adapter.seen();
        let (v, code) = session(adapter, FT_X, verb, baud, fast(), Map::new());
        let seen = seen.lock().unwrap();
        every_line_allowed(&seen);
        (v, code, seen.lines.clone())
    }

    #[test]
    fn probe_end_to_end() {
        let (v, code, lines) = run_fake(can_car(38_400), &Verb::Probe, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["baud"], json!(38_400));
        assert_eq!(v["interface"]["id"], json!("ELM327 v1.5"));
        assert_eq!(
            v["interface"]["description"],
            json!("OBDII to RS232 Interpreter")
        );
        assert_eq!(v["voltage"], json!({"value": 12.6, "unit": "V"}));
        assert_eq!(
            v["protocol"],
            json!({"number": "6", "name": "ISO 15765-4 CAN (11 bit, 500 kbaud)", "automatic": true})
        );
        assert_eq!(v["vin"], json!("0FTEST0VEH0000001"));
        let supported: Vec<String> = serde_json::from_value(v["supported"].clone()).unwrap();
        for pid in ["0C", "0D", "20", "21", "2F", "40", "42"] {
            assert!(supported.contains(&pid.to_string()), "{pid}");
        }
        assert!(!supported.contains(&"A6".to_string()));
        assert_eq!(
            lines[..8],
            [FLUSH, "ATZ", "ATE0", "ATL0", "ATS0", "ATH0", "ATSP0", "ATI"]
        );
        // The bitmaps are followed only while each says the next exists.
        assert!(lines.contains(&"0140".to_string()));
        assert!(!lines.contains(&"0160".to_string()));
    }

    /// The bench's `no_prompt` (a369ec6's test): a try at a wrong speed
    /// leaves noise in the adapter's line buffer. The flush line ends it
    /// with a line the adapter refuses, so the first ATZ at the right speed
    /// answers, with no retry. Without the flush, that ATZ is refused and
    /// the run fails.
    #[test]
    fn probe_finds_the_adapter_s_speed() {
        let (v, code, lines) = run_fake(can_car(115_200), &Verb::Probe, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["baud"], json!(115_200));
        // At 38400 the flush and ATZ are noise; at 115200 the flush takes
        // the `?`, and ATZ answers at once.
        assert_eq!(lines[..5], [FLUSH, "ATZ", FLUSH, "ATZ", "ATE0"]);
        assert_eq!(v["tried"], Value::Null);

        let (v, code, _) = run_fake(can_car(9600), &Verb::Probe, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["baud"], json!(9600));

        let (v, code, lines) = run_fake(can_car(115_200), &Verb::Probe, Some(115_200));
        assert_eq!(code, 0, "{v}");
        assert_eq!(lines[..3], [FLUSH, "ATZ", "ATE0"]);
    }

    #[test]
    fn no_elm327_at_any_speed_is_no_prompt() {
        let (v, code, lines) = run_fake(can_car(57_600), &Verb::Probe, None);
        assert_eq!(code, 1);
        assert_eq!(v["error"], json!("no_prompt"));
        assert_eq!(
            v["tried"],
            json!([
                {"baud": 38_400, "error": "no_prompt"},
                {"baud": 115_200, "error": "no_prompt"},
                {"baud": 9600, "error": "no_prompt"}
            ])
        );
        // Nothing but the flush and ATZ was sent while no speed answered.
        assert_eq!(lines, [FLUSH, "ATZ", FLUSH, "ATZ", FLUSH, "ATZ"]);
    }

    /// A `?` for ATZ after the flush is a defect: said in `tried`, never
    /// retried, and the next speed is tried.
    #[test]
    fn a_refused_atz_after_the_flush_is_not_retried() {
        let car = can_car(38_400).answer("ATZ", &["?"]);
        let (v, code, lines) = run_fake(car, &Verb::Probe, None);
        assert_eq!(code, 1, "{v}");
        assert_eq!(v["error"], json!("no_prompt"));
        assert_eq!(
            v["tried"][0],
            json!({"baud": 38_400, "error": "unknown_command", "after_flush": true})
        );
        assert_eq!(lines, [FLUSH, "ATZ", FLUSH, "ATZ", FLUSH, "ATZ"]);
    }

    #[test]
    fn read_end_to_end() {
        let pids: Vec<u8> = ["speed", "rpm", "coolant", "fuel", "voltage", "odometer"]
            .iter()
            .map(|n| pids::parse(n).unwrap())
            .collect();
        let (v, code, lines) = run_fake(can_car(38_400), &Verb::Read(pids), None);
        assert_eq!(code, 0, "{v}");
        let values = v["values"].as_array().unwrap();
        let get = |name: &str| values.iter().find(|x| x["name"] == json!(name)).unwrap();
        assert_eq!(get("speed")["value"], json!(50.0));
        assert_eq!(get("speed")["unit"], json!("km/h"));
        assert_eq!(get("rpm")["value"], json!(1726.0));
        assert_eq!(get("coolant")["value"], json!(83.0));
        assert_eq!(get("coolant")["unit"], json!("C"));
        assert_eq!(get("fuel")["value"], json!(50.196));
        assert_eq!(get("voltage")["value"], json!(14.19));
        assert_eq!(get("odometer")["ok"], json!(false));
        assert_eq!(get("odometer")["error"], json!("not_supported"));
        // A PID the car does not offer is never asked.
        assert!(!lines.contains(&"01A6".to_string()));
        // Probe-only reads are not made.
        assert!(!lines.contains(&"0902".to_string()));
    }

    #[test]
    fn a_value_the_car_does_not_answer_is_typed() {
        let car = can_car(38_400).answer("010D", &["NO DATA"]);
        let (v, code, _) = run_fake(car, &Verb::Read(vec![0x0D]), None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["values"][0]["ok"], json!(false));
        assert_eq!(v["values"][0]["error"], json!("no_data"));
        assert!(v["values"][0].get("value").is_none());
    }

    /// A garbled multi-frame VIN answer through probe (a frame missing)
    /// answers its code, and the JSON holds no byte of the answer.
    #[test]
    fn a_garbled_vin_leaves_no_byte_of_itself_in_the_json() {
        let car = can_car(38_400).answer("0902", &["014\r0:49020130465445\r2:30303030303155"]);
        let (v, code, _) = run_fake(car, &Verb::Probe, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(
            v["vin"],
            json!({"error": "garbled", "detail": "missing_frame"})
        );
        let text = v.to_string();
        for piece in [
            "4902",
            "49 02",
            "0130",
            "465445",
            "3030303030",
            "0FTE",
            "000001U",
        ] {
            assert!(!text.contains(piece), "{piece} in {text}");
        }
    }

    /// The adapter's error words, and an answer the agent cannot read, are
    /// codes in the JSON, never the adapter's text.
    #[test]
    fn an_answer_that_is_no_value_is_a_code() {
        let car = can_car(38_400)
            .answer("010D", &["BUS BUSY"])
            .answer("010C", &["ERR94"])
            .answer("0105", &["41 0X 7B"])
            .answer("012F", &["410C1AF8"]);
        let (v, code, _) = run_fake(car, &Verb::Read(vec![0x0D, 0x0C, 0x05, 0x2F]), None);
        assert_eq!(code, 0, "{v}");
        let values = &v["values"];
        assert_eq!(
            (&values[0]["error"], &values[0]["detail"]),
            (&json!("adapter_error"), &json!("bus_busy"))
        );
        assert_eq!(values[1]["detail"], json!("err_nn"));
        assert_eq!(
            (&values[2]["error"], &values[2]["detail"]),
            (&json!("garbled"), &json!("unparsed_line"))
        );
        assert_eq!(values[3]["detail"], json!("other_answer"));
        let text = v["values"].to_string();
        for piece in ["BUS", "ERR", "94", "0X", "1AF8"] {
            assert!(!text.contains(piece), "{piece} in {text}");
        }
    }

    #[test]
    fn dtc_end_to_end_on_can() {
        let (v, code, lines) = run_fake(can_car(38_400), &Verb::Dtc, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["stored"], json!({"codes": ["P0133", "P0301"]}));
        assert_eq!(v["pending"], json!({"codes": []}));
        assert_eq!(v["permanent"], json!({"error": "no_data"}));
        assert!(lines.ends_with(&["03".to_string(), "07".to_string(), "0A".to_string()]));
    }

    #[test]
    fn dtc_on_an_older_protocol() {
        let car = can_car(38_400)
            .answer("ATDPN", &["A3"])
            .answer("03", &["43013303010000\r4301130000 0000"])
            .answer("07", &["47000000000000"]);
        let (v, code, _) = run_fake(car, &Verb::Dtc, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["protocol"]["number"], json!("3"));
        assert_eq!(v["stored"], json!({"codes": ["P0133", "P0301", "P0113"]}));
        // Three pairs of padding are no codes.
        assert_eq!(v["pending"], json!({"codes": []}));
    }

    #[test]
    fn a_car_that_does_not_answer_is_no_car_answer() {
        let car = can_car(38_400).answer("0100", &["SEARCHING...\rUNABLE TO CONNECT"]);
        let (v, code, _) = run_fake(car, &Verb::Probe, None);
        assert_eq!(code, 1);
        assert_eq!(v["error"], json!("no_car_answer"));
        assert_eq!(v["detail"], json!({"error": "unable_to_connect"}));
        // What was read before is still there.
        assert_eq!(v["voltage"]["value"], json!(12.6));
    }

    #[test]
    fn the_fake_saw_the_ftdi_set_up() {
        let car = can_car(38_400);
        let seen = car.seen();
        let _ = session(car, FT_X, &Verb::Dtc, None, fast(), Map::new());
        let vendor = &seen.lock().unwrap().vendor;
        // Reset, DTR/RTS, no flow control, 8N1, latency 16 ms, baud 38400
        // (0xC04E), purge RX and TX, all on port A.
        assert_eq!(
            vendor[..8],
            [
                (0, 0, 1),
                (1, 0x0303, 1),
                (2, 0, 1),
                (4, 0x0008, 1),
                (9, 16, 1),
                (3, 0xC04E, 0),
                (0, 1, 1),
                (0, 2, 1)
            ]
        );
    }

    #[test]
    fn parse_bridge() {
        let (verb, options) = parse(&args(&[
            "bridge",
            "--connect",
            "relay.example:35001",
            "--idle-secs",
            "60",
        ]))
        .unwrap();
        assert_eq!(
            verb,
            Verb::Bridge {
                connect: "relay.example:35001".into()
            }
        );
        assert_eq!(options.idle_secs, Some(60));
        assert!(parse(&args(&["bridge"])).is_err());
        assert!(parse(&args(&["bridge", "--connect", "h:1", "extra"])).is_err());
        assert!(parse(&args(&["bridge", "--connect", "h:1", "--idle-secs", "5"])).is_err());
    }

    #[test]
    fn parse_verbs_and_options() {
        assert_eq!(
            parse(&args(&["probe"])),
            Ok((Verb::Probe, Options::default()))
        );
        assert_eq!(parse(&args(&["dtc"])).unwrap().0, Verb::Dtc);
        assert_eq!(
            parse(&args(&["read", "speed", "rpm", "0x2F", "speed"]))
                .unwrap()
                .0,
            Verb::Read(vec![0x0D, 0x0C, 0x2F])
        );
        let (_, o) = parse(&args(&[
            "probe",
            "--device",
            "001/004",
            "--baud=115200",
            "--timeout-ms",
            "8000",
            "--config=/x.toml",
        ]))
        .unwrap();
        assert_eq!(
            o,
            Options {
                device: Some((1, 4)),
                baud: Some(115_200),
                timeout_ms: Some(8000),
                config: Some("/x.toml".into()),
                ..Options::default()
            }
        );
    }

    #[test]
    fn parse_refuses_what_it_does_not_know() {
        for bad in [
            &["read"][..],
            &["read", "boost"],
            &["read", "0412"],
            &["probe", "extra"],
            &["clear"],
            &["probe", "--device", "1-4"],
            &["probe", "--device"],
            &["probe", "--baud", "fast"],
            &["probe", "--baud", "10"],
            &["probe", "--timeout-ms", "0"],
            &["probe", "--raw", "04"],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
        // A usage error does not repeat a long argument.
        let long = "x".repeat(200);
        let e = parse(&args(&["read", &long])).unwrap_err();
        assert!(!e.contains(&long));
    }

    #[test]
    fn a_held_lock_is_refused() {
        let dir = std::env::temp_dir().join(format!("sctl-obd-lock-{}", std::process::id()));
        let first = lock(&dir).unwrap();
        assert!(matches!(lock(&dir), Err(LockError::Held)));
        drop(first);
        let again = lock(&dir);
        assert!(again.is_ok());
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn found(bus: u16, dev: u16, vendor: u16, product: u16) -> usbfs::Found {
        usbfs::Found {
            name: format!("{bus}-{dev}"),
            bus,
            dev,
            vendor,
            product,
            bcd_device: None,
            manufacturer: None,
            product_name: None,
            serial: None,
            max_packet: None,
            tty: None,
        }
    }

    #[test]
    fn pick_the_one_adapter_or_say_why_not() {
        let modem = found(1, 3, 0x2c7c, 0x0125);
        let ftx = found(1, 4, 0x0403, 0x6015);
        let ch340 = found(1, 5, 0x1a86, 0x7523);
        let mut out = Map::new();

        let (f, chip) = pick(&[modem.clone(), ftx.clone()], None, None, &mut out).unwrap();
        assert_eq!((f.dev, chip.name), (4, "FT-X"));
        // An unsupported chip beside a supported one does not matter.
        assert!(pick(&[ftx.clone(), ch340.clone()], None, None, &mut out).is_ok());

        let e = pick(std::slice::from_ref(&modem), None, None, &mut out).unwrap_err();
        assert_eq!(e.0, "no_adapter");
        let e = pick(&[modem.clone(), ch340.clone()], None, None, &mut out).unwrap_err();
        assert_eq!(e.0, "unsupported_chip");
        assert!(e.1.contains("1a86:7523"));
        let e = pick(
            &[ftx.clone(), found(2, 2, 0x0403, 0x6001)],
            None,
            None,
            &mut out,
        )
        .unwrap_err();
        assert_eq!(e.0, "several_adapters");
        // --device names one among several, and only that one.
        let both = [ftx.clone(), found(2, 2, 0x0403, 0x6001)];
        assert_eq!(
            pick(&both, Some((2, 2)), None, &mut out).unwrap().1.name,
            "FT232R"
        );
        assert_eq!(
            pick(&both, Some((9, 9)), None, &mut out).unwrap_err().0,
            "no_adapter"
        );
        assert_eq!(
            pick(&[modem], Some((1, 3)), None, &mut out).unwrap_err().0,
            "unsupported_chip"
        );
    }

    /// `[obd] adapter` (ADR-016 decision 2): by the chip's serial string or
    /// by its port path, one adapter among two; `--device` wins over it.
    #[test]
    fn the_configured_adapter_is_picked_among_two() {
        let mut first = found(1, 4, 0x0403, 0x6015);
        first.name = "1-1.2".into();
        first.serial = Some("FAKE0001".into());
        let mut second = found(1, 5, 0x0403, 0x6015);
        second.name = "1-1.3".into();
        second.serial = Some("FAKE0002".into());
        let modem = found(1, 3, 0x2c7c, 0x0125);
        let all = [modem.clone(), first, second];
        let mut out = Map::new();

        let by = |key: &str| AdapterKey::Serial(key.into());
        assert_eq!(
            pick(&all, None, Some(&by("FAKE0002")), &mut out)
                .unwrap()
                .0
                .dev,
            5
        );
        let port = AdapterKey::Port("1-1.2".into());
        assert_eq!(pick(&all, None, Some(&port), &mut out).unwrap().0.dev, 4);
        assert_eq!(
            pick(&all, Some((1, 5)), Some(&port), &mut out)
                .unwrap()
                .0
                .dev,
            5
        );
        // A serial string is compared whole.
        for absent in ["FAKE000", "fake0001", "FAKE0001 "] {
            let e = pick(&all, None, Some(&by(absent)), &mut out).unwrap_err();
            assert_eq!(e.0, "no_adapter", "{absent}");
            assert!(!e.1.contains(absent), "{}", e.1);
        }
        let e = pick(
            &all,
            None,
            Some(&AdapterKey::Port("1-1.9".into())),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(e.0, "no_adapter");
        // The configured device is not a supported chip.
        let mut modem_port = modem;
        modem_port.name = "1-1.1".into();
        let e = pick(
            &[modem_port],
            None,
            Some(&AdapterKey::Port("1-1.1".into())),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(e.0, "unsupported_chip");
        // Two adapters and no key: several_adapters, both named.
        let mut out = Map::new();
        let e = pick(&all, None, None, &mut out).unwrap_err();
        assert_eq!(e.0, "several_adapters");
        assert_eq!(out["adapters"], json!(["001/004", "001/005"]));
    }

    /// A configured adapter the section cannot name is a refusal before
    /// the lock, the scan or a claim: its reason and field, never its
    /// value.
    #[test]
    fn a_section_s_bad_adapter_refuses_the_run_before_anything() {
        let dir = std::env::temp_dir().join(format!("sctl-obd-section-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("sctl.toml");
        let state = dir.join("state");
        std::fs::write(
            &config,
            format!(
                "[server]\nstate_dir = \"{}\"\n[obd]\nlink = \"j1962\"\nadapter = \"usb:001/004\"\n",
                state.display()
            ),
        )
        .unwrap();
        let options = Options {
            config: Some(config.display().to_string()),
            ..Options::default()
        };
        let (v, code) = run(&Verb::Dtc, &options);
        assert_eq!(code, EXIT_FAILED, "{v}");
        assert_eq!(v["error"], json!("config_invalid"));
        assert_eq!(v["field"], json!("adapter"));
        assert!(!v.to_string().contains("usb:001"), "{v}");
        assert!(!state.join(LOCK_FILE).exists(), "the lock was taken");
        std::fs::remove_dir_all(&dir).ok();
    }
}
