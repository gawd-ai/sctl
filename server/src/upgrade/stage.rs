//! The running agent's half of an upgrade: refuse early, fetch and verify
//! the manifest, fetch and verify the artifacts, prove the binary runs,
//! write the rollback set, write the helper's plan, hand off to the
//! detached helper. Nothing here changes an installed file; on `ramboot`
//! the verified files take their boot cache names just before the hand-off.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::fetch::{Fetcher, Target};
use super::install::{InstallInfo, Layout};
use super::manifest::{ArtifactFile, Manifest, MAX_MANIFEST_BYTES};
use super::state::{Handle, Outcome, Phase, UpgradeState};
use super::version::Version;
use super::{Reason, Refusal, TARGET};

/// A clock before this is "not set" (a box before NTP reads 1970 or 2000).
const CLOCK_SANITY_UNIX: u64 = 1_704_067_200; // 2024-01-01T00:00:00Z

/// `POST /api/upgrade`'s body.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Request {
    pub version: String,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub manifest_url: Option<String>,
    #[serde(default)]
    pub not_before: Option<String>,
    #[serde(default)]
    pub not_after: Option<String>,
    #[serde(default)]
    pub allow_downgrade: bool,
    /// Where a ramboot device's boot fetcher can get the same files.
    #[serde(default)]
    pub mirror_base: Option<String>,
}

/// What the staging needs from the agent.
#[derive(Clone)]
pub struct Context {
    pub state_dir: String,
    pub listen: String,
    pub install: Option<InstallInfo>,
    pub tunnel: Option<crate::config::TunnelConfig>,
    pub trust_keys: Vec<[u8; 32]>,
    pub config_path: Option<String>,
    pub hold: bool,
    pub hold_file: PathBuf,
    pub running_version: String,
    /// The Infra recovery runs in progress, which the hand-off waits for
    /// (ADR-010 decision 9); `None` where no agent's runs are in reach, as
    /// in `sctl upgrade` from a shell.
    pub recovery_runs: Option<crate::infra::Runs>,
    /// The `instance` of the agent the upgrade's restart is to replace
    /// (ADR-014 decision 6): the agent's own on the route, the running
    /// agent's as its health gives it for `sctl upgrade` from a shell.
    /// `None` when it is not known: the helper then counts any answer, as
    /// before ADR-016.
    pub instance: Option<String>,
}

/// One file the helper moves into place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Swap {
    pub staged: PathBuf,
    pub target: PathBuf,
    pub sha256: String,
    pub size: u64,
    /// Octal mode, e.g. `0o755`.
    pub mode: u32,
}

/// One file the helper restores on rollback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restore {
    pub backup: PathBuf,
    pub target: PathBuf,
    pub mode: u32,
}

/// The helper's instructions, written to `<stage>/plan.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub v: u32,
    pub request_id: Option<String>,
    pub from_version: String,
    pub to_version: String,
    pub layout: Layout,
    pub swaps: Vec<Swap>,
    pub restores: Vec<Restore>,
    pub restart: String,
    pub health_url: String,
    /// Whether health must show the tunnel connected.
    pub need_tunnel: bool,
    pub min_free_kb: u64,
    pub state_path: PathBuf,
    pub log_path: PathBuf,
    /// The `instance` of the agent that staged (ADR-016 decision 11): an
    /// answer that carries it, after the restart or a rollback's, comes from
    /// the process the restart was to replace and is not counted. Absent
    /// when it was not known.
    #[serde(default)]
    pub instance_before: Option<String>,
}

/// Parse an RFC 3339 instant (`2026-10-02T06:00:00Z`, fractional seconds
/// and `+hh:mm` offsets tolerated) to unix seconds.
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = text.split_once(['T', 't', ' '])?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let split = rest.find(['Z', 'z', '+', '-'])?;
    let (time, offset) = (&rest[..split], &rest[split..]);
    let time = time.split('.').next()?;
    let mut t = time.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let second: i64 = t.next().unwrap_or("0").parse().ok()?;
    if t.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let offset_secs: i64 = match offset {
        "Z" | "z" => 0,
        o => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            let (oh, om) = o[1..].split_once(':')?;
            let oh: i64 = oh.parse().ok()?;
            let om: i64 = om.parse().ok()?;
            sign * (oh * 3600 + om * 60)
        }
    };
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs)
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The `instance` the agent's health gives now, read on loopback within
/// the helper's own deadline for one read: for `sctl upgrade` from a shell,
/// the process the helper's restart is to replace. `None` when health does
/// not answer or names no process. It blocks.
pub fn agent_instance(install: &InstallInfo, listen: &str) -> Option<String> {
    use super::apply::Health as _;
    super::apply::HttpHealth {
        url: install.health_url(listen),
        total: super::apply::HEALTH_READ_TOTAL,
    }
    .check()
    .ok()?
    .instance
}

/// The checks that refuse a request before anything is fetched. `Ok` is the
/// target's parsed version.
pub fn refuse_early(ctx: &Context, req: &Request) -> Result<Version, Refusal> {
    if ctx.hold {
        return Err(Refusal::new(Reason::Held, "[upgrade] hold = true"));
    }
    if let Some(reason) = super::install::hold_file_reason(&ctx.hold_file) {
        return Err(Refusal::new(
            Reason::Held,
            format!("{}: {reason}", ctx.hold_file.display()),
        ));
    }
    let Some(install) = &ctx.install else {
        return Err(Refusal::new(
            Reason::NoInstallJson,
            "no /etc/sctl/install.json: this device was installed before 0.6.7",
        ));
    };
    let target = Version::parse(&req.version).ok_or_else(|| {
        Refusal::new(
            Reason::ManifestInvalid,
            format!("'{}' is not a version", req.version),
        )
    })?;
    let running = Version::parse(&ctx.running_version);
    if let Some(running) = &running {
        if target < *running && !req.allow_downgrade {
            return Err(Refusal::new(
                Reason::Downgrade,
                format!("{target} is below the running {running}"),
            ));
        }
    }
    if req.not_before.is_some() || req.not_after.is_some() {
        let now = now_unix();
        if now < CLOCK_SANITY_UNIX {
            return Err(Refusal::new(Reason::NoClock, "the clock is not set"));
        }
        let now = i64::try_from(now).unwrap_or(i64::MAX);
        if let Some(nb) = &req.not_before {
            let at = parse_rfc3339(nb).ok_or_else(|| {
                Refusal::new(
                    Reason::ManifestInvalid,
                    format!("not_before '{nb}' is not a time"),
                )
            })?;
            if now < at {
                return Err(Refusal::new(
                    Reason::WindowPassed,
                    format!("the window opens at {nb}"),
                ));
            }
        }
        if let Some(na) = &req.not_after {
            let at = parse_rfc3339(na).ok_or_else(|| {
                Refusal::new(
                    Reason::ManifestInvalid,
                    format!("not_after '{na}' is not a time"),
                )
            })?;
            if now > at {
                return Err(Refusal::new(
                    Reason::WindowPassed,
                    format!("the window closed at {na}"),
                ));
            }
        }
    }
    if install.layout == Layout::Ramboot && req.mirror_base.is_none() {
        return Err(Refusal::new(
            Reason::NoMirror,
            "a ramboot device needs mirror_base: where its boot fetcher can get the files",
        ));
    }
    Ok(target)
}

/// The manifest URL: the request's, else the device's relay (`[tunnel] url`),
/// else, on a relay, its own artifacts route on loopback (ADR-003): a relay
/// has no `[tunnel] url` and upgrades itself from the bundle it serves.
pub fn manifest_url(ctx: &Context, req: &Request) -> Result<String, Refusal> {
    if let Some(url) = &req.manifest_url {
        return Ok(url.clone());
    }
    let Some(tunnel_url) = ctx.tunnel.as_ref().and_then(|tc| tc.url.clone()) else {
        if ctx.tunnel.as_ref().is_some_and(|tc| tc.relay) {
            let port = ctx.listen.rsplit(':').next().unwrap_or("8443");
            return Ok(format!(
                "http://127.0.0.1:{port}/api/tunnel/artifacts/{}/release.json",
                req.version
            ));
        }
        return Err(Refusal::new(
            Reason::Internal,
            "no manifest_url and no [tunnel] url to derive it from",
        ));
    };
    let (tls, rest) = if let Some(r) = tunnel_url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = tunnel_url.strip_prefix("ws://") {
        (false, r)
    } else {
        return Err(Refusal::new(Reason::Internal, "tunnel url is not ws(s)://"));
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let scheme = if tls { "https" } else { "http" };
    Ok(format!(
        "{scheme}://{authority}/api/tunnel/artifacts/{}/release.json",
        req.version
    ))
}

/// The stage directory for `version`: `<state_dir>/upgrade/stage/<version>/`,
/// or on `ramboot` `<cache_dir>/stage/<version>/`, on the boot cache's
/// filesystem and never under a name the boot fetcher reads (ADR-016
/// decision 10). One directory per version, so a file left by an earlier
/// release, or the payload the unit runs, is never mistaken for a partial
/// download of this one.
pub fn stage_dir(ctx: &Context, version: &str) -> PathBuf {
    stage_dir_of(ctx.install.as_ref(), &ctx.state_dir, version)
}

/// [`stage_dir`] from the install and the state directory alone: where an
/// upgrade to `version` is staged, and so where its helper holds its lock.
pub fn stage_dir_of(install: Option<&InstallInfo>, state_dir: &str, version: &str) -> PathBuf {
    let root = match install {
        Some(i) if i.layout == Layout::Ramboot => ramboot_cache_dir(i).join("stage"),
        _ => super::state::upgrade_dir(state_dir).join("stage"),
    };
    root.join(version)
}

/// The boot fetcher's cache on a `ramboot` unit.
fn ramboot_cache_dir(install: &InstallInfo) -> PathBuf {
    install
        .cache_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("/tmp/sctl/cache"))
}

/// The first release whose `ramboot` helper takes its lock in its own stage
/// (ADR-016 decision 10). The helper is a copy of the agent that staged, so
/// an upgrade from a version below it has its helper's lock in the boot
/// cache itself.
const OWN_STAGE_FROM: &str = "0.6.15";

/// Whether the helper of an upgrade from `from_version` took its lock in a
/// `ramboot` unit's boot cache: from a version below 0.6.15, or one the
/// state does not name or that does not parse.
fn helper_locks_the_cache(from_version: Option<&str>) -> bool {
    match (
        from_version.and_then(Version::parse),
        Version::parse(OWN_STAGE_FROM),
    ) {
        (Some(from), Some(own)) => from < own,
        _ => true,
    }
}

/// Whether a helper holds the lock of the upgrade from `from_version` to
/// `version`: the lock in that version's stage, and on `ramboot`, for an
/// upgrade from a version below 0.6.15, the one in the boot cache itself,
/// where that version's helper took it (its stage was the cache). The state
/// records `from_version`, so an upgrade from 0.6.15 on never looks there. A
/// stage that is not there holds no lock: a reboot empties `/tmp`, while the
/// state on flash may still say `applying`.
pub fn helper_holds_lock(
    install: Option<&InstallInfo>,
    state_dir: &str,
    from_version: Option<&str>,
    version: &str,
) -> bool {
    held_lock(install, state_dir, from_version, version).is_some()
}

/// The directory whose lock a helper of the upgrade from `from_version` to
/// `version` holds, looked for where [`helper_holds_lock`] looks; `None`
/// when no helper holds one.
pub fn held_lock(
    install: Option<&InstallInfo>,
    state_dir: &str,
    from_version: Option<&str>,
    version: &str,
) -> Option<PathBuf> {
    let held = |dir: &Path| dir.is_dir() && !super::apply::lock_is_free(dir);
    let stage = stage_dir_of(install, state_dir, version);
    if held(&stage) {
        return Some(stage);
    }
    install
        .filter(|i| i.layout == Layout::Ramboot && helper_locks_the_cache(from_version))
        .map(ramboot_cache_dir)
        .filter(|cache| held(cache))
}

/// The upgrade whose helper is at work on this unit, read from disk: the
/// state file says an upgrade is in flight, and its helper holds the lock
/// of its stage. An upgrade asked from a shell (`sctl upgrade`) is another
/// process, which the agent's memory knows nothing of; the files say so.
/// `None` when no helper holds a lock, a stale state included.
pub fn helper_at_work(
    install: Option<&InstallInfo>,
    state_dir: &str,
) -> Option<super::state::UpgradeState> {
    let on_disk = super::state::load(&super::state::state_path(state_dir))?;
    if !on_disk.in_flight() {
        return None;
    }
    helper_holds_lock(
        install,
        state_dir,
        on_disk.from_version.as_deref(),
        on_disk.to_version.as_deref()?,
    )
    .then_some(on_disk)
}

/// What the stage of an agent before ADR-016 left in a `ramboot` unit's
/// boot cache, beside the payloads: its helper's copy of the binary, its
/// plan, its log, the `ramboot.conf` it staged and its lock. The sweep stays
/// in every release: it is the only cleanup of a stage an agent before
/// 0.6.15 left, which `/tmp` keeps until the next reboot, it costs five
/// unlinks per request, and it touches only names the boot fetcher never
/// reads. The state of the request it runs for no longer names the
/// previous upgrade's `from_version`, which would bound it.
const LEGACY_RAMBOOT_STAGE: [&str; 5] = ["helper", "plan.json", "log", "ramboot.conf.new", "lock"];

/// Remove every other version's stage directory (their downloads, helper
/// copies and logs) beside `keep`, keeping the space for this one. On
/// `ramboot` that is under the boot cache, and the stage an agent before
/// ADR-016 left in the cache itself goes too once no helper holds its
/// lock: on a unit with little RAM, its helper's copy is the size of the
/// agent.
fn sweep_other_stages(install: &InstallInfo, keep: &Path) {
    if let Some(root) = keep.parent() {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path != keep && path.is_dir() {
                    if let Err(e) = std::fs::remove_dir_all(&path) {
                        warn!(
                            "upgrade: could not remove old stage {}: {e}",
                            path.display()
                        );
                    }
                }
            }
        }
    }
    if install.layout != Layout::Ramboot {
        return;
    }
    remove_legacy_stage(install, None);
}

/// On `ramboot`, what the stage of an agent before ADR-016 left in the boot
/// cache itself ([`LEGACY_RAMBOOT_STAGE`]), but `keep`, once no helper
/// holds the cache's lock. Only those names: never a payload, never a name
/// the boot fetcher reads.
fn remove_legacy_stage(install: &InstallInfo, keep: Option<&str>) {
    let cache = ramboot_cache_dir(install);
    if !cache.is_dir() || !super::apply::lock_is_free(&cache) {
        return;
    }
    for name in LEGACY_RAMBOOT_STAGE {
        if keep == Some(name) {
            continue;
        }
        let path = cache.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => info!(
                "upgrade: removed {}, left by an earlier stage",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!("upgrade: could not remove {}: {e}", path.display()),
        }
    }
}

/// Whether the stage of a settled upgrade is removed once its helper is
/// gone: on `ramboot`, where the stage is in RAM (`/tmp`) and holds the
/// helper's copy of the agent until a reboot or the next request's sweep.
/// Elsewhere the stage is on persistent storage and stays until the next
/// request's sweep, as before: a rolled-back version's downloads there
/// serve a retry with nothing to fetch.
pub fn drops_settled_stages(install: Option<&InstallInfo>) -> bool {
    install.is_some_and(|i| i.layout == Layout::Ramboot)
}

/// Whether a settled state's upgrade reached its helper, read from the
/// state alone: `ok`, `rolled_back` and `needs_hands` are a hand-off's
/// outcomes only. A `not_applied` may be a cut download, whose stage is
/// kept to resume; the process that saw the upgrade `applying` (the
/// watcher, the start that settles a lost helper) knows it reached the
/// helper and removes its stage whatever the outcome.
pub fn reached_the_helper(settled: &UpgradeState) -> bool {
    settled.phase == Phase::Done
        && matches!(
            settled.outcome,
            Some(Outcome::Ok | Outcome::RolledBack | Outcome::NeedsHands)
        )
}

/// The name a `needs_hands` stage keeps: the helper's log, a few KB, the
/// whole record of what the helper did for the person the outcome asks for
/// (the state carries only its last KiB). The next request's sweep, the
/// same version's next stage or a reboot removes it.
const KEPT_FOR_HANDS: &str = "log";

/// On `ramboot`, the stage of a settled upgrade (`done`, its outcome final)
/// removed whole once no helper holds its lock: the helper's copy of the
/// agent, its plan, its log, the `ramboot.conf` it staged, its lock, and
/// any file it staged that has no boot cache name; for an upgrade from a
/// version below 0.6.15, what its helper left in the boot cache itself
/// ([`LEGACY_RAMBOOT_STAGE`]). A `needs_hands` stage keeps its log
/// ([`KEPT_FOR_HANDS`]). The cache's payloads and every name the boot
/// fetcher reads are never touched. The caller says the upgrade reached
/// its helper: a stage before the hand-off (a cut download) is kept to
/// resume.
pub fn remove_settled_stage(
    install: Option<&InstallInfo>,
    state_dir: &str,
    settled: &UpgradeState,
) {
    let Some(i) = install.filter(|i| drops_settled_stages(Some(i))) else {
        return;
    };
    let Some(version) = settled.to_version.as_deref() else {
        return;
    };
    if settled.phase != Phase::Done {
        return;
    }
    let from = settled.from_version.as_deref();
    if helper_holds_lock(install, state_dir, from, version) {
        info!("upgrade: a helper still holds the lock of {version}'s stage; kept");
        return;
    }
    let keep = (settled.outcome == Some(Outcome::NeedsHands)).then_some(KEPT_FOR_HANDS);
    let stage = stage_dir_of(install, state_dir, version);
    match keep {
        None => match std::fs::remove_dir_all(&stage) {
            Ok(()) => info!(
                "upgrade: removed the stage {} of the settled upgrade",
                stage.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!("upgrade: could not remove {}: {e}", stage.display()),
        },
        Some(kept) => {
            if let Ok(entries) = std::fs::read_dir(&stage) {
                for entry in entries.flatten() {
                    if entry.file_name().to_str() == Some(kept) {
                        continue;
                    }
                    let path = entry.path();
                    let removed = if path.is_dir() {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_file(&path)
                    };
                    if let Err(e) = removed {
                        warn!("upgrade: could not remove {}: {e}", path.display());
                    }
                }
                info!(
                    "upgrade: emptied the stage {} of the settled upgrade but its {kept}",
                    stage.display()
                );
            }
        }
    }
    if helper_locks_the_cache(from) {
        remove_legacy_stage(i, keep);
    }
}

/// Free space on the filesystem holding `path`, in bytes.
pub fn free_bytes(path: &Path) -> Option<u64> {
    let mut probe = path;
    loop {
        if let Ok(st) = nix::sys::statvfs::statvfs(probe) {
            // `c_ulong` is u32 on the 32-bit targets, u64 here.
            fn widen(v: impl Into<u64>) -> u64 {
                v.into()
            }
            let bsize = widen(st.fragment_size());
            let avail = widen(st.blocks_available());
            return Some(bsize.saturating_mul(avail));
        }
        probe = probe.parent()?;
    }
}

fn need_space(path: &Path, bytes: u64, min_free_kb: u64) -> Result<(), Refusal> {
    let free = free_bytes(path).unwrap_or(u64::MAX);
    let need = bytes.saturating_add(min_free_kb.saturating_mul(1024));
    if free < need {
        return Err(Refusal::new(
            Reason::NoSpace,
            format!(
                "{} has {} KB free, needs {} KB",
                path.display(),
                free / 1024,
                need / 1024
            ),
        ));
    }
    Ok(())
}

/// Run `--version` on a staged server artifact (expanded first when it is
/// gzipped) and compare with the manifest's version.
async fn prove_binary(staged: &Path, gzip: bool, expected: &Version) -> Result<(), Refusal> {
    let probe = std::env::temp_dir().join(format!("sctl-upgrade-probe-{}", std::process::id()));
    let run: PathBuf = if gzip {
        let status = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "gzip -dc '{}' > '{}' && chmod 0755 '{}'",
                staged.display(),
                probe.display(),
                probe.display()
            ))
            .status()
            .await
            .map_err(|e| Refusal::new(Reason::BinaryDoesNotRun, format!("gzip: {e}")))?;
        if !status.success() {
            let _ = std::fs::remove_file(&probe);
            return Err(Refusal::new(
                Reason::BinaryDoesNotRun,
                "the payload does not gunzip",
            ));
        }
        probe.clone()
    } else {
        set_mode(staged, 0o755).map_err(|e| Refusal::new(Reason::Internal, e))?;
        staged.to_path_buf()
    };
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tokio::process::Command::new(&run).arg("--version").output(),
    )
    .await;
    if gzip {
        let _ = std::fs::remove_file(&probe);
    }
    let output = match output {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return Err(Refusal::new(
                Reason::BinaryDoesNotRun,
                format!("{}: {e}", run.display()),
            ))
        }
        Err(_) => {
            return Err(Refusal::new(
                Reason::BinaryDoesNotRun,
                "--version took over 20s",
            ))
        }
    };
    let text = String::from_utf8_lossy(&output.stdout);
    match Version::parse(text.trim()) {
        Some(v) if v == *expected => Ok(()),
        Some(v) => Err(Refusal::new(
            Reason::BinaryDoesNotRun,
            format!("the new binary prints {v}, the manifest says {expected}"),
        )),
        None => Err(Refusal::new(
            Reason::BinaryDoesNotRun,
            format!(
                "the new binary did not print a version (exit {:?}): {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .take(200)
                    .collect::<String>()
            ),
        )),
    }
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

fn mode_for(role: &str) -> u32 {
    match role {
        "server" | "libc" => 0o755,
        _ => 0o644,
    }
}

/// Copy `from` to `to` (create parents), best effort on modes.
fn copy_file(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    std::fs::copy(from, to)
        .map(|_| ())
        .map_err(|e| format!("copy {} to {}: {e}", from.display(), to.display()))
}

/// What a file already at the destination is worth (ADR-002): the one the
/// manifest names (keep it, no download), a stale file at least as large as
/// the one expected (never trusted by size: dropped first), or a partial
/// download (resumed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cache {
    Absent,
    Keep,
    Stale,
    Partial,
}

pub fn cache_disposition(dest: &Path, expected_size: u64, expected_sha256: &str) -> Cache {
    let Ok(meta) = std::fs::metadata(dest) else {
        return Cache::Absent;
    };
    if super::sha256_file(dest).is_ok_and(|actual| actual == expected_sha256) {
        return Cache::Keep;
    }
    if meta.len() >= expected_size {
        Cache::Stale
    } else {
        Cache::Partial
    }
}

/// Whether a `ramboot` unit's boot cache already holds `file` under its
/// role's name, by its SHA-256: the one answer of [`cache_disposition`] the
/// boot cache is asked for. A cache entry that is not the file is the
/// payload the unit runs, never a partial download (ADR-016 decision 10):
/// it is neither resumed nor dropped, and the staged file replaces it only
/// once every file matched.
fn boot_cache_holds(install: &InstallInfo, file: &ArtifactFile) -> bool {
    install.layout == Layout::Ramboot
        && install
            .files
            .get(&file.role)
            .is_some_and(|cached| cache_disposition(cached, file.size, &file.sha256) == Cache::Keep)
}

/// On `ramboot` the stage is in RAM (`/tmp`), beside the boot cache's set
/// until the renames, and the helper's copy of the agent is made there at
/// that peak: the room for every byte still to fetch and for that copy, with
/// `min_free_kb` kept free, is asked for once, before the first byte. `held`
/// says, per file, whether the boot cache holds it already.
fn ramboot_room(
    install: &InstallInfo,
    files: &[ArtifactFile],
    held: &[bool],
    stage: &Path,
) -> Result<(), Refusal> {
    let kb = |bytes: u64| bytes.div_ceil(1024);
    let fetch: u64 = files
        .iter()
        .zip(held)
        .filter(|(_, held)| !**held)
        .map(|(file, _)| {
            // A smaller file in the stage is resumed; a larger one is
            // dropped and fetched whole.
            let have = std::fs::metadata(stage.join(&file.name)).map_or(0, |m| m.len());
            if have > file.size {
                file.size
            } else {
                file.size - have
            }
        })
        .sum();
    let helper = install
        .running()
        .ok()
        .and_then(|running| std::fs::metadata(running.binary).ok())
        .map_or(0, |m| m.len());
    let need = fetch
        .saturating_add(helper)
        .saturating_add(install.min_free_kb.saturating_mul(1024));
    let free = free_bytes(stage).unwrap_or(u64::MAX);
    if free < need {
        return Err(Refusal::new(
            Reason::NoSpace,
            format!(
                "{} has {} KB free; the stage needs {} KB: {} KB still to fetch, {} KB for the helper's copy of the agent, {} KB kept free",
                stage.display(),
                free / 1024,
                kb(need),
                kb(fetch),
                kb(helper),
                install.min_free_kb
            ),
        ));
    }
    Ok(())
}

/// Whether a refusal drops the stage of the version asked for on `ramboot`,
/// where the stage is in RAM: no room, or something this code did not
/// foresee, which the same request would meet again. Its downloads and the
/// helper's copy would otherwise stay pinned in RAM until the next request
/// or a reboot. A cut download keeps its stage, to resume; so does a check
/// that refused some files, whose others matched; a refusal of the manifest
/// leaves the stage as it was.
fn drops_the_stage(reason: Reason) -> bool {
    matches!(reason, Reason::NoSpace | Reason::Internal)
}

/// The check, over every staged file before the stage answers: a file
/// whose SHA-256 is not the manifest's is dropped, so the next request
/// downloads it afresh, and the refusal names every one of them.
fn check_staged(staged: &[(ArtifactFile, PathBuf)]) -> Result<(), Refusal> {
    let mut failed = Vec::new();
    for (file, path) in staged {
        let actual = super::sha256_file(path)
            .map_err(|e| Refusal::new(Reason::Internal, format!("{}: {e}", path.display())))?;
        if actual != file.sha256 {
            let _ = std::fs::remove_file(path);
            failed.push(format!(
                "{}: got {actual}, the manifest says {}",
                file.name, file.sha256
            ));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(Refusal::new(Reason::Sha256Mismatch, failed.join("; ")))
    }
}

/// On `ramboot`, just before the hand-off: each staged file renamed onto
/// its boot cache name, the name the boot fetcher reads (ADR-016 decision
/// 10). The cache then holds the set `ramboot.conf.new` names, as at the
/// hand-off before, so a rollback still fetches the previous set from its
/// mirror. A rename that fails ends the request; the boot fetcher discards
/// a cache file whose SHA-256 its config does not name, so a set moved in
/// part starts the running version from its own mirror.
fn into_boot_cache(
    install: &InstallInfo,
    staged: &[(ArtifactFile, PathBuf)],
) -> Result<(), Refusal> {
    for (file, path) in staged {
        let Some(target) = install.files.get(&file.role) else {
            info!(role = %file.role, "upgrade: no boot cache name for this role; left in the stage");
            continue;
        };
        std::fs::rename(path, target).map_err(|e| {
            Refusal::new(
                Reason::Internal,
                format!("rename {} onto {}: {e}", path.display(), target.display()),
            )
        })?;
        info!("upgrade: {} is now {}", file.name, target.display());
    }
    Ok(())
}

/// The new `ramboot.conf`: the current one with every URL and SHA-256 the
/// manifest covers replaced.
pub fn ramboot_conf(current: &str, files: &[ArtifactFile], mirror_base: &str) -> String {
    let mirror_base = mirror_base.trim_end_matches('/');
    let key_of = |role: &str| match role {
        "server" => Some("SERVER"),
        "plugin" => Some("PLUGIN"),
        "libc" => Some("MUSL_LIBC"),
        "libgcc" => Some("LIBGCC"),
        _ => None,
    };
    let mut out = String::new();
    for line in current.lines() {
        let mut replaced = false;
        for f in files {
            let Some(key) = key_of(&f.role) else { continue };
            if line.starts_with(&format!("{key}_URL=")) {
                let _ = writeln!(out, "{key}_URL='{mirror_base}/{}'", f.name);
                replaced = true;
            } else if line.starts_with(&format!("{key}_SHA256=")) {
                let _ = writeln!(out, "{key}_SHA256='{}'", f.sha256);
                replaced = true;
            } else if line.starts_with(&format!("{key}_GZIP=")) {
                let _ = writeln!(out, "{key}_GZIP='{}'", u8::from(f.gzip));
                replaced = true;
            }
            if replaced {
                break;
            }
        }
        if !replaced {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Everything after the early refusal: the outcome is written to the
/// handle either way. Called from the route's spawned task and from
/// `sctl upgrade`.
pub async fn run(ctx: Context, req: Request, handle: Arc<Handle>) {
    let state = handle.current();
    match stage(&ctx, &req, &handle).await {
        Ok(()) => {
            // The helper's restart is to end this process. Where it did not
            // (ADR-016 decision 11), this agent still answers, and reports
            // what the helper writes: it watches the state file until the
            // outcome is in, then removes a `ramboot` stage once the helper
            // is gone.
            tokio::spawn(super::watch::watch_until_done(
                handle,
                ctx.install.clone(),
                ctx.state_dir.clone(),
            ));
        }
        Err(refusal) => {
            warn!("upgrade: not applied: {refusal}");
            let ramboot = ctx
                .install
                .as_ref()
                .is_some_and(|i| i.layout == Layout::Ramboot);
            if ramboot && drops_the_stage(refusal.reason) {
                let dir = stage_dir(&ctx, &req.version);
                match std::fs::remove_dir_all(&dir) {
                    Ok(()) => info!("upgrade: removed the stage {}", dir.display()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => warn!("upgrade: could not remove {}: {e}", dir.display()),
                }
            }
            handle.set(state.not_applied(refusal.reason, refusal.detail));
        }
    }
}

async fn stage(ctx: &Context, req: &Request, handle: &Handle) -> Result<(), Refusal> {
    let install = ctx
        .install
        .as_ref()
        .ok_or_else(|| Refusal::new(Reason::NoInstallJson, "no install.json"))?;
    let target_version = Version::parse(&req.version)
        .ok_or_else(|| Refusal::new(Reason::ManifestInvalid, "not a version"))?;
    let url = manifest_url(ctx, req)?;
    let manifest_target =
        Target::parse(&url).map_err(|e| Refusal::new(Reason::ManifestInvalid, e))?;
    let bearer = ctx
        .tunnel
        .as_ref()
        .map(|tc| tc.tunnel_key.clone())
        .filter(|k| !k.is_empty());
    let fetcher = Fetcher::new(ctx.tunnel.clone(), bearer);

    // The manifest and its signature.
    let manifest_bytes = fetcher
        .get_small(&url, MAX_MANIFEST_BYTES)
        .await
        .map_err(|e| Refusal::new(Reason::DownloadFailed, e))?;
    if manifest_bytes.status != 200 {
        return Err(Refusal::new(
            Reason::DownloadFailed,
            format!("{url}: HTTP {}", manifest_bytes.status),
        ));
    }
    let sig_url = format!("{url}.sig");
    let sig = fetcher
        .get_small(&sig_url, 1024)
        .await
        .map_err(|e| Refusal::new(Reason::DownloadFailed, e))?;
    if sig.status != 200 {
        return Err(Refusal::new(
            Reason::ManifestUnsigned,
            format!("{sig_url}: HTTP {}", sig.status),
        ));
    }
    let sig_line = String::from_utf8_lossy(&sig.body).into_owned();
    let manifest = Manifest::parse_signed(&manifest_bytes.body, &sig_line, &ctx.trust_keys)
        .map_err(|e| e.refusal())?;
    if manifest.parsed_version() != target_version {
        return Err(Refusal::new(
            Reason::ManifestInvalid,
            format!(
                "the manifest is for {}, not {}",
                manifest.version, req.version
            ),
        ));
    }
    if let (Some(min), Some(running)) = (
        manifest
            .min_from_version
            .as_deref()
            .and_then(Version::parse),
        Version::parse(&ctx.running_version),
    ) {
        if running < min {
            return Err(Refusal::new(
                Reason::BelowMinFromVersion,
                format!(
                    "{} is below the release's min_from_version {min}",
                    ctx.running_version
                ),
            ));
        }
    }
    let files = manifest.files_for(TARGET).ok_or_else(|| {
        Refusal::new(
            Reason::NoArtifactForTarget,
            format!("release {} has no artifact for {TARGET}", manifest.version),
        )
    })?;
    info!(
        version = %manifest.version,
        files = files.len(),
        "upgrade: manifest verified"
    );

    // The artifacts, into this version's stage.
    let stage = stage_dir(ctx, &manifest.version);
    sweep_other_stages(install, &stage);
    std::fs::create_dir_all(&stage)
        .map_err(|e| Refusal::new(Reason::Internal, format!("mkdir {}: {e}", stage.display())))?;
    let dir_url = manifest_target.with_path(&manifest_target.dir());
    let held: Vec<bool> = files
        .iter()
        .map(|file| boot_cache_holds(install, file))
        .collect();
    if install.layout == Layout::Ramboot {
        ramboot_room(install, files, &held, &stage)?;
    }
    let mut staged: Vec<(ArtifactFile, PathBuf)> = Vec::new();
    for (file, held) in files.iter().zip(held) {
        if held {
            // A role this release did not change: the boot cache already
            // holds the very file, by its hash. Nothing to fetch or move.
            info!(file = %file.name, "upgrade: the boot cache holds it already");
            continue;
        }
        let dest = stage.join(&file.name);
        let cached = cache_disposition(&dest, file.size, &file.sha256);
        if cached == Cache::Stale {
            // A file at least as large as this one that is not it: trusting
            // it by size made the first request of an upgrade fail its
            // SHA-256 (ADR-002).
            let _ = std::fs::remove_file(&dest);
        }
        if cached != Cache::Keep {
            // A smaller file here is this version's own partial download:
            // nothing else is ever written in its stage (ADR-016 decision 10).
            let have = std::fs::metadata(&dest).map_or(0, |m| m.len());
            need_space(&stage, file.size.saturating_sub(have), install.min_free_kb)?;
            fetcher
                .get_to_file(
                    &format!("{dir_url}{}", file.name),
                    &dest,
                    file.size,
                    Some(&file.sha256),
                )
                .await
                .map_err(|e| Refusal::new(Reason::DownloadFailed, e))?;
        }
        staged.push((file.clone(), dest));
    }
    check_staged(&staged)?;

    // The binary must run here before anything moves.
    if install.layout.can_prove_binary() {
        if let Some((file, path)) = staged.iter().find(|(f, _)| f.role == "server") {
            prove_binary(path, file.gzip, &target_version).await?;
        }
    }

    // The plan: swaps, restores, restart, health.
    let mut swaps = Vec::new();
    let mut restores = Vec::new();
    let rollback = &install.rollback_dir;
    std::fs::create_dir_all(rollback).map_err(|e| {
        Refusal::new(
            Reason::Internal,
            format!("mkdir {}: {e}", rollback.display()),
        )
    })?;
    if install.layout == Layout::Ramboot {
        let conf_path = install.ramboot_conf_path();
        let current = std::fs::read_to_string(&conf_path)
            .map_err(|e| Refusal::new(Reason::Internal, format!("{}: {e}", conf_path.display())))?;
        let mirror = req.mirror_base.as_deref().unwrap_or_default();
        let new_conf = ramboot_conf(&current, files, mirror);
        let staged_conf = stage.join("ramboot.conf.new");
        std::fs::write(&staged_conf, new_conf.as_bytes()).map_err(|e| {
            Refusal::new(Reason::Internal, format!("{}: {e}", staged_conf.display()))
        })?;
        let backup = rollback.join("ramboot.conf");
        copy_file(&conf_path, &backup).map_err(|e| Refusal::new(Reason::Internal, e))?;
        let sha = super::sha256_file(&staged_conf)
            .map_err(|e| Refusal::new(Reason::Internal, e.to_string()))?;
        swaps.push(Swap {
            staged: staged_conf,
            target: conf_path.clone(),
            sha256: sha,
            size: new_conf.len() as u64,
            mode: 0o600,
        });
        restores.push(Restore {
            backup,
            target: conf_path,
            mode: 0o600,
        });
    } else {
        for (file, path) in &staged {
            let Some(target) = install.files.get(&file.role) else {
                info!(role = %file.role, "upgrade: no installed file for this role; skipped");
                continue;
            };
            let mode = mode_for(&file.role);
            if target.exists() {
                let backup = rollback.join(&file.role);
                copy_file(target, &backup).map_err(|e| Refusal::new(Reason::Internal, e))?;
                restores.push(Restore {
                    backup,
                    target: target.clone(),
                    mode,
                });
            }
            swaps.push(Swap {
                staged: path.clone(),
                target: target.clone(),
                sha256: file.sha256.clone(),
                size: file.size,
                mode,
            });
        }
    }
    if let Some(config) = ctx.config_path.as_deref() {
        let backup = rollback.join("sctl.toml");
        if copy_file(Path::new(config), &backup).is_ok() {
            restores.push(Restore {
                backup,
                target: PathBuf::from(config),
                mode: 0o600,
            });
        }
    }
    let plan = Plan {
        v: 1,
        request_id: req.request_id.clone(),
        from_version: ctx.running_version.clone(),
        to_version: manifest.version.clone(),
        layout: install.layout,
        swaps,
        restores,
        restart: install.restart.clone(),
        health_url: install.health_url(&ctx.listen),
        need_tunnel: ctx
            .tunnel
            .as_ref()
            .is_some_and(|tc| tc.url.is_some() && !tc.relay),
        min_free_kb: install.min_free_kb,
        state_path: handle.path().to_path_buf(),
        log_path: stage.join("log"),
        instance_before: ctx.instance.clone(),
    };
    let plan_path = stage.join("plan.json");
    std::fs::write(
        &plan_path,
        serde_json::to_vec_pretty(&plan).unwrap_or_default(),
    )
    .map_err(|e| Refusal::new(Reason::Internal, format!("{}: {e}", plan_path.display())))?;

    // The helper: a copy of the running binary, detached, started through
    // the unit's loader words when it runs its agent under a loader (the
    // WE826's musl `libc.so --library-path`, `InstallInfo::running`).
    let helper = stage.join("helper");
    let running = install
        .running()
        .map_err(|e| Refusal::new(Reason::Internal, e))?;
    copy_file(&running.binary, &helper).map_err(|e| Refusal::new(Reason::Internal, e))?;
    set_mode(&helper, 0o755).map_err(|e| Refusal::new(Reason::Internal, e))?;
    // The old helper's log starts afresh for this attempt.
    let _ = std::fs::remove_file(&plan.log_path);
    // On `ramboot`, the staged files go onto their boot cache names after
    // the wait for recovery runs, just before `applying`: through the wait
    // the cache still holds the set `ramboot.conf` names.
    let into_cache = || {
        if install.layout == Layout::Ramboot {
            into_boot_cache(install, &staged)
        } else {
            Ok(())
        }
    };
    let applying = || {
        UpgradeState::staging(
            req.request_id.clone(),
            &ctx.running_version,
            &manifest.version,
        )
        .with_phase(Phase::Applying)
    };
    hand_off(ctx, handle, into_cache, applying, || {
        spawn_helper(
            &helper,
            &upgrade_helper_args(&stage),
            &upgrade_helper_unit(&manifest.version),
            install.layout,
            &plan.log_path,
            &running.loader,
        )
    })
    .await?;
    info!(version = %manifest.version, "upgrade: handed off to the helper");
    Ok(())
}

/// The hand-off (step 6 of `docs/upgrade.md`): wait for the Infra recovery
/// runs in progress, then `prepare` (on `ramboot`, the renames onto the boot
/// cache), then write the state `applying` builds, stamped then, and start
/// the helper with `spawn`. The helper restarts the agent: a recovery run in
/// progress, maybe a power cycle between off and on, ends first. A `prepare`
/// that fails ends the request with its refusal, still `staging`.
async fn hand_off(
    ctx: &Context,
    handle: &Handle,
    prepare: impl FnOnce() -> Result<(), Refusal>,
    applying: impl FnOnce() -> UpgradeState,
    spawn: impl FnOnce() -> Result<(), String>,
) -> Result<(), Refusal> {
    wait_for_recovery_runs(ctx).await;
    prepare()?;
    handle.set(applying());
    spawn().map_err(|e| Refusal::new(Reason::Internal, e))
}

/// Before the hand-off, wait for the Infra recovery runs in progress to
/// end, at most a run's own limit (ADR-010 decision 9): the helper's
/// restart ends the agent, and a run with it. A run begun after this can
/// still be cut, and the next start logs it with its outcome unknown.
pub async fn wait_for_recovery_runs(ctx: &Context) {
    let Some(runs) = &ctx.recovery_runs else {
        return;
    };
    let running = runs.in_progress();
    if running == 0 {
        return;
    }
    let limit = crate::infra::monitor::RECOVERY_LIMIT;
    info!(
        running,
        "upgrade: waiting for the Infra recovery runs in progress to end, at most {}s",
        limit.as_secs()
    );
    if runs.wait_idle(limit).await {
        info!("upgrade: no recovery run in progress; handing off");
    } else {
        warn!(
            running = runs.in_progress(),
            "upgrade: a recovery run is still in progress after {}s; handing off",
            limit.as_secs()
        );
    }
}

/// The upgrade's words for its helper: `upgrade-apply --stage <stage>`.
pub fn upgrade_helper_args(stage: &Path) -> Vec<OsString> {
    vec!["upgrade-apply".into(), "--stage".into(), stage.into()]
}

/// The transient unit an upgrade's helper runs as on the systemd layout.
pub fn upgrade_helper_unit(version: &str) -> String {
    format!(
        "sctl-upgrade-{}",
        version
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
    )
}

/// The command line that starts a helper, `helper <args>`: on the systemd
/// layout as the transient unit `unit`, so it lives outside the hardened
/// service's cgroup, its output appended to `log`; through `prefix` (the
/// unit's loader and its words) when the unit runs its agent that way.
pub fn helper_command(
    helper: &Path,
    args: &[OsString],
    unit: &str,
    layout: Layout,
    log: &Path,
    prefix: &[String],
) -> std::process::Command {
    if layout == Layout::Systemd {
        let mut c = std::process::Command::new("systemd-run");
        c.arg("--collect")
            .arg(format!("--unit={unit}"))
            .arg("--quiet")
            .arg(format!(
                "--property=StandardOutput=append:{}",
                log.display()
            ))
            .arg(format!("--property=StandardError=append:{}", log.display()))
            .arg(helper)
            .args(args);
        c
    } else if let Some((first, rest)) = prefix.split_first() {
        let mut c = std::process::Command::new(first);
        c.args(rest).arg(helper).args(args);
        c
    } else {
        let mut c = std::process::Command::new(helper);
        c.args(args);
        c
    }
}

/// Start `helper <args>` in its own session with its output in `log`
/// ([`helper_command`]). The upgrade starts `upgrade-apply --stage <stage>`
/// this way, and a restart on request `restart-apply --dir <dir>`
/// (ADR-014): one detached start for both.
pub fn spawn_helper(
    helper: &Path,
    args: &[OsString],
    unit: &str,
    layout: Layout,
    log: &Path,
    prefix: &[String],
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(|e| format!("{}: {e}", log.display()))?;
    let err_file = log_file
        .try_clone()
        .map_err(|e| format!("{}: {e}", log.display()))?;
    let mut command = helper_command(helper, args, unit, layout, log, prefix);
    command
        .stdin(std::process::Stdio::null())
        .stdout(log_file)
        .stderr(err_file);
    // SAFETY: setsid only changes the child's session; nothing here
    // allocates or takes a lock between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| format!("spawn helper: {e}"))?;
    if layout == Layout::Systemd {
        // systemd-run returns once the unit is started; its exit says
        // whether that worked.
        let status = child.wait().map_err(|e| format!("systemd-run: {e}"))?;
        if !status.success() {
            return Err(format!("systemd-run exited {:?}", status.code()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_parses_utc_offsets_and_fractions() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-10-02T06:00:00Z"), Some(1_790_920_800));
        assert_eq!(
            parse_rfc3339("2026-10-02T06:00:00.123Z"),
            Some(1_790_920_800)
        );
        assert_eq!(
            parse_rfc3339("2026-10-02T02:00:00-04:00"),
            Some(1_790_920_800)
        );
        assert_eq!(
            parse_rfc3339("2026-10-02T08:00:00+02:00"),
            Some(1_790_920_800)
        );
        assert_eq!(parse_rfc3339("2024-02-29T12:00:00Z"), Some(1_709_208_000));
        assert_eq!(parse_rfc3339("yesterday"), None);
        assert_eq!(parse_rfc3339("2026-13-02T06:00:00Z"), None);
        assert_eq!(parse_rfc3339("2026-10-02T06:00"), None);
    }

    /// The words a command was built with: its program, then its arguments.
    fn words(command: &std::process::Command) -> Vec<String> {
        std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|w| w.to_string_lossy().into_owned())
            .collect()
    }

    /// The upgrade's helper is started by the words it always was: the
    /// start is shared with a restart on request now (ADR-014), and what
    /// an upgrade runs did not change. Pinned word for word.
    #[test]
    fn the_upgrades_helper_is_started_by_the_words_it_always_was() {
        let (helper, stage, log) = (
            Path::new("/var/lib/sctl/upgrade/stage/0.6.8.440/helper"),
            Path::new("/var/lib/sctl/upgrade/stage/0.6.8.440"),
            Path::new("/var/lib/sctl/upgrade/stage/0.6.8.440/log"),
        );
        let build = |layout, prefix: &[String]| {
            words(&helper_command(
                helper,
                &upgrade_helper_args(stage),
                &upgrade_helper_unit("0.6.8.440"),
                layout,
                log,
                prefix,
            ))
        };
        for layout in [Layout::UsrBin, Layout::GzTmp, Layout::Ramboot] {
            assert_eq!(
                build(layout, &[]),
                [
                    "/var/lib/sctl/upgrade/stage/0.6.8.440/helper",
                    "upgrade-apply",
                    "--stage",
                    "/var/lib/sctl/upgrade/stage/0.6.8.440"
                ],
                "{}",
                layout.as_str()
            );
        }
        // Under a loader: its words first, then the helper as its argument.
        let loader = [
            "/tmp/sctl/lib/libc.so".to_string(),
            "--library-path".to_string(),
            "/tmp/sctl/lib".to_string(),
        ];
        assert_eq!(
            build(Layout::Ramboot, &loader),
            [
                "/tmp/sctl/lib/libc.so",
                "--library-path",
                "/tmp/sctl/lib",
                "/var/lib/sctl/upgrade/stage/0.6.8.440/helper",
                "upgrade-apply",
                "--stage",
                "/var/lib/sctl/upgrade/stage/0.6.8.440"
            ]
        );
        // On systemd: a transient unit named by the version, outside the
        // service's cgroup.
        assert_eq!(
            build(Layout::Systemd, &[]),
            [
                "systemd-run",
                "--collect",
                "--unit=sctl-upgrade-0-6-8-440",
                "--quiet",
                "--property=StandardOutput=append:/var/lib/sctl/upgrade/stage/0.6.8.440/log",
                "--property=StandardError=append:/var/lib/sctl/upgrade/stage/0.6.8.440/log",
                "/var/lib/sctl/upgrade/stage/0.6.8.440/helper",
                "upgrade-apply",
                "--stage",
                "/var/lib/sctl/upgrade/stage/0.6.8.440"
            ]
        );
    }

    /// A restart's helper is the running binary, started through the same
    /// words: its loader where there is one, a transient unit on systemd.
    #[test]
    fn a_restarts_helper_is_started_the_same_way_with_its_own_words() {
        let dir = Path::new("/etc/sctl/state/upgrade/restart");
        let log = dir.join("log");
        let args = crate::upgrade::restart_apply::helper_args(dir);
        let unit = crate::upgrade::restart_apply::helper_unit(1_795_000_000);
        let loader = [
            "/tmp/sctl/lib/libc.so".to_string(),
            "--library-path".to_string(),
            "/tmp/sctl/lib".to_string(),
        ];
        assert_eq!(
            words(&helper_command(
                Path::new("/tmp/sctl/sctl-server"),
                &args,
                &unit,
                Layout::Ramboot,
                &log,
                &loader
            )),
            [
                "/tmp/sctl/lib/libc.so",
                "--library-path",
                "/tmp/sctl/lib",
                "/tmp/sctl/sctl-server",
                "restart-apply",
                "--dir",
                "/etc/sctl/state/upgrade/restart"
            ]
        );
        assert_eq!(
            words(&helper_command(
                Path::new("/usr/local/bin/sctl"),
                &args,
                &unit,
                Layout::Systemd,
                &log,
                &[]
            )),
            [
                "systemd-run",
                "--collect",
                "--unit=sctl-restart-1795000000",
                "--quiet",
                "--property=StandardOutput=append:/etc/sctl/state/upgrade/restart/log",
                "--property=StandardError=append:/etc/sctl/state/upgrade/restart/log",
                "/usr/local/bin/sctl",
                "restart-apply",
                "--dir",
                "/etc/sctl/state/upgrade/restart"
            ]
        );
    }

    fn ctx(install: Option<InstallInfo>) -> Context {
        Context {
            state_dir: "/tmp/sctl-test-state".into(),
            listen: "127.0.0.1:1337".into(),
            install,
            tunnel: None,
            trust_keys: Vec::new(),
            config_path: None,
            hold: false,
            hold_file: PathBuf::from("/nonexistent/upgrade-hold"),
            running_version: "0.6.7.100".into(),
            recovery_runs: None,
            instance: None,
        }
    }

    fn req(version: &str) -> Request {
        Request {
            version: version.into(),
            ..Request::default()
        }
    }

    #[test]
    fn early_refusals_in_order() {
        let install = InstallInfo::defaults(Layout::UsrBin, "x86_64");
        let mut c = ctx(None);
        assert_eq!(
            refuse_early(&c, &req("0.6.8.1")).unwrap_err().reason,
            Reason::NoInstallJson
        );
        c.install = Some(install.clone());
        assert!(refuse_early(&c, &req("0.6.8.1")).is_ok());
        assert_eq!(
            refuse_early(&c, &req("0.6.6.1")).unwrap_err().reason,
            Reason::Downgrade
        );
        let mut down = req("0.6.6.1");
        down.allow_downgrade = true;
        assert!(refuse_early(&c, &down).is_ok());
        assert_eq!(
            refuse_early(&c, &req("nope")).unwrap_err().reason,
            Reason::ManifestInvalid
        );
        c.hold = true;
        assert_eq!(
            refuse_early(&c, &req("0.6.8.1")).unwrap_err().reason,
            Reason::Held
        );
        c.hold = false;
        c.install = Some(InstallInfo::defaults(Layout::Ramboot, "mips_24kc"));
        assert_eq!(
            refuse_early(&c, &req("0.6.8.1")).unwrap_err().reason,
            Reason::NoMirror
        );
    }

    #[test]
    fn a_window_is_judged_by_the_clock() {
        let c = ctx(Some(InstallInfo::defaults(Layout::UsrBin, "x86_64")));
        let mut r = req("0.6.8.1");
        r.not_after = Some("2020-01-01T00:00:00Z".into());
        assert_eq!(
            refuse_early(&c, &r).unwrap_err().reason,
            Reason::WindowPassed
        );
        let mut r = req("0.6.8.1");
        r.not_before = Some("2099-01-01T00:00:00Z".into());
        assert_eq!(
            refuse_early(&c, &r).unwrap_err().reason,
            Reason::WindowPassed
        );
        let mut r = req("0.6.8.1");
        r.not_before = Some("2020-01-01T00:00:00Z".into());
        r.not_after = Some("2099-01-01T00:00:00Z".into());
        assert!(refuse_early(&c, &r).is_ok());
        let mut r = req("0.6.8.1");
        r.not_after = Some("soon".into());
        assert_eq!(
            refuse_early(&c, &r).unwrap_err().reason,
            Reason::ManifestInvalid
        );
    }

    #[test]
    fn the_hold_file_refuses_with_its_reason() {
        let dir = std::env::temp_dir().join(format!("sctl-stage-hold-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hold = dir.join("upgrade-hold");
        std::fs::write(&hold, "bench in use\n").unwrap();
        let mut c = ctx(Some(InstallInfo::defaults(Layout::UsrBin, "x86_64")));
        c.hold_file = hold;
        let r = refuse_early(&c, &req("0.6.8.1")).unwrap_err();
        assert_eq!(r.reason, Reason::Held);
        assert!(r.detail.contains("bench in use"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_manifest_url_derives_from_the_tunnel() {
        let mut c = ctx(Some(InstallInfo::defaults(Layout::UsrBin, "x86_64")));
        assert_eq!(
            manifest_url(&c, &req("0.6.8.1")).unwrap_err().reason,
            Reason::Internal
        );
        let mut tc = crate::config::TunnelConfig::plain();
        tc.url = Some("wss://relay.example:8443/api/tunnel/register".into());
        c.tunnel = Some(tc);
        assert_eq!(
            manifest_url(&c, &req("0.6.8.1")).unwrap(),
            "https://relay.example:8443/api/tunnel/artifacts/0.6.8.1/release.json"
        );
        let mut r = req("0.6.8.1");
        r.manifest_url = Some("http://mirror/r.json".into());
        assert_eq!(manifest_url(&c, &r).unwrap(), "http://mirror/r.json");
    }

    #[test]
    fn a_relay_derives_the_manifest_url_from_its_own_listener() {
        let mut c = ctx(Some(InstallInfo::defaults(Layout::Systemd, "x86_64")));
        c.listen = "0.0.0.0:8443".into();
        let mut tc = crate::config::TunnelConfig::plain();
        tc.relay = true;
        c.tunnel = Some(tc.clone());
        assert_eq!(
            manifest_url(&c, &req("0.6.9.1")).unwrap(),
            "http://127.0.0.1:8443/api/tunnel/artifacts/0.6.9.1/release.json"
        );
        // An explicit URL still wins, and a relay that also names a tunnel
        // url (unusual) follows that url as a device would.
        let mut r = req("0.6.9.1");
        r.manifest_url = Some("http://mirror/r.json".into());
        assert_eq!(manifest_url(&c, &r).unwrap(), "http://mirror/r.json");
        tc.url = Some("ws://upstream:8443/api/tunnel/register".into());
        c.tunnel = Some(tc);
        assert_eq!(
            manifest_url(&c, &req("0.6.9.1")).unwrap(),
            "http://upstream:8443/api/tunnel/artifacts/0.6.9.1/release.json"
        );
    }

    #[test]
    fn a_cached_file_is_kept_by_hash_never_by_size() {
        let dir = std::env::temp_dir().join(format!("sctl-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("sctl-server.payload");
        let good = b"the payload the manifest names";
        std::fs::write(&dest, good).unwrap();
        let sha = super::super::sha256_file(&dest).unwrap();
        assert_eq!(
            cache_disposition(&dest, good.len() as u64, &sha),
            Cache::Keep
        );
        std::fs::remove_file(&dest).unwrap();
        assert_eq!(
            cache_disposition(&dest, good.len() as u64, &sha),
            Cache::Absent
        );
        // An older payload, larger than the new one: stale, not "complete".
        std::fs::write(&dest, b"an older payload that happens to be longer").unwrap();
        assert_eq!(
            cache_disposition(&dest, good.len() as u64, &sha),
            Cache::Stale
        );
        // Same size, different bytes: stale too.
        std::fs::write(&dest, b"the payload the manifest shames").unwrap();
        assert_eq!(
            cache_disposition(&dest, good.len() as u64, &sha),
            Cache::Stale
        );
        std::fs::write(&dest, &good[..10]).unwrap();
        assert_eq!(
            cache_disposition(&dest, good.len() as u64, &sha),
            Cache::Partial
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Hand off as `stage` does, with a `spawn` that starts nothing: it
    /// notes how long after `at` it was called, and the phase the agent had
    /// written by then. Bounded a second past a run's limit: on the paused
    /// clock with no other timer, a hand-off that lost its limit would wait
    /// for good, and the run would hang instead of failing.
    async fn handed_off(
        ctx: &Context,
        handle: &Handle,
        at: tokio::time::Instant,
    ) -> (std::time::Duration, Phase) {
        let started = std::cell::Cell::new(None);
        let staging = UpgradeState::staging(None, "0.6.11", "0.6.12");
        handle.set(staging.clone());
        let applying = || staging.with_phase(Phase::Applying);
        let bound = crate::infra::monitor::RECOVERY_LIMIT + std::time::Duration::from_secs(1);
        tokio::time::timeout(
            bound,
            hand_off(
                ctx,
                handle,
                || Ok(()),
                applying,
                || {
                    started.set(Some((at.elapsed(), handle.current().phase)));
                    Ok(())
                },
            ),
        )
        .await
        .expect("bounded by a run's limit")
        .expect("handed off");
        started.get().expect("the helper was started")
    }

    /// The helper's restart ends the agent, and a recovery run with it: a
    /// power cycle cut between off and on. The hand-off writes `applying`
    /// and starts the helper only once every run in progress has ended, at
    /// most a run's own limit later. Nothing here starts a helper.
    #[tokio::test(start_paused = true)]
    async fn the_hand_off_starts_the_helper_once_the_recovery_runs_end() {
        use std::time::Duration;
        use tokio::time::Instant;

        let dir = std::env::temp_dir().join(format!("sctl-stage-hand-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let handle = Handle::open(dir.to_str().unwrap());
        let runs = crate::infra::Runs::default();
        let mut ctx = ctx(None);
        ctx.recovery_runs = Some(runs.clone());

        let at = Instant::now();
        assert_eq!(
            handed_off(&ctx, &handle, at).await,
            (Duration::ZERO, Phase::Applying),
            "no run: no wait"
        );

        let run = runs.start("pdu").unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(40)).await;
            drop(run);
        });
        let at = Instant::now();
        assert_eq!(
            handed_off(&ctx, &handle, at).await,
            (Duration::from_secs(40), Phase::Applying),
            "once the run ended, `applying` written first"
        );

        let stuck = runs.start("pdu").unwrap();
        let at = Instant::now();
        assert_eq!(
            handed_off(&ctx, &handle, at).await.0,
            Duration::from_mins(5),
            "at most the run's limit"
        );

        // `sctl upgrade` from a shell is another process, with no runs in
        // reach: it does not wait (docs/upgrade.md, step 6).
        ctx.recovery_runs = None;
        let at = Instant::now();
        assert_eq!(handed_off(&ctx, &handle, at).await.0, Duration::ZERO);
        drop(stuck);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_helper_starts_through_the_units_loader_words() {
        let dir = std::env::temp_dir().join(format!("sctl-prefix-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The "helper" is a script that records how it was called; the
        // "loader" is /bin/sh, which runs it with the words that follow.
        let helper = dir.join("helper");
        let argv = dir.join("argv");
        std::fs::write(
            &helper,
            format!("#!/bin/sh\necho \"$0 $*\" > '{}'\n", argv.display()),
        )
        .unwrap();
        set_mode(&helper, 0o755).unwrap();
        let log = dir.join("log");
        let prefix = vec!["/bin/sh".to_string(), "-e".to_string()];
        spawn_helper(
            &helper,
            &upgrade_helper_args(&dir),
            &upgrade_helper_unit("0.6.9.1"),
            Layout::Ramboot,
            &log,
            &prefix,
        )
        .unwrap();
        let mut recorded = String::new();
        for _ in 0..50 {
            if let Ok(s) = std::fs::read_to_string(&argv) {
                recorded = s;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            recorded.trim(),
            format!(
                "{} upgrade-apply --stage {}",
                helper.display(),
                dir.display()
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_ramboot_conf_is_rewritten_per_role() {
        let current = "RUN_DIR='/tmp/sctl'\nSERVER_URL='http://old/s.gz'\nSERVER_SHA256='aa'\nSERVER_GZIP='1'\nPLUGIN_URL='http://old/p.gz'\nPLUGIN_SHA256='bb'\nMIN_TMP_KB='24576'\n";
        let files = vec![
            ArtifactFile {
                role: "server".into(),
                name: "sctl-server-mips_24kc.gz".into(),
                size: 1,
                sha256: "11".into(),
                gzip: true,
            },
            ArtifactFile {
                role: "plugin".into(),
                name: "sctl-comms-quectel-mips_24kc.so.gz".into(),
                size: 1,
                sha256: "22".into(),
                gzip: true,
            },
        ];
        let out = ramboot_conf(current, &files, "http://mirror/0.6.8.1/");
        assert_eq!(
            out,
            "RUN_DIR='/tmp/sctl'\nSERVER_URL='http://mirror/0.6.8.1/sctl-server-mips_24kc.gz'\nSERVER_SHA256='11'\nSERVER_GZIP='1'\nPLUGIN_URL='http://mirror/0.6.8.1/sctl-comms-quectel-mips_24kc.so.gz'\nPLUGIN_SHA256='22'\nMIN_TMP_KB='24576'\n"
        );
    }

    /// What the test's relay serves, and what it was asked.
    #[derive(Default)]
    struct Relay {
        files: std::collections::HashMap<String, Vec<u8>>,
        /// Each request: its path, and where its `Range` starts.
        asked: Vec<(String, Option<u64>)>,
    }

    impl Relay {
        /// The requests for `name`, each with where its `Range` starts.
        fn asked_for(&self, name: &str) -> Vec<Option<u64>> {
            self.asked
                .iter()
                .filter(|(path, _)| path.ends_with(&format!("/{name}")))
                .map(|(_, range)| *range)
                .collect()
        }
    }

    /// A plain HTTP/1.1 relay on loopback that serves `relay`'s files, with
    /// `Range`, and records every request.
    async fn serve_relay(relay: Arc<std::sync::Mutex<Relay>>) -> std::net::SocketAddr {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let relay = relay.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let mut range = None;
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).await.unwrap_or(0) == 0 || header == "\r\n"
                        {
                            break;
                        }
                        if let Some(r) = header.to_ascii_lowercase().strip_prefix("range: bytes=") {
                            range = r.trim().trim_end_matches('-').parse::<usize>().ok();
                        }
                    }
                    let body = {
                        let mut relay = relay.lock().unwrap();
                        relay.asked.push((path.clone(), range.map(|r| r as u64)));
                        relay.files.get(&path).cloned()
                    };
                    let (status, bytes) = match (body, range) {
                        (None, _) => ("404 Not Found", Vec::new()),
                        (Some(b), Some(from)) if from < b.len() => {
                            ("206 Partial Content", b[from..].to_vec())
                        }
                        (Some(_), Some(_)) => ("416 Range Not Satisfiable", Vec::new()),
                        (Some(b), None) => ("200 OK", b),
                    };
                    let mut stream = reader.into_inner();
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&bytes).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    /// The version a `ramboot` unit is asked for, and the one it runs.
    const TO: &str = "0.6.15.1";
    const FROM: &str = "0.6.14.1";

    /// A release's files on a `ramboot` unit: role, bundle name, boot cache
    /// name.
    const ROLES: [(&str, &str, &str); 4] = [
        ("server", "sctl-server.gz", "sctl-server.payload"),
        ("plugin", "sctl-comms.so.gz", "sctl-comms.payload"),
        ("libc", "libc.so.gz", "musl-libc.payload"),
        ("libgcc", "libgcc_s.so.1.gz", "libgcc.payload"),
    ];

    /// A payload's bytes: `size` of them, different per role and version.
    fn payload(role: &str, version: &str, size: usize) -> Vec<u8> {
        format!("{role} {version} ")
            .bytes()
            .cycle()
            .take(size)
            .collect()
    }

    /// A `ramboot` unit in a scratch directory, its boot cache holding the
    /// payloads it runs, a relay serving the release `TO`, and a stand-in
    /// for the helper: a script `/bin/sh` runs, as the unit's loader words
    /// would run the helper. Nothing else is started.
    struct RambootUnit {
        dir: PathBuf,
        install: InstallInfo,
        signer: crate::upgrade::manifest::testing::TestSigner,
        relay: Arc<std::sync::Mutex<Relay>>,
        addr: std::net::SocketAddr,
        handle: Arc<Handle>,
    }

    impl RambootUnit {
        /// `running`: each role's payload in the boot cache now. `release`:
        /// each role's file in the release `TO`.
        async fn new(tag: &str, running: &[(&str, Vec<u8>)], release: &[(&str, Vec<u8>)]) -> Self {
            let dir =
                std::env::temp_dir().join(format!("sctl-ramboot-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            for sub in ["cache", "etc", "bin", "state", "rollback"] {
                std::fs::create_dir_all(dir.join(sub)).unwrap();
            }
            let mut install = InstallInfo::defaults(Layout::Ramboot, TARGET);
            install.files.clear();
            for (role, _, cached) in ROLES {
                install
                    .files
                    .insert(role.to_string(), dir.join("cache").join(cached));
            }
            install.cache_dir = Some(dir.join("cache"));
            install.ramboot_conf = Some(dir.join("etc").join("ramboot.conf"));
            install.rollback_dir = dir.join("rollback");
            install.min_free_kb = 0;
            install.helper_prefix = vec![
                "/bin/sh".to_string(),
                dir.join("helper.sh").display().to_string(),
            ];
            std::fs::write(dir.join("bin").join("sctl-server"), b"the running binary").unwrap();
            std::fs::write(
                install.ramboot_conf_path(),
                format!(
                    "BIN='{}'\nSERVER_URL='http://mirror.example/{FROM}/sctl-server.gz'\nSERVER_SHA256='aa'\n",
                    dir.join("bin").join("sctl-server").display()
                ),
            )
            .unwrap();
            std::fs::write(dir.join("helper.sh"), "exit 0\n").unwrap();
            for (role, bytes) in running {
                std::fs::write(&install.files[*role], bytes).unwrap();
            }

            let signer = crate::upgrade::manifest::testing::TestSigner::new();
            let mut relay = Relay::default();
            let mut listed = Vec::new();
            for (role, bytes) in release {
                let name = ROLES.iter().find(|r| r.0 == *role).unwrap().1;
                listed.push(serde_json::json!({
                    "role": role,
                    "name": name,
                    "size": bytes.len(),
                    "sha256": sha256_of(bytes),
                    "gzip": true,
                }));
                relay.files.insert(format!("/r/{TO}/{name}"), bytes.clone());
            }
            let manifest = serde_json::json!({
                "v": 1,
                "version": TO,
                "channel": "candidate",
                "targets": { TARGET: { "files": listed } }
            })
            .to_string();
            relay.files.insert(
                format!("/r/{TO}/release.json.sig"),
                signer.sign(manifest.as_bytes()).into_bytes(),
            );
            relay
                .files
                .insert(format!("/r/{TO}/release.json"), manifest.into_bytes());
            let relay = Arc::new(std::sync::Mutex::new(relay));
            let addr = serve_relay(relay.clone()).await;
            let handle = Arc::new(Handle::open(dir.join("state").to_str().unwrap()));
            Self {
                dir,
                install,
                signer,
                relay,
                addr,
                handle,
            }
        }

        fn ctx(&self) -> Context {
            Context {
                state_dir: self.dir.join("state").display().to_string(),
                listen: "127.0.0.1:1".into(),
                install: Some(self.install.clone()),
                tunnel: None,
                trust_keys: vec![self.signer.public_key()],
                config_path: None,
                hold: false,
                hold_file: self.dir.join("no-hold"),
                running_version: FROM.into(),
                recovery_runs: None,
                instance: Some("the-agent-that-staged".into()),
            }
        }

        fn stage(&self) -> PathBuf {
            stage_dir_of(
                Some(&self.install),
                &self.dir.join("state").display().to_string(),
                TO,
            )
        }

        /// Serve `bytes` in place of `role`'s file, the manifest unchanged.
        fn serve_instead(&self, role: &str, bytes: Vec<u8>) {
            let name = ROLES.iter().find(|r| r.0 == role).unwrap().1;
            self.relay
                .lock()
                .unwrap()
                .files
                .insert(format!("/r/{TO}/{name}"), bytes);
        }

        /// The boot cache's file for `role`.
        fn cached(&self, role: &str) -> Vec<u8> {
            std::fs::read(&self.install.files[role]).unwrap()
        }

        /// The request for `TO`, as the fleet sends it.
        fn request(&self) -> Request {
            Request {
                version: TO.into(),
                request_id: Some("r-1".into()),
                manifest_url: Some(format!("http://{}/r/{TO}/release.json", self.addr)),
                mirror_base: Some(format!("http://mirror.example/{TO}/")),
                ..Request::default()
            }
        }

        /// One request, as the route takes it: the state `staging`, then
        /// the staging; the state it ends in.
        async fn ask(&self) -> UpgradeState {
            let req = self.request();
            self.handle
                .set(UpgradeState::staging(req.request_id.clone(), FROM, TO));
            run(self.ctx(), req, self.handle.clone()).await;
            self.handle.current()
        }
    }

    impl Drop for RambootUnit {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn sha256_of(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        crate::upgrade::hex_lower(&sha2::Sha256::digest(bytes))
    }

    /// The release `TO`: each role's file, of its own size.
    fn release() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("server", payload("server", TO, 4000)),
            ("plugin", payload("plugin", TO, 3000)),
            ("libc", payload("libc", TO, 2000)),
            ("libgcc", payload("libgcc", TO, 1000)),
        ]
    }

    fn of<'a>(files: &'a [(&str, Vec<u8>)], role: &str) -> &'a [u8] {
        &files.iter().find(|(r, _)| *r == role).unwrap().1
    }

    /// The defect of the bench WE826 (ADR-016 decision 10): the stage was
    /// the boot cache, so a running payload smaller than the new file was
    /// taken for a partial download and resumed, and the request failed
    /// its SHA-256. Each version now stages in a directory of its own: the
    /// running payloads, smaller, larger or the same size as the new files,
    /// are never resumed, and one request stages them all. A role the
    /// release did not change is kept from the cache, never fetched.
    #[tokio::test]
    async fn a_ramboot_unit_stages_in_a_directory_of_its_own_and_never_resumes_its_cache() {
        let new = release();
        let running = vec![
            ("server", payload("server", FROM, 1500)),
            ("plugin", payload("plugin", FROM, 3500)),
            ("libc", payload("libc", FROM, 2000)),
            ("libgcc", of(&new, "libgcc").to_vec()),
        ];
        let unit = RambootUnit::new("own-dir", &running, &new).await;
        // What an earlier agent's stage left in the cache, and another
        // version's stage: swept.
        let cache = unit.dir.join("cache");
        for name in LEGACY_RAMBOOT_STAGE {
            std::fs::write(cache.join(name), b"left").unwrap();
        }
        let other = cache.join("stage").join("0.6.14.9");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("helper"), b"left").unwrap();

        let ended = unit.ask().await;
        assert_eq!(ended.phase, Phase::Applying, "{ended:?}");
        let relay = unit.relay.lock().unwrap();
        for role in ["server", "plugin", "libc"] {
            let name = ROLES.iter().find(|r| r.0 == role).unwrap().1;
            assert_eq!(relay.asked_for(name), [None], "{role}: one fetch, from 0");
            assert_eq!(unit.cached(role), of(&new, role), "{role}: the new file");
        }
        assert!(
            relay.asked_for("libgcc_s.so.1.gz").is_empty(),
            "kept from the cache"
        );
        assert_eq!(unit.cached("libgcc"), of(&new, "libgcc"));
        drop(relay);
        // Staged beside the cache, never under a name the fetcher reads;
        // nothing of the set is left in the stage, the conf is.
        let stage = unit.stage();
        assert_eq!(stage, cache.join("stage").join(TO));
        assert!(stage.join("ramboot.conf.new").is_file());
        assert!(stage.join("plan.json").is_file());
        for (_, name, _) in ROLES {
            assert!(!stage.join(name).exists(), "{name} moved to the cache");
        }
        assert!(!other.exists(), "another version's stage is swept");
        for name in LEGACY_RAMBOOT_STAGE {
            assert!(
                !cache.join(name).exists(),
                "{name} of an earlier stage is swept"
            );
        }
        let plan: Plan =
            serde_json::from_slice(&std::fs::read(stage.join("plan.json")).unwrap()).unwrap();
        assert_eq!(
            plan.instance_before.as_deref(),
            Some("the-agent-that-staged")
        );
        assert_eq!(
            plan.swaps.len(),
            1,
            "on ramboot the helper swaps the conf alone"
        );
    }

    /// A partial download in this version's own stage is this version's:
    /// it is resumed where it stopped.
    #[tokio::test]
    async fn a_partial_download_in_the_versions_stage_is_resumed() {
        let new = release();
        let running: Vec<(&str, Vec<u8>)> = ROLES
            .iter()
            .map(|(role, _, _)| (*role, payload(role, FROM, 2500)))
            .collect();
        let unit = RambootUnit::new("resume", &running, &new).await;
        let stage = unit.stage();
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("sctl-server.gz"), &of(&new, "server")[..1234]).unwrap();

        let ended = unit.ask().await;
        assert_eq!(ended.phase, Phase::Applying, "{ended:?}");
        assert_eq!(
            unit.relay.lock().unwrap().asked_for("sctl-server.gz"),
            [Some(1234)]
        );
        assert_eq!(unit.cached("server"), of(&new, "server"));
    }

    /// Every file is checked before the stage answers: two files that are
    /// not the manifest's are refused once, both named and both dropped,
    /// and no file moves into the cache, the ones that matched included.
    /// The next request fetches the two again and stages the set.
    #[tokio::test]
    async fn every_file_that_fails_its_check_is_named_dropped_and_nothing_moves() {
        let new = release();
        let running: Vec<(&str, Vec<u8>)> = ROLES
            .iter()
            .map(|(role, _, _)| (*role, payload(role, FROM, 1800)))
            .collect();
        let unit = RambootUnit::new("check", &running, &new).await;
        unit.serve_instead("server", payload("not the server", TO, 4000));
        unit.serve_instead("plugin", payload("not the plugin", TO, 3000));

        let ended = unit.ask().await;
        assert_eq!(ended.outcome, Some(Outcome::NotApplied), "{ended:?}");
        assert_eq!(ended.reason, Some(Reason::Sha256Mismatch));
        let detail = ended.detail.unwrap();
        assert!(
            detail.contains("sctl-server.gz: got") && detail.contains("sctl-comms.so.gz: got"),
            "{detail}"
        );
        let stage = unit.stage();
        assert!(!stage.join("sctl-server.gz").exists());
        assert!(!stage.join("sctl-comms.so.gz").exists());
        assert!(
            stage.join("libc.so.gz").exists(),
            "a file that matched stays staged"
        );
        for (role, bytes) in &running {
            assert_eq!(&unit.cached(role), bytes, "{role}: nothing moved");
        }

        unit.serve_instead("server", of(&new, "server").to_vec());
        unit.serve_instead("plugin", of(&new, "plugin").to_vec());
        let ended = unit.ask().await;
        assert_eq!(ended.phase, Phase::Applying, "{ended:?}");
        let relay = unit.relay.lock().unwrap();
        assert_eq!(relay.asked_for("sctl-server.gz"), [None, None]);
        assert_eq!(relay.asked_for("sctl-comms.so.gz"), [None, None]);
        assert_eq!(relay.asked_for("libc.so.gz"), [None], "kept in the stage");
        drop(relay);
        for (role, bytes) in &new {
            assert_eq!(&unit.cached(role), bytes, "{role}");
        }
    }

    /// The staged files are renamed onto the boot cache only once the Infra
    /// recovery runs in progress have ended, just before `applying` is
    /// written and the helper starts (ADR-016 decision 10). Through that
    /// wait, up to a run's 300 s, the state says `staging` and the cache
    /// still holds the set `ramboot.conf` names: an agent respawned
    /// meanwhile starts from its cache, with nothing to fetch again.
    #[tokio::test]
    async fn the_cache_takes_the_staged_files_only_once_the_recovery_runs_end() {
        let new = release();
        let running: Vec<(&str, Vec<u8>)> = ROLES
            .iter()
            .map(|(role, _, _)| (*role, payload(role, FROM, 1800)))
            .collect();
        let unit = RambootUnit::new("recovery", &running, &new).await;
        let runs = crate::infra::Runs::default();
        let in_progress = runs.start("pdu").unwrap();
        let mut ctx = unit.ctx();
        ctx.recovery_runs = Some(runs);
        let req = unit.request();
        unit.handle
            .set(UpgradeState::staging(req.request_id.clone(), FROM, TO));
        let staging = tokio::spawn(run(ctx, req, unit.handle.clone()));

        // The stage is made and the helper copied: the agent waits. Each
        // download is synced to disk, which on a busy disk takes seconds.
        let helper = unit.stage().join("helper");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_mins(2);
        while !helper.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no helper copy: {:?}",
                unit.handle.current()
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(unit.handle.current().phase, Phase::Staging);
        for (role, bytes) in &running {
            assert!(unit.cached(role) == *bytes, "{role}: moved during the wait");
        }

        drop(in_progress);
        staging.await.unwrap();
        assert_eq!(unit.handle.current().phase, Phase::Applying);
        for (role, bytes) in &new {
            assert!(
                unit.cached(role) == *bytes,
                "{role}: not moved after the wait"
            );
        }
    }

    /// On `ramboot` the stage sits in RAM beside the cache until the
    /// renames, and the helper's copy of the agent is made at that peak:
    /// the room for all of it is asked for once, before the first byte, and
    /// the refusal names each part. A refusal for room drops the stage, a
    /// partial download of an earlier request included, so nothing is left
    /// pinned in RAM until the next request.
    #[tokio::test]
    async fn a_ramboot_stage_asks_for_its_whole_peak_before_the_first_byte() {
        let new = release();
        let running = vec![
            ("server", payload("server", FROM, 1500)),
            ("plugin", payload("plugin", FROM, 3500)),
            ("libc", payload("libc", FROM, 2000)),
            ("libgcc", of(&new, "libgcc").to_vec()),
        ];
        let mut unit = RambootUnit::new("room", &running, &new).await;
        let stage = unit.stage();
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("sctl-server.gz"), &of(&new, "server")[..1000]).unwrap();
        // More room kept free than any filesystem has.
        let keep_kb: u64 = 1 << 40;
        unit.install.min_free_kb = keep_kb;

        let ended = unit.ask().await;
        assert_eq!(ended.outcome, Some(Outcome::NotApplied), "{ended:?}");
        assert_eq!(ended.reason, Some(Reason::NoSpace));
        let detail = ended.detail.unwrap();
        // Still to fetch: the server's 3000 bytes past its partial, the
        // plugin's 3000 and the libc's 2000; the libgcc the cache holds is
        // not fetched. The helper: the running binary's 18 bytes.
        let fetch = 3000 + 3000 + 2000;
        let helper = "the running binary".len() as u64;
        let kb = |bytes: u64| bytes.div_ceil(1024);
        let need = kb(fetch + helper + keep_kb * 1024);
        assert!(
            detail.contains(&format!("needs {need} KB"))
                && detail.contains(&format!("{} KB still to fetch", kb(fetch)))
                && detail.contains(&format!(
                    "{} KB for the helper's copy of the agent",
                    kb(helper)
                ))
                && detail.contains(&format!("{keep_kb} KB kept free")),
            "{detail}"
        );
        let relay = unit.relay.lock().unwrap();
        assert!(
            relay
                .asked
                .iter()
                .all(|(path, _)| path.ends_with("/release.json")
                    || path.ends_with("/release.json.sig")),
            "nothing fetched: {:?}",
            relay.asked
        );
        drop(relay);
        assert!(
            !stage.exists(),
            "the stage is dropped, its partial file too"
        );
        for (role, bytes) in &running {
            assert!(unit.cached(role) == *bytes, "{role}: moved");
        }
    }

    /// The agent that staged watches the state file after the hand-off
    /// (ADR-016 decision 11): a helper whose restart did not end it writes
    /// `rolled_back`, and the agent that still answers reports it, where it
    /// said `applying` for good.
    #[tokio::test]
    async fn the_agent_that_staged_reports_what_its_helper_writes() {
        let new = release();
        let unit = RambootUnit::new("watch", &[], &new).await;
        let written = unit.dir.join("rolled-back.json");
        let state_file = unit.handle.path().to_path_buf();
        let tmp = state_file.with_extension("json.helper");
        std::fs::write(
            &written,
            serde_json::to_vec(
                &UpgradeState::staging(Some("r-1".into()), FROM, TO)
                    .with_phase(Phase::Applying)
                    .finished(Outcome::RolledBack),
            )
            .unwrap(),
        )
        .unwrap();
        // The stand-in helper: written whole beside the state, renamed
        // over it, as the helper writes it. Paths of this test's own.
        std::fs::write(
            unit.dir.join("helper.sh"),
            format!(
                "cp '{}' '{}' && mv '{}' '{}'\n",
                written.display(),
                tmp.display(),
                tmp.display(),
                state_file.display()
            ),
        )
        .unwrap();

        let state = unit.ask().await;
        assert!(
            state.phase == Phase::Applying || state.outcome == Some(Outcome::RolledBack),
            "{state:?}"
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while unit.handle.current().outcome != Some(Outcome::RolledBack) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the agent still says {:?}",
                unit.handle.current()
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(unit.handle.current().phase, Phase::Done);
    }

    /// The helper of an upgrade from a version below 0.6.15 took its lock in
    /// a `ramboot` unit's boot cache; from 0.6.15 on, in its own stage. The
    /// state records `from_version`, so the cache is looked at only for the
    /// first, and looking makes no lock file there.
    #[test]
    fn the_boot_caches_lock_is_looked_at_only_for_an_upgrade_from_before_0_6_15() {
        let dir = std::env::temp_dir().join(format!("sctl-cache-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let mut install = InstallInfo::defaults(Layout::Ramboot, TARGET);
        install.cache_dir = Some(cache.clone());
        let state_dir = dir.join("state").display().to_string();
        let holds = |from: Option<&str>| helper_holds_lock(Some(&install), &state_dir, from, TO);

        assert!(!holds(Some("0.6.14.354")));
        assert!(!cache.join("lock").exists(), "looking made no lock file");

        let lock = crate::upgrade::apply::take_lock(&cache).unwrap();
        assert!(
            holds(Some("0.6.14.354")),
            "an old helper at work in the cache"
        );
        assert!(holds(None), "a state that names no version: looked at");
        assert!(holds(Some("not a version")));
        assert!(
            !holds(Some("0.6.15.1")),
            "from 0.6.15 on, never the cache's"
        );
        assert!(!holds(Some("0.6.16")));
        drop(lock);

        // The version's own stage, whatever the version it is from.
        let stage = stage_dir_of(Some(&install), &state_dir, TO);
        std::fs::create_dir_all(&stage).unwrap();
        let lock = crate::upgrade::apply::take_lock(&stage).unwrap();
        assert!(holds(Some("0.6.15.1")));
        assert!(holds(Some("0.6.14.354")));
        drop(lock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn free_space_is_read_for_a_real_path() {
        assert!(free_bytes(Path::new("/tmp")).unwrap() > 0);
        assert!(need_space(Path::new("/tmp"), 1, 0).is_ok());
        assert_eq!(
            need_space(Path::new("/tmp"), u64::MAX / 2, 0)
                .unwrap_err()
                .reason,
            Reason::NoSpace
        );
    }
}
