//! Configuration loading and defaults.
//!
//! Configuration is resolved in order of precedence (highest wins):
//!
//! 1. **Environment variables** — `SCTL_API_KEY`, `SCTL_LISTEN`,
//!    `SCTL_DEVICE_SERIAL`
//! 2. **Config file** — path via `--config <path>`, or `sctl.toml` in CWD
//! 3. **Compiled defaults** — see each field's default value below
//!
//! The TOML file mirrors the struct hierarchy:
//!
//! ```toml
//! [server]
//! listen = "0.0.0.0:1337"
//! max_sessions = 20
//! exec_timeout_ms = 30000
//! include_interface_addresses_in_info = true
//! max_batch_size = 20
//! max_file_size = 52428800  # 50 MB
//! journal_enabled = true
//! openwrt_persistent_logs = false
//! openwrt_persistent_log_size_kb = 128
//! max_concurrent_transfers = 4
//! transfer_chunk_size = 262144  # 256 KiB
//! transfer_max_file_size = 1073741824  # 1 GiB
//! transfer_stale_timeout_secs = 3600
//!
//! [auth]
//! api_key = "your-secret-key"
//!
//! [shell]
//! default_shell = "/bin/sh"
//! default_working_dir = "/"
//!
//! [device]
//! serial = "SCTL-0001-DEV-001"
//!
//! [logging]
//! level = "info"
//!
//! # Optional — omit entirely to disable tunnel
//! [tunnel]
//! relay = false                            # true = relay mode, false = client mode
//! tunnel_key = "shared-secret"             # device<->relay auth
//! url = "wss://relay.example.com/api/tunnel/register"  # client mode only
//! reconnect_delay_secs = 2                 # client mode, initial backoff
//! reconnect_max_delay_secs = 30            # client mode, max backoff
//! heartbeat_interval_secs = 5              # client mode, ping interval
//! bind_address = "wwan0"                   # client mode, interface name or IP
//! relay_route = "off"                      # client mode, "off", "follow_default" or "prefer"
//! relay_route_prefer = ["eth0", "usb0"]    # client mode, with relay_route = "prefer"
//!
//! # Optional — external comms plugin
//! [comms]
//! provider = "quectel-at"
//! library = "/usr/lib/sctl/comms/libsctl_comms_quectel.so"
//! device = "/dev/ttyUSB2"
//! ```

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Top-level configuration, deserialized from TOML.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub shell: ShellConfig,
    #[serde(default)]
    pub device: DeviceConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub supervisor: SupervisorConfig,
    /// Optional tunnel configuration for relay or client mode.
    pub tunnel: Option<TunnelConfig>,
    /// Optional external comms provider binding.
    pub comms: Option<CommsConfig>,
    /// Optional GPS/location configuration.
    pub gps: Option<GpsConfig>,
    /// Optional LTE/cellular signal monitoring.
    pub lte: Option<LteConfig>,
    /// Managed upgrades (`docs/upgrade.md`).
    #[serde(default)]
    pub upgrade: UpgradeConfig,
    /// `[obd]`, the vehicle reader (ADR-016 decision 2), kept as the raw
    /// value it is in every build: nothing in it can fail the load or add a
    /// `validate()` error, so a wrong value never stops the agent or its
    /// tunnel. [`Config::obd_off`] says what it asks for.
    #[serde(default)]
    pub obd: Option<toml::Value>,
}

/// `[upgrade]`: the box's own say over managed upgrades.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct UpgradeConfig {
    /// Refuse every upgrade request (`423`, reported as `held`). The file
    /// `/etc/sctl/upgrade-hold` does the same without a config edit.
    #[serde(default)]
    pub hold: bool,
    /// Extra release signing public keys (64 hex characters each) trusted
    /// beside the embedded ones: a bench or a lab signing its own builds.
    /// Never set in the fleet.
    #[serde(default)]
    pub trust_keys: Vec<String>,
}

/// External comms provider plugin.
///
/// Unknown keys are tolerated (no `deny_unknown_fields`): units provisioned in
/// the process-helper era carry a now-removed `[comms] command = "..."` key,
/// and rejecting it here would panic `Config::load` and take down the entire
/// management plane on a unit that is otherwise fine. Unknown keys are ignored.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CommsConfig {
    /// Provider name (e.g. `quectel-at`). `none` disables external comms.
    #[serde(default = "default_comms_provider")]
    pub provider: String,
    /// Shared library path implementing the C ABI.
    pub library: Option<String>,
    /// Optional provider device hint (for example `/dev/ttyUSB2`).
    pub device: Option<String>,
    /// Seconds to wait for provider startup/open.
    #[serde(default = "default_comms_startup_timeout")]
    pub startup_timeout_secs: u64,
    /// Seconds to wait for each provider request.
    #[serde(default = "default_comms_request_timeout")]
    pub request_timeout_secs: u64,
}

impl CommsConfig {
    #[must_use]
    pub fn effective_library(&self) -> String {
        self.library.clone().unwrap_or_else(|| {
            if self.provider == "quectel-at" {
                "/usr/lib/sctl/comms/libsctl_comms_quectel.so".to_string()
            } else {
                format!(
                    "/usr/lib/sctl/comms/libsctl_comms_{}.so",
                    self.provider.replace('-', "_")
                )
            }
        })
    }

    #[must_use]
    pub fn effective_device(&self, config: &Config) -> Option<String> {
        self.device
            .clone()
            .or_else(|| config.lte.as_ref().and_then(|c| c.device.clone()))
            .or_else(|| config.gps.as_ref().and_then(|c| c.device.clone()))
    }

    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.provider == "none"
    }
}

/// HTTP server and resource-limit settings.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerConfig {
    /// Socket address to bind (default `0.0.0.0:1337`).
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Maximum concurrent TCP connections (default 10). Enforced via tower `ConcurrencyLimitLayer`.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    /// Maximum concurrent WebSocket shell sessions (default 20).
    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,
    /// Default timeout for `POST /api/exec` in milliseconds (default 30 000).
    #[serde(default = "default_exec_timeout_ms")]
    pub exec_timeout_ms: u64,
    /// Whether `/api/info` should enumerate interface IP addresses on demand.
    /// Default `true`. Set `false` to keep interface names/state/MAC but skip
    /// request-path address discovery on fragile network stacks.
    #[serde(default = "default_include_interface_addresses_in_info")]
    pub include_interface_addresses_in_info: bool,
    /// Maximum commands per `POST /api/exec/batch` request (default 20).
    #[serde(default = "default_max_batch_size")]
    pub max_batch_size: usize,
    /// Maximum file size in bytes for `/api/files` read/write (default 50 MB).
    #[serde(default = "default_max_file_size")]
    pub max_file_size: usize,
    /// Maximum output entries kept per session buffer (default 1000).
    #[serde(default = "default_session_buffer_size")]
    pub session_buffer_size: usize,
    /// Directory for persistent data (journals, etc). Default `/var/lib/sctl`.
    #[serde(default = "default_data_dir")]
    pub data_dir: String,
    /// Directory for the few small files that must survive a reboot even
    /// where `data_dir` is tmpfs (RAM-booted units): the infra monitoring
    /// config, the infra credentials, the infra recovery counts, the TLS pin
    /// store and the upgrade state. Empty, the default, means `data_dir`.
    /// Env: `SCTL_STATE_DIR`.
    #[serde(default)]
    pub state_dir: String,
    /// Enable output journaling to disk (default true).
    #[serde(default = "default_journal_enabled")]
    pub journal_enabled: bool,
    /// On OpenWrt, configure logd to persist system logs to overlay. Default
    /// false to avoid flash wear and storage pressure on small embedded devices.
    #[serde(default)]
    pub openwrt_persistent_logs: bool,
    /// Persistent OpenWrt log size in KiB when `openwrt_persistent_logs` is true.
    #[serde(default = "default_openwrt_persistent_log_size_kb")]
    pub openwrt_persistent_log_size_kb: u32,
    /// Batch fsync interval in milliseconds (0 = every write). Default 5000.
    #[serde(default = "default_journal_fsync_interval_ms")]
    pub journal_fsync_interval_ms: u64,
    /// Auto-delete journals older than this many hours (default 72).
    #[serde(default = "default_journal_max_age_hours")]
    pub journal_max_age_hours: u64,
    /// Directory containing playbook markdown files (default `/etc/sctl/playbooks`).
    #[serde(default = "default_playbooks_dir")]
    pub playbooks_dir: String,
    /// Maximum entries in the in-memory activity log ring buffer (default 200).
    #[serde(default = "default_activity_log_max_entries")]
    pub activity_log_max_entries: usize,
    /// Maximum cached exec results kept in memory (default 100).
    #[serde(default = "default_exec_result_cache_size")]
    pub exec_result_cache_size: usize,
    /// Default terminal rows for PTY sessions (default 24).
    #[serde(default = "default_terminal_rows")]
    pub default_terminal_rows: u16,
    /// Default terminal columns for PTY sessions (default 80).
    #[serde(default = "default_terminal_cols")]
    pub default_terminal_cols: u16,
    /// Max concurrent gawdxfer transfers (default 4).
    #[serde(default = "default_max_concurrent_transfers")]
    pub max_concurrent_transfers: usize,
    /// Chunk size in bytes for gawdxfer (default 256 KiB).
    #[serde(default = "default_transfer_chunk_size")]
    pub transfer_chunk_size: u32,
    /// Max file size for gawdxfer transfers in bytes (default 1 GiB).
    #[serde(default = "default_transfer_max_file_size")]
    pub transfer_max_file_size: u64,
    /// Stale transfer timeout in seconds (default 3600).
    #[serde(default = "default_transfer_stale_timeout")]
    pub transfer_stale_timeout_secs: u64,
}

/// Supervisor settings for `sctl supervise`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SupervisorConfig {
    /// Maximum seconds between restart attempts (default 60).
    #[serde(default = "default_supervisor_max_backoff")]
    pub max_backoff: u64,
    /// Seconds of uptime before resetting backoff (default 60).
    #[serde(default = "default_supervisor_stable_threshold")]
    pub stable_threshold: u64,
}

/// Authentication settings.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuthConfig {
    /// Pre-shared Bearer token. Override with `SCTL_API_KEY` env var.
    /// Defaults to `"change-me"` which triggers a startup warning.
    #[serde(default = "default_api_key")]
    pub api_key: String,
}

/// Shell defaults used when requests don't specify overrides.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShellConfig {
    /// Shell binary for exec and sessions (default `/bin/sh`).
    #[serde(default = "default_shell")]
    pub default_shell: String,
    /// Working directory for exec and sessions (default `/`).
    #[serde(default = "default_working_dir")]
    pub default_working_dir: String,
}

/// Device identity, embedded in `/api/info` responses.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DeviceConfig {
    /// Unique device serial number. Override with `SCTL_DEVICE_SERIAL`.
    #[serde(default = "default_serial")]
    pub serial: String,
}

/// Logging configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LoggingConfig {
    /// Log level (default `info`). Overridden by `RUST_LOG` env var.
    /// Accepts `off`, `error`, `warn`, `info`, `debug`, or `trace`.
    /// Target-specific `RUST_LOG` directives are parsed for their most verbose
    /// level but are not target-filtered.
    #[serde(default = "default_log_level")]
    pub level: String,
}

/// Tunnel configuration — enables relay mode or client (outbound) mode.
///
/// - **Relay mode** (`relay = true`): this instance acts as a relay server.
///   Devices connect inbound, clients connect to `/d/{serial}/api/*`.
/// - **Client mode** (`url` is set): this instance connects outbound to a relay.
/// - If neither is set, tunnel is disabled (default behavior).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TunnelConfig {
    /// Run as a tunnel relay (default false).
    #[serde(default)]
    pub relay: bool,
    /// Shared secret for device<->relay authentication.
    pub tunnel_key: String,
    /// Relay URL for client mode (e.g. `wss://relay.example.com/api/tunnel/register`).
    pub url: Option<String>,
    /// Seconds between reconnect attempts (client mode, default 2).
    #[serde(default = "default_reconnect_delay")]
    pub reconnect_delay_secs: u64,
    /// Max seconds between reconnect attempts (client mode, default 30).
    #[serde(default = "default_reconnect_max_delay")]
    pub reconnect_max_delay_secs: u64,
    /// Seconds between heartbeat pings (client mode, default 5).
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval_secs: u64,
    /// Seconds before a device is considered dead if no heartbeat (relay mode, default 45).
    #[serde(default = "default_heartbeat_timeout")]
    pub heartbeat_timeout_secs: u64,
    /// Default proxy request timeout in seconds (relay mode, default 60).
    #[serde(default = "default_tunnel_proxy_timeout")]
    pub tunnel_proxy_timeout_secs: u64,
    /// Local address or interface name to bind outbound tunnel connections to
    /// (client mode). Forces traffic over a specific interface.
    /// Accepts either an IP (`"10.180.41.231"`) or interface name (`"wwan0"`).
    /// Interface names are resolved to their current IPv4 on each connect
    /// attempt, surviving DHCP/carrier IP changes across reboots.
    pub bind_address: Option<String>,
    /// Who keeps the host route to the relay (client mode, default `off`).
    /// With `follow_default`, sctl keeps one `/32` to the relay through the
    /// lowest-metric default route that reaches it; with `prefer`, through
    /// the first of `relay_route_prefer` that holds a default route and
    /// reaches it. Conflicts with `bind_address`.
    #[serde(default)]
    pub relay_route: RelayRouteMode,
    /// The uplinks to prefer for the relay route, in order, whatever their
    /// default routes' metrics (`relay_route = "prefer"` only). An uplink not
    /// listed is used only when no listed one holds a default route and
    /// reaches the relay, lowest metric first.
    #[serde(default)]
    pub relay_route_prefer: Vec<String>,
    /// Optional PEM file with additional root CA certificates for `wss://`
    /// tunnel client connections. Public webpki roots remain enabled.
    pub tls_ca_file: Option<String>,
    /// Optional lowercase or colon-separated SHA-256 pin for the relay leaf
    /// certificate DER. Checked after the normal rustls certificate validation
    /// and before device registration.
    pub tls_server_cert_sha256: Option<String>,
}

/// `[tunnel] relay_route`: who keeps the host route to the relay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayRouteMode {
    /// sctl leaves the route to the system (netifd, hotplugs, runbooks).
    #[default]
    Off,
    /// sctl keeps one host route to the relay through the lowest-metric
    /// default route that reaches it (`netwatch::owner`).
    FollowDefault,
    /// As `FollowDefault`, but the uplinks in `relay_route_prefer` come
    /// first, in that order, whatever their metrics.
    Prefer,
}

impl RelayRouteMode {
    /// The value as it is written in the config file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::FollowDefault => "follow_default",
            Self::Prefer => "prefer",
        }
    }
}

/// The longest interface name the kernel accepts (`IFNAMSIZ - 1`).
const MAX_IFNAME_LEN: usize = 15;

/// GPS/location configuration.
///
/// When present, sctl asks the active comms provider for location fixes and
/// exposes location data through `/api/gps` and the health endpoint.
///
/// ```toml
/// [gps]
/// # device is optional. sctl auto-detects the Quectel AT port via sysfs.
/// poll_interval_secs = 30
/// history_size = 100
/// auto_enable = true
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GpsConfig {
    /// Hint for the AT command serial device (e.g. `/dev/ttyUSB2`).
    ///
    /// Provider device hint. `[comms].device` takes precedence when set.
    #[serde(default)]
    pub device: Option<String>,
    /// Seconds between GPS polls (default 30).
    #[serde(default = "default_gps_poll_interval")]
    pub poll_interval_secs: u64,
    /// Maximum GPS fix history entries (default 100).
    #[serde(default = "default_gps_history_size")]
    pub history_size: usize,
    /// Auto-enable GNSS engine on startup (default true).
    #[serde(default = "default_gps_auto_enable")]
    pub auto_enable: bool,
}

/// LTE/cellular signal monitoring.
///
/// When present, sctl asks the active comms provider for cellular signal
/// quality and exposes the data through `/api/info` and `/api/lte`.
///
/// ```toml
/// [lte]
/// # device is optional. sctl auto-detects the Quectel AT port via sysfs.
/// poll_interval_secs = 60
/// watchdog = true
/// interface = "wwan0"
/// ```
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LteConfig {
    /// Hint for the AT command serial device (e.g. `/dev/ttyUSB2`).
    ///
    /// Provider device hint. `[comms].device` takes precedence when set.
    #[serde(default)]
    pub device: Option<String>,
    /// Seconds between LTE signal polls (default 60).
    #[serde(default = "default_lte_poll_interval")]
    pub poll_interval_secs: u64,
    /// Enable the LTE watchdog for autonomous modem recovery (default true).
    ///
    /// The watchdog only acts when the tunnel is down and grace has elapsed; it
    /// diagnoses the fault from kernel truth and picks the matching recovery.
    /// USB power-cycle stays opt-in behind `max_escalation_level >= 4`.
    #[serde(default = "default_lte_watchdog")]
    pub watchdog: bool,
    /// Network interface name for the LTE modem (default `wwan0`).
    #[serde(default = "default_lte_interface")]
    pub interface: String,
    /// URL for download speed test during band scan (optional).
    pub speed_test_url: Option<String>,
    /// URL for upload speed test during band scan (optional).
    /// E.g. `"http://speedtest.tele2.net/upload.php"` — server must accept POST data.
    pub speed_test_upload_url: Option<String>,
    /// Host to ping for internet reachability check before modem escalation.
    /// Default: relay host extracted from tunnel URL, or `8.8.8.8`.
    pub reachability_host: Option<String>,
    /// Custom command to restart the LTE interface (overrides auto-detection).
    /// E.g. `"ifdown wwan && sleep 2 && ifup wwan"`.
    pub interface_restart_cmd: Option<String>,
    /// Seconds the tunnel must be down before the watchdog takes any action (default 120).
    /// Higher values prevent interference during natural roaming handovers.
    #[serde(default = "default_watchdog_grace")]
    pub watchdog_grace_secs: u64,
    /// USB power-cycle is opt-in: the watchdog only deauthorizes/reauthorizes
    /// the modem's USB port when this is `>= 4`. Default `3`. Re-enumeration can
    /// shift the `ttyUSB*` minor and is not idempotent, so it stays the action
    /// of last resort. Manual `POST /api/lte/usb_cycle` ignores this.
    #[serde(default = "default_max_escalation_level")]
    pub max_escalation_level: u8,
    /// Evidence requirements that gate an automatic USB power-cycle even when
    /// `max_escalation_level >= 4`. Applies only to the auto path.
    #[serde(default)]
    pub usb_cycle_evidence: UsbCycleEvidence,
    /// Seconds of `NotRegistered` to tolerate before treating as actionable
    /// (default 180). Wider window survives natural roaming handovers without
    /// the watchdog interfering.
    #[serde(default = "default_notregistered_grace")]
    pub notregistered_grace_secs: u64,
}

/// Evidence gates for the automatic USB power-cycle path. Manual
/// `POST /api/lte/usb_cycle` ignores these. A USB cycle additionally requires
/// the modem to still be present in sysfs (so re-enumeration can actually
/// help — if it has vanished the watchdog declares `ModemGone` instead).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UsbCycleEvidence {
    /// Minimum sustained seconds of the qualifying symptom before USB cycle
    /// is allowed (default 600 = 10 minutes).
    #[serde(default = "default_evidence_sustained")]
    pub min_sustained_secs: u64,
}

impl Default for UsbCycleEvidence {
    fn default() -> Self {
        Self {
            min_sustained_secs: default_evidence_sustained(),
        }
    }
}

fn default_lte_poll_interval() -> u64 {
    60
}
fn default_lte_watchdog() -> bool {
    true
}
fn default_comms_provider() -> String {
    "quectel-at".to_string()
}
fn default_comms_startup_timeout() -> u64 {
    15
}
fn default_comms_request_timeout() -> u64 {
    20
}
fn default_lte_interface() -> String {
    "wwan0".to_string()
}
fn default_watchdog_grace() -> u64 {
    120
}
fn default_max_escalation_level() -> u8 {
    3
}
fn default_notregistered_grace() -> u64 {
    180
}
fn default_evidence_sustained() -> u64 {
    600
}

fn default_listen() -> String {
    "0.0.0.0:1337".to_string()
}
fn default_max_connections() -> usize {
    10
}
fn default_max_sessions() -> usize {
    20
}
fn default_exec_timeout_ms() -> u64 {
    30000
}
fn default_include_interface_addresses_in_info() -> bool {
    true
}
fn default_max_batch_size() -> usize {
    20
}
fn default_max_file_size() -> usize {
    50 * 1024 * 1024 // 50 MB
}
fn default_session_buffer_size() -> usize {
    1000
}
fn default_api_key() -> String {
    "change-me".to_string()
}
fn default_shell() -> String {
    "/bin/sh".to_string()
}
fn default_working_dir() -> String {
    "/".to_string()
}
fn default_serial() -> String {
    "SCTL-0000-DEV-001".to_string()
}
fn default_log_level() -> String {
    "info".to_string()
}
fn default_data_dir() -> String {
    "/var/lib/sctl".to_string()
}
fn default_journal_enabled() -> bool {
    true
}
fn default_openwrt_persistent_log_size_kb() -> u32 {
    128
}
fn default_journal_fsync_interval_ms() -> u64 {
    5000
}
fn default_journal_max_age_hours() -> u64 {
    72
}
fn default_activity_log_max_entries() -> usize {
    200
}
fn default_exec_result_cache_size() -> usize {
    100
}
fn default_terminal_rows() -> u16 {
    24
}
fn default_terminal_cols() -> u16 {
    80
}
fn default_playbooks_dir() -> String {
    "/etc/sctl/playbooks".to_string()
}
fn default_supervisor_max_backoff() -> u64 {
    60
}
fn default_supervisor_stable_threshold() -> u64 {
    60
}
fn default_max_concurrent_transfers() -> usize {
    4
}
fn default_transfer_chunk_size() -> u32 {
    256 * 1024 // 256 KiB
}
fn default_transfer_max_file_size() -> u64 {
    1024 * 1024 * 1024 // 1 GiB
}
fn default_transfer_stale_timeout() -> u64 {
    3600 // 1 hour
}
fn default_gps_poll_interval() -> u64 {
    30
}
fn default_gps_history_size() -> usize {
    100
}
fn default_gps_auto_enable() -> bool {
    true
}
fn default_reconnect_delay() -> u64 {
    2
}
fn default_reconnect_max_delay() -> u64 {
    30
}
fn default_heartbeat_interval() -> u64 {
    5
}
fn default_heartbeat_timeout() -> u64 {
    45
}
fn default_tunnel_proxy_timeout() -> u64 {
    60
}

impl ServerConfig {
    /// Where reboot-surviving state lives: `state_dir` when set, else
    /// `data_dir`. Callers that persist infra config, credentials or
    /// recovery counts, TLS pins or the upgrade state go through this, never
    /// through `data_dir` directly.
    pub fn state_dir(&self) -> &str {
        if self.state_dir.is_empty() {
            &self.data_dir
        } else {
            &self.state_dir
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            max_connections: default_max_connections(),
            max_sessions: default_max_sessions(),
            exec_timeout_ms: default_exec_timeout_ms(),
            include_interface_addresses_in_info: default_include_interface_addresses_in_info(),
            max_batch_size: default_max_batch_size(),
            max_file_size: default_max_file_size(),
            session_buffer_size: default_session_buffer_size(),
            data_dir: default_data_dir(),
            state_dir: String::new(),
            journal_enabled: default_journal_enabled(),
            openwrt_persistent_logs: false,
            openwrt_persistent_log_size_kb: default_openwrt_persistent_log_size_kb(),
            journal_fsync_interval_ms: default_journal_fsync_interval_ms(),
            journal_max_age_hours: default_journal_max_age_hours(),
            activity_log_max_entries: default_activity_log_max_entries(),
            exec_result_cache_size: default_exec_result_cache_size(),
            default_terminal_rows: default_terminal_rows(),
            default_terminal_cols: default_terminal_cols(),
            playbooks_dir: default_playbooks_dir(),
            max_concurrent_transfers: default_max_concurrent_transfers(),
            transfer_chunk_size: default_transfer_chunk_size(),
            transfer_max_file_size: default_transfer_max_file_size(),
            transfer_stale_timeout_secs: default_transfer_stale_timeout(),
        }
    }
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            max_backoff: default_supervisor_max_backoff(),
            stable_threshold: default_supervisor_stable_threshold(),
        }
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            api_key: default_api_key(),
        }
    }
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            default_shell: default_shell(),
            default_working_dir: default_working_dir(),
        }
    }
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            serial: default_serial(),
        }
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

impl Config {
    /// Validate configuration values after loading. Returns a list of errors.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();

        // Validate listen address parses as SocketAddr
        if self.server.listen.parse::<std::net::SocketAddr>().is_err() {
            errors.push(format!(
                "server.listen '{}' is not a valid socket address",
                self.server.listen
            ));
        }

        if !(1..=500).contains(&self.server.default_terminal_rows) {
            errors.push(format!(
                "server.default_terminal_rows {} out of range [1, 500]",
                self.server.default_terminal_rows
            ));
        }
        if !(1..=500).contains(&self.server.default_terminal_cols) {
            errors.push(format!(
                "server.default_terminal_cols {} out of range [1, 500]",
                self.server.default_terminal_cols
            ));
        }

        if self.server.max_sessions > 10_000 {
            errors.push(format!(
                "server.max_sessions {} exceeds limit of 10000",
                self.server.max_sessions
            ));
        }

        if self.server.max_file_size < 1024 {
            errors.push(format!(
                "server.max_file_size {} is too small (min 1024)",
                self.server.max_file_size
            ));
        }

        if self.server.transfer_chunk_size < 1024 {
            errors.push(format!(
                "server.transfer_chunk_size {} is too small (min 1024)",
                self.server.transfer_chunk_size
            ));
        }

        if self.server.max_concurrent_transfers < 1 {
            errors.push("server.max_concurrent_transfers must be >= 1".to_string());
        }

        if let Some(ref tc) = self.tunnel {
            if !tc.relay {
                if let Some(ref url) = tc.url {
                    if !url.starts_with("ws://") && !url.starts_with("wss://") {
                        errors.push(format!(
                            "tunnel.url '{url}' must start with ws:// or wss://"
                        ));
                    }
                    if url.starts_with("ws://")
                        && (tc.tls_ca_file.is_some() || tc.tls_server_cert_sha256.is_some())
                    {
                        errors.push("tunnel TLS options require a wss:// tunnel.url".to_string());
                    }
                }
            }
            if tc.relay_route != RelayRouteMode::Off && tc.bind_address.is_some() {
                errors.push(format!(
                    "tunnel.relay_route = \"{}\" conflicts with tunnel.bind_address: \
                     bind_address pins the tunnel to one interface, relay_route moves the \
                     relay's route between uplinks; set one or the other",
                    tc.relay_route.as_str()
                ));
            }
            if tc.relay_route == RelayRouteMode::Prefer {
                if tc.relay_route_prefer.is_empty() {
                    errors.push(
                        "tunnel.relay_route = \"prefer\" needs tunnel.relay_route_prefer: the \
                         interfaces to prefer, in order, such as [\"eth0\", \"usb0\"]"
                            .to_string(),
                    );
                }
                for (i, name) in tc.relay_route_prefer.iter().enumerate() {
                    if name.is_empty()
                        || name.len() > MAX_IFNAME_LEN
                        || name.chars().any(char::is_whitespace)
                    {
                        errors.push(format!(
                            "tunnel.relay_route_prefer[{i}] '{name}' is not an interface name \
                             (1 to {MAX_IFNAME_LEN} bytes, no whitespace)"
                        ));
                    }
                    if tc.relay_route_prefer[..i].contains(name) {
                        errors.push(format!(
                            "tunnel.relay_route_prefer lists '{name}' more than once"
                        ));
                    }
                }
            } else if !tc.relay_route_prefer.is_empty() {
                errors.push(
                    "tunnel.relay_route_prefer needs tunnel.relay_route = \"prefer\"".to_string(),
                );
            }
            if tc.relay && tc.tunnel_key.len() < 8 {
                errors.push(format!(
                    "tunnel.tunnel_key length {} is too short (min 8)",
                    tc.tunnel_key.len()
                ));
            }
        }

        if (self.gps.is_some() || self.lte.is_some())
            && self.comms.as_ref().is_none_or(CommsConfig::is_disabled)
        {
            errors.push(
                "[gps] or [lte] requires an enabled [comms] plugin configuration".to_string(),
            );
        }

        if let Err(e) = crate::upgrade::keys::trusted(&self.upgrade.trust_keys) {
            errors.push(e);
        }

        errors
    }

    /// Load configuration with the precedence chain: env vars > file > defaults.
    ///
    /// If `path` is `Some`, reads that file (panics on failure). Otherwise looks
    /// for `sctl.toml` in the current directory, falling back to compiled defaults.
    pub fn load(path: Option<&str>) -> Self {
        let mut config = if let Some(p) = path {
            let content = std::fs::read_to_string(p)
                .unwrap_or_else(|e| panic!("Failed to read config file {p}: {e}"));
            toml::from_str(&content)
                .unwrap_or_else(|e| panic!("Failed to parse config file {p}: {e}"))
        } else if Path::new("sctl.toml").exists() {
            let content = std::fs::read_to_string("sctl.toml").expect("Failed to read sctl.toml");
            toml::from_str(&content).expect("Failed to parse sctl.toml")
        } else {
            Config {
                server: ServerConfig::default(),
                auth: AuthConfig::default(),
                shell: ShellConfig::default(),
                device: DeviceConfig::default(),
                logging: LoggingConfig::default(),
                supervisor: SupervisorConfig::default(),
                tunnel: None,
                comms: None,
                gps: None,
                lte: None,
                upgrade: UpgradeConfig::default(),
                obd: None,
            }
        };

        config.apply_env();
        config
    }

    /// Environment variable overrides, which win over the file.
    fn apply_env(&mut self) {
        if let Ok(key) = std::env::var("SCTL_API_KEY") {
            self.auth.api_key = key;
        }
        if let Ok(listen) = std::env::var("SCTL_LISTEN") {
            self.server.listen = listen;
        }
        if let Ok(serial) = std::env::var("SCTL_DEVICE_SERIAL") {
            self.device.serial = serial;
        }
        if let Ok(dir) = std::env::var("SCTL_DATA_DIR") {
            self.server.data_dir = dir;
        }
        if let Ok(dir) = std::env::var("SCTL_STATE_DIR") {
            self.server.state_dir = dir;
        }
        if let Ok(dir) = std::env::var("SCTL_PLAYBOOKS_DIR") {
            self.server.playbooks_dir = dir;
        }
    }

    /// Parse a config's text as `load` does, the environment's overrides
    /// applied, or None when it is not one: never a panic, and nothing of
    /// the text is quoted. `sctl net` reads the agent's config this way
    /// (ADR-012); an empty text is the compiled defaults.
    pub fn from_toml(text: &str) -> Option<Self> {
        let mut config: Self = toml::from_str(text).ok()?;
        config.apply_env();
        Some(config)
    }

    /// The file `load(path)` reads, as an absolute path: `path`, else
    /// `sctl.toml` in the working directory when it exists, else none (the
    /// compiled defaults).
    pub fn file_for(path: Option<&str>) -> Option<std::path::PathBuf> {
        let file = match path {
            Some(p) => Path::new(p).to_path_buf(),
            None if Path::new("sctl.toml").exists() => Path::new("sctl.toml").to_path_buf(),
            None => return None,
        };
        Some(std::path::absolute(&file).unwrap_or(file))
    }

    /// The state of `[obd]` (ADR-016 decision 2), for `GET /api/info` and
    /// the start's log: the reason the reader is off and, for
    /// `config_invalid`, the field. `not_built` in a build without the
    /// reader; `monitor_later` for a usable section, which no monitor reads
    /// in this release. None when the section is absent. Never an error.
    pub fn obd_off(&self) -> Option<(&'static str, Option<&'static str>)> {
        let section = self.obd.as_ref()?;
        #[cfg(feature = "obd")]
        let off = match crate::obd::config::judge(section) {
            Ok(_) => (crate::obd::config::USABLE, None),
            Err(off) => (off.reason(), off.field()),
        };
        #[cfg(not(feature = "obd"))]
        let off = {
            let _ = section;
            ("not_built", None)
        };
        Some(off)
    }

    /// Effective external comms provider. Hardware-backed GPS/LTE configs must
    /// declare `[comms]`; relay/VPS/server-only installs omit it.
    #[must_use]
    pub fn effective_comms_config(&self) -> Option<CommsConfig> {
        if let Some(ref comms) = self.comms {
            if comms.is_disabled() {
                return None;
            }
            return Some(comms.clone());
        }
        None
    }

    /// Effective client heartbeat interval after applying safety clamps.
    ///
    /// On LTE/CGNAT paths, outbound idle periods much above ~15s are prone to
    /// being culled by the network path long before the logical tunnel timeout.
    /// Clamp only in client mode so a stale device config cannot silently
    /// disable keepalives and fall into a ws_close/reconnect loop.
    pub fn effective_client_heartbeat_interval_secs(&self) -> u64 {
        self.tunnel
            .as_ref()
            .filter(|tc| !tc.relay)
            .map_or(default_heartbeat_interval(), |tc| {
                tc.heartbeat_interval_secs.clamp(1, 15)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_text_parses_without_a_panic_or_none() {
        let defaults = Config::from_toml("").expect("an empty text is the defaults");
        assert!(defaults.lte.is_none());
        let with_lte = Config::from_toml("[lte]\ninterface = \"qmimux0\"\n").expect("a config");
        assert_eq!(with_lte.lte.unwrap().interface, "qmimux0");
        assert!(
            Config::from_toml("{\"devices\": {}}").is_none(),
            "JSON is not one"
        );
        assert!(Config::from_toml("[lte\n").is_none());
        assert!(Config::from_toml("[lte]\ninterface = 7\n").is_none());
    }

    /// `[obd]` never stops the agent (ADR-016 decision 2): any value in it
    /// parses, adds no `validate()` error, and only says why the reader is
    /// off. No section, no state.
    #[test]
    fn an_obd_section_never_fails_the_config() {
        let sections = [
            "[obd]\nlink = \"j1962\"\n",
            "[obd]\nlink = \"j1962\"\nadapter = \"port:1-1.2\"\n",
            "[obd]\nlink = \"j1962\"\nadapter = 6015\n",
            "[obd]\nlink = \"j1939\"\n",
            "[obd]\n",
            "[obd]\nlink = [1, 2]\nunknown = { x = 1 }\n",
            "obd = 5\n",
        ];
        for text in sections {
            let config = Config::from_toml(text).expect(text);
            assert!(config.obd.is_some(), "{text}");
            assert!(config.validate().is_empty(), "{text}");
            let off = config.obd_off().expect(text);
            #[cfg(not(feature = "obd"))]
            assert_eq!(off, ("not_built", None), "{text}");
            #[cfg(feature = "obd")]
            assert_ne!(off.0, "not_built", "{text}");
        }
        let none = Config::from_toml("").unwrap();
        assert!(none.obd.is_none());
        assert_eq!(none.obd_off(), None);
    }

    /// In the reader's build: the reasons a section is off, and the one a
    /// usable section reports.
    #[cfg(feature = "obd")]
    #[test]
    fn the_reader_s_build_judges_the_section() {
        let off = |text: &str| Config::from_toml(text).unwrap().obd_off().unwrap();
        assert_eq!(
            off("[obd]\nlink = \"j1962\"\nadapter = 6015\n"),
            ("config_invalid", Some("adapter"))
        );
        assert_eq!(off("[obd]\nlink = \"j1962\"\n"), ("monitor_later", None));
        assert_eq!(off("[obd]\nlink = \"j1939\"\n"), ("link_not_built", None));
        assert_eq!(off("[obd]\n"), ("config_invalid", Some("link")));
        assert_eq!(off("obd = 5\n"), ("config_invalid", Some("obd")));
    }

    #[test]
    fn the_file_load_reads_is_named_absolute() {
        let given = Config::file_for(Some("/etc/sctl/sctl.toml")).unwrap();
        assert_eq!(given, std::path::Path::new("/etc/sctl/sctl.toml"));
        let relative = Config::file_for(Some("conf/sctl.toml")).unwrap();
        assert!(relative.is_absolute(), "{}", relative.display());
        assert!(relative.ends_with("conf/sctl.toml"));
    }

    fn client(extra: &str) -> Config {
        toml::from_str(&format!(
            "[tunnel]\ntunnel_key = \"k\"\nurl = \"wss://relay.example.com/api/tunnel/register\"\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn relay_route_defaults_to_off() {
        let config = client("");
        assert_eq!(config.tunnel.unwrap().relay_route, RelayRouteMode::Off);
    }

    #[test]
    fn relay_route_follow_default_is_valid_alone() {
        let config = client("relay_route = \"follow_default\"");
        assert_eq!(
            config.tunnel.as_ref().unwrap().relay_route,
            RelayRouteMode::FollowDefault
        );
        assert!(config.validate().is_empty(), "{:?}", config.validate());
    }

    #[test]
    fn relay_route_with_bind_address_is_refused_and_names_the_mode() {
        let config = client("relay_route = \"follow_default\"\nbind_address = \"wwan0\"");
        let errors = config.validate();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("relay_route = \"follow_default\""));
        assert!(errors[0].contains("bind_address"));

        let prefer = client(
            "relay_route = \"prefer\"\nrelay_route_prefer = [\"eth0\"]\nbind_address = \"eth0\"",
        );
        let errors = prefer.validate();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("relay_route = \"prefer\""), "{errors:?}");
        assert!(errors[0].contains("bind_address"));
    }

    #[test]
    fn bind_address_alone_and_explicit_off_stay_valid() {
        assert!(client("bind_address = \"wwan0\"").validate().is_empty());
        let off = client("relay_route = \"off\"\nbind_address = \"wwan0\"");
        assert!(off.validate().is_empty());
    }

    #[test]
    fn an_unknown_relay_route_value_does_not_parse() {
        let err = toml::from_str::<Config>(
            "[tunnel]\ntunnel_key = \"k\"\nrelay_route = \"follow_wire\"\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("follow_default"), "{err}");
        assert!(err.to_string().contains("prefer"), "{err}");
    }

    #[test]
    fn relay_route_prefer_lists_the_uplinks_in_order() {
        let config = client("relay_route = \"prefer\"\nrelay_route_prefer = [\"eth0\", \"usb0\"]");
        let tc = config.tunnel.as_ref().unwrap();
        assert_eq!(tc.relay_route, RelayRouteMode::Prefer);
        assert_eq!(tc.relay_route_prefer, ["eth0", "usb0"]);
        assert!(config.validate().is_empty(), "{:?}", config.validate());
        assert!(client("").tunnel.unwrap().relay_route_prefer.is_empty());
    }

    #[test]
    fn prefer_needs_a_non_empty_list() {
        for extra in [
            "relay_route = \"prefer\"",
            "relay_route = \"prefer\"\nrelay_route_prefer = []",
        ] {
            let errors = client(extra).validate();
            assert_eq!(errors.len(), 1, "{extra}: {errors:?}");
            assert!(
                errors[0].contains("needs tunnel.relay_route_prefer"),
                "{errors:?}"
            );
        }
    }

    #[test]
    fn the_list_holds_distinct_interface_names() {
        let errors = client("relay_route = \"prefer\"\nrelay_route_prefer = [\"eth0\", \"eth0\"]")
            .validate();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("'eth0' more than once"), "{errors:?}");

        for bad in [
            "\"\"",
            "\"eth 0\"",
            "\"an-interface-name-too-long\"",
            "\"eth0\\n\"",
        ] {
            let errors = client(&format!(
                "relay_route = \"prefer\"\nrelay_route_prefer = [{bad}]"
            ))
            .validate();
            assert_eq!(errors.len(), 1, "{bad}: {errors:?}");
            assert!(
                errors[0].contains("is not an interface name"),
                "{bad}: {errors:?}"
            );
        }
        // Fifteen bytes is the longest name the kernel takes.
        assert!(
            client("relay_route = \"prefer\"\nrelay_route_prefer = [\"abcdefghijklmno\"]")
                .validate()
                .is_empty()
        );
    }

    #[test]
    fn the_list_without_prefer_is_refused() {
        for mode in [
            "",
            "relay_route = \"off\"\n",
            "relay_route = \"follow_default\"\n",
        ] {
            let errors = client(&format!("{mode}relay_route_prefer = [\"eth0\"]")).validate();
            assert_eq!(errors.len(), 1, "{mode:?}: {errors:?}");
            assert_eq!(
                errors[0],
                "tunnel.relay_route_prefer needs tunnel.relay_route = \"prefer\""
            );
        }
    }
}
