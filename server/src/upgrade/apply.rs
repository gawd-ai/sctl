//! The helper's half of an upgrade: `sctl upgrade-apply --stage <dir>`,
//! run detached from the service by [`super::stage`]. It swaps the staged
//! files into place, restarts the service, waits for the new agent's
//! health, and restores the rollback set when health does not come. It is
//! plain synchronous code: the fewer moving parts, the fewer ways to leave a
//! box half-swapped.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::stage::Plan;
use super::state::{self, Outcome, Phase, UpgradeState};
use super::version::Version;

/// Health must pass twice, this far apart, within [`HEALTH_WINDOW`].
pub const HEALTH_INTERVAL: Duration = Duration::from_secs(5);
/// After the restart, how long health may take.
pub const HEALTH_WINDOW: Duration = Duration::from_mins(3);
/// Consecutive healthy answers needed.
pub const HEALTH_PASSES: u32 = 2;
/// Before touching anything: the 202 and the state push must leave first.
pub(crate) const SETTLE: Duration = Duration::from_secs(2);

/// One answer of health.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub version: String,
    pub tunnel: bool,
    /// The process that answered (ADR-014 decision 6); `None` from an agent
    /// before 0.6.14, which has none.
    pub instance: Option<String>,
}

/// How the helper judges health: the real thing, or a stand-in for tests.
pub trait Health {
    /// `Ok(answer)` when the service answered.
    fn check(&mut self) -> Result<Answer, String>;
}

/// How long one health read may take, connect to last byte. A health
/// answer that takes longer on loopback is not a healthy agent, and a
/// process that takes the connection and never ends its answer must not
/// hold the helper, which holds the lock every later upgrade and restart
/// waits on.
pub const HEALTH_READ_TOTAL: Duration = Duration::from_secs(5);

/// `GET health_url` over plain HTTP/1.0 on loopback: each step within
/// `total`, and the whole read within it too.
pub struct HttpHealth {
    pub url: String,
    /// One read's total deadline: [`HEALTH_READ_TOTAL`] in the helper.
    pub total: Duration,
}

impl Health for HttpHealth {
    fn check(&mut self) -> Result<Answer, String> {
        let body = http_get_within(&self.url, self.total)?;
        let json: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| format!("health is not JSON: {e}"))?;
        let version = json["version"]
            .as_str()
            .ok_or("health has no version")?
            .to_string();
        let tunnel = json["tunnel"]["connected"].as_bool().unwrap_or(false);
        let instance = json["instance"].as_str().map(ToString::to_string);
        Ok(Answer {
            version,
            tunnel,
            instance,
        })
    }
}

/// A minimal HTTP/1.0 GET: the body of a 200, or the error. The whole
/// exchange ends by `total`, connect to last byte: a peer that keeps a
/// connection open, or sends a byte now and then, cannot hold the caller
/// past it. Both helpers read health through it: the restart's from the
/// start (ADR-014), the upgrade's since 0.6.14 (TRD-11), where each read
/// was bounded and the exchange was not.
pub(crate) fn http_get_within(url: &str, total: Duration) -> Result<String, String> {
    use std::io::Read;
    let started = Instant::now();
    // What is left of the total.
    let left = || {
        total
            .checked_sub(started.elapsed())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| format!("no answer within {} ms", total.as_millis()))
    };
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("{url} is not http://"))?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let addr = if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let socket: std::net::SocketAddr = addr
        .parse()
        .map_err(|_| format!("{addr} is not an address"))?;
    let mut stream =
        std::net::TcpStream::connect_timeout(&socket, left()?).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(left()?)).ok();
    let request = format!("GET /{path} HTTP/1.0\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    // Each read is given only what is left of the total.
    let mut response = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        stream.set_read_timeout(Some(left()?)).ok();
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            // The read's own timeout was what was left of the total.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                left()?;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let text = String::from_utf8_lossy(&response);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("no HTTP response")?;
    let status: u16 = head
        .get(9..12)
        .and_then(|s| s.parse().ok())
        .ok_or("no HTTP status")?;
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    Ok(body.to_string())
}

/// What runs commands: the shell, or a stand-in for tests.
pub trait Runner {
    fn run(&mut self, command: &str) -> Result<i32, String>;
}

/// `sh -c <command>`.
pub struct Shell;

impl Runner for Shell {
    fn run(&mut self, command: &str) -> Result<i32, String> {
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .status()
            .map_err(|e| e.to_string())?;
        Ok(status.code().unwrap_or(-1))
    }
}

/// The helper's log: the stage's `log` file, one stamped line per step.
pub struct Log {
    file: Option<std::fs::File>,
}

impl Log {
    pub(crate) fn open(path: &Path) -> Self {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok();
        Self { file }
    }

    pub(crate) fn line(&mut self, text: &str) {
        let line = format!("{} {text}\n", crate::infra::now_iso());
        // The helper's stderr is the same log file: write once.
        match &mut self.file {
            Some(f) => {
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
            }
            None => eprint!("{line}"),
        }
    }
}

/// Copy `from` to `<target>.new` and rename over `target`: a full
/// filesystem fails at the copy, before anything moved.
fn place(from: &Path, target: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let new = target.with_extension(match target.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{ext}.new"),
        None => "new".to_string(),
    });
    std::fs::copy(from, &new)
        .map_err(|e| format!("copy {} to {}: {e}", from.display(), new.display()))?;
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", new.display()))?;
    std::fs::rename(&new, target)
        .map_err(|e| format!("rename {} over {}: {e}", new.display(), target.display()))?;
    Ok(())
}

fn sync_disks() {
    // SAFETY: sync(2) takes no arguments and cannot fail.
    unsafe { libc::sync() };
}

/// How a wait for health ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waited {
    /// [`HEALTH_PASSES`] answers in a row that count.
    Healthy,
    /// Not healthy, and every answer in the window came from a process the
    /// restart was to replace: the restart did not replace it (ADR-016
    /// decision 11).
    NotReplaced,
    /// Not healthy.
    NotHealthy,
}

/// A wait for health: how it ended, and who answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wait {
    pub waited: Waited,
    /// Every process that answered in the window and was not one the
    /// restart was to replace, by its `instance`, first seen first. An
    /// answer that names no process is not here.
    pub answered: Vec<String>,
}

/// A process whose answers never count in a wait for health: the restart
/// was to replace it. `what` names it in the helper's log.
#[derive(Clone, Copy, Debug)]
pub struct Replaced<'a> {
    pub instance: &'a str,
    pub what: &'a str,
}

/// The process that staged, in the helper's log.
const STAGED: &str = "the process that staged";
/// A process that answered after the upgrade's restart, in the log of the
/// rollback's wait.
const UPGRADED: &str = "the process the upgrade's restart started";

/// The detail of an outcome whose window saw only a process the restart was
/// to replace: after the upgrade's restart, the process that staged; after
/// the rollback's, that one or one that answered after the upgrade's.
pub const NOT_REPLACED: &str = "the restart did not replace the agent";

/// Wait for health: `expected` version (any when `None`), the tunnel up when
/// `need_tunnel`, [`HEALTH_PASSES`] times in a row within `window`. An
/// answer from a process in `replaced` never counts, and starts the count
/// again: after a restart, it is a process the restart was to replace.
pub fn wait_healthy(
    health: &mut dyn Health,
    expected: Option<&Version>,
    need_tunnel: bool,
    replaced: &[Replaced<'_>],
    window: Duration,
    interval: Duration,
    log: &mut Log,
) -> Wait {
    let start = Instant::now();
    let mut passes = 0;
    let (mut saw_replaced, mut saw_another) = (false, false);
    let mut answered: Vec<String> = Vec::new();
    while start.elapsed() < window {
        match health.check() {
            Ok(answer)
                if replaced
                    .iter()
                    .any(|r| answer.instance.as_deref() == Some(r.instance)) =>
            {
                passes = 0;
                saw_replaced = true;
                let what = replaced
                    .iter()
                    .find(|r| answer.instance.as_deref() == Some(r.instance))
                    .map_or(STAGED, |r| r.what);
                log.line(&format!(
                    "health: {what} still answers (version {})",
                    answer.version
                ));
            }
            Ok(Answer {
                version,
                tunnel,
                instance,
            }) => {
                saw_another = true;
                if let Some(instance) = instance {
                    if !answered.contains(&instance) {
                        answered.push(instance);
                    }
                }
                let version_ok =
                    expected.is_none_or(|e| Version::parse(&version).as_ref() == Some(e));
                let tunnel_ok = !need_tunnel || tunnel;
                if version_ok && tunnel_ok {
                    passes += 1;
                    log.line(&format!(
                        "health ok ({passes}/{HEALTH_PASSES}): version {version}, tunnel {tunnel}"
                    ));
                    if passes >= HEALTH_PASSES {
                        return Wait {
                            waited: Waited::Healthy,
                            answered,
                        };
                    }
                } else {
                    passes = 0;
                    log.line(&format!(
                        "health not yet: version {version}, tunnel {tunnel}"
                    ));
                }
            }
            Err(e) => {
                passes = 0;
                log.line(&format!("health: {e}"));
            }
        }
        std::thread::sleep(interval);
    }
    let waited = if saw_replaced && !saw_another {
        Waited::NotReplaced
    } else {
        Waited::NotHealthy
    };
    Wait { waited, answered }
}

/// Why an upgrade is rolled back, and what the upgrade's window saw.
struct Failed {
    why: String,
    /// Only the process that staged answered after the upgrade's restart.
    not_replaced: bool,
    /// The processes that answered after the upgrade's restart: the ones
    /// the rollback's restart is to replace.
    answered: Vec<String>,
}

/// The helper's whole run, with its collaborators injected. Returns the
/// outcome it wrote. `settle` is [`SETTLE`] in production and zero in tests.
pub fn apply(
    plan: &Plan,
    runner: &mut dyn Runner,
    health: &mut dyn Health,
    window: Duration,
    interval: Duration,
    settle: Duration,
) -> Outcome {
    let mut log = Log::open(&plan.log_path);
    let mut state = UpgradeState::staging(
        plan.request_id.clone(),
        &plan.from_version,
        &plan.to_version,
    )
    .with_phase(Phase::Applying);
    let finish = |state: UpgradeState, outcome: Outcome, log: &mut Log| {
        log.line(&format!(
            "outcome: {}",
            serde_json::to_string(&outcome).unwrap_or_default()
        ));
        let tail = state::log_tail(&plan.log_path);
        let state = state.finished(outcome).with_log_tail(tail);
        if let Err(e) = state::save(&plan.state_path, &state) {
            log.line(&format!(
                "could not write {}: {e}",
                plan.state_path.display()
            ));
        }
        outcome
    };
    log.line(&format!(
        "upgrade-apply: {} to {} ({} files, layout {})",
        plan.from_version,
        plan.to_version,
        plan.swaps.len(),
        plan.layout.as_str()
    ));
    std::thread::sleep(settle);

    // Every staged file, hashed again just before the swap.
    for swap in &plan.swaps {
        match super::sha256_file(&swap.staged) {
            Ok(actual) if actual == swap.sha256 => {}
            Ok(actual) => {
                log.line(&format!(
                    "{}: sha256 {actual} is not {}",
                    swap.staged.display(),
                    swap.sha256
                ));
                state.reason = Some(super::Reason::Sha256Mismatch);
                state.detail = Some(format!(
                    "{} changed since it was staged",
                    swap.staged.display()
                ));
                return finish(state, Outcome::NotApplied, &mut log);
            }
            Err(e) => {
                log.line(&format!("{}: {e}", swap.staged.display()));
                state.reason = Some(super::Reason::Internal);
                state.detail = Some(format!("{}: {e}", swap.staged.display()));
                return finish(state, Outcome::NotApplied, &mut log);
            }
        }
    }
    // Room for the copies beside the targets.
    let total: u64 = plan.swaps.iter().map(|s| s.size).sum();
    if let Some(first) = plan.swaps.first() {
        let dir = first.target.parent().unwrap_or(Path::new("/"));
        let free = super::stage::free_bytes(dir).unwrap_or(u64::MAX);
        let need = total.saturating_add(plan.min_free_kb.saturating_mul(1024));
        if free < need {
            log.line(&format!(
                "{}: {} KB free, need {} KB",
                dir.display(),
                free / 1024,
                need / 1024
            ));
            state.reason = Some(super::Reason::NoSpace);
            state.detail = Some(format!(
                "{} has {} KB free, needs {} KB",
                dir.display(),
                free / 1024,
                need / 1024
            ));
            return finish(state, Outcome::NotApplied, &mut log);
        }
    }

    // The swap. From here on a failure is a rollback, not a refusal.
    let mut moved = false;
    for swap in &plan.swaps {
        match place(&swap.staged, &swap.target, swap.mode) {
            Ok(()) => {
                moved = true;
                log.line(&format!("placed {}", swap.target.display()));
            }
            Err(e) => {
                log.line(&format!("place failed: {e}"));
                if !moved {
                    state.reason = Some(super::Reason::Internal);
                    state.detail = Some(e);
                    return finish(state, Outcome::NotApplied, &mut log);
                }
                let failed = Failed {
                    why: e,
                    not_replaced: false,
                    answered: Vec::new(),
                };
                return rollback(
                    plan, runner, health, window, interval, &mut log, state, failed,
                );
            }
        }
    }
    sync_disks();
    log.line(&format!("restart: {}", plan.restart));
    match runner.run(&plan.restart) {
        Ok(code) => log.line(&format!("restart exited {code}")),
        Err(e) => log.line(&format!("restart: {e}")),
    }
    let expected = Version::parse(&plan.to_version);
    let before: Vec<Replaced<'_>> = plan
        .instance_before
        .as_deref()
        .map(|instance| Replaced {
            instance,
            what: STAGED,
        })
        .into_iter()
        .collect();
    let upgrade = wait_healthy(
        health,
        expected.as_ref(),
        plan.need_tunnel,
        &before,
        window,
        interval,
        &mut log,
    );
    if upgrade.waited == Waited::Healthy {
        return finish(state, Outcome::Ok, &mut log);
    }
    log.line(&format!(
        "{} did not pass health within {}s",
        plan.to_version,
        window.as_secs()
    ));
    // Only the process that staged answered: the new version never ran.
    let not_replaced = upgrade.waited == Waited::NotReplaced;
    let why = if not_replaced {
        NOT_REPLACED.to_string()
    } else {
        format!("{} did not answer health", plan.to_version)
    };
    let failed = Failed {
        why,
        not_replaced,
        answered: upgrade.answered,
    };
    rollback(
        plan, runner, health, window, interval, &mut log, state, failed,
    )
}

#[allow(clippy::too_many_arguments)]
fn rollback(
    plan: &Plan,
    runner: &mut dyn Runner,
    health: &mut dyn Health,
    window: Duration,
    interval: Duration,
    log: &mut Log,
    mut state: UpgradeState,
    failed: Failed,
) -> Outcome {
    log.line(&format!("rolling back: {}", failed.why));
    state.detail = Some(failed.why);
    let mut restored_all = true;
    for restore in &plan.restores {
        match place(&restore.backup, &restore.target, restore.mode) {
            Ok(()) => log.line(&format!("restored {}", restore.target.display())),
            Err(e) => {
                restored_all = false;
                log.line(&format!("restore failed: {e}"));
            }
        }
    }
    sync_disks();
    match runner.run(&plan.restart) {
        Ok(code) => log.line(&format!("restart exited {code}")),
        Err(e) => log.line(&format!("restart: {e}")),
    }
    // Back means the previous version answers health again, from a process
    // the rollback's restart started (ADR-016 decision 11): not the one that
    // staged, which was never replaced, and not one that answered after the
    // upgrade's restart, which may be the version that failed, still
    // running. The tunnel is not required here, since a network that fell
    // during the upgrade is not something the helper can repair and the old
    // agent reconnects on its own when it can.
    let mut replaced: Vec<Replaced<'_>> = plan
        .instance_before
        .as_deref()
        .map(|instance| Replaced {
            instance,
            what: STAGED,
        })
        .into_iter()
        .collect();
    replaced.extend(failed.answered.iter().map(|instance| Replaced {
        instance,
        what: UPGRADED,
    }));
    let previous = Version::parse(&plan.from_version);
    let back = wait_healthy(
        health,
        previous.as_ref(),
        false,
        &replaced,
        window,
        interval,
        log,
    )
    .waited;
    if back == Waited::NotReplaced {
        log.line(NOT_REPLACED);
        state.detail = Some(NOT_REPLACED.to_string());
    }
    // An upgrade whose restart did not replace the agent needs a person
    // even when the rollback's did: the new version never ran, and the
    // next restart may do the same (ADR-016 decision 11).
    let outcome = if restored_all && back == Waited::Healthy && !failed.not_replaced {
        Outcome::RolledBack
    } else {
        Outcome::NeedsHands
    };
    log.line(&format!(
        "outcome: {}",
        serde_json::to_string(&outcome).unwrap_or_default()
    ));
    let tail = state::log_tail(&plan.log_path);
    let state = state.finished(outcome).with_log_tail(tail);
    if let Err(e) = state::save(&plan.state_path, &state) {
        log.line(&format!(
            "could not write {}: {e}",
            plan.state_path.display()
        ));
    }
    outcome
}

/// Take the stage's lock (`<stage>/lock`), non-blocking; `None` when held.
pub fn take_lock(stage: &Path) -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let path = stage.join("lock");
    let file = std::fs::File::create(&path).ok()?;
    // SAFETY: flock on a file descriptor we own.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    (rc == 0).then_some(file)
}

/// Whether the stage's lock is free (the helper is not running): no lock
/// file, or one no process holds. Looking never creates the file: the agent
/// looks while an upgrade is in flight, and on `ramboot` in the boot cache.
pub fn lock_is_free(stage: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let file = match std::fs::File::open(stage.join("lock")) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        // A lock that cannot be read cannot be shown free.
        Err(_) => return false,
    };
    // SAFETY: flock on a file descriptor we own; the lock goes with it.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    rc == 0
}

/// `sctl upgrade-apply --stage <dir>`: the process entry. Exit 0 on `ok`,
/// 1 on `rolled_back`, 2 on `needs_hands`, 3 on `not_applied`, 4 when the
/// stage cannot be read or is locked.
pub fn main(stage: &str) -> i32 {
    let stage = PathBuf::from(stage);
    let plan_path = stage.join("plan.json");
    let plan: Plan = match std::fs::read(&plan_path)
        .and_then(|b| serde_json::from_slice(&b).map_err(std::io::Error::other))
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("upgrade-apply: {}: {e}", plan_path.display());
            return 4;
        }
    };
    let Some(_lock) = take_lock(&stage) else {
        eprintln!(
            "upgrade-apply: {} is locked: another helper is running",
            stage.display()
        );
        return 4;
    };
    let mut runner = Shell;
    let mut health = HttpHealth {
        url: plan.health_url.clone(),
        total: HEALTH_READ_TOTAL,
    };
    match apply(
        &plan,
        &mut runner,
        &mut health,
        HEALTH_WINDOW,
        HEALTH_INTERVAL,
        SETTLE,
    ) {
        Outcome::Ok => 0,
        Outcome::RolledBack => 1,
        Outcome::NeedsHands => 2,
        Outcome::NotApplied => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upgrade::install::Layout;
    use crate::upgrade::stage::{Restore, Swap};

    /// The process that staged, as health names it.
    const BEFORE: &str = "instance-before";

    /// A scripted service: each `run` "restarts" it onto the version of the
    /// file now at `binary`, as a new process, and health answers from that
    /// file's content. `replaces` says, for the upgrade's restart and then
    /// the rollback's, whether it does: one that does not starts nothing
    /// new, and the process already running keeps answering, as on the
    /// bench WE826 whose init left a second supervisor (ADR-016 decision 11).
    struct Fake {
        binary: PathBuf,
        running: String,
        instance: String,
        replaces: [bool; 2],
        tunnel: bool,
        restarts: u32,
        /// Health answers to swallow before answering (per restart).
        silent: u32,
        /// Every health read fails until this many restarts have run.
        deaf_until: u32,
    }

    impl Runner for Fake {
        fn run(&mut self, command: &str) -> Result<i32, String> {
            assert_eq!(command, "restart-it");
            self.restarts += 1;
            let replaces = self.replaces[usize::try_from(self.restarts - 1).unwrap_or(1).min(1)];
            if replaces {
                self.running = std::fs::read_to_string(&self.binary)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                self.instance = format!("instance-{}", self.restarts);
            }
            Ok(0)
        }
    }

    impl Health for Fake {
        fn check(&mut self) -> Result<Answer, String> {
            if self.restarts < self.deaf_until {
                return Err("connection refused".into());
            }
            if self.silent > 0 {
                self.silent -= 1;
                return Err("connection refused".into());
            }
            if self.running == "broken" {
                return Err("connection refused".into());
            }
            Ok(Answer {
                version: self.running.clone(),
                tunnel: self.tunnel,
                instance: Some(self.instance.clone()),
            })
        }
    }

    /// Both traits on one struct: a helper to hand the same fake twice.
    struct Split<'a>(&'a std::cell::RefCell<Fake>);
    impl Runner for Split<'_> {
        fn run(&mut self, c: &str) -> Result<i32, String> {
            self.0.borrow_mut().run(c)
        }
    }
    impl Health for Split<'_> {
        fn check(&mut self) -> Result<Answer, String> {
            self.0.borrow_mut().check()
        }
    }

    struct Bench {
        dir: PathBuf,
        plan: Plan,
    }

    fn bench(tag: &str, new_content: &str) -> Bench {
        let dir = std::env::temp_dir().join(format!("sctl-apply-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("stage")).unwrap();
        std::fs::create_dir_all(dir.join("rollback")).unwrap();
        let binary = dir.join("bin").join("sctl");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, "0.6.7.1\n").unwrap();
        let staged = dir.join("stage").join("sctl-x86_64");
        std::fs::write(&staged, new_content).unwrap();
        let backup = dir.join("rollback").join("server");
        std::fs::copy(&binary, &backup).unwrap();
        let plan = Plan {
            v: 1,
            request_id: Some("r-1".into()),
            from_version: "0.6.7.1".into(),
            to_version: "0.6.8.2".into(),
            layout: Layout::UsrBin,
            swaps: vec![Swap {
                staged: staged.clone(),
                target: binary.clone(),
                sha256: crate::upgrade::sha256_file(&staged).unwrap(),
                size: new_content.len() as u64,
                mode: 0o755,
            }],
            restores: vec![Restore {
                backup,
                target: binary,
                mode: 0o755,
            }],
            restart: "restart-it".into(),
            health_url: "http://127.0.0.1:1/api/health".into(),
            need_tunnel: true,
            min_free_kb: 0,
            state_path: dir.join("state.json"),
            log_path: dir.join("stage").join("log"),
            instance_before: Some(BEFORE.into()),
        };
        Bench { dir, plan }
    }

    fn run(b: &Bench, fake: Fake) -> (Outcome, UpgradeState, Fake) {
        let cell = std::cell::RefCell::new(fake);
        let outcome = {
            let mut runner = Split(&cell);
            let mut health = Split(&cell);
            apply(
                &b.plan,
                &mut runner,
                &mut health,
                Duration::from_millis(300),
                Duration::from_millis(10),
                Duration::ZERO,
            )
        };
        let state = state::load(&b.plan.state_path).unwrap();
        (outcome, state, cell.into_inner())
    }

    fn fake(b: &Bench) -> Fake {
        Fake {
            binary: b.plan.swaps[0].target.clone(),
            running: "0.6.7.1".into(),
            instance: BEFORE.into(),
            replaces: [true, true],
            tunnel: true,
            restarts: 0,
            silent: 1,
            deaf_until: 0,
        }
    }

    /// A new process after the restart, answering with the new version.
    #[test]
    fn a_good_binary_is_swapped_restarted_and_confirmed() {
        let b = bench("ok", "0.6.8.2\n");
        let (outcome, state, fake) = run(&b, fake(&b));
        assert_eq!(outcome, Outcome::Ok);
        assert_eq!(state.phase, Phase::Done);
        assert_eq!(state.outcome, Some(Outcome::Ok));
        assert_eq!(fake.restarts, 1);
        assert_eq!(fake.instance, "instance-1");
        assert_eq!(
            std::fs::read_to_string(&b.plan.swaps[0].target)
                .unwrap()
                .trim(),
            "0.6.8.2"
        );
        assert!(state.log_tail.unwrap().contains("health ok (2/2)"));
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    /// A new process after each restart: the rollback's answers with the
    /// previous version, and that is back.
    #[test]
    fn a_binary_with_the_wrong_version_is_rolled_back() {
        let b = bench("wrong", "0.6.8.9\n");
        let (outcome, state, fake) = run(&b, fake(&b));
        assert_eq!(outcome, Outcome::RolledBack);
        assert_eq!(state.outcome, Some(Outcome::RolledBack));
        assert_eq!(fake.restarts, 2);
        assert_eq!(fake.instance, "instance-2");
        assert_eq!(
            std::fs::read_to_string(&b.plan.swaps[0].target)
                .unwrap()
                .trim(),
            "0.6.7.1"
        );
        assert!(state.detail.unwrap().contains("did not answer health"));
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn a_binary_that_does_not_come_up_is_rolled_back() {
        let b = bench("broken", "broken\n");
        let (outcome, _, fake) = run(&b, fake(&b));
        assert_eq!(outcome, Outcome::RolledBack);
        assert_eq!(fake.restarts, 2);
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn a_tunnel_that_stays_down_is_a_rollback() {
        let b = bench("tunnel", "0.6.8.2\n");
        let mut f = fake(&b);
        f.tunnel = false;
        let (outcome, _, _) = run(&b, f);
        assert_eq!(outcome, Outcome::RolledBack);
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn a_restore_that_does_not_come_back_needs_hands() {
        let mut b = bench("hands", "broken\n");
        // The backup is broken too: nothing the helper can do.
        std::fs::write(&b.plan.restores[0].backup, "broken\n").unwrap();
        b.plan.need_tunnel = false;
        let (outcome, state, _) = run(&b, fake(&b));
        assert_eq!(outcome, Outcome::NeedsHands);
        assert_eq!(state.outcome, Some(Outcome::NeedsHands));
        assert_ne!(state.detail.as_deref(), Some(NOT_REPLACED));
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    /// The bench WE826 (ADR-016 decision 11): a restart that starts nothing
    /// new, the process that staged answering throughout, with its version
    /// and its tunnel. Its answers never count, after the restart or after
    /// the rollback's: the outcome is `needs_hands`, saying why, never a
    /// quiet `rolled_back`.
    #[test]
    fn the_process_that_staged_answering_throughout_needs_hands() {
        let b = bench("not-replaced", "0.6.8.2\n");
        let mut f = fake(&b);
        f.replaces = [false, false];
        let (outcome, state, fake) = run(&b, f);
        assert_eq!(outcome, Outcome::NeedsHands);
        assert_eq!(state.outcome, Some(Outcome::NeedsHands));
        assert_eq!(state.detail.as_deref(), Some(NOT_REPLACED));
        assert_eq!(fake.restarts, 2, "the restart, then the rollback's");
        let tail = state.log_tail.unwrap();
        assert!(
            tail.contains("the process that staged still answers (version 0.6.7.1)"),
            "{tail}"
        );
        assert!(!tail.contains("health ok"), "{tail}");
        // The previous files are back all the same.
        assert_eq!(
            std::fs::read_to_string(&b.plan.swaps[0].target)
                .unwrap()
                .trim(),
            "0.6.7.1"
        );
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    /// The upgrade's restart started the new version, which answered
    /// without its tunnel; the rollback's restart did not replace it. It
    /// answers on, with the version that failed: that is not the previous
    /// files back, and never a `rolled_back` (ADR-016 decision 11: after a
    /// rollback's restart, only an answer from a new process counts).
    #[test]
    fn the_process_the_upgrade_started_answering_after_the_rollback_needs_hands() {
        let b = bench("upgraded-stays", "0.6.8.2\n");
        let mut f = fake(&b);
        f.tunnel = false;
        f.replaces = [true, false];
        let (outcome, state, fake) = run(&b, f);
        assert_eq!(outcome, Outcome::NeedsHands);
        assert_eq!(state.outcome, Some(Outcome::NeedsHands));
        assert_eq!(state.detail.as_deref(), Some(NOT_REPLACED));
        assert_eq!(fake.restarts, 2);
        assert_eq!(fake.instance, "instance-1", "the upgrade's process runs on");
        let tail = state.log_tail.unwrap();
        assert!(
            tail.contains(
                "the process the upgrade's restart started still answers (version 0.6.8.2)"
            ),
            "{tail}"
        );
        // The previous files are back all the same.
        assert_eq!(
            std::fs::read_to_string(&b.plan.swaps[0].target)
                .unwrap()
                .trim(),
            "0.6.7.1"
        );
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    /// The same, where the upgrade's process did not answer in its own
    /// window and so was never seen: after the rollback's restart it answers
    /// with the version that failed, which is not the previous version.
    #[test]
    fn the_version_that_failed_answering_after_the_rollback_is_not_back() {
        let b = bench("upgraded-late", "0.6.8.2\n");
        let mut f = fake(&b);
        f.replaces = [true, false];
        // No answer at all until the rollback's restart.
        f.deaf_until = 2;
        let (outcome, state, fake) = run(&b, f);
        assert_eq!(outcome, Outcome::NeedsHands);
        assert_eq!(fake.restarts, 2);
        let tail = state.log_tail.unwrap();
        assert!(tail.contains("health not yet: version 0.6.8.2"), "{tail}");
        assert!(!tail.contains("health ok"), "{tail}");
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    /// The upgrade's restart did not replace the agent: only the process
    /// that staged answered in its window. The rollback's restart did, and
    /// the previous files answer from a new process. The previous files are
    /// back, but a restart that does not replace the agent needs a person:
    /// `needs_hands`, saying why, never a `rolled_back` that names a health
    /// failure of a version that never ran (ADR-016 decision 11).
    #[test]
    fn an_upgrade_restart_that_did_not_replace_the_agent_needs_hands() {
        let b = bench("first-not-replaced", "0.6.8.2\n");
        let mut f = fake(&b);
        f.replaces = [false, true];
        let (outcome, state, fake) = run(&b, f);
        assert_eq!(outcome, Outcome::NeedsHands);
        assert_eq!(state.outcome, Some(Outcome::NeedsHands));
        assert_eq!(state.detail.as_deref(), Some(NOT_REPLACED));
        assert_eq!(fake.restarts, 2);
        assert_eq!(
            fake.instance, "instance-2",
            "the rollback's restart replaced it"
        );
        let tail = state.log_tail.unwrap();
        assert!(
            tail.contains(&format!("rolling back: {NOT_REPLACED}")),
            "{tail}"
        );
        assert!(tail.contains("health ok (2/2): version 0.6.7.1"), "{tail}");
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    /// A plan that names no process (`sctl upgrade` where the agent's health
    /// did not answer) counts any answer after the upgrade's restart, as
    /// before ADR-016, so its window cannot say the restart replaced
    /// nothing. The rollback's restart is judged all the same: a process
    /// that answered after the upgrade's never counts after it.
    #[test]
    fn a_plan_without_the_process_that_staged_counts_any_answer() {
        // The upgrade's restart replaced nothing, the rollback's did.
        let mut b = bench("no-before", "0.6.8.2\n");
        b.plan.instance_before = None;
        let mut f = fake(&b);
        f.replaces = [false, true];
        let (outcome, state, _) = run(&b, f);
        assert_eq!(outcome, Outcome::RolledBack);
        assert_eq!(
            state.detail.as_deref(),
            Some("0.6.8.2 did not answer health")
        );
        let _ = std::fs::remove_dir_all(&b.dir);

        // Neither replaced anything.
        let mut b = bench("no-before-none", "0.6.8.2\n");
        b.plan.instance_before = None;
        let mut f = fake(&b);
        f.replaces = [false, false];
        let (outcome, state, _) = run(&b, f);
        assert_eq!(outcome, Outcome::NeedsHands);
        assert_eq!(state.detail.as_deref(), Some(NOT_REPLACED));
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn a_staged_file_that_changed_is_not_applied() {
        let b = bench("sha", "0.6.8.2\n");
        std::fs::write(&b.plan.swaps[0].staged, "tampered\n").unwrap();
        let (outcome, state, fake) = run(&b, fake(&b));
        assert_eq!(outcome, Outcome::NotApplied);
        assert_eq!(state.reason, Some(crate::upgrade::Reason::Sha256Mismatch));
        assert_eq!(fake.restarts, 0);
        assert_eq!(
            std::fs::read_to_string(&b.plan.swaps[0].target)
                .unwrap()
                .trim(),
            "0.6.7.1"
        );
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn the_lock_is_exclusive() {
        let dir = std::env::temp_dir().join(format!("sctl-apply-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let held = take_lock(&dir).unwrap();
        assert!(!lock_is_free(&dir));
        drop(held);
        assert!(lock_is_free(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Looking at a lock never makes one: a stage with no lock file is
    /// free, and is left with none. The agent looks at stages, and on
    /// `ramboot` at the boot cache, while an upgrade is in flight.
    #[test]
    fn looking_at_a_lock_never_creates_it() {
        let dir = std::env::temp_dir().join(format!("sctl-apply-look-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(lock_is_free(&dir));
        assert!(!dir.join("lock").exists());
        // Nor does it under a directory that is not there.
        assert!(lock_is_free(&dir.join("gone")));
        assert!(!dir.join("gone").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn health_parses_a_real_answer() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for body in [
                r#"{"status":"ok","instance":"abc","version":"0.6.8.2","tunnel":{"connected":true}}"#,
                r#"{"status":"ok","version":"0.6.8.2","tunnel":{"connected":false}}"#,
            ] {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    format!(
                        "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        let mut h = HttpHealth {
            url: format!("http://{addr}/api/health"),
            total: HEALTH_READ_TOTAL,
        };
        assert_eq!(
            h.check().unwrap(),
            Answer {
                version: "0.6.8.2".into(),
                tunnel: true,
                instance: Some("abc".into()),
            }
        );
        // An agent before 0.6.14 names no process.
        assert_eq!(h.check().unwrap().instance, None);
    }

    /// One health read ends by its total deadline. A process that takes
    /// the connection and sends a byte now and then kept the read going
    /// for as long as it liked, each byte inside its own 5 s, and the
    /// helper with it, its lock held.
    #[test]
    fn a_health_answer_that_never_ends_is_one_failed_read() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            // A byte every 100 ms for 3 s: no read waits long, and the
            // answer does not end.
            for byte in b"HTTP/1.0 200 OK\r\n\r\n{\"ver".iter().cycle().take(30) {
                if s.write_all(&[*byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let mut h = HttpHealth {
            url: format!("http://{addr}/api/health"),
            total: Duration::from_millis(400),
        };
        let at = Instant::now();
        let error = h.check().unwrap_err();
        assert!(
            at.elapsed() < Duration::from_millis(1500),
            "ended by the total, not by the peer: {:?}",
            at.elapsed()
        );
        assert!(error.contains("no answer within 400 ms"), "{error}");
        server.join().unwrap();
        // The helper's own deadline.
        assert_eq!(HEALTH_READ_TOTAL, Duration::from_secs(5));
    }

    /// A scripted health that records when it was asked.
    struct Scripted {
        answers: Vec<Result<Answer, String>>,
        asked_at: Vec<Instant>,
    }
    impl Health for Scripted {
        fn check(&mut self) -> Result<Answer, String> {
            self.asked_at.push(Instant::now());
            if self.answers.is_empty() {
                Err("connection refused".into())
            } else {
                self.answers.remove(0)
            }
        }
    }

    /// The read's deadline changes nothing else of the upgrade's judgment:
    /// the same number of answers in a row, the same spacing, the same
    /// window, and a failed read still starts the count again.
    #[test]
    fn the_upgrades_judgment_is_what_it_was() {
        assert_eq!(HEALTH_PASSES, 2);
        assert_eq!(HEALTH_INTERVAL, Duration::from_secs(5));
        assert_eq!(HEALTH_WINDOW, Duration::from_mins(3));

        let answer = |version: &str, tunnel: bool| {
            Ok(Answer {
                version: version.to_string(),
                tunnel,
                instance: Some("new".into()),
            })
        };
        let good = || answer("0.6.8.2", true);
        let no_tunnel = || answer("0.6.8.2", false);
        let old = || answer("0.6.7.1", true);
        let dir = std::env::temp_dir().join(format!("sctl-apply-judgment-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut log = Log::open(&dir.join("log"));
        let expected = Version::parse("0.6.8.2");
        let interval = Duration::from_millis(30);
        let staged = [Replaced {
            instance: BEFORE,
            what: STAGED,
        }];

        // Healthy once, a failed read, then twice in a row: four reads, the
        // interval between each, and the count began again after the miss.
        let mut health = Scripted {
            answers: vec![good(), Err("timed out".into()), good(), good()],
            asked_at: Vec::new(),
        };
        assert_eq!(
            wait_healthy(
                &mut health,
                expected.as_ref(),
                true,
                &staged,
                Duration::from_secs(5),
                interval,
                &mut log
            )
            .waited,
            Waited::Healthy
        );
        assert_eq!(health.asked_at.len(), 4);
        assert!(health
            .asked_at
            .windows(2)
            .all(|w| w[1].duration_since(w[0]) >= interval));

        // The wrong version or no tunnel is not a pass, and the window
        // ends the wait: never healthy, asked to the window's end.
        let mut health = Scripted {
            answers: vec![old(), good(), no_tunnel(), good(), old()],
            asked_at: Vec::new(),
        };
        let window = Duration::from_millis(300);
        let at = Instant::now();
        assert_eq!(
            wait_healthy(
                &mut health,
                expected.as_ref(),
                true,
                &staged,
                window,
                interval,
                &mut log
            )
            .waited,
            Waited::NotHealthy
        );
        assert!(at.elapsed() >= window);
        assert!(health.asked_at.len() >= 6, "{}", health.asked_at.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An answer from the process that staged never counts, and breaks a
    /// count begun: a new process must answer twice in a row. A window in
    /// which only that process answered says so. After the rollback's
    /// restart, the same holds for a process that answered after the
    /// upgrade's. The wait names who else answered.
    #[test]
    fn the_process_that_staged_is_never_a_pass() {
        let from = |instance: &str| {
            Ok(Answer {
                version: "0.6.7.1".to_string(),
                tunnel: true,
                instance: Some(instance.to_string()),
            })
        };
        let dir = std::env::temp_dir().join(format!("sctl-apply-instance-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut log = Log::open(&dir.join("log"));
        let interval = Duration::from_millis(10);
        let window = Duration::from_millis(200);
        let staged = Replaced {
            instance: BEFORE,
            what: STAGED,
        };
        let upgraded = Replaced {
            instance: "upgraded",
            what: UPGRADED,
        };
        let mut wait = |answers: Vec<Result<Answer, String>>, replaced: &[Replaced<'_>]| {
            let mut health = Scripted {
                answers,
                asked_at: Vec::new(),
            };
            wait_healthy(
                &mut health,
                None,
                false,
                replaced,
                window,
                interval,
                &mut log,
            )
        };
        // Not from the process that staged: it answers throughout, between
        // failed reads.
        assert_eq!(
            wait(
                vec![
                    from(BEFORE),
                    Err("refused".into()),
                    from(BEFORE),
                    from(BEFORE)
                ],
                &[staged]
            )
            .waited,
            Waited::NotReplaced
        );
        // A new process once, the old one between: never twice in a row.
        assert_eq!(
            wait(
                vec![from("new"), from(BEFORE), from("new"), from(BEFORE)],
                &[staged]
            )
            .waited,
            Waited::NotHealthy
        );
        // Twice in a row from a new process is back.
        assert_eq!(
            wait(vec![from(BEFORE), from("new"), from("new")], &[staged]).waited,
            Waited::Healthy
        );
        // After the rollback's restart, a process that answered after the
        // upgrade's never counts either.
        assert_eq!(
            wait(
                vec![from("upgraded"), from(BEFORE), from("upgraded")],
                &[staged, upgraded]
            )
            .waited,
            Waited::NotReplaced
        );
        assert_eq!(
            wait(
                vec![from("upgraded"), from("back"), from("back")],
                &[staged, upgraded]
            )
            .waited,
            Waited::Healthy
        );
        // An answer that names no process, from an agent before 0.6.14,
        // is another process.
        let unnamed = || {
            Ok(Answer {
                version: "0.6.6.1".to_string(),
                tunnel: true,
                instance: None,
            })
        };
        assert_eq!(
            wait(vec![unnamed(), unnamed()], &[staged]).waited,
            Waited::Healthy
        );
        // Nothing answering is not the old process answering.
        assert_eq!(wait(Vec::new(), &[staged]).waited, Waited::NotHealthy);
        // With no process named, every answer counts, as before ADR-016.
        assert_eq!(
            wait(vec![from(BEFORE), from(BEFORE)], &[]).waited,
            Waited::Healthy
        );
        // Who answered, apart from the replaced: each once, first seen
        // first; an answer that names no process is not named.
        assert_eq!(
            wait(
                vec![from("a"), from(BEFORE), unnamed(), from("b"), from("a")],
                &[staged]
            )
            .answered,
            vec!["a".to_string(), "b".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
