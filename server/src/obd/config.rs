//! `[obd]` (ADR-016 decision 2): what the section asks for, judged from the
//! raw table every build reads. Nothing in it is a config error: a section
//! the reader cannot use turns the reader off and says why, by a reason and
//! the field, never by its value.

/// The link a person declared (ADR-016 decision 4). There is no default and
/// no `auto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    /// A car's OBD-II port.
    J1962,
}

impl Link {
    pub fn name(self) -> &'static str {
        match self {
            Link::J1962 => "j1962",
        }
    }
}

/// Which adapter a run uses, by a name that holds when it is plugged in
/// again: never a usbfs device number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdapterKey {
    /// The chip's serial string (its iSerial, sysfs `serial`).
    Serial(String),
    /// The sysfs port path (`1-1.2`).
    Port(String),
}

/// A usable section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub link: Link,
    pub adapter: Option<AdapterKey>,
}

/// Why a section is not usable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Off {
    /// The field holds what the reader does not read (`obd` when the section
    /// is not a table).
    ConfigInvalid(&'static str),
    /// `link = "j1939"`: reserved, not built in this release.
    LinkNotBuilt,
}

impl Off {
    pub fn reason(self) -> &'static str {
        match self {
            Off::ConfigInvalid(_) => "config_invalid",
            Off::LinkNotBuilt => "link_not_built",
        }
    }

    /// The field, for `config_invalid`.
    pub fn field(self) -> Option<&'static str> {
        match self {
            Off::ConfigInvalid(field) => Some(field),
            Off::LinkNotBuilt => None,
        }
    }
}

/// The longest serial string `adapter` takes, in bytes.
pub const MAX_SERIAL: usize = 64;
/// The deepest port path `adapter` takes: a root port and six hubs.
const MAX_PORTS: usize = 7;

/// The reason a usable section reports: no monitor runs in this release,
/// so the reader reads only when a person runs `sctl obd`.
pub const USABLE: &str = "monitor_later";

/// A link by its name: `j1962`; `j1939` is not built.
pub fn parse_link(text: &str) -> Result<Link, Off> {
    match text {
        "j1962" => Ok(Link::J1962),
        "j1939" => Err(Off::LinkNotBuilt),
        _ => Err(Off::ConfigInvalid("link")),
    }
}

fn table(section: &toml::Value) -> Result<&toml::value::Table, Off> {
    section.as_table().ok_or(Off::ConfigInvalid("obd"))
}

/// Whether the section declares a link: a `link` key, whatever it holds.
pub fn declares_link(section: &toml::Value) -> bool {
    section.as_table().is_some_and(|t| t.contains_key("link"))
}

/// The section's `link`, which it must name.
pub fn link(section: &toml::Value) -> Result<Link, Off> {
    match table(section)?.get("link") {
        Some(toml::Value::String(text)) => parse_link(text),
        _ => Err(Off::ConfigInvalid("link")),
    }
}

/// Whether `text` is a sysfs port path: `<bus>-<port>[.<port>]...`, each a
/// number from 1 with no leading zero.
pub fn is_port_path(text: &str) -> bool {
    fn number(part: &str, max: u16) -> bool {
        !part.is_empty()
            && part.len() <= 3
            && !part.starts_with('0')
            && part.bytes().all(|b| b.is_ascii_digit())
            && part.parse::<u16>().is_ok_and(|n| n <= max)
    }
    let Some((bus, ports)) = text.split_once('-') else {
        return false;
    };
    let ports: Vec<&str> = ports.split('.').collect();
    number(bus, 999) && ports.len() <= MAX_PORTS && ports.iter().all(|p| number(p, 255))
}

/// An adapter key from its text: `serial:` then 1 to 64 bytes of printable
/// ASCII, or `port:` then a sysfs port path.
pub fn parse_adapter(text: &str) -> Option<AdapterKey> {
    if let Some(serial) = text.strip_prefix("serial:") {
        let ok = !serial.is_empty()
            && serial.len() <= MAX_SERIAL
            && serial.bytes().all(|b| (0x20..=0x7E).contains(&b));
        return ok.then(|| AdapterKey::Serial(serial.to_string()));
    }
    let port = text.strip_prefix("port:")?;
    is_port_path(port).then(|| AdapterKey::Port(port.to_string()))
}

/// The section's `adapter`, which it may leave out.
pub fn adapter(section: &toml::Value) -> Result<Option<AdapterKey>, Off> {
    match table(section)?.get("adapter") {
        None => Ok(None),
        Some(toml::Value::String(text)) => parse_adapter(text)
            .map(Some)
            .ok_or(Off::ConfigInvalid("adapter")),
        Some(_) => Err(Off::ConfigInvalid("adapter")),
    }
}

/// What the section asks for, or why it is off: the link first, then the
/// adapter. A key the reader does not know is ignored.
pub fn judge(section: &toml::Value) -> Result<Section, Off> {
    Ok(Section {
        link: link(section)?,
        adapter: adapter(section)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(text: &str) -> toml::Value {
        let config: toml::Value = toml::from_str(text).unwrap();
        config.get("obd").cloned().unwrap()
    }

    fn off(text: &str) -> (&'static str, Option<&'static str>) {
        let off = judge(&section(text)).unwrap_err();
        (off.reason(), off.field())
    }

    #[test]
    fn a_usable_section_names_its_link_and_maybe_its_adapter() {
        assert_eq!(
            judge(&section("[obd]\nlink = \"j1962\"\n")),
            Ok(Section {
                link: Link::J1962,
                adapter: None
            })
        );
        assert_eq!(
            judge(&section(
                "[obd]\nlink = \"j1962\"\nadapter = \"serial:FAKE0001\"\n"
            ))
            .unwrap()
            .adapter,
            Some(AdapterKey::Serial("FAKE0001".into()))
        );
        assert_eq!(
            judge(&section(
                "[obd]\nlink = \"j1962\"\nadapter = \"port:1-1.2\"\n"
            ))
            .unwrap()
            .adapter,
            Some(AdapterKey::Port("1-1.2".into()))
        );
        // A key the reader does not know is ignored.
        assert!(judge(&section(
            "[obd]\nlink = \"j1962\"\ncadence_secs = 5\n[obd.later]\nx = 1\n"
        ))
        .is_ok());
    }

    #[test]
    fn the_link_is_required_and_j1939_is_not_built() {
        assert_eq!(off("[obd]\nlink = \"j1939\"\n"), ("link_not_built", None));
        for text in [
            "[obd]\n",
            "[obd]\nadapter = \"port:1-1\"\n",
            "[obd]\nlink = \"auto\"\n",
            "[obd]\nlink = \"J1962\"\n",
            "[obd]\nlink = \"\"\n",
            "[obd]\nlink = 1962\n",
            "[obd]\nlink = [\"j1962\"]\n",
        ] {
            assert_eq!(off(text), ("config_invalid", Some("link")), "{text}");
        }
        // The link is judged first.
        assert_eq!(
            off("[obd]\nlink = \"x\"\nadapter = 6015\n"),
            ("config_invalid", Some("link"))
        );
    }

    #[test]
    fn each_refusal_of_the_adapter() {
        for value in [
            "6015",
            "true",
            "\"\"",
            "\"FAKE0001\"",
            "\"serial:\"",
            "\"SERIAL:A1\"",
            "\"usb:001/004\"",
            "\"port:\"",
            "\"port:1\"",
            "\"port:1-\"",
            "\"port:0-1\"",
            "\"port:01-1\"",
            "\"port:1-0\"",
            "\"port:1-1.\"",
            "\"port:1-1..2\"",
            "\"port:1-256\"",
            "\"port:1000-1\"",
            "\"port:1-1.2:1.0\"",
            "\"port:1-1.1.1.1.1.1.1.1\"",
            "\"port:usb1\"",
            "\"serial:tab\\there\"",
            "\"serial:caf\u{e9}\"",
        ] {
            assert_eq!(
                off(&format!("[obd]\nlink = \"j1962\"\nadapter = {value}\n")),
                ("config_invalid", Some("adapter")),
                "{value}"
            );
        }
        let long = "x".repeat(MAX_SERIAL + 1);
        assert_eq!(
            off(&format!(
                "[obd]\nlink = \"j1962\"\nadapter = \"serial:{long}\"\n"
            )),
            ("config_invalid", Some("adapter"))
        );
        let longest = "x".repeat(MAX_SERIAL);
        assert!(parse_adapter(&format!("serial:{longest}")).is_some());
        assert!(parse_adapter("serial:A B~1").is_some());
        assert!(parse_adapter("port:2-1.4.3").is_some());
        assert!(parse_adapter("port:1-1.1.1.1.1.1.1").is_some());
    }

    #[test]
    fn a_section_that_is_not_a_table_is_invalid() {
        let config: toml::Value = toml::from_str("obd = 5\n").unwrap();
        let off = judge(config.get("obd").unwrap()).unwrap_err();
        assert_eq!((off.reason(), off.field()), ("config_invalid", Some("obd")));
    }
}
