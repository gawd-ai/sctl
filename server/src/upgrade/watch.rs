//! What the running agent does about the state file it did not write: at
//! start it reconciles what the previous process (or the helper) left, and
//! while the helper works it watches the file (inotify, no polling) and
//! publishes what the helper writes. On `ramboot`, once the outcome is
//! final and the helper is gone, it removes the upgrade's stage.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use super::install::InstallInfo;
use super::state::{Handle, Outcome, Phase, UpgradeState};
use super::Reason;

/// How long the watcher waits, once the helper wrote its outcome, for the
/// helper to let go of its stage's lock. The helper exits right after it
/// writes, and its lock goes with it; one that still holds it after this
/// keeps its stage, for the next start or request to remove.
const RELEASE_WAIT: Duration = Duration::from_secs(30);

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
///   which the boot fetcher discards and fetches again. Its stage is kept:
///   a cut download resumes from it.
///
/// On `ramboot`, the stage of an upgrade settled here (a lost helper), or
/// found settled with an outcome only a hand-off gives (`ok`,
/// `rolled_back`, `needs_hands`), is removed once no helper holds its lock
/// ([`super::stage::remove_settled_stage`]): it is in RAM and holds the
/// helper's copy of the agent. A `not_applied` found settled keeps its
/// stage, which may be a cut download's.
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
            handle.set(settled.clone());
            super::stage::remove_settled_stage(install, state_dir, &settled);
            false
        }
        Phase::Staging => {
            handle.set(state.not_applied(Reason::HelperLost, "the agent restarted while staging"));
            false
        }
        Phase::Done => {
            if super::stage::reached_the_helper(&state) {
                super::stage::remove_settled_stage(install, state_dir, &state);
            }
            false
        }
        Phase::Idle => false,
    }
}

/// Watch the state file's directory until the state is `done`, publishing
/// every write. Returns when the outcome is in, or when inotify is not
/// available (the state is then reported when the agent next starts). On
/// `ramboot` it then removes the upgrade's stage once the helper is gone
/// ([`remove_stage_once_released`]): the stage is in RAM, and a watched
/// upgrade reached its helper, whatever its outcome.
pub async fn watch_until_done(
    handle: Arc<Handle>,
    install: Option<InstallInfo>,
    state_dir: String,
) {
    let Some(dir) = handle.path().parent().map(Path::to_path_buf) else {
        return;
    };
    let watched = handle.clone();
    watch_file(dir, "state.json", move |written| {
        let Some(state) = watched.reload() else {
            return false;
        };
        if written {
            info!(phase = ?state.phase, outcome = ?state.outcome, "upgrade: the helper wrote its state");
        }
        state.phase == Phase::Done
    })
    .await;
    let settled = handle.current();
    if settled.phase == Phase::Done {
        remove_stage_once_released(&handle, install.as_ref(), &state_dir, &settled).await;
    }
}

/// Once the helper wrote its outcome: wait for it to let go of its stage's
/// lock (it exits right after it writes; the lock's file is closed with
/// it, which inotify sees, at most [`RELEASE_WAIT`]), then remove the
/// stage ([`super::stage::remove_settled_stage`], which keeps a stage
/// whose lock is still held). Left alone while a request is staging, which
/// owns the stages and sweeps the others, and when the state moved on.
async fn remove_stage_once_released(
    handle: &Handle,
    install: Option<&InstallInfo>,
    state_dir: &str,
    settled: &UpgradeState,
) {
    if !super::stage::drops_settled_stages(install) {
        return;
    }
    let Some(version) = settled.to_version.as_deref() else {
        return;
    };
    let from = settled.from_version.as_deref();
    let held = || super::stage::held_lock(install, state_dir, from, version);
    if let Some(dir) = held() {
        let released =
            tokio::time::timeout(RELEASE_WAIT, watch_file(dir, "lock", |_| held().is_none())).await;
        if released.is_err() {
            warn!(
                "upgrade: the helper of {version} still holds its lock {}s after its outcome; its stage is kept",
                RELEASE_WAIT.as_secs()
            );
            return;
        }
    }
    let Ok(_staging) = handle.in_flight.try_lock() else {
        info!("upgrade: a request is staging; the stage of {version} is left to its sweep");
        return;
    };
    if handle.reload().as_ref() != Some(settled) {
        return;
    }
    super::stage::remove_settled_stage(install, state_dir, settled);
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
    use crate::upgrade::state;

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
        assert!(!stage.exists(), "the settled upgrade's stage is removed");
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
        let watcher = tokio::spawn(watch_until_done(
            handle.clone(),
            None,
            dir.display().to_string(),
        ));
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

    /// The upgrade the stage tests settle: from 0.6.15 on, so its helper's
    /// lock is in its own stage.
    const FROM: &str = "0.6.15.1";
    const TO: &str = "0.6.16.1";

    /// A `ramboot` unit in a scratch directory: its boot cache holding the
    /// payloads it runs, under the names the boot fetcher reads.
    struct Ramboot {
        dir: std::path::PathBuf,
        install: InstallInfo,
        state_dir: String,
        handle: Arc<Handle>,
        payloads: Vec<(std::path::PathBuf, Vec<u8>)>,
    }

    impl Ramboot {
        fn new(tag: &str) -> Self {
            use crate::upgrade::install::Layout;
            let (dir, handle) = bench(tag);
            let cache = dir.join("cache");
            std::fs::create_dir_all(&cache).unwrap();
            let mut install = InstallInfo::defaults(Layout::Ramboot, "mips_24kc");
            install.cache_dir = Some(cache.clone());
            let mut payloads = Vec::new();
            for (role, name) in [
                ("server", "sctl-server.payload"),
                ("plugin", "sctl-comms.payload"),
                ("libc", "musl-libc.payload"),
                ("libgcc", "libgcc.payload"),
            ] {
                let path = cache.join(name);
                let bytes = format!("the {role} the unit runs").into_bytes();
                std::fs::write(&path, &bytes).unwrap();
                install.files.insert(role.to_string(), path.clone());
                payloads.push((path, bytes));
            }
            let state_dir = dir.display().to_string();
            Self {
                dir,
                install,
                state_dir,
                handle,
                payloads,
            }
        }

        fn cache(&self) -> std::path::PathBuf {
            self.dir.join("cache")
        }

        fn stage(&self) -> std::path::PathBuf {
            crate::upgrade::stage::stage_dir_of(Some(&self.install), &self.state_dir, TO)
        }

        /// The stage as a helper leaves it once the files went onto the
        /// cache: its copy of the agent, its plan, its log, the conf and
        /// its lock's file.
        fn leave_stage(&self) {
            let stage = self.stage();
            std::fs::create_dir_all(&stage).unwrap();
            for (name, bytes) in [
                ("helper", &b"the helper's copy of the agent"[..]),
                ("plan.json", b"{}"),
                ("log", b"upgrade-apply: what the helper did\n"),
                ("ramboot.conf.new", b"SERVER_SHA256='bb'\n"),
                ("lock", b""),
            ] {
                std::fs::write(stage.join(name), bytes).unwrap();
            }
        }

        fn start(&self, running: &str) -> bool {
            reconcile(&self.handle, Some(&self.install), &self.state_dir, running)
        }

        fn assert_payloads_untouched(&self) {
            for (path, bytes) in &self.payloads {
                assert_eq!(
                    &std::fs::read(path).unwrap(),
                    bytes,
                    "{}: untouched",
                    path.display()
                );
            }
        }
    }

    impl Drop for Ramboot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn applying() -> UpgradeState {
        UpgradeState::staging(Some("r-1".into()), FROM, TO).with_phase(Phase::Applying)
    }

    /// The bench finding: after an upgrade ended `done` `ok`, and after a
    /// restart on request, the stage of the running version still held
    /// the helper's copy of the agent, its plan, log and conf, in RAM
    /// until the next upgrade or a reboot. A starting agent that finds the
    /// upgrade settled removes its stage; the payloads stay. On another
    /// layout the stage is on persistent storage and stays, as before.
    #[test]
    fn a_settled_upgrades_stage_is_removed_at_start() {
        let unit = Ramboot::new("settled");
        for (outcome, running) in [(Outcome::Ok, TO), (Outcome::RolledBack, FROM)] {
            unit.leave_stage();
            unit.handle.set(applying().finished(outcome));
            assert!(!unit.start(running));
            assert!(!unit.stage().exists(), "{outcome:?}: the stage is removed");
            assert_eq!(unit.handle.current().outcome, Some(outcome));
            unit.assert_payloads_untouched();
        }

        let elsewhere = unit.dir.join("upgrade").join("stage").join(TO);
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("helper"), b"a copy").unwrap();
        unit.handle.set(applying().finished(Outcome::Ok));
        assert!(!reconcile(&unit.handle, None, &unit.state_dir, TO));
        assert!(
            elsewhere.join("helper").exists(),
            "a stage on persistent storage stays"
        );
    }

    /// A stage whose lock a helper holds is kept, its outcome written or
    /// not, and removed once no helper holds it.
    #[test]
    fn a_stage_whose_lock_is_held_is_kept() {
        let unit = Ramboot::new("held");
        unit.leave_stage();
        unit.handle.set(applying().finished(Outcome::Ok));
        let lock = crate::upgrade::apply::take_lock(&unit.stage()).unwrap();
        assert!(!unit.start(TO));
        for name in ["helper", "plan.json", "log", "ramboot.conf.new", "lock"] {
            assert!(unit.stage().join(name).exists(), "{name}: kept");
        }
        drop(lock);
        assert!(!unit.start(TO));
        assert!(!unit.stage().exists(), "removed once the lock is free");
        unit.assert_payloads_untouched();
    }

    /// An upgrade `applying` keeps its stage while its helper works: the
    /// start watches it. The watcher, once the helper wrote its outcome,
    /// keeps the stage while the helper still holds its lock and removes
    /// it when the helper lets go.
    #[tokio::test]
    async fn an_applying_stage_is_kept_until_its_helper_wrote_and_let_go() {
        let unit = Ramboot::new("applying");
        unit.leave_stage();
        let lock = crate::upgrade::apply::take_lock(&unit.stage()).unwrap();
        unit.handle.set(applying());
        assert!(unit.start(TO), "the helper is at work");
        assert!(unit.stage().join("helper").exists(), "kept while applying");

        let watcher = tokio::spawn(watch_until_done(
            unit.handle.clone(),
            Some(unit.install.clone()),
            unit.state_dir.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(unit.stage().join("helper").exists(), "kept while applying");
        // The helper writes its outcome, still holding its lock.
        state::save(unit.handle.path(), &applying().finished(Outcome::Ok)).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while unit.handle.current().outcome != Some(Outcome::Ok) {
            assert!(tokio::time::Instant::now() < deadline, "no outcome seen");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            unit.stage().join("helper").exists(),
            "kept while the helper holds its lock"
        );

        // The helper exits; its lock goes with it.
        drop(lock);
        tokio::time::timeout(Duration::from_secs(10), watcher)
            .await
            .expect("the watcher returns once the stage is removed")
            .unwrap();
        assert!(!unit.stage().exists(), "removed once the helper let go");
        unit.assert_payloads_untouched();
    }

    /// A cut download's stage is kept to resume, whether the request ended
    /// `not_applied` or the agent restarted while it fetched; the same
    /// stage, once the retry reached its helper and settled, is removed.
    #[test]
    fn a_cut_downloads_stage_is_kept() {
        let unit = Ramboot::new("cut");
        let partial = unit.stage().join("sctl-server.gz");
        std::fs::create_dir_all(unit.stage()).unwrap();
        std::fs::write(&partial, b"the first 1234 bytes").unwrap();
        let staging = || UpgradeState::staging(Some("r-1".into()), FROM, TO);

        unit.handle
            .set(staging().not_applied(Reason::DownloadFailed, "the link went down"));
        assert!(!unit.start(FROM));
        assert!(partial.exists(), "a cut download is kept to resume");

        unit.handle.set(staging());
        assert!(!unit.start(FROM));
        assert_eq!(unit.handle.current().reason, Some(Reason::HelperLost));
        assert!(partial.exists(), "an agent cut while it fetched keeps it");

        // The retry resumed it, handed off, and its helper rolled back.
        std::fs::remove_file(&partial).unwrap();
        unit.leave_stage();
        unit.handle.set(applying().finished(Outcome::RolledBack));
        assert!(!unit.start(FROM));
        assert!(!unit.stage().exists(), "the settled retry's stage goes");
        unit.assert_payloads_untouched();
    }

    /// A `needs_hands` stage keeps the helper's log, the whole record for
    /// the person the outcome asks for (the state carries its last KiB);
    /// the rest goes.
    #[test]
    fn a_needs_hands_stage_keeps_its_log_alone() {
        let unit = Ramboot::new("hands");
        unit.leave_stage();
        unit.handle.set(applying().finished(Outcome::NeedsHands));
        assert!(!unit.start(FROM));
        let left: Vec<String> = std::fs::read_dir(unit.stage())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["log"]);
        assert_eq!(
            std::fs::read(unit.stage().join("log")).unwrap(),
            b"upgrade-apply: what the helper did\n"
        );
        unit.assert_payloads_untouched();
    }

    /// The helper of an upgrade from a version below 0.6.15 staged in the
    /// boot cache itself: once settled and its lock in the cache free, what
    /// it left there goes, and only that. The payloads the unit runs, the
    /// names the boot fetcher reads, stay byte for byte.
    #[test]
    fn the_cache_payloads_are_untouched() {
        let unit = Ramboot::new("payloads");
        let cache = unit.cache();
        let left = ["helper", "plan.json", "log", "ramboot.conf.new", "lock"];
        for name in left {
            std::fs::write(cache.join(name), b"left by the helper").unwrap();
        }
        let from_before = || {
            UpgradeState::staging(Some("r-1".into()), "0.6.14.354", TO)
                .with_phase(Phase::Applying)
                .finished(Outcome::Ok)
        };
        unit.handle.set(from_before());
        let lock = crate::upgrade::apply::take_lock(&cache).unwrap();
        assert!(!unit.start(TO));
        for name in left {
            assert!(
                cache.join(name).exists(),
                "{name}: kept while its lock is held"
            );
        }
        drop(lock);
        assert!(!unit.start(TO));
        for name in left {
            assert!(!cache.join(name).exists(), "{name}: removed");
        }
        unit.assert_payloads_untouched();
        let names: Vec<String> = std::fs::read_dir(&cache)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "stage")
            .collect();
        assert_eq!(names.len(), unit.payloads.len(), "{names:?}");
    }
}
