//! Before any request, the bus is identified (ADR-016 decision 5), and a
//! bus error ends the run (decision 6).
//!
//! [`identify`] takes ADR-016 decision 5's steps in order, after the
//! adapter's own setup and before the first request of the vehicle: the
//! declared link; the voltage at the port, read with `ATRV` (adapter-local);
//! the remembered protocol when the pin names this adapter, `ATSPn` only
//! when `ATDPN` does not read it set by hand (another, or found
//! automatically as a search leaves it); with no usable pin, `ATSP0` once.
//! [`Bus`] carries every request of the run after it, and ends the run at
//! a bus error.

use serde_json::Value;

use super::config::Link;
use super::elm::{Elm, ElmError, Garbled};
use super::ftdi::Transport;
use super::guard::{At, Command, Protocol};
use super::pids::{self, VinError};
use super::pin::Pin;

/// Above this, the port is not a car's: a 24 V vehicle is not served on
/// `j1962`.
pub const UNSUPPORTED_ABOVE_V: f64 = 18.0;
/// Below this, no vehicle powers the port.
pub const NO_POWER_BELOW_V: f64 = 6.0;

/// The bus a run may speak on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Identified {
    /// The voltage `ATRV` read.
    pub volts: f64,
    /// The pin named this adapter, and the adapter runs its protocol: the
    /// run's first request of the vehicle is the VIN (`0902`).
    pub pinned: bool,
    /// The protocol `ATSPn` set, when `ATDPN` did not read the pin's set by
    /// hand.
    pub set: Option<Protocol>,
}

/// Why nothing is sent to the vehicle.
#[derive(Clone, Debug, PartialEq)]
pub enum Refused {
    /// Above [`UNSUPPORTED_ABOVE_V`]: not a car's port (exit 3).
    UnsupportedVehicle { volts: f64 },
    /// Below [`NO_POWER_BELOW_V`] (exit 1).
    NoVehiclePower { volts: f64 },
    /// `ATRV` answered no voltage: the bus is not identified (exit 1).
    VoltageUnread(ElmError),
    /// `ATSPn` or `ATSP0` was not taken.
    Setup(At, ElmError),
}

/// The pin, when it names this adapter's serial string: an adapter with
/// none matches only a pin with none.
pub fn usable_pin<'a>(pin: Option<&'a Pin>, adapter_serial: Option<&str>) -> Option<&'a Pin> {
    pin.filter(|p| p.adapter_serial.as_deref() == adapter_serial && p.protocol().is_some())
}

/// `ATRV` as a number of volts: digits and one point, then `V`. Anything
/// else is not a voltage.
fn volts_of(text: &str) -> Option<f64> {
    let number = text.trim().trim_end_matches(['V', 'v']).trim();
    let shaped = !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && number.bytes().filter(|b| *b == b'.').count() <= 1;
    shaped.then(|| number.parse().ok()).flatten()
}

fn voltage<T: Transport>(elm: &mut Elm<T>) -> Result<f64, Refused> {
    let lines = elm.at(At::Voltage).map_err(Refused::VoltageUnread)?;
    lines
        .first()
        .and_then(|text| volts_of(text))
        .ok_or(Refused::VoltageUnread(ElmError::Garbled(
            Garbled::UnparsedLine,
        )))
}

/// Send an AT command that answers `OK`.
fn taken<T: Transport>(elm: &mut Elm<T>, at: At) -> Result<(), Refused> {
    let lines = elm.at(at).map_err(|e| Refused::Setup(at, e))?;
    if lines.iter().any(|l| l.eq_ignore_ascii_case("OK")) {
        Ok(())
    } else {
        Err(Refused::Setup(at, ElmError::Garbled(Garbled::OtherAnswer)))
    }
}

/// ADR-016 decision 5's steps, in order, before any request of the vehicle.
pub fn identify<T: Transport>(
    elm: &mut Elm<T>,
    link: Link,
    pin: Option<&Pin>,
    adapter_serial: Option<&str>,
) -> Result<Identified, Refused> {
    // 1. The declared link: `j1962` is the one this release builds.
    let Link::J1962 = link;
    // 2. The voltage at the port, adapter-local: nothing reaches the
    //    vehicle. Above 18 V no search and no request; below 6 V neither.
    let volts = voltage(elm)?;
    if volts > UNSUPPORTED_ABOVE_V {
        return Err(Refused::UnsupportedVehicle { volts });
    }
    if volts < NO_POWER_BELOW_V {
        return Err(Refused::NoVehiclePower { volts });
    }
    // 3. A passive check for a J1939 bus is not in this release.
    // 4. The remembered protocol, when the pin names this adapter. Only the
    //    pin's protocol set by hand matches: an automatic one (`A`) would
    //    search again on a failure, transmitting on every protocol it tries.
    if let Some(protocol) = usable_pin(pin, adapter_serial).and_then(Pin::protocol) {
        let reads = elm
            .at(At::ProtocolNumber)
            .ok()
            .and_then(|lines| lines.first().and_then(|l| pids::dpn(l)));
        let matches =
            matches!(reads, Some((false, digit)) if Protocol::from_digit(digit) == Some(protocol));
        let set = if matches {
            None
        } else {
            taken(elm, At::ProtocolSet(protocol))?;
            Some(protocol)
        };
        return Ok(Identified {
            volts,
            pinned: true,
            set,
        });
    }
    // With no usable pin, the search, once, only after steps 1 and 2.
    taken(elm, At::ProtocolAuto)?;
    Ok(Identified {
        volts,
        pinned: false,
        set: None,
    })
}

/// Why a run ended at a bus error (ADR-016 decision 6). Nothing more is
/// sent in it, and the pin stays: a fresh search transmits on more
/// protocols than the pin does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// After the vehicle answered in this run: the bus is not the one the
    /// run identified. Terminal: the next request is a person's next run.
    BusMismatch(ElmError),
    /// Before any answer: a sleeping car's bus may answer a request so.
    NoCarAnswer(ElmError),
}

impl Stop {
    pub fn code(&self) -> &'static str {
        match self {
            Stop::BusMismatch(_) => "bus_mismatch",
            Stop::NoCarAnswer(_) => "no_car_answer",
        }
    }

    pub fn error(&self) -> &ElmError {
        match self {
            Stop::BusMismatch(e) | Stop::NoCarAnswer(e) => e,
        }
    }
}

/// The run's requests of the vehicle. The bus is known awake once one of
/// them was answered; a bus error after that is [`Stop::BusMismatch`],
/// before it [`Stop::NoCarAnswer`]. An answer holding a bus error word is
/// that bus error whatever else it holds ([`super::elm::messages`]), so it
/// is no answer: data that came with it does not make the bus known awake.
pub struct Bus<'a, T: Transport> {
    pub elm: &'a mut Elm<T>,
    answered: bool,
}

impl<'a, T: Transport> Bus<'a, T> {
    pub fn new(elm: &'a mut Elm<T>) -> Self {
        Self {
            elm,
            answered: false,
        }
    }

    /// Whether the vehicle has answered a request in this run.
    pub fn answered(&self) -> bool {
        self.answered
    }

    /// One request: its messages, or what came in their place; a bus error
    /// ends the run.
    pub fn request(&mut self, command: &Command) -> Result<Result<Vec<Vec<u8>>, ElmError>, Stop> {
        match self.elm.request(command) {
            Ok(messages) => {
                self.answered = true;
                Ok(Ok(messages))
            }
            Err(e) if e.is_bus_error() => Err(if self.answered {
                Stop::BusMismatch(e)
            } else {
                Stop::NoCarAnswer(e)
            }),
            Err(e) => Ok(Err(e)),
        }
    }

    /// `0902`: the VIN, what the answer held in its place, or what came.
    pub fn vin(&mut self) -> Result<VinAnswer, Stop> {
        Ok(self.request(&Command::vin())?.map(|m| pids::vin(&m)))
    }

    /// `0900`: whether the vehicle offers `0902`, by its bitmap. `None`
    /// when no bitmap came: then nothing says.
    pub fn offers_vin(&mut self) -> Result<Option<bool>, Stop> {
        let Ok(messages) = self.request(&Command::info_pids())? else {
            return Ok(None);
        };
        let bitmaps: Vec<&[u8]> = messages
            .iter()
            .filter(|m| m.len() >= 6 && m[0] == 0x49 && m[1] == 0x00)
            .map(|m| &m[2..6])
            .collect();
        if bitmaps.is_empty() {
            return Ok(None);
        }
        Ok(Some(bitmaps.iter().any(|bitmap| {
            pids::supported(0x00, bitmap).contains(&0x02)
        })))
    }
}

/// An answer to `0902`.
pub type VinAnswer = Result<Result<String, VinError>, ElmError>;

/// What a pinned run's first answer says of its pin. Only a VIN read whole
/// is evidence of which vehicle answered: nothing else drops a pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VinCheck {
    /// The pin's vehicle: the run goes on.
    Same,
    /// A VIN read whole that is not the pin's, or one where the pin holds
    /// none: the pin is dropped and the run ends `vin_changed`.
    Changed,
    /// No answer (`NO DATA` against a pinned VIN included): nothing to
    /// compare. The run ends `no_car_answer`, and the pin stays.
    Unread,
    /// An answer holding no VIN the agent can read whole: a message or a
    /// frame of it lost, or a refusal. Nothing to compare: the run ends
    /// `vin_unread`, and the pin stays.
    Unreadable,
}

/// Whether a `0902` answer is how a vehicle that does not offer it
/// answers: `NO DATA`, or an answer with no `49 02` in it.
pub fn no_vin_offered(answer: &VinAnswer) -> bool {
    matches!(answer, Ok(Err(VinError::Absent)) | Err(ElmError::NoData))
}

/// Compare a pinned run's `0902` answer with the pin's VIN. A vehicle that
/// does not offer `0902` matches only a pin with none, and a VIN read whole
/// matches only its own.
pub fn check_vin(pinned: Option<&str>, answer: &VinAnswer) -> VinCheck {
    match (answer, pinned) {
        (Ok(Ok(vin)), Some(pinned)) if vin == pinned => VinCheck::Same,
        (Ok(Ok(_)), _) => VinCheck::Changed,
        (answer, None) if no_vin_offered(answer) => VinCheck::Same,
        (Ok(Err(_)) | Err(ElmError::Garbled(_)), _) => VinCheck::Unreadable,
        (Err(_), _) => VinCheck::Unread,
    }
}

/// The VIN a new pin holds: `Some(Some(vin))` for a VIN read whole;
/// `Some(None)` for a vehicle that answered none and whose `0900` bitmap
/// does not offer `02` (`offers`); `None` when the answers do not say, and
/// nothing is pinned.
pub fn vin_to_pin(answer: &VinAnswer, offers: Option<bool>) -> Option<Option<String>> {
    match (answer, offers) {
        (Ok(Ok(vin)), _) => Some(Some(vin.clone())),
        (answer, Some(false)) if no_vin_offered(answer) => Some(None),
        _ => None,
    }
}

/// The voltage as the answer carries it.
pub fn volts_json(volts: f64) -> Value {
    serde_json::json!({"value": volts, "unit": "V"})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_voltage_is_digits_and_a_point() {
        assert_eq!(volts_of("12.6V"), Some(12.6));
        assert_eq!(volts_of(" 24.4 V "), Some(24.4));
        assert_eq!(volts_of("3.1v"), Some(3.1));
        assert_eq!(volts_of("12"), Some(12.0));
        for bad in [
            "", "V", "NaN", "inf", "-12.6V", "1e3V", "12.6.1V", "?", "12,6V",
        ] {
            assert_eq!(volts_of(bad), None, "{bad:?}");
        }
    }

    /// Only a VIN read whole compares: another drops the pin, and every
    /// answer short of one (lost messages, a lost frame, a refusal) keeps
    /// it. A vehicle with no VIN matches only a pin with none.
    #[test]
    fn a_pinned_vin_is_the_same_vehicle_another_or_unread() {
        let vin = || Ok(Ok("0FTEST0VEH0000001".to_string()));
        let other = || Ok(Ok("0FTEST0VEH0000002".to_string()));
        let absent: VinAnswer = Ok(Err(VinError::Absent));
        let invalid: VinAnswer = Ok(Err(VinError::Invalid { length: 13 }));
        let garbled: VinAnswer = Err(ElmError::Garbled(Garbled::MissingFrame));
        let no_data: VinAnswer = Err(ElmError::NoData);
        let pinned = Some("0FTEST0VEH0000001");
        assert_eq!(check_vin(pinned, &vin()), VinCheck::Same);
        assert_eq!(check_vin(pinned, &other()), VinCheck::Changed);
        assert_eq!(check_vin(None, &vin()), VinCheck::Changed);
        for short in [&absent, &invalid, &garbled] {
            assert_eq!(check_vin(pinned, short), VinCheck::Unreadable, "{short:?}");
        }
        assert_eq!(check_vin(pinned, &no_data), VinCheck::Unread);
        assert_eq!(
            check_vin(pinned, &Err(ElmError::UnableToConnect)),
            VinCheck::Unread
        );
        assert_eq!(check_vin(None, &absent), VinCheck::Same);
        assert_eq!(check_vin(None, &no_data), VinCheck::Same);
        assert_eq!(check_vin(None, &invalid), VinCheck::Unreadable);
        assert_eq!(check_vin(None, &garbled), VinCheck::Unreadable);
        assert_eq!(
            check_vin(None, &Err(ElmError::UnableToConnect)),
            VinCheck::Unread
        );
    }

    /// A pin holds a VIN read whole, or none when the vehicle's 0900 bitmap
    /// says it does not offer 02; anything else pins nothing.
    #[test]
    fn a_pin_s_vin_is_read_whole_or_offered_by_none() {
        let vin: VinAnswer = Ok(Ok("0FTEST0VEH0000001".to_string()));
        let absent: VinAnswer = Ok(Err(VinError::Absent));
        let invalid: VinAnswer = Ok(Err(VinError::Invalid { length: 13 }));
        let no_data: VinAnswer = Err(ElmError::NoData);
        for offers in [None, Some(true), Some(false)] {
            assert_eq!(
                vin_to_pin(&vin, offers),
                Some(Some("0FTEST0VEH0000001".to_string()))
            );
            assert_eq!(vin_to_pin(&invalid, offers), None, "{offers:?}");
            assert_eq!(vin_to_pin(&Err(ElmError::Stopped), offers), None);
        }
        for answer in [&absent, &no_data] {
            assert_eq!(vin_to_pin(answer, Some(false)), Some(None));
            assert_eq!(vin_to_pin(answer, Some(true)), None);
            assert_eq!(vin_to_pin(answer, None), None);
        }
    }
}
