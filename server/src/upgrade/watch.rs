//! What the running agent does about the state file it did not write: at
//! start it reconciles what the previous process (or the helper) left, and
//! while the helper works it watches the file (inotify, no polling) and
//! publishes what the helper writes.

use std::path::Path;
use std::sync::Arc;

use tracing::{info, warn};

use super::install::InstallInfo;
use super::state::{Handle, Outcome, Phase};
use super::Reason;

/// nix's Inotify offers `AsFd`; tokio's AsyncFd wants `AsRawFd`.
struct Watched(nix::sys::inotify::Inotify);

impl std::os::unix::io::AsRawFd for Watched {
    fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
        use std::os::unix::io::AsFd;
        self.0.as_fd().as_raw_fd()
    }
}

/// At start: settle a state the previous process left in flight.
///
/// - `applying` with the helper's lock free: the helper is gone without
///   writing an outcome. The running version says how it ended: the target
///   version running is `ok`, the old version running is `rolled_back`.
/// - `applying` with the lock held: the helper is at it; the caller watches.
///   The lock is looked for where the helper takes it, the stage the
///   upgrade route names ([`super::stage::helper_holds_lock`]): on
///   `ramboot`, in the boot cache's `stage/<version>/`, and for an upgrade
///   from a version below 0.6.15 in the cache itself.
/// - `staging`: the agent restarted mid-stage; nothing the unit runs from
///   moved. On `ramboot` the renames onto the boot cache are the last step
///   before `applying`, after the wait for recovery runs: an agent cut
///   among them leaves a cache whose files `ramboot.conf` does not name,
///   which the boot fetcher discards and fetches again.
///
/// Returns whether the helper is still working.
pub fn reconcile(
    handle: &Handle,
    install: Option<&InstallInfo>,
    state_dir: &str,
    running_version: &str,
) -> bool {
    let state = handle.current();
    match state.phase {
        Phase::Applying => {
            let version = state.to_version.as_deref().unwrap_or_default();
            let from = state.from_version.as_deref();
            if super::stage::helper_holds_lock(install, state_dir, from, version) {
                info!("upgrade: the helper is still at it; watching its outcome");
                return true;
            }
            let running = super::version::Version::parse(running_version);
            let is = |v: &Option<String>| {
                v.as_deref().and_then(super::version::Version::parse) == running
            };
            let settled = if is(&state.to_version) {
                info!("upgrade: the helper did not report, and the new version is running: ok");
                let mut s = state.clone();
                s.detail =
                    Some("the helper did not report; the new version is running".to_string());
                s.finished(Outcome::Ok)
            } else if is(&state.from_version) {
                warn!("upgrade: the helper did not report, and the old version is running: rolled back");
                let mut s = state.clone();
                s.detail =
                    Some("the helper did not report; the previous version is running".to_string());
                s.finished(Outcome::RolledBack)
            } else {
                state.clone().not_applied(
                    Reason::HelperLost,
                    format!("the helper did not report; {running_version} is running"),
                )
            };
            handle.set(settled);
            false
        }
        Phase::Staging => {
            handle.set(state.not_applied(Reason::HelperLost, "the agent restarted while staging"));
            false
        }
        Phase::Idle | Phase::Done => false,
    }
}

/// Watch the state file's directory until the state is `done`, publishing
/// every write. Returns when the outcome is in, or when inotify is not
/// available (the state is then reported when the agent next starts).
pub async fn watch_until_done(handle: Arc<Handle>) {
    let Some(dir) = handle.path().parent().map(Path::to_path_buf) else {
        return;
    };
    watch_file(dir, "state.json", move |written| {
        let Some(state) = handle.reload() else {
            return false;
        };
        if written {
            info!(phase = ?state.phase, outcome = ?state.outcome, "upgrade: the helper wrote its state");
        }
        state.phase == Phase::Done
    })
    .await;
}

/// Watch `dir` for writes of the file `name` (inotify, no polling) until
/// `done` says so. `done` re-reads the file and answers whether its record
/// has ended; it is asked once before the first event (`false`), since the
/// writer may have finished before the watch began, then at every write
/// (`true`). Returns when `done` answers true, or when the directory cannot
/// be watched.
pub async fn watch_file(
    dir: std::path::PathBuf,
    name: &'static str,
    mut done: impl FnMut(bool) -> bool + Send,
) {
    use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
    let inotify = match Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC) {
        Ok(i) => i,
        Err(e) => {
            warn!("upgrade: inotify unavailable ({e}); the outcome is reported at the next start");
            return;
        }
    };
    if let Err(e) = inotify.add_watch(
        &dir,
        AddWatchFlags::IN_CLOSE_WRITE | AddWatchFlags::IN_MOVED_TO,
    ) {
        warn!("upgrade: cannot watch {}: {e}", dir.display());
        return;
    }
    let fd = match tokio::io::unix::AsyncFd::new(Watched(inotify)) {
        Ok(fd) => fd,
        Err(e) => {
            warn!("upgrade: cannot watch {}: {e}", dir.display());
            return;
        }
    };
    // The writer may have finished before the watch began.
    if done(false) {
        return;
    }
    loop {
        let mut guard = match fd.readable().await {
            Ok(g) => g,
            Err(e) => {
                warn!("upgrade: watch ended: {e}");
                return;
            }
        };
        match guard.try_io(|inner| {
            inner
                .get_ref()
                .0
                .read_events()
                .map_err(std::io::Error::from)
        }) {
            Ok(Ok(events)) => {
                if events
                    .iter()
                    .any(|e| e.name.as_deref().is_some_and(|n| n == name))
                    && done(true)
                {
                    return;
                }
            }
            Ok(Err(e)) => {
                warn!("upgrade: watch read: {e}");
                return;
            }
            Err(_would_block) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upgrade::state::{self, UpgradeState};

    fn bench(tag: &str) -> (std::path::PathBuf, Arc<Handle>) {
        let dir = std::env::temp_dir().join(format!("sctl-watch-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("upgrade").join("stage")).unwrap();
        let handle = Arc::new(Handle::open(dir.to_str().unwrap()));
        (dir, handle)
    }

    #[test]
    fn a_lost_helper_is_settled_by_the_running_version() {
        let (dir, handle) = bench("lost");
        let state_dir = dir.to_str().unwrap();
        std::fs::create_dir_all(dir.join("upgrade").join("stage").join("0.6.8.2")).unwrap();
        let settle = |running: &str| reconcile(&handle, None, state_dir, running);
        handle.set(UpgradeState::staging(None, "0.6.7.1", "0.6.8.2").with_phase(Phase::Applying));
        assert!(!settle("0.6.8.2"));
        assert_eq!(handle.current().outcome, Some(Outcome::Ok));

        handle.set(UpgradeState::staging(None, "0.6.7.1", "0.6.8.2").with_phase(Phase::Applying));
        assert!(!settle("0.6.7.1"));
        assert_eq!(handle.current().outcome, Some(Outcome::RolledBack));

        handle.set(UpgradeState::staging(None, "0.6.7.1", "0.6.8.2").with_phase(Phase::Applying));
        assert!(!settle("0.5.0.0"));
        assert_eq!(handle.current().reason, Some(Reason::HelperLost));

        handle.set(UpgradeState::staging(None, "0.6.7.1", "0.6.8.2"));
        assert!(!settle("0.6.7.1"));
        assert_eq!(handle.current().reason, Some(Reason::HelperLost));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_working_helper_is_left_alone() {
        let (dir, handle) = bench("alive");
        let stage = dir.join("upgrade").join("stage").join("0.6.8.2");
        std::fs::create_dir_all(&stage).unwrap();
        let _lock = crate::upgrade::apply::take_lock(&stage).unwrap();
        handle.set(UpgradeState::staging(None, "0.6.7.1", "0.6.8.2").with_phase(Phase::Applying));
        assert!(reconcile(&handle, None, dir.to_str().unwrap(), "0.6.8.2"));
        assert_eq!(handle.current().phase, Phase::Applying);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A starting `ramboot` agent looks for the helper's lock where the
    /// helper takes it, as the upgrade route does (ADR-016 decision 11):
    /// the boot cache's `stage/<version>/`, and the cache itself, where the
    /// helper of an agent before ADR-016 takes it. Not under the state
    /// directory, where no `ramboot` helper ever held one; and a stage a
    /// reboot emptied holds none, so the state on flash is settled, not
    /// watched for good.
    #[test]
    fn a_ramboot_agent_finds_the_helpers_lock_where_the_helper_takes_it() {
        use crate::upgrade::install::Layout;
        let (dir, handle) = bench("ramboot");
        let state_dir = dir.to_str().unwrap();
        let mut install = InstallInfo::defaults(Layout::Ramboot, "mips_24kc");
        let cache = dir.join("cache");
        install.cache_dir = Some(cache.clone());
        let stage = crate::upgrade::stage::stage_dir_of(Some(&install), state_dir, "0.6.8.2");
        assert_eq!(stage, cache.join("stage").join("0.6.8.2"));
        std::fs::create_dir_all(&stage).unwrap();
        let applying =
            || UpgradeState::staging(None, "0.6.7.1", "0.6.8.2").with_phase(Phase::Applying);

        // The helper at work in the version's stage.
        handle.set(applying());
        let lock = crate::upgrade::apply::take_lock(&stage).unwrap();
        assert!(reconcile(&handle, Some(&install), state_dir, "0.6.8.2"));
        assert_eq!(handle.current().phase, Phase::Applying);
        drop(lock);

        // An earlier agent's helper, at work in the cache itself.
        let lock = crate::upgrade::apply::take_lock(&cache).unwrap();
        assert!(reconcile(&handle, Some(&install), state_dir, "0.6.8.2"));
        drop(lock);

        // A lock held under the state directory is no ramboot helper's.
        let elsewhere = dir.join("upgrade").join("stage").join("0.6.8.2");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let lock = crate::upgrade::apply::take_lock(&elsewhere).unwrap();
        assert!(!reconcile(&handle, Some(&install), state_dir, "0.6.8.2"));
        assert_eq!(handle.current().outcome, Some(Outcome::Ok));
        drop(lock);

        // A reboot emptied `/tmp`: the state on flash is settled.
        handle.set(applying());
        std::fs::remove_dir_all(&cache).unwrap();
        assert!(!reconcile(&handle, Some(&install), state_dir, "0.6.7.1"));
        assert_eq!(handle.current().outcome, Some(Outcome::RolledBack));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_watcher_publishes_what_another_process_writes() {
        let (dir, handle) = bench("inotify");
        handle.set(UpgradeState::staging(None, "0.6.7.1", "0.6.8.2").with_phase(Phase::Applying));
        let path = handle.path().to_path_buf();
        let watcher = tokio::spawn(watch_until_done(handle.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let done = UpgradeState::staging(None, "0.6.7.1", "0.6.8.2").finished(Outcome::Ok);
        state::save(&path, &done).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), watcher)
            .await
            .expect("the watcher returns on done")
            .unwrap();
        assert_eq!(handle.current().outcome, Some(Outcome::Ok));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
