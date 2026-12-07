//! System information endpoint.
//!
//! `GET /api/info` returns a comprehensive snapshot of the device: identity,
//! kernel, uptime, CPU, memory, disk, and network interfaces with IP addresses.
//!
//! ## Data sources
//!
//! | Field          | Source                                              |
//! |----------------|-----------------------------------------------------|
//! | `hostname`     | `/proc/sys/kernel/hostname`                         |
//! | `kernel`       | `/proc/version`                                     |
//! | `system_uptime_secs` | `/proc/uptime`                                |
//! | `cpu_model`    | `/proc/cpuinfo` (`model name` or `Hardware`)        |
//! | `load_average` | `/proc/loadavg`                                     |
//! | `memory`       | `/proc/meminfo`                                     |
//! | `disk`         | `statvfs("/")` syscall                              |
//! | `interfaces`   | `/proc/net/dev` + sysfs (`master`, `bridge`), `getifaddrs` for addresses |
//! | `infra`        | the Infra monitor's digest, its own cell, never the Infra lock (ADR-010) |
//! | `obd`          | `[obd]` as the config holds it (ADR-016), only when the section is there |

use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Instant;
use tracing::{debug, warn};

use crate::AppState;

#[derive(Debug, Default, Deserialize)]
pub struct InfoQuery {
    pub groups: Option<String>,
}

#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct InfoGroups {
    core: bool,
    interfaces: bool,
    disk: bool,
    tunnel: bool,
    gps: bool,
    lte: bool,
    infra: bool,
    obd: bool,
}

impl InfoGroups {
    fn all() -> Self {
        Self {
            core: true,
            interfaces: true,
            disk: true,
            tunnel: true,
            gps: true,
            lte: true,
            infra: true,
            obd: true,
        }
    }

    fn from_csv(groups: Option<&str>) -> Self {
        let Some(groups) = groups else {
            return Self::all();
        };
        let requested: HashSet<_> = groups
            .split(',')
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .collect();
        if requested.is_empty() || requested.contains("all") {
            return Self::all();
        }
        Self {
            core: requested.contains("core"),
            interfaces: requested.contains("interfaces"),
            disk: requested.contains("disk"),
            tunnel: requested.contains("tunnel"),
            gps: requested.contains("gps"),
            lte: requested.contains("lte"),
            infra: requested.contains("infra"),
            obd: requested.contains("obd"),
        }
    }
}

/// `GET /api/info` — system information snapshot.
///
/// Returns a JSON object with device serial, hostname, kernel version, uptime,
/// CPU model, load averages, memory stats, disk usage, and network interfaces
/// with IP addresses, and the `infra` group: the proof that the Infra
/// monitor is checking, which the fleet reads on the poll it already makes.
pub async fn info(
    State(state): State<AppState>,
    Query(query): Query<InfoQuery>,
) -> Result<Json<Value>, StatusCode> {
    info_with_groups(state, InfoGroups::from_csv(query.groups.as_deref())).await
}

pub(crate) async fn info_with_groups(
    state: AppState,
    groups: InfoGroups,
) -> Result<Json<Value>, StatusCode> {
    let start = Instant::now();
    let req_id = uuid::Uuid::new_v4().to_string();
    let has_lte = state.config.lte.is_some();
    debug!(
        req_id,
        has_lte,
        groups = ?groups,
        "api.info: begin"
    );

    let mut response = json!({});

    if groups.core {
        let proc_started = Instant::now();
        let hostname = read_proc_file("/proc/sys/kernel/hostname");
        let kernel = read_proc_file("/proc/version");
        let uptime_str = read_proc_file("/proc/uptime");
        let meminfo = read_proc_file("/proc/meminfo");
        let loadavg = read_proc_file("/proc/loadavg");
        let cpuinfo = read_proc_file("/proc/cpuinfo");
        let proc_ms = proc_started.elapsed().as_millis() as u64;
        debug!(req_id, proc_ms, "api.info: phase proc complete");

        #[allow(clippy::cast_sign_loss)]
        let system_uptime = uptime_str
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0) as u64;

        let (mem_total, mem_available) = parse_meminfo(&meminfo);
        let load = parse_loadavg(&loadavg);
        let cpu_model = parse_cpu_model(&cpuinfo);
        // Inspect safe_mode.flag: a best-effort read that never waits.
        let safe_mode_block =
            super::safe_mode::block(std::path::Path::new(&state.config.server.data_dir));
        response = json!({
            "serial": state.config.device.serial,
            "hostname": hostname.trim(),
            "kernel": kernel.split(' ').take(3).collect::<Vec<_>>().join(" "),
            "system_uptime_secs": system_uptime,
            "cpu_model": cpu_model,
            "load_average": load,
            "memory": {
                "total_bytes": mem_total * 1024,
                "available_bytes": mem_available * 1024,
                "used_bytes": mem_total.saturating_sub(mem_available) * 1024,
            },
            "safe_mode": safe_mode_block,
        });
    }

    if groups.interfaces {
        let interfaces_started = Instant::now();
        let interfaces = collect_interfaces(
            &req_id,
            state.config.server.include_interface_addresses_in_info,
        )
        .await;
        let interfaces_ms = interfaces_started.elapsed().as_millis() as u64;
        debug!(
            req_id,
            interfaces_ms,
            interface_count = interfaces.len(),
            "api.info: phase interfaces complete"
        );
        response["interfaces"] = json!(interfaces);
    }

    if groups.disk {
        let disk_started = Instant::now();
        // `disk` stays the root filesystem for back-compat (existing consumers
        // read disk.total_bytes/used_bytes). `disks` is the full picture — a
        // device has multiple storages (e.g. an OpenWrt unit's read-only
        // squashfs root plus a writable overlay), and reporting only `/`
        // (always 100% on squashfs) is misleading.
        let disk = get_disk_usage("/");
        let disks = collect_disks();
        let disk_ms = disk_started.elapsed().as_millis() as u64;
        debug!(
            req_id,
            disk_ms,
            disk_count = disks.len(),
            "api.info: phase disk complete"
        );
        response["disk"] = disk;
        response["disks"] = json!(disks);
    }

    if groups.tunnel {
        if let Some(ref tc) = state.config.tunnel {
            if tc.url.is_some() && !tc.relay {
                response["tunnel"] = json!({
                    "connected": state.tunnel_stats.connected.load(std::sync::atomic::Ordering::Relaxed),
                    "relay_url": tc.url,
                    "reconnects": state.tunnel_stats.reconnects.load(std::sync::atomic::Ordering::Relaxed),
                    "path": state.tunnel_stats.path(),
                    "relay_route": state.relay_route.as_ref().map(|r| r.report()),
                });
            }
        }
    }

    if groups.gps && state.config.gps.is_some() {
        let gps_lock_started = Instant::now();
        if let Some(ref comms_state) = state.comms_state {
            let cs = comms_state.lock().await;
            if let Some(ref gps) = cs.gps {
                let mut projected = json!({
                    "status": gps.get("status").cloned().unwrap_or_else(|| json!("unknown")),
                });
                if let Some(fix) = gps.get("last_fix").filter(|v| !v.is_null()) {
                    projected["latitude"] = fix.get("latitude").cloned().unwrap_or(Value::Null);
                    projected["longitude"] = fix.get("longitude").cloned().unwrap_or(Value::Null);
                    projected["altitude"] = fix.get("altitude").cloned().unwrap_or(Value::Null);
                    projected["satellites"] = fix.get("satellites").cloned().unwrap_or(Value::Null);
                    projected["speed_kmh"] = fix.get("speed_kmh").cloned().unwrap_or(Value::Null);
                    // Course over ground. The driver has parsed this since the
                    // GPS support landed (parts[6] of the +QGPSLOC reply) and
                    // serialises it into the fix, but the projection dropped it,
                    // so no consumer has ever been able to see heading. On a
                    // vehicle that is the difference between a dot and a track.
                    projected["course"] = fix.get("course").cloned().unwrap_or(Value::Null);
                    projected["hdop"] = fix.get("hdop").cloned().unwrap_or(Value::Null);
                    projected["fix_age_secs"] =
                        gps.get("fix_age_secs").cloned().unwrap_or(Value::Null);
                }
                response["gps"] = projected;
            }
        }
        let gps_lock_wait_ms = gps_lock_started.elapsed().as_millis() as u64;
        debug!(req_id, gps_lock_wait_ms, "api.info: phase gps complete");
    }

    let mut lte_lock_wait_ms = 0u64;
    if groups.lte && state.config.lte.is_some() {
        if let Some(ref comms_state) = state.comms_state {
            let lock_started = Instant::now();
            let cs = comms_state.lock().await;
            {
                lte_lock_wait_ms = lock_started.elapsed().as_millis() as u64;
            }
            let mut lte = if let Some(sig) = cs.lte.as_ref().and_then(|v| v.get("signal")) {
                sig.clone()
            } else {
                json!({"status": "no_signal"})
            };
            if let Some(modem) = cs.lte.as_ref().and_then(|v| v.get("modem")) {
                lte["modem"] = modem.clone();
            }
            lte["detected_path"] = json!(cs.detected_path.clone());
            response["lte"] = lte;
            debug!(req_id, lte_lock_wait_ms, "api.info: phase lte complete");
        }
    }

    if groups.infra {
        // Read from the digest's own cell, never under the Infra lock: a
        // lock held for good shows as `rounds` standing still.
        response["infra"] = serde_json::to_value(state.infra_digest.group()).unwrap_or_default();
    }

    if groups.obd {
        // `[obd]` never stops the agent (ADR-016 decision 2): the group
        // says why the reader is off, and with no section there is none.
        if let Some((off, field)) = state.config.obd_off() {
            let mut group = json!({"v": 1, "off": off});
            if let Some(field) = field {
                group["field"] = json!(field);
            }
            response["obd"] = group;
        }
    }

    let serialize_started = Instant::now();
    let response_body_len = serde_json::to_string(&response).map_or(0, |s| s.len());
    let serialize_ms = serialize_started.elapsed().as_millis() as u64;
    debug!(
        req_id,
        serialize_ms, response_body_len, "api.info: phase serialize complete"
    );

    let total_ms = start.elapsed().as_millis() as u64;
    if lte_lock_wait_ms >= 250 {
        warn!(
            req_id,
            total_ms, lte_lock_wait_ms, "api.info: slow LTE state lock acquisition"
        );
    }
    debug!(
        req_id,
        total_ms, lte_lock_wait_ms, response_body_len, "api.info: end"
    );

    Ok(Json(response))
}

pub(crate) fn read_proc_file(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Parse `MemTotal` and `MemAvailable` from `/proc/meminfo` content.
pub(crate) fn parse_meminfo(meminfo: &str) -> (u64, u64) {
    let mut total = 0u64;
    let mut available = 0u64;
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = parse_kb_value(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available = parse_kb_value(rest);
        }
    }
    (total, available)
}

fn parse_kb_value(s: &str) -> u64 {
    s.split_whitespace()
        .next()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Parse the 1/5/15-minute load averages from `/proc/loadavg`.
pub(crate) fn parse_loadavg(loadavg: &str) -> Vec<f64> {
    loadavg
        .split_whitespace()
        .take(3)
        .filter_map(|s| s.parse::<f64>().ok())
        .collect()
}

/// Extract the CPU model string from `/proc/cpuinfo`.
///
/// Handles both x86 (`model name`) and ARM/OpenWrt (`Hardware`) formats.
fn parse_cpu_model(cpuinfo: &str) -> String {
    for line in cpuinfo.lines() {
        if let Some(rest) = line.strip_prefix("model name") {
            if let Some(value) = rest.strip_prefix('\t').and_then(|s| s.strip_prefix(": ")) {
                return value.trim().to_string();
            }
            // Handle "model name : ..." (with spaces)
            if let Some(value) = rest.split(':').nth(1) {
                return value.trim().to_string();
            }
        }
        // ARM / OpenWrt fallback: "Hardware" line
        if let Some(rest) = line.strip_prefix("Hardware") {
            if let Some(value) = rest.split(':').nth(1) {
                return value.trim().to_string();
            }
        }
    }
    "unknown".to_string()
}

/// Collect interfaces with addresses.
/// Primary approach: `getifaddrs` for IPs + sysfs for MAC/state.
/// Fallback: /proc/net/dev + /sys/class/net for names/MAC/state only.
async fn collect_interfaces(req_id: &str, include_addresses: bool) -> Vec<Value> {
    let start = Instant::now();
    let net_dev = read_proc_file("/proc/net/dev");
    let mut interfaces = Vec::new();

    for line in net_dev.lines().skip(2) {
        let name = match line.split(':').next() {
            Some(n) => n.trim().to_string(),
            None => continue,
        };
        if name == "lo" {
            continue;
        }

        let mac = read_sys_file(&format!("/sys/class/net/{name}/address"));
        let operstate = read_sys_file(&format!("/sys/class/net/{name}/operstate"));
        let sysfs = std::path::Path::new("/sys/class/net").join(&name);

        interfaces.push(json!({
            "name": name,
            "state": operstate.trim().to_uppercase(),
            "mac": mac.trim(),
            "addresses": Value::Array(vec![]),
            "master": master_of(&sysfs),
            "bridge": sysfs.join("bridge").exists(),
        }));
    }

    if include_addresses {
        let addr_started = Instant::now();
        if let Some(addresses_by_name) = collect_interface_addresses(req_id) {
            let addr_ms = addr_started.elapsed().as_millis() as u64;
            debug!(
                req_id,
                addr_ms,
                address_interface_count = addresses_by_name.len(),
                "api.info: collect_interface_addresses complete"
            );
            for iface in &mut interfaces {
                let Some(name) = iface["name"].as_str() else {
                    continue;
                };
                if let Some(addresses) = addresses_by_name.get(name) {
                    iface["addresses"] = json!(addresses);
                }
            }
        } else {
            let addr_ms = addr_started.elapsed().as_millis() as u64;
            warn!(
                req_id,
                addr_ms, "api.info: collect_interface_addresses unavailable"
            );
        }
    } else {
        debug!(
            req_id,
            "api.info: interface address enumeration disabled by config"
        );
    }

    let total_ms = start.elapsed().as_millis() as u64;
    debug!(
        req_id,
        total_ms,
        interface_count = interfaces.len(),
        "api.info: collect_interfaces complete"
    );

    interfaces
}

/// The bridge (or bond) the interface at `sysfs` is a port of: its
/// `master` entry is a symlink to the master's own directory. None when it
/// is not enslaved.
fn master_of(sysfs: &std::path::Path) -> Option<String> {
    std::fs::read_link(sysfs.join("master"))
        .ok()?
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Enumerate interface addresses without spawning external commands.
fn collect_interface_addresses(
    req_id: &str,
) -> Option<std::collections::HashMap<String, Vec<String>>> {
    let start = Instant::now();
    let mut addresses = std::collections::HashMap::<String, Vec<String>>::new();

    unsafe {
        let mut ifaddrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&raw mut ifaddrs) != 0 {
            warn!(
                "system info: getifaddrs failed, falling back to proc/sysfs only: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }

        let mut current = ifaddrs;
        while !current.is_null() {
            let ifa = &*current;
            if !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
                let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                    .to_string_lossy()
                    .into_owned();
                if name != "lo" {
                    if let Some(addr) = format_interface_address(ifa.ifa_addr, ifa.ifa_netmask) {
                        addresses.entry(name).or_default().push(addr);
                    }
                }
            }
            current = ifa.ifa_next;
        }

        libc::freeifaddrs(ifaddrs);
    }

    for values in addresses.values_mut() {
        values.sort();
        values.dedup();
    }

    let total_ms = start.elapsed().as_millis() as u64;
    let address_count: usize = addresses.values().map(std::vec::Vec::len).sum();
    debug!(
        req_id,
        total_ms,
        interface_count = addresses.len(),
        address_count,
        "api.info: getifaddrs complete"
    );

    Some(addresses)
}

/// Format an interface address as `ip/prefixlen`.
#[allow(clippy::cast_ptr_alignment)] // kernel guarantees sockaddr alignment
unsafe fn format_interface_address(
    addr: *const libc::sockaddr,
    netmask: *const libc::sockaddr,
) -> Option<String> {
    // SAFETY: caller passes pointers straight out of getifaddrs(); addr is
    // non-null (checked by the caller) and the kernel sized the sockaddr to
    // match its own sa_family.
    match i32::from(unsafe { (*addr).sa_family }) {
        libc::AF_INET => {
            let addr_in = unsafe { &*addr.cast::<libc::sockaddr_in>() };
            let ip = std::net::Ipv4Addr::from(u32::from_be(addr_in.sin_addr.s_addr));
            let prefix = unsafe { prefix_len_v4(netmask) };
            Some(format!("{ip}/{prefix}"))
        }
        libc::AF_INET6 => {
            let addr_in6 = unsafe { &*addr.cast::<libc::sockaddr_in6>() };
            let ip = std::net::Ipv6Addr::from(addr_in6.sin6_addr.s6_addr);
            let prefix = unsafe { prefix_len_v6(netmask) };
            Some(format!("{ip}/{prefix}"))
        }
        _ => None,
    }
}

#[allow(clippy::cast_ptr_alignment)]
unsafe fn prefix_len_v4(netmask: *const libc::sockaddr) -> u32 {
    // SAFETY: null is checked first; a non-null getifaddrs netmask with
    // AF_INET family is a kernel-written sockaddr_in.
    if netmask.is_null() || i32::from(unsafe { (*netmask).sa_family }) != libc::AF_INET {
        return 0;
    }
    let mask = unsafe { &*netmask.cast::<libc::sockaddr_in>() };
    u32::from_be(mask.sin_addr.s_addr).count_ones()
}

#[allow(clippy::cast_ptr_alignment)]
unsafe fn prefix_len_v6(netmask: *const libc::sockaddr) -> u32 {
    // SAFETY: null is checked first; a non-null getifaddrs netmask with
    // AF_INET6 family is a kernel-written sockaddr_in6.
    if netmask.is_null() || i32::from(unsafe { (*netmask).sa_family }) != libc::AF_INET6 {
        return 0;
    }
    let mask = unsafe { &*netmask.cast::<libc::sockaddr_in6>() };
    mask.sin6_addr.s6_addr.iter().map(|b| b.count_ones()).sum()
}

fn read_sys_file(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Get disk usage for a filesystem via the POSIX `statvfs` syscall.
///
/// Returns `null` on failure (e.g. path doesn't exist, or `statvfs` errors).
pub(crate) fn get_disk_usage(path: &str) -> Value {
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    let Ok(c_path) = CString::new(path) else {
        return json!(null);
    };

    let mut stat = MaybeUninit::<libc::statvfs>::uninit();

    // SAFETY: statvfs is a standard POSIX call, we pass a valid C string
    // and a pointer to uninitialized but properly aligned memory.
    let ret = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };

    if ret != 0 {
        return json!(null);
    }

    // SAFETY: statvfs returned 0, so stat is fully initialized.
    let stat = unsafe { stat.assume_init() };

    #[allow(clippy::unnecessary_cast)]
    let block_size = stat.f_frsize as u64;
    let total = stat.f_blocks * block_size;
    let available = stat.f_bavail * block_size;
    let used = total - (stat.f_bfree * block_size);

    json!({
        "path": path,
        "total_bytes": total,
        "used_bytes": used,
        "available_bytes": available,
    })
}

/// Enumerate mounted filesystems and report per-mount usage for the real
/// (non-pseudo) storage volumes.
///
/// Devices have more than one storage: an OpenWrt/RUTOS unit exposes a
/// read-only squashfs root (always 100% — it's a compressed image), a writable
/// `jffs2`/`ubifs` overlay (the storage that actually fills up), a `tmpfs`
/// working area, and sometimes a separate log partition. Reporting only `/` was
/// both alarming (100%) and wrong (the overlay was invisible).
///
/// Pseudo/kernel filesystems are skipped, `overlay`-type merge mounts are
/// skipped (they mirror the underlying writable partition), and entries sharing
/// a source device + size are de-duplicated (e.g. squashfs `/` and `/rom/*`).
///
/// One mount point yields at most one entry, last one wins. The kernel lets a
/// later mount shadow an earlier one at the same path, so `/proc/mounts`
/// legitimately lists a target twice — an OpenWrt root shows `rootfs on /`
/// followed by `overlayfs:/overlay on /`. Those share neither source nor a
/// skipped fstype, so the two filters above both let them through, and a
/// consumer keying on the mount point has no way to tell which one is real.
/// Last wins because that is the filesystem actually mounted there.
pub(crate) fn collect_disks() -> Vec<Value> {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    disks_from_mounts(&mounts, &get_disk_usage)
}

/// The rules above, applied to a `/proc/mounts` body with usage supplied by the
/// caller — so the selection can be tested against a real device's mount table
/// without that device, or a filesystem, being present.
fn disks_from_mounts(mounts: &str, usage_of: &dyn Fn(&str) -> Value) -> Vec<Value> {
    const SKIP_FSTYPE: &[&str] = &[
        "proc",
        "sysfs",
        "devtmpfs",
        "devpts",
        "cgroup",
        "cgroup2",
        "debugfs",
        "tracefs",
        "securityfs",
        "pstore",
        "bpf",
        "mqueue",
        "hugetlbfs",
        "fusectl",
        "configfs",
        "ramfs",
        "autofs",
        "nsfs",
        "rpc_pipefs",
        "binfmt_misc",
        "fuse.gvfsd-fuse",
        "overlay",
        // Same merge mount, older kernels' name for it. Without this the skip
        // above misses every OpenWrt build before the rename.
        "overlayfs",
    ];

    let mut out: Vec<Value> = Vec::new();
    let mut seen: Vec<(String, u64)> = Vec::new();

    for line in mounts.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let source = parts[0];
        let target = parts[1];
        let fstype = parts[2];
        let opts = parts[3];

        if SKIP_FSTYPE.contains(&fstype) {
            continue;
        }
        // Kernel mountpoints that slipped past the fstype filter.
        if target == "/dev" || target.starts_with("/proc") || target.starts_with("/sys") {
            continue;
        }

        let usage = usage_of(target);
        let Some(total) = usage.get("total_bytes").and_then(Value::as_u64) else {
            continue;
        };
        if total == 0 {
            continue;
        }
        // De-dup bind/remount views of the same device+size (squashfs / vs /rom).
        if seen.iter().any(|(s, t)| s == source && *t == total) {
            continue;
        }
        seen.push((source.to_string(), total));

        let read_only = opts.split(',').any(|o| o == "ro");
        let entry = json!({
            "mount": target,
            "fstype": fstype,
            "source": source,
            "read_only": read_only,
            "total_bytes": total,
            "used_bytes": usage.get("used_bytes").cloned().unwrap_or(Value::Null),
            "available_bytes": usage.get("available_bytes").cloned().unwrap_or(Value::Null),
        });
        // One row per mount point: replace in place rather than appending, so a
        // shadowed target keeps its position in the list and the surviving row
        // is the mount that is actually live there.
        match out
            .iter()
            .position(|e| e.get("mount").and_then(Value::as_str) == Some(target))
        {
            Some(i) => out[i] = entry,
            None => out.push(entry),
        }
    }

    out
}

#[cfg(test)]
mod infra_group_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::FutureExt as _;
    use serde_json::{json, Value};
    use tokio::sync::Mutex;

    use super::{info_with_groups, InfoGroups};
    use crate::config::Config;
    use crate::file_access::Gate;
    use crate::infra::checks::{CheckContext, CheckResult};
    use crate::infra::monitor::{spawn_monitor_with, Checker, Timing};
    use crate::infra::{CheckSpec, Digest, Group, InfraConfig, InfraState, InfraTarget, Off};
    use crate::AppState;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sctl-info-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A state whose digest is `digest`, with an Infra state that shares it.
    fn state(dir: &std::path::Path, digest: Arc<Digest>) -> (AppState, Arc<Mutex<InfraState>>) {
        let mut config: Config = toml::from_str("").unwrap();
        config.server.data_dir = dir.join("data").display().to_string();
        let gate = Arc::new(Gate::for_agent(&config, None, None));
        let mut state = AppState::for_tests(config, gate);
        let infra = Arc::new(Mutex::new(InfraState::with_digest(
            &dir.join("state").display().to_string(),
            digest.clone(),
        )));
        state.infra_state = Some(infra.clone());
        state.infra_digest = digest;
        (state, infra)
    }

    async fn info(state: &AppState, groups: Option<&str>) -> Value {
        info_with_groups(state.clone(), InfoGroups::from_csv(groups))
            .await
            .unwrap()
            .0
    }

    fn config() -> InfraConfig {
        InfraConfig {
            version: 7,
            check_interval_secs: 60,
            targets: vec![InfraTarget {
                id: "t1".into(),
                name: "Gateway".into(),
                check: CheckSpec::Ping {
                    host: "192.0.2.1".into(),
                    timeout_ms: None,
                },
                degraded_threshold_ms: 200,
                down_after_consecutive: 3,
                up_after_consecutive: 2,
                interval_secs: None,
                recovery: None,
            }],
        }
    }

    /// Every check answers at once, and well; nothing is sent.
    fn answers_ok() -> Checker {
        Arc::new(|_: &InfraTarget, _: CheckContext| {
            async {
                CheckResult {
                    ok: true,
                    latency_ms: Some(3),
                    detail: "OK 3ms".into(),
                    ..CheckResult::default()
                }
            }
            .boxed()
        })
    }

    async fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + limit;
        while !done() {
            assert!(std::time::Instant::now() < deadline, "not within {limit:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn the_infra_group_comes_alone_with_all_and_not_with_core() {
        let dir = scratch("groups");
        let (state, _) = state(&dir, Arc::new(Digest::new(1_790_000_000_000, false)));

        let alone = info(&state, Some("infra")).await;
        assert_eq!(
            alone,
            json!({"infra": {"rounds": 0, "seq": 1, "hash": "c2ccc438d385f035", "off": "no_config"}}),
            "a unit that holds no config answers it too"
        );
        for all in [None, Some("all"), Some("core,infra")] {
            let answer = info(&state, all).await;
            assert_eq!(answer["infra"], alone["infra"], "{all:?}");
            assert!(answer.get("serial").is_some(), "{all:?}");
        }
        let core = info(&state, Some("core")).await;
        assert!(core.get("serial").is_some());
        assert!(core.get("infra").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A state whose config is `text`.
    fn state_with(dir: &std::path::Path, text: &str) -> AppState {
        let mut config: Config = toml::from_str(text).unwrap();
        config.server.data_dir = dir.join("data").display().to_string();
        let gate = Arc::new(Gate::for_agent(&config, None, None));
        AppState::for_tests(config, gate)
    }

    /// The `obd` group (ADR-016 decision 2): absent with no section, in
    /// `all` and alone, never in `core`; its answer depends on the build.
    #[tokio::test]
    async fn the_obd_group_says_why_the_reader_is_off() {
        let dir = scratch("obd");
        let none = state_with(&dir, "");
        assert!(info(&none, None).await.get("obd").is_none());
        assert!(info(&none, Some("obd")).await.get("obd").is_none());

        let usable = state_with(&dir, "[obd]\nlink = \"j1962\"\n");
        let bad = state_with(&dir, "[obd]\nlink = \"j1962\"\nadapter = 6015\n");
        #[cfg(not(feature = "obd"))]
        let (want_usable, want_bad) = (
            json!({"v": 1, "off": "not_built"}),
            json!({"v": 1, "off": "not_built"}),
        );
        #[cfg(feature = "obd")]
        let (want_usable, want_bad) = (
            json!({"v": 1, "off": "monitor_later"}),
            json!({"v": 1, "off": "config_invalid", "field": "adapter"}),
        );
        for groups in [None, Some("all"), Some("obd"), Some("core,obd")] {
            assert_eq!(
                info(&usable, groups).await["obd"],
                want_usable,
                "{groups:?}"
            );
            assert_eq!(info(&bad, groups).await["obd"], want_bad, "{groups:?}");
        }
        assert!(info(&usable, Some("core")).await.get("obd").is_none());
        // Never a value of the section.
        assert!(!info(&bad, Some("obd")).await.to_string().contains("6015"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `GET /api/health` answers without the key, and Infra state stays
    /// behind it.
    #[tokio::test]
    async fn the_infra_group_is_not_in_health() {
        let dir = scratch("health");
        let (state, _) = state(&dir, Arc::new(Digest::new(1_790_000_000_000, false)));
        let axum::Json(health) = crate::routes::health::health(axum::extract::State(state)).await;
        assert_eq!(health["status"], "ok");
        assert!(health.get("infra").is_none(), "{health}");
        assert!(!health.to_string().contains("c2ccc438d385f035"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn off_reads_safe_mode_in_an_agent_that_started_in_safe_mode() {
        let dir = scratch("safe-mode");
        let (state, infra) = state(&dir, Arc::new(Digest::new(1, true)));
        assert_eq!(
            info(&state, Some("infra")).await["infra"]["off"],
            "safe_mode"
        );
        // A config held changes nothing: safe mode keeps the monitor off.
        infra.lock().await.hold_config(config());
        assert_eq!(
            info(&state, Some("infra")).await["infra"]["off"],
            "safe_mode"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The group example of `docs/http-api.md`.
    #[test]
    fn a_steady_units_group_is_about_60_bytes() {
        let group = Group {
            rounds: 17280,
            seq: 42,
            hash: "1666903c369dff7f".into(),
            off: None,
        };
        let text = serde_json::to_string(&group).unwrap();
        assert_eq!(
            text,
            r#"{"rounds":17280,"seq":42,"hash":"1666903c369dff7f"}"#
        );
        assert_eq!(r#""infra":"#.len() + text.len(), 59);
        let off = Group {
            off: Some(Off::NoConfig),
            ..group
        };
        assert!(serde_json::to_string(&off)
            .unwrap()
            .ends_with(r#","off":"no_config"}"#));
    }

    /// With the Infra lock held for 12 s, `/api/info` answers at once and
    /// `rounds` stands still; once the lock is free, the rounds go on. Each
    /// call made while the lock is held is bounded: an answer that waited
    /// for the lock this test holds would never come, so the test fails
    /// rather than hangs.
    #[tokio::test]
    async fn with_the_infra_lock_held_info_answers_at_once_and_rounds_stand_still() {
        let dir = scratch("lock");
        let digest = Arc::new(Digest::new(1_790_000_000_000, false));
        let (state, infra) = state(&dir, digest.clone());
        infra.lock().await.hold_config(config());
        let monitor = spawn_monitor_with(infra.clone(), config(), Timing::default(), answers_ok());
        wait_until(Duration::from_secs(5), || digest.group().rounds >= 1).await;
        let group = info(&state, Some("infra")).await["infra"].clone();
        assert!(
            group.get("off").is_none(),
            "absent while a monitor runs: {group}"
        );

        let guard = infra.lock().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let held = digest.group().rounds;
        let until = std::time::Instant::now() + Duration::from_secs(12);
        while std::time::Instant::now() < until {
            let answer =
                tokio::time::timeout(Duration::from_millis(500), info(&state, Some("infra")))
                    .await
                    .expect("answered at once, without the Infra lock");
            let group = &answer["infra"];
            assert_eq!(group["rounds"], held, "no round while the lock is held");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        drop(guard);
        wait_until(Duration::from_secs(10), || digest.group().rounds > held).await;
        monitor.abort();
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod disk_tests {
    use super::{disks_from_mounts, master_of};
    use serde_json::{json, Value};

    /// Real `/proc/mounts` from a WE826 unit, the device whose duplicate
    /// `/` took a fleet page down. Read off the unit, not composed by hand.
    const WE826_MOUNTS: &str = "\
rootfs / rootfs rw 0 0
/dev/root /rom squashfs ro,relatime,errors=continue 0 0
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
tmpfs /tmp tmpfs rw,nosuid,nodev,noatime 0 0
/dev/mtdblock3 /overlay jffs2 rw,noatime 0 0
overlayfs:/overlay / overlayfs rw,noatime,lowerdir=/,upperdir=/overlay/upper 0 0
tmpfs /dev tmpfs rw,nosuid,noexec,noatime,size=512k,mode=755 0 0
devpts /dev/pts devpts rw,nosuid,noexec,noatime,mode=600 0 0
";

    fn sized(total: u64) -> Value {
        json!({ "total_bytes": total, "used_bytes": total / 3, "available_bytes": total / 2 })
    }

    /// Distinct sizes per target, so the (source, size) de-dup cannot be the
    /// thing that happens to collapse the duplicate — only the mount rule can.
    fn usage(target: &str) -> Value {
        match target {
            "/" | "/overlay" => sized(851_968),
            "/rom" => sized(14_155_776),
            "/tmp" => sized(64_507_904),
            _ => sized(0),
        }
    }

    fn mounts_of(disks: &[Value]) -> Vec<&str> {
        disks
            .iter()
            .filter_map(|d| d.get("mount").and_then(Value::as_str))
            .collect()
    }

    #[test]
    fn master_of_names_the_bridge_a_port_belongs_to() {
        let root = std::env::temp_dir().join(format!("sctl-info-master-{}", std::process::id()));
        let port = root.join("lan1");
        std::fs::create_dir_all(&port).unwrap();
        // sysfs links a port's `master` to the bridge's own directory.
        std::os::unix::fs::symlink("../br-lan", port.join("master")).unwrap();
        assert_eq!(master_of(&port).as_deref(), Some("br-lan"));
        assert_eq!(master_of(&root.join("br-lan")), None, "no master entry");
        assert_eq!(master_of(&root.join("absent")), None, "no such interface");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_target_reported_twice_yields_one_row() {
        let disks = disks_from_mounts(WE826_MOUNTS, &usage);
        assert_eq!(mounts_of(&disks), vec!["/", "/rom", "/tmp", "/overlay"]);
    }

    #[test]
    fn merge_mounts_are_skipped_under_either_kernel_name() {
        for fstype in ["overlay", "overlayfs"] {
            let table = format!("merged:/x /merged {fstype} rw 0 0\n");
            assert!(
                disks_from_mounts(&table, &|_| sized(1_000)).is_empty(),
                "{fstype} merge mount should not be reported"
            );
        }
    }

    #[test]
    fn the_live_mount_wins_when_one_shadows_another() {
        let table = "\
rootfs / rootfs rw 0 0
/dev/sda1 / ext4 rw 0 0
";
        let disks = disks_from_mounts(table, &|_| sized(4_096));
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0]["fstype"], "ext4");
        assert_eq!(disks[0]["source"], "/dev/sda1");
    }

    #[test]
    fn pseudo_filesystems_and_zero_sized_volumes_are_left_out() {
        let disks = disks_from_mounts(WE826_MOUNTS, &usage);
        for skipped in ["/proc", "/sys", "/dev", "/dev/pts"] {
            assert!(!mounts_of(&disks).contains(&skipped), "{skipped} leaked in");
        }
    }
}
