//! # sctl
//!
//! Remote shell control service for Linux devices.
//!
//! sctl exposes HTTP and WebSocket APIs on port 1337 that allow an AI agent
//! (or any authenticated client) to execute commands, manage interactive shell
//! sessions, read/write files, and query device status — all protected by a
//! pre-shared API key.
//!
//! ## Subcommands
//!
//! - `sctl serve` (default) — run the HTTP/WS server
//! - `sctl supervise` — run as supervisor: starts server and restarts on crash

mod sctlin_proxy;
mod supervisor;

use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::Instant;

use sctl::gawdxfer::manager::TransferManager;
use sctl::gawdxfer::types::TransferConfig;

use axum::{
    middleware,
    routing::{delete, get, post},
    Extension, Router,
};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::{info, warn, Level};
use tracing_subscriber::filter::LevelFilter;

use sctl::{
    activity::ActivityLog,
    auth::ApiKey,
    comms,
    config::{Config, RelayRouteMode},
    file_access, infra, lte_watchdog, netwatch, routes, sessions,
    sessions::SessionManager,
    state::{AppState, TunnelStats},
    supervise::{self, spawn_supervised, supervise_spawned},
    tunnel, ws, ExecResultsCache,
};

use sctl::VERSION;

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Serve {
        config: Option<String>,
        skip_lock: bool,
    },
    Supervise {
        config: Option<String>,
    },
    /// `sctl upgrade <version>`: what `POST /api/upgrade` does, from a shell.
    Upgrade {
        config: Option<String>,
        version: String,
        manifest_url: Option<String>,
        allow_downgrade: bool,
        mirror_base: Option<String>,
    },
    /// `sctl upgrade-apply --stage <dir>`: the detached helper.
    UpgradeApply {
        stage: String,
    },
    /// `sctl restart-apply --dir <dir>`: the detached helper of a restart
    /// on request (ADR-014).
    RestartApply {
        dir: String,
    },
    /// `sctl net <tool> ...`: the network tools for runbooks (ADR-006).
    Net {
        args: Vec<String>,
    },
    /// `sctl obd <verb> ...`: a vehicle's OBD-II through a USB adapter
    /// (ADR-015), in a build with the `obd` feature only (ADR-016).
    #[cfg(feature = "obd")]
    Obd {
        args: Vec<String>,
    },
    /// `sctl target`: the compile target.
    PrintTarget,
    /// `sctl install-info`: `install.json` with defaults applied.
    InstallInfo {
        config: Option<String>,
    },
    PrintHelp(&'static str),
    PrintVersion,
}

#[tokio::main]
async fn main() {
    let command = match parse_cli(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}\n\n{}", main_help());
            std::process::exit(2);
        }
    };

    match command {
        Command::Supervise { config } => {
            run_supervisor_mode(config.as_deref()).await;
        }
        Command::Serve { config, skip_lock } => {
            run_server(config.as_deref(), skip_lock).await;
        }
        Command::Upgrade {
            config,
            version,
            manifest_url,
            allow_downgrade,
            mirror_base,
        } => {
            let code = run_upgrade_cli(
                config.as_deref(),
                version,
                manifest_url,
                allow_downgrade,
                mirror_base,
            )
            .await;
            std::process::exit(code);
        }
        Command::UpgradeApply { stage } => {
            std::process::exit(sctl::upgrade::apply::main(&stage));
        }
        Command::RestartApply { dir } => {
            std::process::exit(sctl::upgrade::restart_apply::main(&dir));
        }
        Command::Net { args } => {
            std::process::exit(sctl::net_tools::main(args).await);
        }
        #[cfg(feature = "obd")]
        Command::Obd { args } => {
            std::process::exit(sctl::obd::main(&args));
        }
        Command::PrintTarget => {
            println!("{}", sctl::upgrade::TARGET);
        }
        Command::InstallInfo { config } => {
            let config = Config::load(config.as_deref());
            match load_install_info() {
                (Some(info), _) => {
                    let mut report = info.report(&config.server.listen);
                    // The name the agent made for its tools at start, as it
                    // stands: read here, never written.
                    match sctl::upgrade::cli_name::reported(&info) {
                        Ok(cli) => report["cli"] = serde_json::json!(cli.display().to_string()),
                        Err(why) => eprintln!("no cli: {why}"),
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                }
                (None, Some(error)) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
                (None, None) => {
                    eprintln!(
                        "no {}: this device was installed before 0.6.7",
                        install_json_path().display()
                    );
                    std::process::exit(1);
                }
            }
        }
        Command::PrintHelp(help) => {
            println!("{help}");
        }
        Command::PrintVersion => {
            println!("sctl {VERSION}");
        }
    }
}

/// Where `install.json` is: `SCTL_INSTALL_JSON` for a bench, else the default.
fn install_json_path() -> std::path::PathBuf {
    std::env::var("SCTL_INSTALL_JSON").map_or_else(
        |_| std::path::PathBuf::from(sctl::upgrade::install::DEFAULT_PATH),
        std::path::PathBuf::from,
    )
}

/// `(info, error)`: the file parsed, or why it could not be (absent is
/// neither).
fn load_install_info() -> (Option<sctl::upgrade::install::InstallInfo>, Option<String>) {
    match sctl::upgrade::install::InstallInfo::load(&install_json_path(), sctl::upgrade::TARGET) {
        Ok(info) => (info, None),
        Err(e) => (None, Some(e)),
    }
}

/// `sctl upgrade`: stage and hand off the way the route does, then wait for
/// the helper's outcome so the shell sees it. Exit 0 on `ok`, 1 otherwise.
async fn run_upgrade_cli(
    config_path: Option<&str>,
    version: String,
    manifest_url: Option<String>,
    allow_downgrade: bool,
    mirror_base: Option<String>,
) -> i32 {
    use sctl::upgrade::state::{Handle, Outcome, Phase, UpgradeState};
    let config = Config::load(config_path);
    init_logging(&std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string()));
    let (install, install_error) = load_install_info();
    if let Some(e) = install_error {
        eprintln!("{e}");
        return 1;
    }
    let trust_keys = match sctl::upgrade::keys::trusted(&config.upgrade.trust_keys) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut ctx = sctl::upgrade::stage::Context {
        state_dir: config.server.state_dir().to_string(),
        listen: config.server.listen.clone(),
        install,
        tunnel: config.tunnel.clone(),
        trust_keys,
        config_path: config_path.map(ToString::to_string),
        hold: config.upgrade.hold,
        hold_file: std::path::PathBuf::from(sctl::upgrade::install::HOLD_PATH),
        running_version: VERSION.to_string(),
        // Another process: the agent's recovery runs are not in reach here.
        recovery_runs: None,
        // Read below, once nothing refuses the request.
        instance: None,
    };
    let req = sctl::upgrade::stage::Request {
        version: version.clone(),
        request_id: Some(format!("cli-{}", std::process::id())),
        manifest_url,
        not_before: None,
        not_after: None,
        allow_downgrade,
        mirror_base,
    };
    if let Err(refusal) = sctl::upgrade::stage::refuse_early(&ctx, &req) {
        eprintln!("refused: {refusal}");
        return 1;
    }
    // A restart on request is the agent's, another process: its helper's
    // lock on disk says it is at work (ADR-014). One at a time.
    if let Some(restart) = sctl::upgrade::restart::helper_at_work(&ctx.state_dir) {
        eprintln!(
            "refused: a restart is in flight (request {}): its helper is at work. Ask again when it has ended.",
            restart.request_id.as_deref().unwrap_or("with no id")
        );
        return 1;
    }
    let handle = Arc::new(Handle::open(&ctx.state_dir));
    if handle.current().in_flight() {
        eprintln!("an upgrade is in flight: {:?}", handle.current());
        return 1;
    }
    // The process the helper's restart is to replace is the agent, not
    // this one: its instance as its health gives it now, read off the
    // runtime (a blocking read, at most 5 s). None when it does not answer.
    if let Some(install) = ctx.install.clone() {
        let listen = ctx.listen.clone();
        ctx.instance = tokio::task::spawn_blocking(move || {
            sctl::upgrade::stage::agent_instance(&install, &listen)
        })
        .await
        .ok()
        .flatten();
    }
    handle.set(UpgradeState::staging(
        req.request_id.clone(),
        VERSION,
        &version,
    ));
    sctl::upgrade::stage::run(ctx, req, handle.clone()).await;
    let state = handle.current();
    if state.phase == Phase::Done {
        eprintln!(
            "not applied: {:?}: {}",
            state.reason,
            state.detail.unwrap_or_default()
        );
        return 1;
    }
    eprintln!("handed off to the helper; waiting for its outcome (the service restarts now)");
    // The helper writes the state file; watch it the way the server does.
    let path = handle.path().to_path_buf();
    let watched = tokio::time::timeout(std::time::Duration::from_secs(500), async {
        loop {
            if let Some(state) = sctl::upgrade::state::load(&path) {
                if state.phase == Phase::Done {
                    return state;
                }
            }
            // A file written by another process: no channel wakes us, so a
            // short sleep between reads is the only clock here, on a CLI.
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    })
    .await;
    let Ok(state) = watched else {
        eprintln!("no outcome after 500s; see the stage log");
        return 1;
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&state).unwrap_or_default()
    );
    i32::from(state.outcome != Some(Outcome::Ok))
}

fn parse_cli<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let mut args: Vec<String> = args.into_iter().collect();
    if args.is_empty() {
        return Ok(Command::Serve {
            config: None,
            skip_lock: false,
        });
    }

    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            if args.len() == 1 {
                return Ok(Command::PrintHelp(main_help()));
            }
            match args[1].as_str() {
                "serve" => Ok(Command::PrintHelp(serve_help())),
                "supervise" => Ok(Command::PrintHelp(supervise_help())),
                "upgrade" => Ok(Command::PrintHelp(upgrade_help())),
                "net" => Ok(Command::PrintHelp(sctl::net_tools::help())),
                #[cfg(feature = "obd")]
                "obd" => Ok(Command::PrintHelp(sctl::obd::help())),
                other => Err(format!("unknown help topic '{other}'")),
            }
        }
        "-V" | "--version" => Ok(Command::PrintVersion),
        "serve" => {
            args.remove(0);
            parse_serve_args(args)
        }
        "supervise" => {
            args.remove(0);
            parse_supervise_args(args)
        }
        "upgrade" => {
            args.remove(0);
            parse_upgrade_args(args)
        }
        "net" => {
            args.remove(0);
            Ok(Command::Net { args })
        }
        #[cfg(feature = "obd")]
        "obd" => {
            args.remove(0);
            Ok(Command::Obd { args })
        }
        "upgrade-apply" => {
            args.remove(0);
            let mut stage = None;
            let mut iter = args.into_iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--stage" => stage = Some(next_arg(&mut iter, "--stage")?),
                    other if other.starts_with("--stage=") => {
                        stage = Some(other["--stage=".len()..].to_string());
                    }
                    other => return Err(format!("unknown upgrade-apply argument '{other}'")),
                }
            }
            stage
                .map(|stage| Command::UpgradeApply { stage })
                .ok_or_else(|| "upgrade-apply needs --stage <dir>".to_string())
        }
        "restart-apply" => {
            args.remove(0);
            let mut dir = None;
            let mut iter = args.into_iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--dir" => dir = Some(next_arg(&mut iter, "--dir")?),
                    other if other.starts_with("--dir=") => {
                        dir = Some(other["--dir=".len()..].to_string());
                    }
                    other => return Err(format!("unknown restart-apply argument '{other}'")),
                }
            }
            dir.map(|dir| Command::RestartApply { dir })
                .ok_or_else(|| "restart-apply needs --dir <dir>".to_string())
        }
        "target" => Ok(Command::PrintTarget),
        "install-info" => {
            args.remove(0);
            let mut config = None;
            let mut iter = args.into_iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--config" => config = Some(next_arg(&mut iter, "--config")?),
                    other if other.starts_with("--config=") => {
                        config = Some(other["--config=".len()..].to_string());
                    }
                    other => return Err(format!("unknown install-info argument '{other}'")),
                }
            }
            Ok(Command::InstallInfo { config })
        }
        _ => parse_serve_args(args),
    }
}

fn parse_upgrade_args(args: Vec<String>) -> Result<Command, String> {
    let mut config = None;
    let mut version = None;
    let mut manifest_url = None;
    let mut allow_downgrade = false;
    let mut mirror_base = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::PrintHelp(upgrade_help())),
            "--config" => config = Some(next_arg(&mut iter, "--config")?),
            "--manifest" => manifest_url = Some(next_arg(&mut iter, "--manifest")?),
            "--mirror" => mirror_base = Some(next_arg(&mut iter, "--mirror")?),
            "--allow-downgrade" => allow_downgrade = true,
            other if other.starts_with("--config=") => {
                config = Some(other["--config=".len()..].to_string());
            }
            other if other.starts_with("--manifest=") => {
                manifest_url = Some(other["--manifest=".len()..].to_string());
            }
            other if other.starts_with("--mirror=") => {
                mirror_base = Some(other["--mirror=".len()..].to_string());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown upgrade argument '{other}'"))
            }
            other if version.is_none() => version = Some(other.to_string()),
            other => return Err(format!("unexpected upgrade argument '{other}'")),
        }
    }
    let version = version.ok_or_else(|| "upgrade needs a version".to_string())?;
    Ok(Command::Upgrade {
        config,
        version,
        manifest_url,
        allow_downgrade,
        mirror_base,
    })
}

fn upgrade_help() -> &'static str {
    "Upgrade this agent to a signed release its relay serves (docs/upgrade.md)\n\n\
Usage: sctl upgrade <VERSION> [OPTIONS]\n\n\
Options:\n      --config <PATH>     Path to TOML config file\n      --manifest <URL>    release.json to use instead of the relay's\n      --mirror <URL>      Where a ramboot device's boot fetcher gets the files\n      --allow-downgrade   Accept a version below the running one\n  -h, --help              Print help\n\n\
Related:\n  sctl target          Print the compile target\n  sctl install-info    Print install.json with defaults applied\n  sctl upgrade-apply --stage <DIR>   The detached helper (never run by hand)\n  sctl restart-apply --dir <DIR>     The detached helper of a restart on request (never run by hand)"
}

fn parse_serve_args(args: Vec<String>) -> Result<Command, String> {
    let mut config = None;
    let mut skip_lock = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::PrintHelp(serve_help())),
            "--config" => config = Some(next_arg(&mut iter, "--config")?),
            "--skip-lock" => skip_lock = true,
            other if other.starts_with("--config=") => {
                config = Some(other["--config=".len()..].to_string());
            }
            other => return Err(format!("unknown serve argument '{other}'")),
        }
    }
    Ok(Command::Serve { config, skip_lock })
}

fn parse_supervise_args(args: Vec<String>) -> Result<Command, String> {
    let mut config = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::PrintHelp(supervise_help())),
            "--config" => config = Some(next_arg(&mut iter, "--config")?),
            other if other.starts_with("--config=") => {
                config = Some(other["--config=".len()..].to_string());
            }
            other => return Err(format!("unknown supervise argument '{other}'")),
        }
    }
    Ok(Command::Supervise { config })
}

fn next_arg<I>(iter: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

/// The `obd` line of the command list, in a build with the reader only
/// (ADR-016 decision 1).
#[cfg(feature = "obd")]
macro_rules! obd_help_line {
    () => {
        "  obd        Read a vehicle's OBD-II through a USB adapter (see `help obd`)\n"
    };
}
#[cfg(not(feature = "obd"))]
macro_rules! obd_help_line {
    () => {
        ""
    };
}

fn main_help() -> &'static str {
    concat!(
        "Remote shell control service for Linux devices\n\n\
Usage: sctl [COMMAND] [OPTIONS]\n\n\
Commands:\n  serve      Run the HTTP/WS server (default when no subcommand is given)\n  supervise  Start and monitor the server process\n  upgrade    Upgrade this agent to a signed release (see `help upgrade`)\n  net        Network tools for runbooks: snmp, http, tcp (see `help net`)\n",
        obd_help_line!(),
        "  help       Print this message or the help for a command\n\n\
Options:\n  -h, --help     Print help\n  -V, --version  Print version"
    )
}

fn serve_help() -> &'static str {
    "Run the HTTP/WS server\n\n\
Usage: sctl serve [OPTIONS]\n       sctl [OPTIONS]\n\n\
Options:\n      --config <PATH>  Path to TOML config file\n  -h, --help           Print help"
}

fn supervise_help() -> &'static str {
    "Start and monitor the server process\n\n\
Usage: sctl supervise [OPTIONS]\n\n\
Options:\n      --config <PATH>  Path to TOML config file\n  -h, --help           Print help"
}

fn parse_log_level(value: &str) -> LevelFilter {
    value
        .split(',')
        .filter_map(|directive| {
            let level = directive
                .rsplit_once('=')
                .map_or(directive, |(_, level)| level)
                .trim();
            match level.to_ascii_lowercase().as_str() {
                "off" => Some(LevelFilter::OFF),
                "error" => Some(LevelFilter::ERROR),
                "warn" | "warning" => Some(LevelFilter::WARN),
                "info" => Some(LevelFilter::INFO),
                "debug" => Some(LevelFilter::DEBUG),
                "trace" => Some(LevelFilter::TRACE),
                _ => Level::from_str(level).ok().map(LevelFilter::from_level),
            }
        })
        .max_by_key(|level| match *level {
            LevelFilter::OFF => 0,
            LevelFilter::ERROR => 1,
            LevelFilter::WARN => 2,
            LevelFilter::INFO => 3,
            LevelFilter::DEBUG => 4,
            LevelFilter::TRACE => 5,
        })
        .unwrap_or(LevelFilter::INFO)
}

fn init_logging(level: &str) {
    tracing_subscriber::fmt()
        .with_max_level(parse_log_level(level))
        .init();
}

/// Install a panic hook that persists a panic marker to disk for post-mortem.
///
/// Writes `<data_dir>/last_panic.log` with the timestamp, thread name, and the
/// panic message + location (no full backtrace). Keeps the default tracing
/// output (so logread still shows it).
fn install_panic_hook(data_dir: &str) {
    use std::time::{SystemTime, UNIX_EPOCH};

    let log_path = std::path::Path::new(data_dir).join("last_panic.log");
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        let payload = format!("panic at unix={ts}\nthread={thread_name}\n{info}\n");
        // Best-effort — never panic inside the panic hook.
        let _ = std::fs::write(&log_path, &payload);
        prev(info);
    }));
}

/// Acquire exclusive process lock. Returns the held file (must not be dropped).
/// Retries 3 times with 1s delay to handle the race between old process dying
/// and new process starting (e.g. during upgrades). Exits with code 99 if still locked.
#[cfg(unix)]
fn acquire_process_lock(data_dir: &str) -> std::fs::File {
    use std::os::unix::io::AsRawFd;

    let lock_path = format!("{data_dir}/sctl.lock");
    let f = std::fs::File::create(&lock_path).unwrap_or_else(|e| {
        eprintln!("Failed to create lock file {lock_path}: {e}");
        std::process::exit(1);
    });
    for attempt in 0..3 {
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return f;
        }
        if attempt < 2 {
            eprintln!(
                "Lock held by another instance, retrying in 1s ({}/3)",
                attempt + 1
            );
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    eprintln!("Another sctl instance is already running (lock: {lock_path})");
    std::process::exit(99);
}

async fn run_supervisor_mode(config_path: Option<&str>) -> ! {
    let config = Config::load(config_path);

    let log_filter = std::env::var("RUST_LOG").unwrap_or_else(|_| config.logging.level.clone());
    init_logging(&log_filter);

    // Acquire lock at supervisor level — prevents two supervisors from running
    #[cfg(unix)]
    let _lock = acquire_process_lock(&config.server.data_dir);

    info!("sctl supervisor starting");
    supervisor::run_supervisor(config_path, &config.supervisor).await
}

async fn run_server(config_path: Option<&str>, skip_lock: bool) {
    let config = Config::load(config_path);

    let log_filter = std::env::var("RUST_LOG").unwrap_or_else(|_| config.logging.level.clone());
    init_logging(&log_filter);

    // Install panic hook early so panics in any spawned subsystem leave a
    // persisted marker on disk for post-mortem.
    install_panic_hook(&config.server.data_dir);

    // Honor safe-mode flag if the supervisor wrote one (crash-loop). When set
    // we skip every optional subsystem (modem, GPS, LTE, watchdog, infra) and
    // keep only the management plane (HTTP + tunnel + sessions) live so an
    // operator can reach the box, inspect logs, and clear the flag.
    let safe_mode_flag_path = std::path::Path::new(&config.server.data_dir).join("safe_mode.flag");
    // One judgment for boot and the routes: anything at the flag's name is
    // the flag, a link to nothing and a directory included.
    let safe_mode_active = routes::safe_mode::active(std::path::Path::new(&config.server.data_dir));
    if safe_mode_active {
        warn!(
            "==== SAFE MODE ACTIVE ==== modem/GPS/LTE/watchdog/infra subsystems will be skipped. \
             Flag: {} — clear via DELETE /api/safe_mode/flag (auth required).",
            safe_mode_flag_path.display()
        );
    }

    // Validate config before proceeding
    let validation_errors = config.validate();
    if !validation_errors.is_empty() {
        for err in &validation_errors {
            tracing::error!("Config error: {err}");
        }
        std::process::exit(1);
    }

    // The net tools' guard (ADR-012): the Infra checks read the LTE bearer
    // this config names, and every command the agent runs gets the config's
    // path as SCTL_AGENT_CONFIG, so its `sctl net` reads the same.
    sctl::net_tools::declare_agent(&config, Config::file_for(config_path));

    // `[obd]` never stops the agent (ADR-016 decision 2): a section the
    // reader cannot use is this one line, its reason and its field, never a
    // value of it. `GET /api/info` answers the same in its `obd` group.
    if let Some((off, field)) = config.obd_off() {
        if off != "monitor_later" {
            warn!(
                off,
                field = field.unwrap_or("none"),
                "[obd] is set and the vehicle reader is off"
            );
        }
    }

    // Acquire exclusive lock — prevents dual instances (e.g. upgrade race, cron watchdog).
    // Skipped when launched by supervisor (which holds its own lock).
    #[cfg(unix)]
    let _lock = if skip_lock {
        None
    } else {
        Some(acquire_process_lock(&config.server.data_dir))
    };

    info!("sctl v{} starting", VERSION);
    info!("Device serial: {}", config.device.serial);
    info!("Listening on {}", config.server.listen);

    // Best-effort OpenWrt logd setup. Disabled by default on small flash devices.
    sctl::platform::openwrt::ensure_persistent_logs(
        config.server.openwrt_persistent_logs,
        config.server.openwrt_persistent_log_size_kb,
    )
    .await;

    if let Some(tc) = &config.tunnel {
        if !tc.relay && tc.heartbeat_interval_secs > 15 {
            warn!(
                configured_secs = tc.heartbeat_interval_secs,
                effective_secs = config.effective_client_heartbeat_interval_secs(),
                "Tunnel client heartbeat interval too high for LTE/CGNAT; clamping to safe keepalive interval"
            );
        }
    }

    if config.auth.api_key == "change-me" {
        warn!("Using default API key — set SCTL_API_KEY or update config");
    }

    let journal_enabled = config.server.journal_enabled;
    let data_dir = config.server.data_dir.clone();
    let journal_max_age_hours = config.server.journal_max_age_hours;

    let session_manager = if journal_enabled {
        info!("Journaling enabled, data_dir: {data_dir}");
        SessionManager::with_journal(
            config.server.max_sessions,
            config.server.session_buffer_size,
            &data_dir,
        )
    } else {
        SessionManager::new(
            config.server.max_sessions,
            config.server.session_buffer_size,
        )
    };

    // Recover archived sessions from journal and clean up orphans
    if journal_enabled {
        // Kill any shell processes orphaned by a previous crash
        sessions::journal::kill_orphaned_processes(Path::new(&data_dir)).await;
        // Reload output history from journals
        session_manager
            .recover_from_journal(Path::new(&data_dir))
            .await;
        // Delete stale journal files
        sessions::journal::cleanup_old_journals(Path::new(&data_dir), journal_max_age_hours).await;
    }

    let (session_events, _) = broadcast::channel(256);
    let activity_log = Arc::new(ActivityLog::new(
        config.server.activity_log_max_entries,
        session_events.clone(),
    ));

    let exec_results_cache = Arc::new(ExecResultsCache::new(config.server.exec_result_cache_size));

    // How this box is installed: the file gate needs its rollback set.
    let (install, install_error) = load_install_info();
    if let Some(e) = &install_error {
        warn!("upgrade: {e}; this device cannot upgrade itself until install.json is fixed");
    }
    match &install {
        Some(i) => info!(
            layout = i.layout.as_str(),
            target = sctl::upgrade::TARGET,
            "Install layout"
        ),
        None if install_error.is_none() => info!(
            "No {}: installed before 0.6.7, upgrades by hand only",
            install_json_path().display()
        ),
        None => {}
    }

    // The name the agent's tools run by on every layout, `/usr/bin/sctl`
    // (TRD-9 3.6): made now if it is not already right, so `/api/health`
    // can name it as `cli`.
    let cli = sctl::upgrade::cli_name::at_start(install.as_ref(), install_error.as_deref());

    // The one gate before a file's content is read (ADR-011), for the file
    // routes and every transfer.
    let file_gate = Arc::new(file_access::Gate::for_agent(
        &config,
        config_path,
        install.as_ref(),
    ));

    let transfer_config = TransferConfig::new(
        config.server.max_concurrent_transfers,
        config.server.transfer_chunk_size,
        config.server.transfer_max_file_size,
        config.server.transfer_stale_timeout_secs,
    );
    let transfer_manager = Arc::new(TransferManager::new(
        transfer_config,
        session_events.clone(),
        activity_log.clone(),
        file_gate.clone(),
    ));

    if let Some(gc) = config.gps.as_ref() {
        info!("GPS tracking enabled (poll: {}s)", gc.poll_interval_secs);
    }
    if let Some(lc) = config.lte.as_ref() {
        info!(
            "LTE monitoring enabled (poll: {}s, interface: {})",
            lc.poll_interval_secs, lc.interface
        );
    }

    // Tunnel event persistence: load previous events from disk
    let events_path = std::path::Path::new(&data_dir).join("tunnel_events.json");
    let mut tun_stats = TunnelStats::new();
    tun_stats.events = tokio::sync::Mutex::new(TunnelStats::load_events(&events_path));
    tun_stats.events_path = Some(events_path);

    // When this agent started, unix ms: the `boot` of `net.state` and of
    // the Infra digest, so a reader tells a restart from either.
    let boot_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    // ─── Infra monitoring state ───────────────────────────────────
    // The digest the fleet reads on every poll (ADR-010): it knows the
    // agent started in safe mode, whatever the flag file says later.
    let infra_digest = Arc::new(infra::Digest::new(boot_unix_ms, safe_mode_active));
    let infra_state = {
        // Reboot-surviving state (infra config, credentials, recovery
        // counts, TLS pins) lives in `state_dir`, which on a RAM-booted unit
        // is the flash overlay while `data_dir` is tmpfs. Owner-only: it
        // holds credentials.
        let state_dir = config.server.state_dir().to_string();
        if let Err(e) = create_private_dir(&state_dir) {
            warn!("Could not create state dir {state_dir}: {e}");
        }
        let mut is = infra::InfraState::with_digest(&state_dir, infra_digest.clone());
        is.load_config();
        is.load_credentials();
        // Each target's recovery count, and any run the agent did not see
        // end, logged now with its outcome unknown (ADR-010 decision 9).
        is.load_recoveries();
        // The http_api profiles reach the pin store through this; set once.
        let _ = infra::profiles::peplink::DATA_DIR.set(state_dir);
        Arc::new(tokio::sync::Mutex::new(is))
    };

    // ─── Kernel network events (every mode but relay) ─────────────
    let (net_publisher, net_rx) = if config.tunnel.as_ref().is_some_and(|tc| tc.relay) {
        (None, None)
    } else {
        let (tx, rx) = netwatch::channel();
        (Some(Arc::new(tx)), Some(rx))
    };
    // The relay route owner's shared side, in tunnel client mode.
    let relay_route = config
        .tunnel
        .as_ref()
        .filter(|tc| tc.url.is_some() && !tc.relay)
        .map(|tc| {
            Arc::new(netwatch::owner::RelayRoute::new(
                tc.relay_route,
                tc.relay_route_prefer.clone(),
            ))
        });

    // Where its last upgrade stands.
    let upgrade = Arc::new(sctl::upgrade::state::Handle::open(
        config.server.state_dir(),
    ));
    // The helper's lock is looked for in the stage the upgrade route names
    // (on `ramboot`, under the boot cache), where the helper takes it. On
    // `ramboot` the stage of a settled upgrade is removed once no helper
    // holds that lock: here at start, or by the watcher once the helper
    // wrote its outcome and let go.
    let helper_working = sctl::upgrade::watch::reconcile(
        &upgrade,
        install.as_ref(),
        config.server.state_dir(),
        VERSION,
    );
    if helper_working {
        tokio::spawn(sctl::upgrade::watch::watch_until_done(
            upgrade.clone(),
            install.clone(),
            config.server.state_dir().to_string(),
        ));
    }

    // Where its last restart on request stands (ADR-014): settled as this
    // process reads it, and watched while its helper still works.
    let instance: Arc<str> = sctl::upgrade::restart::new_instance().into();
    let restart = Arc::new(sctl::upgrade::restart::Handle::open(
        config.server.state_dir(),
    ));
    let restart_helper_working = sctl::upgrade::restart::reconcile(
        &restart,
        &sctl::upgrade::restart::Process {
            instance: &instance,
            boot: boot_unix_ms,
        },
    );
    if restart_helper_working {
        // The helper reads this process's health; it is given its own time
        // and a margin, and settled if it leaves no outcome.
        let timing = sctl::upgrade::restart::Timing::production();
        let bound = timing.bound(
            install
                .as_ref()
                .map_or(sctl::upgrade::install::Layout::GzTmp, |i| i.layout),
        );
        tokio::spawn(sctl::upgrade::restart::supervise(
            restart.clone(),
            instance.to_string(),
            boot_unix_ms,
            timing,
            bound,
        ));
    } else {
        sctl::upgrade::restart::note_outcome(&restart.current());
    }

    let mut state = AppState {
        session_manager,
        config: Arc::new(config),
        start_time: Instant::now(),
        session_events,
        activity_log,
        exec_results_cache,
        tunnel_stats: Arc::new(tun_stats),
        transfer_manager,
        sse_connections: Arc::new(AtomicU32::new(0)),
        comms_client: None,
        comms_state: None,
        comms_poll_notify: None,
        relay_history: None,
        device_snapshots: None,
        relay_state: None,
        infra_state: Some(infra_state.clone()),
        infra_digest,
        api_router: Arc::new(std::sync::OnceLock::new()),
        netwatch: net_rx,
        relay_route,
        upgrade,
        restart,
        boot_unix_ms,
        instance,
        install: install.map(Arc::new),
        install_error,
        cli,
        config_path: config_path.map(ToString::to_string),
        file_gate,
    };

    // Build router
    let public_routes = Router::new().route("/api/health", get(routes::health::health));

    let authed_routes = Router::new()
        .route("/api/info", get(routes::info::info))
        .route(
            "/api/safe_mode/flag",
            get(routes::safe_mode::get_flag).delete(routes::safe_mode::clear_flag),
        )
        .route("/api/diagnostics", get(routes::diagnostics::diagnostics))
        .route("/api/net", get(routes::net::net))
        .route("/api/exec", post(routes::exec::exec))
        .route("/api/exec/batch", post(routes::exec::batch_exec))
        .route("/api/fetch", post(routes::fetch::fetch))
        .route(
            "/api/files",
            get(routes::files::get_file)
                .put(routes::files::put_file)
                .delete(routes::files::delete_file),
        )
        .route("/api/files/raw", get(routes::files::download_file))
        .route("/api/files/upload", post(routes::files::upload_file))
        .route("/api/activity", get(routes::activity::get_activity))
        .route(
            "/api/activity/{id}/result",
            get(routes::activity::get_exec_result),
        )
        .route("/api/sessions", get(routes::sessions::list_sessions))
        .route(
            "/api/sessions/{id}",
            delete(routes::sessions::kill_session).patch(routes::sessions::patch_session),
        )
        .route(
            "/api/sessions/{id}/signal",
            post(routes::sessions::signal_session),
        )
        .route("/api/shells", get(routes::shells::list_shells))
        .route("/api/events", get(routes::events::event_stream))
        .route("/api/stp/download", post(routes::stp::init_download))
        .route("/api/stp/upload", post(routes::stp::init_upload))
        .route(
            "/api/stp/chunk/{xfer}/{idx}",
            get(routes::stp::get_chunk).post(routes::stp::post_chunk),
        )
        .route("/api/stp/resume/{xfer}", post(routes::stp::resume_transfer))
        .route("/api/stp/status/{xfer}", get(routes::stp::transfer_status))
        .route("/api/stp/transfers", get(routes::stp::list_transfers))
        .route("/api/stp/{xfer}", delete(routes::stp::abort_transfer))
        .route("/api/playbooks", get(routes::playbooks::list_playbooks))
        .route(
            "/api/playbooks/{name}",
            get(routes::playbooks::get_playbook)
                .put(routes::playbooks::put_playbook)
                .delete(routes::playbooks::delete_playbook),
        )
        .route("/api/gps", get(routes::gps::gps))
        .route("/api/lte", get(routes::lte::lte))
        .route("/api/lte/bands", post(routes::lte::set_bands))
        .route("/api/lte/scan", post(routes::lte::start_scan))
        .route("/api/lte/speedtest", post(routes::lte::speed_test))
        .route("/api/lte/usb_cycle", post(routes::lte::manual_usb_cycle))
        .route(
            "/api/lte/watchdog/history",
            get(routes::lte::watchdog_history),
        )
        .route(
            "/api/infra/config",
            post(infra::routes::push_config).delete(infra::routes::delete_config),
        )
        .route("/api/infra/results", get(infra::routes::get_results))
        .route(
            "/api/infra/check/{target_id}",
            post(infra::routes::check_target),
        )
        .route(
            "/api/infra/history/{target_id}",
            get(infra::routes::target_history),
        )
        .route(
            "/api/infra/credentials",
            get(infra::routes::list_credentials).post(infra::routes::upsert_credential),
        )
        .route(
            "/api/infra/credentials/{id}",
            axum::routing::delete(infra::routes::delete_credential),
        )
        .route("/api/infra/discover", post(infra::discovery::discover))
        .route(
            "/api/infra/discover/progress",
            get(infra::routes::discover_progress),
        )
        .route(
            "/api/infra/discover/subnets",
            get(infra::routes::discover_subnets),
        )
        .route(
            "/api/upgrade",
            get(sctl::upgrade::routes::get_upgrade)
                .post(sctl::upgrade::routes::post_upgrade)
                .delete(sctl::upgrade::routes::delete_upgrade),
        )
        .route(
            "/api/restart",
            post(sctl::upgrade::restart_route::post_restart),
        )
        .layer(middleware::from_fn(sctl::auth::require_api_key));

    let ws_route = Router::new().route("/api/ws", get(ws::ws_upgrade));

    // GUARD: Headers must be listed explicitly — `allow_headers(Any)` works in
    // Chrome but Firefox rejects credentialed requests without explicit listing.
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers([
            axum::http::header::AUTHORIZATION,
            axum::http::header::CONTENT_TYPE,
            axum::http::header::ACCEPT,
            axum::http::HeaderName::from_static("x-gx-chunk-hash"),
            axum::http::HeaderName::from_static("x-gx-chunk-index"),
            axum::http::HeaderName::from_static("x-gx-transfer-id"),
        ])
        .expose_headers([
            axum::http::HeaderName::from_static("x-gx-chunk-hash"),
            axum::http::HeaderName::from_static("x-gx-chunk-index"),
            axum::http::HeaderName::from_static("x-gx-transfer-id"),
        ]);

    // Tunnel: create relay state early so relay_history is set before .with_state() clones
    let tunnel_config = state.config.tunnel.clone();
    let mut relay_state_opt: Option<tunnel::relay::RelayState> = None;
    if let Some(ref tc) = tunnel_config {
        if tc.relay {
            info!("Tunnel relay mode enabled");
            let mut relay_state = tunnel::relay::RelayState::new(
                tc.tunnel_key.clone(),
                tc.heartbeat_timeout_secs,
                tc.tunnel_proxy_timeout_secs,
                Some(&data_dir),
            );
            relay_state.set_operator(
                state.config.auth.api_key.clone(),
                sctl::upgrade::keys::trusted(&state.config.upgrade.trust_keys).unwrap_or_default(),
            );
            state.relay_history = Some(relay_state.history.clone());
            state.device_snapshots = Some(relay_state.device_snapshots.clone());
            state.relay_state = Some(relay_state.clone());
            relay_state_opt = Some(relay_state);
        }
    }

    let mut comms_task = None;
    if safe_mode_active {
        info!("Comms provider skipped in safe mode");
    } else if let Some(comms_cfg) = state.config.effective_comms_config() {
        info!(
            "Starting comms provider '{}' from {}",
            comms_cfg.provider,
            comms_cfg.effective_library()
        );
        match comms::start_provider(&state.config, &comms_cfg).await {
            Ok((client, comms_snapshot)) => {
                let comms_state = Arc::new(tokio::sync::Mutex::new(comms_snapshot));
                let notify = Arc::new(tokio::sync::Notify::new());
                let poller_client = client.clone();
                let poller_state = comms_state.clone();
                let gps_enabled = state.config.gps.is_some();
                let gps_interval_secs = state
                    .config
                    .gps
                    .as_ref()
                    .map_or(30, |gc| gc.poll_interval_secs);
                let lte_enabled = state.config.lte.is_some();
                let lte_interval_secs = state
                    .config
                    .lte
                    .as_ref()
                    .map_or(60, |lc| lc.poll_interval_secs);
                let poller_tunnel_stats = state.tunnel_stats.clone();
                let poller_notify = notify.clone();
                comms_task = Some(spawn_supervised(
                    "comms_poller",
                    supervise::RESTART_DELAY,
                    move || {
                        supervise_spawned(comms::spawn_poller(
                            poller_client.clone(),
                            poller_state.clone(),
                            gps_enabled,
                            gps_interval_secs,
                            lte_enabled,
                            lte_interval_secs,
                            poller_tunnel_stats.clone(),
                            poller_notify.clone(),
                        ))
                    },
                ));
                // Autonomous LTE recovery. Shares the serial port with the
                // poller via the same host lock; only acts when the tunnel is
                // down and grace has elapsed.
                if state.config.lte.as_ref().is_some_and(|l| l.watchdog) {
                    if let Some(lte_cfg) = state.config.lte.clone() {
                        lte_watchdog::spawn_watchdog(
                            client.clone(),
                            comms_state.clone(),
                            state.tunnel_stats.clone(),
                            lte_cfg,
                            state.config.server.data_dir.clone(),
                        );
                    }
                }
                state.comms_client = Some(client);
                state.comms_state = Some(comms_state);
                state.comms_poll_notify = Some(notify);
            }
            Err(err) => {
                warn!(
                    "Comms provider '{}' unavailable: {err}. Management plane unaffected.",
                    comms_cfg.provider
                );
                state.comms_state = Some(Arc::new(tokio::sync::Mutex::new(
                    comms::CommsState::new(comms_cfg.provider),
                )));
            }
        }
    }

    let mut app = Router::new()
        .merge(public_routes)
        .merge(authed_routes)
        .merge(ws_route)
        .layer(Extension(ApiKey(state.config.auth.api_key.clone())))
        .with_state(state.clone());

    // Expose the finished API surface to the tunnel client for generic
    // http.request dispatch. Captured BEFORE the relay routes, the web-UI
    // fallback, and the CORS/trace/concurrency layers: a tunnel request
    // should behave exactly like a local API call, nothing more.
    let _ = state.api_router.set(app.clone());

    // Tunnel: add relay routes if configured (before global layers so CORS/tracing apply)
    if let Some(ref relay_state) = relay_state_opt {
        let relay_routes = tunnel::relay::relay_router(relay_state.clone());
        app = app.merge(relay_routes);
    }

    // sctlin web UI: reverse proxy /sctlin/* → localhost:3000 (relay mode only)
    if relay_state_opt.is_some() {
        app = app.fallback(sctlin_proxy::sctlin_proxy);
    }

    // GUARD: .layer() only applies to routes merged BEFORE the call.
    // The trace span records the PATH, never the query: the register upgrade
    // (and, until 0.7.0, some browser WS routes) carry credentials in the
    // query string, and a span that logged the full URI would copy keys into
    // every log line a fronting proxy or journald retains.
    let trace = TraceLayer::new_for_http().make_span_with(|req: &axum::extract::Request| {
        tracing::info_span!(
            "request",
            method = %req.method(),
            path = %req.uri().path(),
        )
    });
    let app = app
        .layer(cors)
        .layer(trace)
        .layer(tower::limit::ConcurrencyLimitLayer::new(
            state.config.server.max_connections,
        ));

    let listener = TcpListener::bind(&state.config.server.listen)
        .await
        .expect("Failed to bind");

    info!("Server ready");

    // Kernel network events. Started before the tunnel client so the first
    // state is on its way when the tunnel dials. The publisher lives in the
    // closure, so a restart after a panic keeps the same channel and `seq`.
    let netwatch_task = net_publisher.map(|tx| {
        spawn_supervised("netwatch", supervise::RESTART_DELAY, move || {
            netwatch::run(tx.clone(), boot_unix_ms)
        })
    });

    // The relay route owner ([tunnel] relay_route = "follow_default" or
    // "prefer"). It needs the network watch; stopping it leaves its route in
    // place.
    let relay_route_task = state
        .relay_route
        .clone()
        .filter(|route| route.mode() != RelayRouteMode::Off)
        .zip(state.netwatch.clone())
        .map(|(route, net)| {
            let tunnel_stats = state.tunnel_stats.clone();
            // A probe of an uplink makes the tunnel's own TLS handshake.
            let probe = state
                .config
                .tunnel
                .as_ref()
                .map_or(netwatch::owner::Probe::Connect, |tc| {
                    netwatch::owner::Probe::for_tunnel(tc)
                });
            spawn_supervised("relay_route", supervise::RESTART_DELAY, move || {
                netwatch::owner::run(
                    route.clone(),
                    net.clone(),
                    tunnel_stats.clone(),
                    netwatch::owner::Timing::default(),
                    probe.clone(),
                )
            })
        });

    // Tunnel: spawn client if configured, with panic-recovery supervisor.
    // The client loop never returns on its own (even a rejected tunnel key is
    // retried on a slow cadence — a tunnel-only device that stops retrying is
    // unreachable until someone drives to it). If the task panics it is
    // restarted after 5s.
    let _tunnel_client_task = if let Some(ref tc) = tunnel_config {
        if tc.url.is_some() && !tc.relay {
            info!(
                "Tunnel client mode enabled, will connect to {}",
                tc.url.as_deref().unwrap()
            );
            let tc = tc.clone();
            let tunnel_state = state.clone();
            Some(tokio::spawn(async move {
                loop {
                    let handle = tunnel::client::spawn(tunnel_state.clone(), tc.clone());
                    match handle.await {
                        Ok(()) => {
                            // Unreachable in practice (the loop is infinite),
                            // kept for cancellation safety during shutdown.
                            info!("Tunnel client exited, not restarting");
                            break;
                        }
                        Err(e) => {
                            // JoinError means panic — restart after delay
                            tracing::error!("Tunnel client panicked: {e}, restarting in 5s");
                            tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                        }
                    }
                }
            }))
        } else {
            None
        }
    } else {
        None
    };

    // The Infra monitor for a config loaded from disk, through the one start
    // path a push also takes: supervised, and not in safe mode (ADR-010).
    {
        let mut guard = infra_state.lock().await;
        if infra::monitor::start(&infra_state, &mut guard) {
            if let Some(cfg) = &guard.config {
                info!(
                    "Infra: resuming monitoring with {} targets (config v{})",
                    cfg.targets.len(),
                    cfg.version
                );
            }
        }
    }

    // Periodic sweep: clean up sessions whose process has exited + stale transfers
    let mgr = state.session_manager.clone();
    let sweep_tx = state.session_events.clone();
    let sweep_transfers = state.transfer_manager.clone();
    let sweep_task = spawn_supervised("session_sweep", supervise::RESTART_DELAY, move || {
        let mgr = mgr.clone();
        let sweep_tx = sweep_tx.clone();
        let sweep_transfers = sweep_transfers.clone();
        async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(30));
            loop {
                interval.tick().await;
                let events = mgr.sweep().await;
                for event in events {
                    match event {
                        sessions::SweepEvent::Destroyed(session_id, reason) => {
                            let _ = sweep_tx.send(serde_json::json!({
                                "type": "session.destroyed",
                                "session_id": session_id,
                                "reason": reason,
                            }));
                        }
                        sessions::SweepEvent::AiAutoCleared(session_id) => {
                            let _ = sweep_tx.send(serde_json::json!({
                                "type": "session.ai_status_changed",
                                "session_id": session_id,
                                "working": false,
                            }));
                        }
                    }
                }
                // Sweep stale gawdxfer transfers
                sweep_transfers.sweep_stale().await;
            }
        }
    });

    // Tunnel relay: periodic sweep to evict dead devices
    let relay_sweep_task = relay_state_opt.clone().map(|rs| {
        spawn_supervised(
            "relay_dead_device_sweep",
            supervise::RESTART_DELAY,
            move || {
                let rs = rs.clone();
                async move {
                    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(15));
                    loop {
                        interval.tick().await;
                        rs.sweep_dead_devices().await;
                    }
                }
            },
        )
    });

    // Tunnel relay: periodic snapshot persistence (60s, debounced via dirty flag)
    let relay_snapshot_task = relay_state_opt.clone().map(|rs| {
        spawn_supervised(
            "relay_snapshot_persist",
            supervise::RESTART_DELAY,
            move || {
                let rs = rs.clone();
                async move {
                    let mut interval = tokio::time::interval(tokio::time::Duration::from_mins(1));
                    loop {
                        interval.tick().await;
                        rs.save_snapshots().await;
                    }
                }
            },
        )
    });

    // Tunnel events: periodic persistence (60s, debounced via dirty flag)
    let tunnel_events_flush_task = {
        let flush_stats = state.tunnel_stats.clone();
        spawn_supervised("tunnel_events_flush", supervise::RESTART_DELAY, move || {
            let flush_stats = flush_stats.clone();
            async move {
                let mut interval = tokio::time::interval(tokio::time::Duration::from_mins(1));
                loop {
                    interval.tick().await;
                    flush_stats.save_events().await;
                }
            }
        })
    };

    // Graceful shutdown
    let shutdown = async {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("Failed to register SIGTERM");
            tokio::select! {
                _ = ctrl_c => info!("Received SIGINT"),
                _ = sigterm.recv() => info!("Received SIGTERM"),
            }
        }
        #[cfg(not(unix))]
        {
            ctrl_c.await.ok();
            info!("Received SIGINT");
        }
    };

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .expect("Server error");

    // Cleanup
    info!("Shutting down...");
    sweep_task.abort();
    tunnel_events_flush_task.abort();
    if let Some(task) = netwatch_task {
        task.abort();
    }
    if let Some(task) = relay_route_task {
        task.abort();
    }
    if let Some(task) = relay_sweep_task {
        task.abort();
    }
    if let Some(task) = relay_snapshot_task {
        task.abort();
    }

    // Tunnel relay: notify devices, drain state, and do a final snapshot save
    if let Some(ref rs) = relay_state_opt {
        info!("Notifying tunnel devices of relay shutdown...");
        rs.broadcast_to_devices(serde_json::json!({
            "type": "tunnel.relay_shutdown",
        }))
        .await;
        rs.drain_all().await;
        if rs.save_snapshots().await {
            info!("Saved device snapshots to disk");
        }
    }

    if let Some(ref client) = state.comms_client {
        let _ = client
            .call(
                sctl_comms_abi::methods::LOCATION_DISABLE,
                serde_json::json!({}),
            )
            .await;
    }
    if let Some(task) = comms_task {
        task.abort();
    }

    // Tunnel events: final flush
    if state.tunnel_stats.save_events().await {
        info!("Saved tunnel events to disk");
    }

    state.session_manager.kill_all().await;
    info!("Goodbye");
}

/// Create a directory readable by its owner only (no-op when it exists).
fn create_private_dir(path: &str) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

#[cfg(test)]
mod cli_tests {
    use super::{main_help, parse_cli, parse_log_level, serve_help, Command};
    use tracing_subscriber::filter::LevelFilter;

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_cli(args.iter().map(|arg| (*arg).to_string()))
    }

    #[test]
    fn no_args_defaults_to_serve() {
        assert_eq!(
            parse(&[]),
            Ok(Command::Serve {
                config: None,
                skip_lock: false,
            })
        );
    }

    #[test]
    fn top_level_config_defaults_to_serve() {
        assert_eq!(
            parse(&["--config", "/etc/sctl.toml"]),
            Ok(Command::Serve {
                config: Some("/etc/sctl.toml".to_string()),
                skip_lock: false,
            })
        );
    }

    #[test]
    fn serve_accepts_config_equals_and_skip_lock() {
        assert_eq!(
            parse(&["serve", "--config=/etc/sctl.toml", "--skip-lock"]),
            Ok(Command::Serve {
                config: Some("/etc/sctl.toml".to_string()),
                skip_lock: true,
            })
        );
    }

    #[test]
    fn supervise_accepts_config() {
        assert_eq!(
            parse(&["supervise", "--config", "/etc/sctl.toml"]),
            Ok(Command::Supervise {
                config: Some("/etc/sctl.toml".to_string()),
            })
        );
    }

    #[test]
    fn restart_apply_takes_its_directory() {
        let dir = "/etc/sctl/state/upgrade/restart";
        let helper = Ok(Command::RestartApply {
            dir: dir.to_string(),
        });
        assert_eq!(parse(&["restart-apply", "--dir", dir]), helper);
        assert_eq!(parse(&["restart-apply", &format!("--dir={dir}")]), helper);
        assert!(parse(&["restart-apply"]).is_err());
        assert!(parse(&["restart-apply", "--stage", dir]).is_err());
    }

    #[cfg(feature = "obd")]
    #[test]
    fn obd_takes_the_rest_of_the_line() {
        assert_eq!(
            parse(&["obd", "read", "speed", "--baud", "38400"]),
            Ok(Command::Obd {
                args: vec![
                    "read".to_string(),
                    "speed".to_string(),
                    "--baud".to_string(),
                    "38400".to_string()
                ]
            })
        );
        assert_eq!(
            parse(&["help", "obd"]),
            Ok(Command::PrintHelp(sctl::obd::help()))
        );
        assert!(main_help().contains("\n  obd        Read a vehicle's OBD-II"));
    }

    /// A build without the reader (ADR-016 decision 1): `sctl obd` is an
    /// unknown command, `help obd` an unknown topic, and the command list
    /// names no `obd`.
    #[cfg(not(feature = "obd"))]
    #[test]
    fn a_build_without_the_reader_knows_no_obd() {
        assert!(parse(&["obd", "probe", "--link", "j1962"]).is_err());
        assert!(parse(&["obd"]).is_err());
        assert!(parse(&["help", "obd"]).is_err());
        assert!(!main_help().contains("obd"), "{}", main_help());
        assert!(!main_help().contains("OBD"), "{}", main_help());
        assert!(main_help().contains("\n  net        Network tools"));
        assert!(main_help().contains("\n  help       Print this message"));
    }

    #[test]
    fn serve_help_is_available() {
        assert_eq!(
            parse(&["help", "serve"]),
            Ok(Command::PrintHelp(serve_help()))
        );
    }

    #[test]
    fn unknown_arg_is_an_error() {
        assert!(parse(&["serve", "--bogus"]).is_err());
    }

    #[test]
    fn rustls_crypto_provider_is_available_for_wss() {
        let _config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
    }

    #[test]
    fn log_level_parser_accepts_plain_and_directive_style() {
        assert_eq!(parse_log_level("debug"), LevelFilter::DEBUG);
        assert_eq!(
            parse_log_level("sctl=debug,tower_http=warn"),
            LevelFilter::DEBUG
        );
        assert_eq!(parse_log_level("off"), LevelFilter::OFF);
        assert_eq!(parse_log_level("not-a-level"), LevelFilter::INFO);
    }
}
