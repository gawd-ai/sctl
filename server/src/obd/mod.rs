//! `sctl obd`: a vehicle's OBD-II read through a USB adapter the agent
//! drives itself (ADR-015, TRD-12), in a build with the `obd` feature only,
//! and never on a bus it has not identified (ADR-016, TRD-13).
//!
//! - [`config`]: what `[obd]` asks for (ADR-016 decision 2)
//! - [`safety`]: the bus identified before any request, and the bus errors
//!   that end a run (ADR-016 decisions 5 and 6)
//! - [`pin`]: the remembered protocol, `obd.link`
//! - [`usbfs`]: the adapter found in sysfs and driven through usbfs ioctls
//! - [`ftdi`]: the adapter's USB serial chip
//! - [`elm`]: the ELM327 dialogue
//! - [`guard`]: the allow-list, the only commands that can be written
//! - [`pids`]: what the answers mean
//! - [`bridge`]: the bench bridge, NOT read only (ADR-016 decision 9)
//!
//! One-shot like `sctl net`: one JSON object on stdout, exit 0 done, 1
//! failed (the object says why), 2 usage, 3 refused (the adapter is held
//! by another run or another program, or the port's voltage is not a
//! car's). Nothing listens.

pub mod bridge;
pub mod config;
pub mod elm;
#[cfg(test)]
mod fake;
pub mod ftdi;
pub mod guard;
pub mod pids;
pub mod pin;
pub mod safety;
pub mod usbfs;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};

use config::{AdapterKey, Link};
use elm::{Elm, ElmError, Timing};
use ftdi::{Chip, Ftdi, Transport};
use guard::{At, Codes, Command, Protocol};
use safety::{Bus, Stop, VinAnswer, VinCheck};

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
  sctl obd probe --link j1962 [OPTIONS]
  sctl obd read <NAME|PID>... --link j1962 [OPTIONS]
  sctl obd dtc --link j1962 [OPTIONS]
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
          only: every byte the far side sends reaches the adapter and the
          car, any AT command and any service, clearing codes included, and
          the person who runs it answers for what the far side sends. It
          takes no --link, and none of the bus rules below apply to it

Options:
      --link j1962         The bus the adapter is plugged into, declared by a
                           person who looked: j1962, a car's OBD-II port
                           (default: link in the agent's [obd]; there is no
                           other default, and probe, read and dtc refuse
                           without one, or when [obd] declares another)
      --device <BBB/DDD>   The adapter's usbfs bus and device number (default:
                           the adapter [obd] names, else the one supported
                           adapter sysfs lists)
      --baud <N>           The adapter's speed (default: the remembered one,
                           then 38400, 115200 and 9600)
      --timeout-ms <N>     Deadline of one request of the car (default 5000;
                           the first, while the adapter searches protocols,
                           waits at least 15000)
      --config <PATH>      The agent's config, for its [obd] section and its
                           state directory, where the lock file and obd.link
                           are (default: $SCTL_AGENT_CONFIG)
      --unpin              Forget obd.link before the run, under the lock:
                           the run searches (ATSP0) as with no pin, and pins
                           what answers. For an adapter moved to a vehicle on
                           another protocol, whose pinned runs end
                           no_car_answer

Before anything reaches the car, the bus is identified: the link declared,
then the voltage at the port read with ATRV, which the adapter answers
itself. Above 18 V nothing is sent (a 24 V vehicle is not served on j1962),
nor below 6 V. The protocol the car answered on is remembered in obd.link
with the adapter's serial string and the VIN: a later run with that adapter
asks the VIN first and sets the protocol by hand (ATSPn) only when the
adapter does not hold it so (the run after a search, which leaves the
adapter automatic, sends it once); the protocol search (ATSP0) runs only
without a pin. Only another VIN read whole drops the pin (vin_changed); an
answer that holds none the agent can read whole ends the run vin_unread and
keeps it, and so does a run that gets no answer, since a sleeping car gives
none: only a person's --unpin drops a pin that no longer fits. A CAN ERROR,
BUS ERROR or BUFFER FULL in an answer ends the run, whatever else the answer
holds.

Read only: the adapter is sent only its own setup and query commands from a
fixed list, and the car only requests of services 01, 02, 03, 07, 09 and 0A.
One run at a time holds the adapter, under obd.lock in the agent's state
directory. A kernel driver bound to the adapter is detached for the run only
when no process holds its tty, and given back after.

Output: one JSON object; its errors are codes, never the adapter's text.
Exit 0 done; 1 failed (`error` says why: no_adapter, several_adapters,
unsupported_chip, open_failed, claim_failed, no_prompt, setup_failed,
voltage_unread, no_vehicle_power, no_car_answer, bus_mismatch, vin_changed,
vin_unread, unpin_failed, config_invalid, config_unreadable, lock_failed);
2 usage, link_required (no --link and no link in [obd]) and link_conflict
(--link and [obd] declare different links) among it; 3 refused (`refused`
is held or tty_held, another run or program holds the adapter, or
unsupported_vehicle, above 18 V; nothing was sent to the car)."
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
    /// `--link`: the bus a person declared (ADR-016 decision 4).
    pub link: Option<Link>,
    pub device: Option<(u16, u16)>,
    pub baud: Option<u32>,
    pub timeout_ms: Option<u64>,
    pub config: Option<String>,
    pub connect: Option<String>,
    pub idle_secs: Option<u64>,
    /// `--unpin`: forget `obd.link` before the run.
    pub unpin: bool,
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
            "--link" => {
                let v = value_of(&mut iter, arg, flag)?;
                options.link = Some(match config::parse_link(&v) {
                    Ok(link) => link,
                    Err(config::Off::LinkNotBuilt) => {
                        return Err("--link j1939 is not built in this release".into());
                    }
                    Err(_) => return Err("--link takes j1962".into()),
                });
            }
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
            "--unpin" if arg == flag => options.unpin = true,
            "--unpin" => return Err("--unpin takes no value".into()),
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
        Some("bridge") if options.link.is_some() => {
            return Err("bridge takes no --link: the far side drives the adapter".into());
        }
        Some("bridge") if options.unpin => {
            return Err("bridge takes no --unpin: it reads no pin".into());
        }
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

/// Why a run has no link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoLink {
    /// Neither `--link` nor a usable `link` in the section.
    Required,
    /// `--link` names this link, and the section declares another (a
    /// `link` key that is not this one, `j1939` or a value the reader does
    /// not read included).
    Conflict(Link),
}

/// The link a run speaks on (ADR-016 decision 4): `--link`, else the
/// section's. A person's `--link` stands for a section that declares no
/// link, never against one that declares another.
fn declared_link(option: Option<Link>, section: Option<&toml::Value>) -> Result<Link, NoLink> {
    let configured = section.map(config::link);
    match (option, configured) {
        (Some(link), Some(Ok(configured))) if configured == link => Ok(link),
        (Some(link), _) if section.is_some_and(config::declares_link) => {
            Err(NoLink::Conflict(link))
        }
        (Some(link), _) | (None, Some(Ok(link))) => Ok(link),
        (None, _) => Err(NoLink::Required),
    }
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
    // A declared link, with no default (ADR-016 decision 4): --link, else
    // the section's; two that disagree are no identified bus. The bridge
    // takes none.
    let link = match (declared_link(options.link, section), verb) {
        (_, Verb::Bridge { .. }) => None,
        (Ok(link), _) => Some(link),
        (Err(no_link), _) => {
            if let Some(section) = section {
                out.insert(
                    "config".into(),
                    match config::link(section) {
                        Ok(link) => json!({"link": link.name()}),
                        Err(off) => json!({"off": off.reason(), "field": off.field()}),
                    },
                );
            }
            out.insert("ok".into(), json!(false));
            let (error, detail) = match no_link {
                NoLink::Required => (
                    "link_required",
                    "declare the bus: --link j1962, or link in the agent's [obd]; nothing was sent",
                ),
                NoLink::Conflict(option) => {
                    out.insert("link".into(), json!(option.name()));
                    (
                        "link_conflict",
                        "--link and the agent's [obd] link declare different buses; nothing was sent",
                    )
                }
            };
            out.insert("error".into(), json!(error));
            out.insert("detail".into(), json!(detail));
            return (Value::Object(out), EXIT_USAGE);
        }
    };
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
    let Some(link) = link else {
        // Refused above, before the lock.
        return failed(out, "link_required", Value::Null);
    };
    let plan = Plan {
        baud: options.baud,
        link,
        state_dir: dir,
        adapter_serial: adapter.serial.clone(),
        unpin: options.unpin,
    };
    session(usb, chip, verb, &plan, timing, out)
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
/// it automatically, and whether it is CAN; and the protocol a pin can hold,
/// when it is one of 1 to 9.
fn protocol<T: Transport>(elm: &mut Elm<T>) -> (Value, Option<bool>, Option<Protocol>) {
    match elm.at(At::ProtocolNumber) {
        Ok(lines) => {
            let text = lines.first().map(String::as_str).unwrap_or_default();
            let Some((auto, digit)) = pids::dpn(text) else {
                return (garbled(elm::Garbled::UnparsedLine), None, None);
            };
            match pids::protocol(digit) {
                Some((name, can)) => (
                    json!({"number": digit.to_string(), "name": name, "automatic": auto}),
                    Some(can),
                    Protocol::from_digit(digit),
                ),
                None => (garbled(elm::Garbled::UnparsedLine), None, None),
            }
        }
        Err(e) => (error_json(&e), None, None),
    }
}

/// How a run ended before it was done.
#[derive(Debug)]
enum Ended {
    /// Exit 1: `error` and its detail.
    Failed(&'static str, Value),
    /// Exit 3: `refused` and its detail; nothing was sent to the car.
    Refused(&'static str, Value),
}

impl From<Stop> for Ended {
    fn from(stop: Stop) -> Self {
        Ended::Failed(stop.code(), error_json(stop.error()))
    }
}

/// The mode 01 PIDs the car offers, every ECU's together, following the
/// bitmaps while each says the next exists. The first request failing is
/// `no_car_answer`; a bus error ends the run.
fn supported<T: Transport>(bus: &mut Bus<'_, T>) -> Result<Vec<u8>, Ended> {
    let mut all = Vec::new();
    let mut base = 0x00u8;
    loop {
        let messages = match bus.request(&Command::current(base))? {
            Ok(m) => m,
            Err(e) if base == 0 => return Err(Ended::Failed("no_car_answer", error_json(&e))),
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
            return Err(Ended::Failed(
                "no_car_answer",
                garbled(elm::Garbled::OtherAnswer),
            ));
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

/// One mode 01 value, decoded, or why not; a bus error ends the run.
fn read_one<T: Transport>(bus: &mut Bus<'_, T>, pid: u8, offered: &[u8]) -> Result<Value, Stop> {
    let named = pids::by_pid(pid);
    let mut v = json!({"pid": format!("{pid:02X}")});
    if let Some(p) = named {
        v["name"] = json!(p.name);
    }
    if !offered.contains(&pid) && pid != 0 {
        v["ok"] = json!(false);
        v["error"] = json!("not_supported");
        return Ok(v);
    }
    let messages = match bus.request(&Command::current(pid))? {
        Ok(m) => m,
        Err(e) => {
            v["ok"] = json!(false);
            if let Value::Object(err) = error_json(&e) {
                for (k, val) in err {
                    v[k] = val;
                }
            }
            return Ok(v);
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
        return Ok(v);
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
    Ok(v)
}

/// The codes of one service, every ECU's; a bus error ends the run.
fn codes<T: Transport>(
    bus: &mut Bus<'_, T>,
    which: Codes,
    can: Option<bool>,
) -> Result<Value, Stop> {
    let reply = which.service() + 0x40;
    Ok(match bus.request(&Command::codes(which))? {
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
    })
}

/// The VIN as `probe` answers it.
fn vin_json(answer: &VinAnswer) -> Value {
    match answer {
        Ok(Ok(vin)) => json!(vin),
        Ok(Err(e)) => json!({"error": e.code()}),
        Err(e) => error_json(e),
    }
}

/// What a session needs beyond the adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// `--baud`: the one speed tried. Without it, the pin's speed first.
    pub baud: Option<u32>,
    /// The declared link (ADR-016 decision 4).
    pub link: Link,
    /// The agent's state directory, where `obd.link` is.
    pub state_dir: PathBuf,
    /// The adapter's serial string, which a pin must name.
    pub adapter_serial: Option<String>,
    /// `--unpin`: `obd.link` is removed before anything is sent.
    pub unpin: bool,
}

/// The speeds to try: `--baud` alone, else the pin's first, then the rest.
fn speeds(baud: Option<u32>, pinned: Option<u32>) -> Vec<u32> {
    if let Some(baud) = baud {
        return vec![baud];
    }
    let mut out: Vec<u32> = pinned.into_iter().collect();
    out.extend(BAUDS.iter().filter(|b| Some(**b) != pinned));
    out
}

/// Everything after the adapter is claimed: find its speed, set it up,
/// identify the bus, and do `verb`. The transport is the usbfs device, or
/// a fake in tests.
pub fn session<T: Transport>(
    transport: T,
    chip: Chip,
    verb: &Verb,
    plan: &Plan,
    timing: Timing,
    mut out: Map<String, Value>,
) -> (Value, i32) {
    let mut elm = Elm::new(Ftdi::new(transport, chip), timing);
    match drive(&mut elm, verb, plan, &mut out) {
        Ok(()) => {
            out.insert("ok".into(), json!(true));
            (Value::Object(out), 0)
        }
        Err(Ended::Failed(code, detail)) => failed(out, code, detail),
        Err(Ended::Refused(code, detail)) => refused(out, code, detail),
    }
}

fn drive<T: Transport>(
    elm: &mut Elm<T>,
    verb: &Verb,
    plan: &Plan,
    out: &mut Map<String, Value>,
) -> Result<(), Ended> {
    // A person's --unpin: the one way past a pin that no longer fits, since
    // a pinned run that gets no answer keeps it. Before anything is sent;
    // the run's lock is held.
    if plan.unpin {
        pin::remove(&plan.state_dir)
            .map_err(|e| Ended::Failed("unpin_failed", json!(e.kind().to_string())))?;
        out.insert("unpinned".into(), json!(true));
    }
    let pin = pin::read(&plan.state_dir);
    let mine = safety::usable_pin(pin.as_ref(), plan.adapter_serial.as_deref()).cloned();
    let bauds = speeds(plan.baud, mine.as_ref().map(|p| p.baud));
    elm.ftdi()
        .configure(bauds[0])
        .map_err(|e| Ended::Failed("transport", json!(e.to_string())))?;
    let (baud, identity) = match connect(elm, &bauds, out) {
        Ok(pair) => pair,
        Err(ElmError::Transport(e)) => return Err(Ended::Failed("transport", json!(e))),
        Err(_) => return Err(Ended::Failed("no_prompt", Value::Null)),
    };
    out.insert("baud".into(), json!(baud));
    if let Err((at, e)) = elm.setup() {
        out.insert("interface".into(), json!({"id": identity}));
        let mut detail = error_json(&e);
        detail["at"] = json!(at.text());
        return Err(Ended::Failed("setup_failed", detail));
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
    }
    out.insert("interface".into(), interface);
    out.insert("link".into(), json!(plan.link.name()));

    // Before any request, the bus is identified (ADR-016 decision 5).
    let identified =
        match safety::identify(elm, plan.link, pin.as_ref(), plan.adapter_serial.as_deref()) {
            Ok(identified) => identified,
            Err(safety::Refused::UnsupportedVehicle { volts }) => {
                out.insert("voltage".into(), safety::volts_json(volts));
                return Err(Ended::Refused(
                    "unsupported_vehicle",
                    json!("above 18 V: a vehicle this link does not serve; nothing was sent to it"),
                ));
            }
            Err(safety::Refused::NoVehiclePower { volts }) => {
                out.insert("voltage".into(), safety::volts_json(volts));
                return Err(Ended::Failed(
                    "no_vehicle_power",
                    json!("below 6 V: no vehicle powers the port; nothing was sent to it"),
                ));
            }
            Err(safety::Refused::VoltageUnread(e)) => {
                return Err(Ended::Failed("voltage_unread", error_json(&e)));
            }
            Err(safety::Refused::Setup(at, e)) => {
                let mut detail = error_json(&e);
                detail["at"] = json!(at.text());
                return Err(Ended::Failed("setup_failed", detail));
            }
        };
    out.insert("voltage".into(), safety::volts_json(identified.volts));
    out.insert("pinned".into(), json!(identified.pinned));
    if let Some(set) = identified.set {
        out.insert("protocol_set".into(), json!(set.number().to_string()));
    }

    let mut bus = Bus::new(elm);
    // A pinned run's first request is the VIN: another vehicle drops the
    // pin and ends the run before any other request. Only a VIN read whole
    // compares; an answer short of one keeps the pin.
    let mut vin = None;
    if let (true, Some(mine)) = (identified.pinned, mine.as_ref()) {
        let answer = bus.vin()?;
        match safety::check_vin(mine.vin.as_deref(), &answer) {
            VinCheck::Same => {}
            VinCheck::Changed => {
                let removed = pin::remove(&plan.state_dir).is_ok();
                out.insert(
                    "pin".into(),
                    json!(if removed { "removed" } else { "remove_failed" }),
                );
                return Err(Ended::Failed(
                    "vin_changed",
                    json!(if mine.vin.is_some() {
                        "another vehicle answered than the one pinned with this adapter; nothing more was sent"
                    } else {
                        "the pin was taken from a vehicle that offers no VIN, and this one answered one; nothing more was sent"
                    }),
                ));
            }
            VinCheck::Unread => {
                let detail = match &answer {
                    Err(e) => error_json(e),
                    Ok(_) => Value::Null,
                };
                return Err(Ended::Failed("no_car_answer", detail));
            }
            VinCheck::Unreadable => {
                return Err(Ended::Failed("vin_unread", vin_json(&answer)));
            }
        }
        vin = Some(answer);
    }

    // The first request of an unpinned run: the interface searches for it.
    let offered = supported(&mut bus)?;
    let (protocol, can, number) = protocol(bus.elm);
    out.insert("protocol".into(), protocol);
    // probe answers the VIN; an unpinned read or dtc asks it only to pin,
    // so only when ATDPN named a protocol a pin can hold.
    let vin = match vin {
        Some(answer) => Some(answer),
        None if *verb == Verb::Probe || number.is_some() => Some(bus.vin()?),
        None => None,
    };

    // The pin: written only when a field changes.
    let before = pin.as_ref();
    let next = match (&mine, number, &vin) {
        (Some(mine), _, _) if identified.pinned => Some(pin::Pin {
            baud,
            ..mine.clone()
        }),
        (_, Some(protocol), Some(answer)) => {
            // A vehicle that answered no VIN is pinned with none only when
            // its 0900 bitmap says it does not offer 0902.
            let offers = if safety::no_vin_offered(answer) {
                bus.offers_vin()?
            } else {
                None
            };
            safety::vin_to_pin(answer, offers)
                .map(|vin| pin::Pin::new(baud, protocol, plan.adapter_serial.clone(), vin))
        }
        _ => None,
    };
    let pin_state = match next {
        None => "not_written",
        Some(next) => match pin::store(&plan.state_dir, before, &next) {
            Ok(false) => "used",
            Ok(true) if identified.pinned => "updated",
            Ok(true) => "written",
            Err(_) => "write_failed",
        },
    };
    out.insert("pin".into(), json!(pin_state));

    match verb {
        Verb::Probe => {
            out.insert("supported".into(), hex_list(&offered));
            if let Some(vin) = &vin {
                out.insert("vin".into(), vin_json(vin));
            }
        }
        Verb::Read(list) => {
            let mut values = Vec::new();
            for pid in list {
                match read_one(&mut bus, *pid, &offered) {
                    Ok(value) => values.push(value),
                    Err(stop) => {
                        out.insert("values".into(), json!(values));
                        return Err(stop.into());
                    }
                }
            }
            out.insert("values".into(), json!(values));
        }
        Verb::Dtc => {
            for which in Codes::ALL {
                let answer = codes(&mut bus, which, can)?;
                out.insert(which.name().into(), answer);
            }
        }
        // `run` hands a bridge to `bridge::run` before a session starts.
        Verb::Bridge { .. } => {
            return Err(Ended::Failed(
                "usage",
                json!("bridge runs without a session"),
            ))
        }
    }
    Ok(())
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
            // ATDPN reads the fake's memory of the protocol: A6 once the
            // search found the car, 6 once ATSP6 set it.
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

    /// The adapter's serial string in the tests: made up.
    const SERIAL: &str = "FAKE0001";
    const VIN: &str = "0FTEST0VEH0000001";

    /// A state directory of the test's own, where the pin is; removed when
    /// it drops.
    struct Bench(PathBuf);

    impl Bench {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("sctl-obd-bench-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn plan(&self, baud: Option<u32>) -> Plan {
            Plan {
                baud,
                link: Link::J1962,
                state_dir: self.0.clone(),
                adapter_serial: Some(SERIAL.into()),
                unpin: false,
            }
        }

        fn pin(&self) -> Option<pin::Pin> {
            pin::read(&self.0)
        }

        fn pin_with(&self, protocol: Protocol, baud: u32, serial: &str, vin: Option<&str>) {
            let pin = pin::Pin::new(baud, protocol, Some(serial.into()), vin.map(Into::into));
            assert!(pin::store(&self.0, None, &pin).unwrap());
        }

        fn run(
            &self,
            adapter: FakeAdapter,
            verb: &Verb,
            baud: Option<u32>,
        ) -> (Value, i32, Vec<String>) {
            run_session(adapter, verb, &self.plan(baud))
        }

        /// A run with --unpin.
        fn run_unpin(&self, adapter: FakeAdapter, verb: &Verb) -> (Value, i32, Vec<String>) {
            let plan = Plan {
                unpin: true,
                ..self.plan(None)
            };
            run_session(adapter, verb, &plan)
        }
    }

    /// A session over `adapter`: its answer, its exit code and every line
    /// the adapter took, each one the allow-list builds.
    fn run_session(adapter: FakeAdapter, verb: &Verb, plan: &Plan) -> (Value, i32, Vec<String>) {
        let seen = adapter.seen();
        let (v, code) = session(adapter, FT_X, verb, plan, fast(), Map::new());
        let seen = seen.lock().unwrap();
        every_line_allowed(&seen);
        (v, code, seen.lines.clone())
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run_fake(adapter: FakeAdapter, verb: &Verb, baud: Option<u32>) -> (Value, i32, Vec<String>) {
        Bench::new().run(adapter, verb, baud)
    }

    /// The requests of the vehicle among the lines the adapter took.
    fn requests(lines: &[String]) -> Vec<&str> {
        lines
            .iter()
            .map(String::as_str)
            .filter(|l| !l.starts_with("AT") && *l != FLUSH)
            .collect()
    }

    fn count(lines: &[String], line: &str) -> usize {
        lines.iter().filter(|l| *l == line).count()
    }

    fn position(lines: &[String], line: &str) -> usize {
        lines
            .iter()
            .position(|l| l == line)
            .unwrap_or_else(|| panic!("no {line} in {lines:?}"))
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
        assert_eq!(v["vin"], json!(VIN));
        assert_eq!(v["link"], json!("j1962"));
        assert_eq!(v["pinned"], json!(false));
        assert_eq!(v["pin"], json!("written"));
        let supported: Vec<String> = serde_json::from_value(v["supported"].clone()).unwrap();
        for pid in ["0C", "0D", "20", "21", "2F", "40", "42"] {
            assert!(supported.contains(&pid.to_string()), "{pid}");
        }
        assert!(!supported.contains(&"A6".to_string()));
        // The adapter's setup, its identity, then the voltage, then the
        // search, once, and only then the first request.
        assert_eq!(
            lines[..11],
            [
                FLUSH, "ATZ", "ATE0", "ATL0", "ATS0", "ATH0", "ATI", "AT@1", "ATRV", "ATSP0",
                "0100"
            ]
        );
        assert_eq!(count(&lines, "ATSP0"), 1);
        // The VIN is asked once, after the protocol is known.
        assert_eq!(count(&lines, "0902"), 1);
        assert!(position(&lines, "ATDPN") < position(&lines, "0902"));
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
        // Probe-only reads are not made; the VIN is asked once, for the pin.
        assert!(!lines.contains(&"ATI".to_string()));
        assert_eq!(count(&lines, "0902"), 1);
        assert!(v.get("vin").is_none());
        assert_eq!(v["pin"], json!("written"));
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
        let bench = Bench::new();
        let car = can_car(38_400).answer("0100", &["SEARCHING...\rUNABLE TO CONNECT"]);
        let (v, code, lines) = bench.run(car, &Verb::Probe, None);
        assert_eq!(code, 1);
        assert_eq!(v["error"], json!("no_car_answer"));
        assert_eq!(v["detail"], json!({"error": "unable_to_connect"}));
        // What was read before is still there.
        assert_eq!(v["voltage"]["value"], json!(12.6));
        assert_eq!(requests(&lines), ["0100"]);
        assert_eq!(bench.pin(), None);
    }

    #[test]
    fn the_fake_saw_the_ftdi_set_up() {
        let car = can_car(38_400);
        let seen = car.seen();
        let bench = Bench::new();
        let _ = session(car, FT_X, &Verb::Dtc, &bench.plan(None), fast(), Map::new());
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

    /// Above 18 V (a 24 V vehicle on a j1962 link): refused, exit 3, and
    /// nothing reaches the vehicle, not even the search.
    #[test]
    fn above_18_v_nothing_is_sent() {
        let bench = Bench::new();
        let car = can_car(38_400).answer("ATRV", &["24.4V"]);
        let (v, code, lines) = bench.run(car, &Verb::Probe, None);
        assert_eq!(code, EXIT_REFUSED, "{v}");
        assert_eq!(v["refused"], json!("unsupported_vehicle"));
        assert_eq!(v["voltage"], json!({"value": 24.4, "unit": "V"}));
        assert_eq!(lines.last().map(String::as_str), Some("ATRV"));
        assert!(requests(&lines).is_empty(), "{lines:?}");
        assert!(!lines.iter().any(|l| l.starts_with("ATSP")), "{lines:?}");
        assert_eq!(bench.pin(), None);
    }

    /// Below 6 V: no_vehicle_power, exit 1, nothing sent to the vehicle.
    /// A voltage the agent cannot read is refused the same way.
    #[test]
    fn below_6_v_or_no_voltage_nothing_is_sent() {
        for (answer, error) in [
            ("3.1V", "no_vehicle_power"),
            ("5.99V", "no_vehicle_power"),
            ("12,6V", "voltage_unread"),
            ("NaN", "voltage_unread"),
            ("?", "voltage_unread"),
        ] {
            let car = can_car(38_400).answer("ATRV", &[answer]);
            let (v, code, lines) = run_fake(car, &Verb::Dtc, None);
            assert_eq!(code, EXIT_FAILED, "{answer}: {v}");
            assert_eq!(v["error"], json!(error), "{answer}");
            assert_eq!(lines.last().map(String::as_str), Some("ATRV"), "{answer}");
            assert!(requests(&lines).is_empty(), "{answer}: {lines:?}");
        }
        // 6 V and 18 V themselves are served.
        for answer in ["6.0V", "18.0V"] {
            let car = can_car(38_400).answer("ATRV", &[answer]);
            let (v, code, _) = run_fake(car, &Verb::Dtc, None);
            assert_eq!(code, 0, "{answer}: {v}");
        }
    }

    /// The lines that set the adapter's protocol, ATSP0 or ATSPn.
    fn protocol_sets(lines: &[String]) -> Vec<&str> {
        lines
            .iter()
            .map(String::as_str)
            .filter(|l| l.starts_with("ATSP"))
            .collect()
    }

    /// Three runs in a row through one adapter, whose memory the fake keeps
    /// (ADR-016 decisions 5.4 and 7). The search run sends ATSP0 and leaves
    /// the adapter automatic (ATDPN reads A6), and pins 6. The next run is
    /// pinned: an automatic protocol would search again on a failure, so it
    /// sets 6 by hand, once. The run after sends neither: two writes of the
    /// adapter's memory per vehicle, then none. Each pinned run's first
    /// request is the VIN.
    #[test]
    fn the_adapter_s_protocol_is_set_twice_per_vehicle_then_never() {
        let bench = Bench::new();
        let memory = fake::Memory::default();
        let pinned = pin::Pin::new(38_400, Protocol::P6, Some(SERIAL.into()), Some(VIN.into()));

        let (v, code, lines) = bench.run(can_car(38_400).with_memory(&memory), &Verb::Dtc, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["pinned"], json!(false));
        assert_eq!(protocol_sets(&lines), ["ATSP0"]);
        assert_eq!(requests(&lines)[0], "0100");
        assert_eq!(v["pin"], json!("written"));
        assert_eq!(bench.pin().as_ref(), Some(&pinned));
        assert_eq!(memory.reads(), "A6");

        let (v, code, lines) = bench.run(can_car(38_400).with_memory(&memory), &Verb::Dtc, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["pinned"], json!(true));
        assert_eq!(protocol_sets(&lines), ["ATSP6"]);
        assert_eq!(v["protocol_set"], json!("6"));
        assert!(position(&lines, "ATRV") < position(&lines, "ATDPN"));
        assert!(position(&lines, "ATSP6") < position(&lines, "0902"));
        assert_eq!(requests(&lines)[0], "0902");
        assert_eq!(count(&lines, "0902"), 1);
        assert_eq!(v["pin"], json!("used"));
        assert_eq!(memory.reads(), "6");

        let (v, code, lines) = bench.run(can_car(38_400).with_memory(&memory), &Verb::Dtc, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["pinned"], json!(true));
        assert!(protocol_sets(&lines).is_empty(), "{lines:?}");
        assert!(v.get("protocol_set").is_none(), "{v}");
        assert_eq!(requests(&lines)[0], "0902");
        assert_eq!(v["pin"], json!("used"));
        assert_eq!(v["protocol"]["automatic"], json!(false));
        assert_eq!(bench.pin().as_ref(), Some(&pinned));
    }

    /// ATSPn only when ATDPN reads another protocol than the pin, 7 and 9
    /// included; an automatic one (A6) is another, since it would search.
    #[test]
    fn atspn_only_when_the_adapter_reads_another_protocol() {
        for (pinned, dpn, sent) in [
            (Protocol::P6, "A6", "ATSP6"),
            (Protocol::P7, "6", "ATSP7"),
            (Protocol::P9, "A0", "ATSP9"),
        ] {
            let bench = Bench::new();
            bench.pin_with(pinned, 38_400, SERIAL, Some(VIN));
            let after = pinned.number().to_string();
            let car = can_car(38_400)
                .on_protocol(pinned.number())
                .answer("ATDPN", &[dpn, &after]);
            let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
            assert_eq!(code, 0, "{sent}: {v}");
            assert_eq!(count(&lines, sent), 1, "{lines:?}");
            assert_eq!(count(&lines, "ATSP0"), 0, "{lines:?}");
            assert!(position(&lines, sent) < position(&lines, "0902"));
            assert_eq!(requests(&lines)[0], "0902");
            assert_eq!(v["protocol_set"], json!(after));
            assert_eq!(v["protocol"]["number"], json!(after));
            // The pin is unchanged, so not written.
            assert_eq!(v["pin"], json!("used"));
        }
    }

    /// ATSP0 only without a usable pin: none, one that does not parse (one
    /// ATSP0, after the voltage), or another adapter's.
    #[test]
    fn the_search_runs_once_and_only_without_a_pin() {
        let unparsable = Bench::new();
        std::fs::write(unparsable.0.join(pin::FILE), "{\"v\": 1, \"baud\": ").unwrap();
        let other = Bench::new();
        other.pin_with(Protocol::P6, 38_400, "FAKE0002", Some(VIN));
        for bench in [Bench::new(), unparsable, other] {
            let (v, code, lines) = bench.run(can_car(38_400), &Verb::Dtc, None);
            assert_eq!(code, 0, "{v}");
            assert_eq!(v["pinned"], json!(false));
            assert_eq!(count(&lines, "ATSP0"), 1, "{lines:?}");
            assert!(position(&lines, "ATRV") < position(&lines, "ATSP0"));
            assert!(position(&lines, "ATSP0") < position(&lines, "0100"));
            assert_eq!(requests(&lines)[0], "0100");
            assert_eq!(v["pin"], json!("written"));
            assert_eq!(bench.pin().unwrap().adapter_serial.as_deref(), Some(SERIAL));
        }
    }

    /// A pinned run whose VIN differs drops the pin and ends `vin_changed`:
    /// the VIN was the only request.
    #[test]
    fn another_vin_drops_the_pin_and_ends_the_run() {
        let bench = Bench::new();
        bench.pin_with(Protocol::P6, 38_400, SERIAL, Some("0FTEST0VEH0000002"));
        let car = can_car(38_400).answer("ATDPN", &["6"]);
        let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
        assert_eq!(code, EXIT_FAILED, "{v}");
        assert_eq!(v["error"], json!("vin_changed"));
        assert_eq!(v["pin"], json!("removed"));
        assert_eq!(requests(&lines), ["0902"]);
        assert!(!bench.0.join(pin::FILE).exists());
        assert!(!v.to_string().contains("0FTEST"), "{v}");
    }

    /// A vehicle that does not offer 0902 pins with no VIN only when its
    /// 0900 bitmap says so, and then matches only a pin with none.
    #[test]
    fn a_vehicle_with_no_vin_pins_with_none() {
        // 0900 offers 04, 06 and 0A, not 02.
        const NO_VIN: &str = "490014400000";
        let bench = Bench::new();
        let memory = fake::Memory::default();
        let car = can_car(38_400)
            .with_memory(&memory)
            .answer("0902", &["NO DATA"])
            .answer("0900", &[NO_VIN]);
        let (v, code, lines) = bench.run(car, &Verb::Probe, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["vin"], json!({"error": "no_data"}));
        assert_eq!(v["pin"], json!("written"));
        assert_eq!(bench.pin().unwrap().vin, None);
        assert_eq!(count(&lines, "0900"), 1);
        assert!(position(&lines, "0902") < position(&lines, "0900"));

        // NO DATA alone, or a bitmap that offers 02, pins nothing.
        for offered in ["NO DATA", "490054400000"] {
            let other = Bench::new();
            let car = can_car(38_400)
                .answer("0902", &["NO DATA"])
                .answer("0900", &[offered]);
            let (v, code, _) = other.run(car, &Verb::Dtc, None);
            assert_eq!(code, 0, "{offered}: {v}");
            assert_eq!(v["pin"], json!("not_written"), "{offered}");
            assert_eq!(other.pin(), None, "{offered}");
        }

        // The pinned run: NO DATA matches the pin with none, and 0900 is
        // not asked again.
        let car = can_car(38_400)
            .with_memory(&memory)
            .answer("0902", &["NO DATA"]);
        let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["pinned"], json!(true));
        assert_eq!(requests(&lines)[0], "0902");
        assert_eq!(count(&lines, "0900"), 0);

        // The same pin, and a vehicle that answers a VIN: the pin is
        // dropped, and the answer says the pin held none.
        let car = can_car(38_400).with_memory(&memory);
        let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
        assert_eq!(code, EXIT_FAILED, "{v}");
        assert_eq!(v["error"], json!("vin_changed"));
        assert_eq!(v["pin"], json!("removed"));
        assert!(v["detail"].as_str().unwrap().contains("no VIN"), "{v}");
        assert_eq!(requests(&lines), ["0902"]);
        assert_eq!(bench.pin(), None);
    }

    /// The VIN as an older protocol sends it: five numbered messages.
    const VIN_K_LINE: &str =
        "49020100000030\r49020246544553\r49020354305645\r49020448303030\r49020530303031";
    /// The same with its third message lost: 13 characters.
    const VIN_MESSAGE_LOST: &str = "49020100000030\r49020246544553\r49020448303030\r49020530303031";

    /// Only a VIN read whole is evidence of which vehicle answered
    /// (ADR-016 decision 5.4). An answer holding none the agent can read
    /// whole (a message or a frame lost, a refusal) pins nothing and drops
    /// no pin: an unpinned run writes none, and the next run that reads the
    /// VIN pins it with no vin_changed; a pinned run ends vin_unread and
    /// keeps its pin, and the same vehicle's whole VIN after it uses it.
    #[test]
    fn a_vin_not_read_whole_pins_nothing_and_drops_nothing() {
        let garbled = "014\r0:49020130465445\r2:30303030303155";
        for answer in [VIN_MESSAGE_LOST, "7F0912", garbled] {
            let bench = Bench::new();
            let car = can_car(38_400).answer("0902", &[answer]);
            let (v, code, _) = bench.run(car, &Verb::Probe, None);
            assert_eq!(code, 0, "{answer:?}: {v}");
            assert_eq!(v["pin"], json!("not_written"), "{answer:?}");
            assert_eq!(bench.pin(), None, "{answer:?}");
            let (v, code, _) = bench.run(can_car(38_400), &Verb::Dtc, None);
            assert_eq!(code, 0, "{answer:?}: {v}");
            assert_eq!(v["pin"], json!("written"), "{answer:?}");
            assert_eq!(bench.pin().and_then(|p| p.vin).as_deref(), Some(VIN));
        }

        let bench = Bench::new();
        bench.pin_with(Protocol::P6, 38_400, SERIAL, Some(VIN));
        let pinned = bench.pin();
        let set = || fake::Memory::holding(false, 6);
        for (answer, detail) in [
            (VIN_MESSAGE_LOST, json!({"error": "invalid"})),
            ("7F0912", json!({"error": "absent"})),
            (
                garbled,
                json!({"error": "garbled", "detail": "missing_frame"}),
            ),
        ] {
            let car = can_car(38_400)
                .with_memory(&set())
                .answer("0902", &[answer]);
            let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
            assert_eq!(code, EXIT_FAILED, "{answer:?}: {v}");
            assert_eq!(v["error"], json!("vin_unread"), "{answer:?}");
            assert_eq!(v["detail"], detail, "{answer:?}");
            assert_eq!(requests(&lines), ["0902"], "{answer:?}");
            assert_eq!(bench.pin(), pinned, "{answer:?}: the pin changed");
            assert!(!v.to_string().contains("0FTE"), "{v}");
        }
        let car = can_car(38_400)
            .with_memory(&set())
            .answer("0902", &[VIN_K_LINE]);
        let (v, code, _) = bench.run(car, &Verb::Dtc, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["pin"], json!("used"));
    }

    /// An unpinned read or dtc asks 0902 only to pin, so not when ATDPN
    /// names no protocol a pin can hold; probe asks it, since it answers
    /// the VIN.
    #[test]
    fn the_vin_is_asked_only_when_it_serves() {
        for verb in [Verb::Read(vec![0x0D]), Verb::Dtc] {
            let car = can_car(38_400).answer("ATDPN", &["A?"]);
            let (v, code, lines) = run_fake(car, &verb, None);
            assert_eq!(code, 0, "{verb:?}: {v}");
            assert_eq!(count(&lines, "0902"), 0, "{verb:?}: {lines:?}");
            assert_eq!(v["pin"], json!("not_written"), "{verb:?}");
        }
        let car = can_car(38_400).answer("ATDPN", &["A?"]);
        let (v, code, lines) = run_fake(car, &Verb::Probe, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(count(&lines, "0902"), 1);
        assert_eq!(v["vin"], json!(VIN));
        assert_eq!(v["pin"], json!("not_written"));
    }

    /// The pin's speed is tried first, and a speed that changed is written.
    #[test]
    fn the_pinned_speed_is_tried_first_and_kept_current() {
        let bench = Bench::new();
        bench.pin_with(Protocol::P6, 115_200, SERIAL, Some(VIN));
        let car = can_car(115_200).answer("ATDPN", &["6"]);
        let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(lines[..3], [FLUSH, "ATZ", "ATE0"]);
        assert_eq!(v["pin"], json!("used"));

        bench.pin_with(Protocol::P6, 9600, SERIAL, Some(VIN));
        let car = can_car(38_400).answer("ATDPN", &["6"]);
        let (v, code, _) = bench.run(car, &Verb::Dtc, None);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["pin"], json!("updated"));
        assert_eq!(bench.pin().unwrap().baud, 38_400);
    }

    /// A bus error after the vehicle answered in the run is `bus_mismatch`
    /// and ends it: no request after it. The pin is not dropped.
    #[test]
    fn a_bus_error_after_an_answer_is_bus_mismatch() {
        for word in ["CAN ERROR", "BUS ERROR", "BUFFER FULL"] {
            let car = can_car(38_400).answer("0120", &[word]);
            let (v, code, lines) = run_fake(car, &Verb::Dtc, None);
            assert_eq!(code, EXIT_FAILED, "{word}: {v}");
            assert_eq!(v["error"], json!("bus_mismatch"), "{word}");
            assert_eq!(requests(&lines), ["0100", "0120"], "{word}");

            let bench = Bench::new();
            bench.pin_with(Protocol::P6, 38_400, SERIAL, Some(VIN));
            let car = can_car(38_400)
                .answer("ATDPN", &["6"])
                .answer("07", &[word]);
            let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
            assert_eq!(code, EXIT_FAILED, "{word}: {v}");
            assert_eq!(v["error"], json!("bus_mismatch"), "{word}");
            assert_eq!(requests(&lines).last(), Some(&"07"), "{word}");
            assert_eq!(v["stored"], json!({"codes": ["P0133", "P0301"]}));
            assert!(v.get("permanent").is_none());
            assert!(bench.pin().is_some(), "{word}: the pin was dropped");

            let car = can_car(38_400).answer("010C", &[word]);
            let (v, code, lines) = run_fake(car, &Verb::Read(vec![0x0D, 0x0C, 0x05]), None);
            assert_eq!(code, EXIT_FAILED, "{word}: {v}");
            assert_eq!(v["error"], json!("bus_mismatch"));
            assert_eq!(requests(&lines).last(), Some(&"010C"), "{word}");
            assert_eq!(v["values"][0]["value"], json!(50.0));
        }
    }

    /// A bus error as the run's first answer is `no_car_answer`, as a
    /// sleeping car's bus may answer; it ends the run, and keeps the pin.
    #[test]
    fn a_bus_error_as_the_first_answer_is_no_car_answer() {
        let car = can_car(38_400).answer("0100", &["CAN ERROR"]);
        let (v, code, lines) = run_fake(car, &Verb::Dtc, None);
        assert_eq!(code, EXIT_FAILED, "{v}");
        assert_eq!(v["error"], json!("no_car_answer"));
        assert_eq!(v["detail"], json!({"error": "can_error"}));
        assert_eq!(requests(&lines), ["0100"]);

        let bench = Bench::new();
        bench.pin_with(Protocol::P6, 38_400, SERIAL, Some(VIN));
        for answer in ["CAN ERROR", "NO DATA", "UNABLE TO CONNECT"] {
            let car = can_car(38_400)
                .answer("ATDPN", &["6"])
                .answer("0902", &[answer]);
            let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
            assert_eq!(code, EXIT_FAILED, "{answer}: {v}");
            assert_eq!(v["error"], json!("no_car_answer"), "{answer}");
            assert_eq!(requests(&lines), ["0902"], "{answer}");
            assert!(bench.pin().is_some(), "{answer}: the pin was dropped");
        }
    }

    /// A bus error word ends the run whatever else came in its answer:
    /// data before or after it, another error word, or a line that does not
    /// parse. Nothing in that answer is taken, no request follows it, and
    /// no pin is written from it.
    #[test]
    fn a_bus_error_with_data_in_its_answer_ends_the_run() {
        // After the vehicle answered in the run: bus_mismatch.
        for answer in [
            "41208002 0001\rCAN ERROR",
            "41208002 0001\rBUFFER FULL",
            "41 0X\rBUS ERROR",
            "NO DATA\rCAN ERROR",
        ] {
            let bench = Bench::new();
            let car = can_car(38_400).answer("0120", &[answer]);
            let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
            assert_eq!(code, EXIT_FAILED, "{answer:?}: {v}");
            assert_eq!(v["error"], json!("bus_mismatch"), "{answer:?}");
            assert_eq!(requests(&lines), ["0100", "0120"], "{answer:?}");
            assert_eq!(bench.pin(), None, "{answer:?}");
        }
        // As the run's first answer: no_car_answer, and no pin.
        for (answer, error) in [
            ("4100BE3EB813\rCAN ERROR", "can_error"),
            ("SEARCHING...\r4100BE3EB813\rBUFFER FULL", "buffer_full"),
            ("NO DATA\rCAN ERROR", "can_error"),
        ] {
            let bench = Bench::new();
            let car = can_car(38_400).answer("0100", &[answer]);
            let (v, code, lines) = bench.run(car, &Verb::Probe, None);
            assert_eq!(code, EXIT_FAILED, "{answer:?}: {v}");
            assert_eq!(v["error"], json!("no_car_answer"), "{answer:?}");
            assert_eq!(v["detail"], json!({ "error": error }), "{answer:?}");
            assert_eq!(requests(&lines), ["0100"], "{answer:?}");
            assert_eq!(bench.pin(), None, "{answer:?}");
        }
        // A pinned run's VIN answer: no_car_answer, the pin kept.
        let bench = Bench::new();
        bench.pin_with(Protocol::P6, 38_400, SERIAL, Some(VIN));
        for answer in [
            "NO DATA\rCAN ERROR",
            "014\r0:49020130465445\r1:53543056454830\r2:30303030303155\rBUFFER FULL",
        ] {
            let car = can_car(38_400)
                .answer("ATDPN", &["6"])
                .answer("0902", &[answer]);
            let (v, code, lines) = bench.run(car, &Verb::Dtc, None);
            assert_eq!(code, EXIT_FAILED, "{answer:?}: {v}");
            assert_eq!(v["error"], json!("no_car_answer"), "{answer:?}");
            assert_eq!(requests(&lines), ["0902"], "{answer:?}");
            assert!(bench.pin().is_some(), "{answer:?}: the pin was dropped");
        }
        // A value whose answer carries data and a bus error: none of it is
        // decoded, and the values read before it stay.
        let car = can_car(38_400).answer("010C", &["410C1AF8\rCAN ERROR"]);
        let (v, code, lines) = run_fake(car, &Verb::Read(vec![0x0D, 0x0C, 0x05]), None);
        assert_eq!(code, EXIT_FAILED, "{v}");
        assert_eq!(v["error"], json!("bus_mismatch"));
        assert_eq!(requests(&lines).last(), Some(&"010C"));
        assert_eq!(v["values"].as_array().map(Vec::len), Some(1), "{v}");
        assert_eq!(v["values"][0]["value"], json!(50.0));
    }

    /// An adapter moved to a vehicle on another protocol: every pinned run
    /// ends no_car_answer and keeps the pin, as a sleeping car's would. A
    /// person's --unpin forgets it before the run, which then searches once
    /// and pins what answers.
    #[test]
    fn unpin_is_the_way_past_a_pin_that_no_longer_fits() {
        let bench = Bench::new();
        bench.pin_with(Protocol::P6, 38_400, SERIAL, Some(VIN));
        let memory = fake::Memory::holding(false, 6);
        // The vehicle answers on 3 (ISO 9141-2): on 6 its bus is silent.
        let car = || can_car(38_400).on_protocol(3).with_memory(&memory);
        for _ in 0..2 {
            let (v, code, lines) = bench.run(car(), &Verb::Dtc, None);
            assert_eq!(code, EXIT_FAILED, "{v}");
            assert_eq!(v["error"], json!("no_car_answer"));
            assert_eq!(requests(&lines), ["0902"]);
            assert_eq!(bench.pin().map(|p| p.protocol), Some(6));
        }
        let (v, code, lines) = bench.run_unpin(car(), &Verb::Dtc);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["unpinned"], json!(true));
        assert_eq!(v["pinned"], json!(false));
        assert_eq!(protocol_sets(&lines), ["ATSP0"]);
        assert!(position(&lines, "ATRV") < position(&lines, "ATSP0"));
        assert_eq!(requests(&lines)[0], "0100");
        assert_eq!(v["pin"], json!("written"));
        assert_eq!(bench.pin().map(|p| p.protocol), Some(3));
        // With no pin there, --unpin changes nothing.
        let other = Bench::new();
        let (v, code, _) = other.run_unpin(can_car(38_400), &Verb::Dtc);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["pin"], json!("written"));
    }

    /// A pin --unpin cannot remove ends the run before anything is sent: a
    /// run that went on would use it.
    #[test]
    fn an_unpin_that_fails_sends_nothing() {
        let bench = Bench::new();
        std::fs::create_dir(bench.0.join(pin::FILE)).unwrap();
        std::fs::write(bench.0.join(pin::FILE).join("x"), "x").unwrap();
        let car = can_car(38_400);
        let seen = car.seen();
        let plan = Plan {
            unpin: true,
            ..bench.plan(None)
        };
        let (v, code) = session(car, FT_X, &Verb::Dtc, &plan, fast(), Map::new());
        assert_eq!(code, EXIT_FAILED, "{v}");
        assert_eq!(v["error"], json!("unpin_failed"));
        assert!(v.get("unpinned").is_none(), "{v}");
        assert!(seen.lock().unwrap().lines.is_empty());
    }

    /// Without --link or a link in [obd]: exit 2, link_required, before the
    /// lock, the scan or the adapter. The section's own reason is named.
    #[test]
    fn no_link_is_exit_2_before_anything() {
        let dir = std::env::temp_dir().join(format!("sctl-obd-nolink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("state");
        for (section, off) in [
            ("", None),
            (
                "[obd]\n",
                Some(json!({"off": "config_invalid", "field": "link"})),
            ),
            (
                "[obd]\nlink = \"j1939\"\n",
                Some(json!({"off": "link_not_built", "field": null})),
            ),
        ] {
            let config = dir.join("sctl.toml");
            std::fs::write(
                &config,
                format!("[server]\nstate_dir = \"{}\"\n{section}", state.display()),
            )
            .unwrap();
            let options = Options {
                config: Some(config.display().to_string()),
                ..Options::default()
            };
            for verb in [Verb::Probe, Verb::Read(vec![0x0D]), Verb::Dtc] {
                let (v, code) = run(&verb, &options);
                assert_eq!(code, EXIT_USAGE, "{section}: {v}");
                assert_eq!(v["error"], json!("link_required"));
                assert_eq!(v.get("config").cloned(), off, "{section}");
                assert!(!state.join(LOCK_FILE).exists(), "the lock was taken");
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// --link and a section that declares another link (j1939, or a value
    /// the reader does not read) are two declarations that disagree: exit
    /// 2, link_conflict, naming both, before the lock, the scan or the
    /// adapter. Nothing reaches the search a j1962 run would start.
    #[test]
    fn a_link_the_section_does_not_declare_is_refused_before_anything() {
        let dir = std::env::temp_dir().join(format!("sctl-obd-conflict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("state");
        for (link, config) in [
            ("\"j1939\"", json!({"off": "link_not_built", "field": null})),
            (
                "\"auto\"",
                json!({"off": "config_invalid", "field": "link"}),
            ),
            ("1962", json!({"off": "config_invalid", "field": "link"})),
        ] {
            let path = dir.join("sctl.toml");
            std::fs::write(
                &path,
                format!(
                    "[server]\nstate_dir = \"{}\"\n[obd]\nlink = {link}\n",
                    state.display()
                ),
            )
            .unwrap();
            let options = Options {
                link: Some(Link::J1962),
                config: Some(path.display().to_string()),
                ..Options::default()
            };
            for verb in [Verb::Probe, Verb::Read(vec![0x0D]), Verb::Dtc] {
                let (v, code) = run(&verb, &options);
                assert_eq!(code, EXIT_USAGE, "{link}: {v}");
                assert_eq!(v["error"], json!("link_conflict"), "{link}");
                assert_eq!(v["link"], json!("j1962"));
                assert_eq!(v["config"], config, "{link}");
                assert!(!v.to_string().contains("auto"), "{v}");
                assert!(!state.join(LOCK_FILE).exists(), "the lock was taken");
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// --link stands alone, or with a section that declares the same link
    /// or none; the section's link stands alone.
    #[test]
    fn the_declared_link() {
        let section = |text: &str| -> toml::Value { toml::from_str(text).unwrap() };
        let same = section("link = \"j1962\"");
        let none = section("adapter = \"port:1-1.2\"");
        let other = section("link = \"j1939\"");
        let j1962 = Some(Link::J1962);
        assert_eq!(declared_link(j1962, None), Ok(Link::J1962));
        assert_eq!(declared_link(j1962, Some(&same)), Ok(Link::J1962));
        assert_eq!(declared_link(j1962, Some(&none)), Ok(Link::J1962));
        assert_eq!(declared_link(None, Some(&same)), Ok(Link::J1962));
        assert_eq!(
            declared_link(j1962, Some(&other)),
            Err(NoLink::Conflict(Link::J1962))
        );
        assert_eq!(declared_link(None, Some(&other)), Err(NoLink::Required));
        assert_eq!(declared_link(None, Some(&none)), Err(NoLink::Required));
        assert_eq!(declared_link(None, None), Err(NoLink::Required));
        // A section that is not a table declares nothing.
        assert_eq!(
            declared_link(j1962, Some(&toml::Value::Integer(5))),
            Ok(Link::J1962)
        );
    }

    /// The bridge takes the lock as every run does: a held lock refuses it,
    /// and it needs no link.
    #[test]
    fn a_held_lock_refuses_a_bridge() {
        let dir = std::env::temp_dir().join(format!("sctl-obd-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("state");
        let config = dir.join("sctl.toml");
        std::fs::write(
            &config,
            format!("[server]\nstate_dir = \"{}\"\n", state.display()),
        )
        .unwrap();
        let held = lock(&state).unwrap();
        let options = Options {
            config: Some(config.display().to_string()),
            ..Options::default()
        };
        let bridge = Verb::Bridge {
            connect: "127.0.0.1:9".into(),
        };
        let (v, code) = run(&bridge, &options);
        assert_eq!(code, EXIT_REFUSED, "{v}");
        assert_eq!(v["refused"], json!("held"));
        drop(held);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parse_link() {
        let (verb, options) = parse(&args(&["dtc", "--link", "j1962"])).unwrap();
        assert_eq!((verb, options.link), (Verb::Dtc, Some(Link::J1962)));
        assert_eq!(
            parse(&args(&["probe", "--link=j1962"])).unwrap().1.link,
            Some(Link::J1962)
        );
        assert_eq!(parse(&args(&["probe"])).unwrap().1.link, None);
        for bad in [
            &["probe", "--link", "j1939"][..],
            &["probe", "--link", "auto"],
            &["probe", "--link", "J1962"],
            &["probe", "--link"],
            &["bridge", "--connect", "h:1", "--link", "j1962"],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
        assert!(parse(&args(&["probe", "--link", "j1939"]))
            .unwrap_err()
            .contains("not built"));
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
        assert!(parse(&args(&["bridge", "--connect", "h:1", "--unpin"])).is_err());
    }

    #[test]
    fn parse_verbs_and_options() {
        assert_eq!(
            parse(&args(&["probe"])),
            Ok((Verb::Probe, Options::default()))
        );
        assert_eq!(parse(&args(&["dtc"])).unwrap().0, Verb::Dtc);
        assert!(parse(&args(&["dtc", "--unpin"])).unwrap().1.unpin);
        assert!(!parse(&args(&["dtc"])).unwrap().1.unpin);
        assert!(parse(&args(&["dtc", "--unpin=1"])).is_err());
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
