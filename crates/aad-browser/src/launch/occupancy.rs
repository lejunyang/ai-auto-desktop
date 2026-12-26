//! Profile-scoped occupancy checks. Never terminate browsers by image name.
use super::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use sysinfo::{
    Pid, Process, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, Signal, System, UpdateKind,
};

/// Keep the evidence independent of the caller's recovery options. Only a
/// verified browser owner can be closed by a launcher.
#[derive(Debug)]
pub struct ProfileConflict {
    message: String,
    verified: bool,
}

impl ProfileConflict {
    pub(super) fn unverified(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            verified: false,
        }
    }

    pub fn cli_hint(&self, allow_close: bool) -> &'static str {
        if self.verified && allow_close {
            "Inspect existing windows with `aad apps` then `aad describe <resource_id>`. Only with consent: --kill-browser closes all windows sharing this directory and can lose unsaved work."
        } else {
            "Inspect existing windows with `aad apps` then `aad describe <resource_id>`. Wait for the profile to become available before retrying."
        }
    }
}

impl std::fmt::Display for ProfileConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ProfileConflict {}

fn refresh(system: &mut System) {
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always)
            .with_cwd(UpdateKind::Always)
            .with_user(UpdateKind::Always),
    );
}

/// The product a process runs, which decides its default profile directory.
fn browser_family(name: &str) -> Option<&'static str> {
    // Linux preserves /proc/<pid>/exe after an upgrade replaces the binary.
    #[cfg(target_os = "linux")]
    let name = name.strip_suffix(" (deleted)").unwrap_or(name);
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        "msedge" | "msedge.exe" | "microsoft edge" | "microsoft-edge" => Some("edge"),
        "chrome" | "chrome.exe" | "google chrome" => Some("chrome"),
        "chromium" | "chromium-browser" => Some("chromium"),
        "brave" | "brave.exe" | "brave browser" | "brave-browser" => Some("brave"),
        _ => None,
    }
}

fn switches(process: &Process) -> Vec<String> {
    // Chromium on Linux may rewrite argv into a single process title. Split
    // switch boundaries, not whitespace, so profile paths can contain spaces.
    if process.cmd().len() == 1 {
        return process.cmd()[0]
            .to_string_lossy()
            .split(" --")
            .skip(1)
            .map(|s| format!("--{s}"))
            .collect();
    }
    process
        .cmd()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

enum ProfileArgument {
    Default,
    Directory(PathBuf),
    MissingPath,
}

fn profile_argument(cwd: Option<&Path>, args: &[String]) -> Result<ProfileArgument> {
    for (index, arg) in args.iter().enumerate() {
        let value = if let Some(value) = arg.strip_prefix("--user-data-dir=") {
            Some(value.to_string())
        } else if arg == "--user-data-dir" {
            Some(
                args.get(index + 1)
                    .ok_or("browser user-data-dir argument is missing its value")?
                    .to_string(),
            )
        } else {
            arg.strip_prefix("--user-data-dir ").map(str::to_owned)
        };
        if let Some(value) = value {
            let mut path = PathBuf::from(value.trim_matches('"'));
            if path.is_relative() {
                path = cwd
                    .ok_or("cannot resolve browser's relative profile directory")?
                    .join(path);
            }
            return match path.canonicalize() {
                Ok(path) => Ok(ProfileArgument::Directory(path)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Ok(ProfileArgument::MissingPath)
                }
                Err(err) => Err(err.into()),
            };
        }
    }
    Ok(ProfileArgument::Default)
}

/// One pass over the process table: the browsers proven to own `path`, or the
/// first browser-family process whose profile/owner could not be read.
enum Scan {
    Owners(Vec<Pid>),
    Unverified(Pid),
}

/// One read-only sample per user-data root. Never call ensure_available here:
/// it can reclaim leases, remove stale locks and connect to an endpoint.
pub(super) fn sample(root: &Path) -> serde_json::Value {
    let mut owner_pids = Vec::new();
    let status = match root
        .canonicalize()
        .ok()
        .and_then(|root| scan(&mut System::new(), &root).ok())
    {
        Some(Scan::Owners(owners)) if !owners.is_empty() => {
            owner_pids.extend(owners.into_iter().map(Pid::as_u32));
            owner_pids.sort_unstable();
            "occupied"
        }
        Some(Scan::Owners(_)) => {
            // Leftovers and live locks look alike without active checks.
            let no_markers = [
                "SingletonLock",
                "lockfile",
                "DevToolsActivePort",
                ".aad-recording.lock",
            ]
            .iter()
            .all(|name| {
                std::fs::symlink_metadata(root.join(name))
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            });
            if no_markers {
                "not_detected"
            } else {
                "unknown"
            }
        }
        Some(Scan::Unverified(_)) | None => "unknown",
    };
    let sampled_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    serde_json::json!({"status":status,"owner_pids":owner_pids,"sampled_at_ms":sampled_at_ms})
}

/// Browser processes that own `path`. A process caught while starting or
/// exiting briefly exposes no command line, executable or owner (on Windows
/// the system Edge and WebView2 hosts spawn and reap children constantly), so
/// rescan for a short while before treating it as an unverifiable owner.
fn roots(system: &mut System, path: &Path) -> Result<Vec<Pid>> {
    settle(|| scan(system, path), std::thread::sleep)
}

const SETTLE_STEP: Duration = Duration::from_millis(100);
const SETTLE_STEPS: u32 = 20;

/// Repeat `scan` while some browser process is unverifiable, up to
/// `SETTLE_STEPS` waits. Only a process that stays unreadable that long is
/// reported; any other scan error is returned at once.
fn settle(
    mut scan: impl FnMut() -> Result<Scan>,
    mut wait: impl FnMut(Duration),
) -> Result<Vec<Pid>> {
    let mut waits = 0;
    loop {
        match scan()? {
            Scan::Owners(owners) => return Ok(owners),
            Scan::Unverified(pid) if waits >= SETTLE_STEPS => {
                return Err(ProfileConflict::unverified(format!(
                    "cannot verify browser PID {pid}'s profile/owner"
                ))
                .into());
            }
            Scan::Unverified(_) => {
                wait(SETTLE_STEP);
                waits += 1;
            }
        }
    }
}

fn scan(system: &mut System, path: &Path) -> Result<Scan> {
    refresh(system);
    let uid = system
        .process(Pid::from_u32(std::process::id()))
        .and_then(Process::user_id)
        .ok_or("cannot verify current process owner for profile occupancy check")?;
    let mut found = Vec::new();
    for (pid, process) in system.processes() {
        if process.status() == ProcessStatus::Zombie || process.thread_kind().is_some() {
            continue;
        }
        let name = process
            .exe()
            .and_then(Path::file_name)
            .unwrap_or(process.name())
            .to_string_lossy();
        // An explicit user-data directory can be held by any Chromium family.
        let Some(family) = browser_family(&name) else {
            continue;
        };
        if process.user_id().is_some_and(|owner| owner != uid) {
            continue;
        }
        let args = switches(process);
        if args
            .iter()
            .any(|s| s.starts_with("--type=") || s == "--type")
        {
            continue;
        }
        if process.cmd().is_empty() || process.exe().is_none() || process.user_id().is_none() {
            return Ok(Scan::Unverified(*pid));
        }
        let directory = match profile_argument(process.cwd(), &args)? {
            ProfileArgument::Directory(path) => Some(path),
            // Where the browser's default path is unreadable, corroborate
            // its lock PID with the socket held by that browser.
            ProfileArgument::Default => default_directory(process, family)
                .ok()
                .flatten()
                .or_else(|| singleton_owner(path, *pid).then(|| path.to_path_buf())),
            // A different launch can remove its profile after refresh(). Its PID
            // must disappear or resolve on a fresh scan before choosing owners.
            ProfileArgument::MissingPath => return Ok(Scan::Unverified(*pid)),
        };
        if directory.as_deref() == Some(path) {
            found.push(*pid);
        }
    }
    Ok(Scan::Owners(found))
}

#[cfg(target_os = "linux")]
fn default_directory(process: &Process, browser: &str) -> Result<Option<PathBuf>> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    // Default is relative to the browser's own environment, which can differ
    // from aad's (for example when running the browser in another session).
    let env = std::fs::read(format!("/proc/{}/environ", process.pid()))?;
    let value = |key: &[u8]| {
        env.split(|&byte| byte == 0)
            .find_map(|entry| entry.strip_prefix(key))
            .filter(|value| !value.is_empty())
            .map(|value| PathBuf::from(OsStr::from_bytes(value)))
    };
    let directory = if let Some(path) = value(b"CHROME_USER_DATA_DIR=") {
        let path = if path.is_absolute() {
            path
        } else {
            process
                .cwd()
                .ok_or("cannot resolve browser's relative profile directory")?
                .join(path)
        };
        Some(path)
    } else {
        super::profile::linux_default_root(
            browser,
            value(b"HOME="),
            value(b"XDG_CONFIG_HOME="),
            value(b"CHROME_CONFIG_HOME="),
        )
    };
    let directory = directory.ok_or("cannot determine browser's default profile directory")?;
    match directory.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn default_directory(_process: &Process, browser: &str) -> Result<Option<PathBuf>> {
    Ok(super::real_user_data(browser).and_then(|path| path.canonicalize().ok()))
}

#[cfg(target_os = "linux")]
fn singleton_owner(path: &Path, pid: Pid) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileTypeExt;

    // Chromium may rewrite its process title and hide the original HOME and
    // XDG values. Require the matching local PID and the listening socket it
    // actually holds before using the lock to identify the data directory.
    let Some(host) = System::host_name() else {
        return false;
    };
    if !std::fs::read_link(path.join("SingletonLock"))
        .is_ok_and(|lock| lock.as_os_str() == std::ffi::OsStr::new(&format!("{host}-{pid}")))
    {
        return false;
    }
    let Ok(socket) = path.join("SingletonSocket").canonicalize() else {
        return false;
    };
    if !socket.metadata().is_ok_and(|m| m.file_type().is_socket()) {
        return false;
    }
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let Ok(unix) = std::fs::read(proc.join("net/unix")) else {
        return false;
    };
    let Some(inode) = unix.split(|&byte| byte == b'\n').find_map(|line| {
        // The first seven fields are space separated, followed by the full path.
        let fields: Vec<_> = line.splitn(8, |&byte| byte == b' ').collect();
        (fields.len() == 8
            && fields[3] == b"00010000"
            && fields[4] == b"0001"
            && fields[7] == socket.as_os_str().as_bytes())
        .then(|| std::str::from_utf8(fields[6]).ok()?.parse::<u64>().ok())
        .flatten()
    }) else {
        return false;
    };
    let descriptor = PathBuf::from(format!("socket:[{inode}]"));
    std::fs::read_dir(proc.join("fd")).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| std::fs::read_link(entry.path()).is_ok_and(|target| target == descriptor))
    })
}

#[cfg(not(target_os = "linux"))]
fn singleton_owner(_path: &Path, _pid: Pid) -> bool {
    false
}

#[derive(Clone)]
struct Identity {
    start: u64,
    exe: PathBuf,
}
fn identity(process: &Process) -> Option<Identity> {
    Some(Identity {
        start: process.start_time(),
        exe: process.exe()?.to_path_buf(),
    })
}
fn matches(process: &Process, id: &Identity) -> bool {
    process.status() != ProcessStatus::Zombie
        && process.start_time() == id.start
        && process.exe() == Some(id.exe.as_path())
}

/// What Chromium's `SingletonLock` in a data directory amounts to, judged only
/// after the process scan found no browser holding that directory.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq)]
enum Singleton {
    Absent,
    /// Left by a browser that is gone; carries the lock's target.
    Stale(PathBuf),
    /// Possibly still held; carries why it cannot be judged stale.
    Held(String),
}

/// Chromium's own rule for a leftover lock, applied from outside: the lock
/// names this host, its PID is gone or is no browser at all (a PID from a
/// sandbox's private PID namespace can land on any host process, a kernel
/// thread included), and nobody listens on its `SingletonSocket` (a socket
/// file outlives a killed browser; one in a sandbox's private /tmp is a
/// dangling link here). Only meaningful from the initial PID namespace, where
/// the scan sees every process that could hold the directory.
#[cfg(target_os = "linux")]
fn judge_singleton(path: &Path) -> Singleton {
    use std::os::unix::fs::MetadataExt;
    const INITIAL_PID_NAMESPACE_INODE: u64 = 0xefff_fffc;
    match judge_visible_singleton(path) {
        Singleton::Stale(_)
            if !std::fs::metadata("/proc/self/ns/pid")
                .is_ok_and(|ns| ns.ino() == INITIAL_PID_NAMESPACE_INODE) =>
        {
            Singleton::Held(
                "aad runs outside the initial PID namespace and cannot see every process".into(),
            )
        }
        judged => judged,
    }
}

/// The rule itself, as seen from the processes visible to aad.
#[cfg(target_os = "linux")]
fn judge_visible_singleton(path: &Path) -> Singleton {
    use std::io::ErrorKind;
    use std::os::unix::fs::FileTypeExt;

    let lock = path.join("SingletonLock");
    let target = match std::fs::read_link(&lock) {
        Ok(target) => target,
        Err(err) if err.kind() == ErrorKind::NotFound => return Singleton::Absent,
        Err(err) => return Singleton::Held(format!("cannot read SingletonLock: {err}")),
    };
    let target_text = target.to_string_lossy().into_owned();
    let Some((owner_host, pid)) = target_text.rsplit_once('-') else {
        return Singleton::Held(format!(
            "SingletonLock points to {target_text:?}, not host-PID"
        ));
    };
    let Some(host) = System::host_name() else {
        return Singleton::Held("cannot read this machine's host name".into());
    };
    if owner_host != host {
        return Singleton::Held(format!("SingletonLock belongs to host {owner_host}"));
    }
    let Ok(pid) = pid.parse::<libc::pid_t>() else {
        return Singleton::Held(format!(
            "SingletonLock points to {target_text:?}, not host-PID"
        ));
    };
    if pid <= 1 {
        return Singleton::Held(format!("SingletonLock names PID {pid}"));
    }
    if let Some(reason) = lock_process_may_be_browser(pid) {
        return Singleton::Held(reason);
    }
    let socket = path.join("SingletonSocket");
    match std::fs::metadata(&socket) {
        // Missing, or a link into a /tmp that no longer exists or is private to a sandbox.
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Singleton::Held(format!("cannot inspect SingletonSocket: {err}")),
        Ok(meta) if !meta.file_type().is_socket() => {
            return Singleton::Held("SingletonSocket is not a socket".into())
        }
        Ok(_) => match std::os::unix::net::UnixStream::connect(&socket) {
            Ok(_) => {
                return Singleton::Held("a process is listening on its SingletonSocket".into())
            }
            Err(err) if err.kind() == ErrorKind::ConnectionRefused => {}
            Err(err) => return Singleton::Held(format!("cannot probe SingletonSocket: {err}")),
        },
    }
    Singleton::Stale(target)
}

/// None when the lock's PID is gone, a zombie, a kernel thread, or a process
/// whose executable is no Chromium-family browser; otherwise why not.
#[cfg(target_os = "linux")]
fn lock_process_may_be_browser(pid: libc::pid_t) -> Option<String> {
    // SAFETY: signal 0 checks existence/permissions without sending a signal.
    if unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return None;
    }
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let stat = match std::fs::read_to_string(proc.join("stat")) {
        Ok(stat) => stat,
        // Exited between the two checks.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => return Some(format!("cannot read lock PID {pid}: {err}")),
    };
    // Fields after the parenthesised command: state is field 3, flags field 9.
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest.split_whitespace().collect())
        .unwrap_or_default();
    const PF_KTHREAD: u64 = 0x0020_0000;
    if fields.first() == Some(&"Z")
        || fields
            .get(6)
            .and_then(|flags| flags.parse::<u64>().ok())
            .is_some_and(|flags| flags & PF_KTHREAD != 0)
    {
        return None;
    }
    match std::fs::read_link(proc.join("exe")) {
        Ok(exe) => {
            let name = exe.file_name().unwrap_or_default().to_string_lossy();
            browser_family(&name)
                .map(|family| format!("lock PID {pid} is a running {family} browser"))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => Some(format!("cannot read lock PID {pid}'s executable: {err}")),
    }
}

/// Remove a stale lock and its companions, only while the lock still names
/// the target that was judged stale.
#[cfg(target_os = "linux")]
fn remove_singleton(path: &Path, target: &Path) -> Result<()> {
    let lock = path.join("SingletonLock");
    let unchanged = || std::fs::read_link(&lock).is_ok_and(|current| current == target);
    if !unchanged() {
        return Ok(());
    }
    for name in ["SingletonSocket", "SingletonCookie"] {
        match std::fs::remove_file(path.join(name)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
    }
    if unchanged() {
        std::fs::remove_file(&lock)?;
    }
    Ok(())
}

/// Detect and optionally terminate only processes proven to own this data root.
/// Chromium's process lock spans all named profiles in the root, not just one.
pub fn ensure_available(path: &Path, _browser: &str, kill: bool) -> Result<()> {
    ensure_available_guarded(path, kill, &super::Unrestricted)
}
pub(super) fn ensure_available_guarded(
    path: &Path,
    kill: bool,
    authority: &dyn super::Authority,
) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let path = path.canonicalize()?;
    let mut system = System::new();
    let owners = roots(&mut system, &path)?;
    if !owners.is_empty() && !kill {
        return Err(ProfileConflict {
            message: format!(
                "profile source/working directory {} is occupied by browser PID(s) {}",
                path.display(),
                owners
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            verified: true,
        }
        .into());
    }
    if !owners.is_empty() {
        eprintln!("--kill-browser: closing browser PID(s) {} using {}; all profiles sharing this directory may close.", owners.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "), path.display());
        #[cfg(unix)]
        let lock = path.join("SingletonLock");
        #[cfg(unix)]
        let owned_lock = std::fs::read_link(&lock).ok().filter(|target| {
            let Some(host) = System::host_name() else {
                return false;
            };
            target
                .to_str()
                .is_some_and(|target| owners.iter().any(|pid| target == format!("{host}-{pid}")))
        });
        let mut tree: HashMap<Pid, Identity> = owners
            .iter()
            .filter_map(|pid| Some((*pid, identity(system.process(*pid)?)?)))
            .collect();
        loop {
            let before = tree.len();
            for (pid, process) in system.processes() {
                if process.thread_kind().is_some() {
                    continue;
                }
                if process
                    .parent()
                    .is_some_and(|parent| tree.contains_key(&parent))
                {
                    if let Some(id) = identity(process) {
                        tree.insert(*pid, id);
                    }
                }
            }
            if before == tree.len() {
                break;
            }
        }
        // Rescan (which refreshes) before sending signals to guard against
        // exited/reused PIDs.
        let confirmed = roots(&mut system, &path)?;
        for pid in &owners {
            if let Some(process) = system
                .process(*pid)
                .filter(|p| tree.get(pid).is_some_and(|id| matches(p, id)))
            {
                if !confirmed.contains(pid) {
                    return Err("browser ownership changed before termination; retry".into());
                }
                authority.effect(&mut || {
                    let _ = process.kill_with(Signal::Term);
                    Ok(())
                })?;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            refresh(&mut system);
            let live = tree
                .iter()
                .filter_map(|(pid, id)| system.process(*pid).filter(|p| matches(p, id)))
                .collect::<Vec<_>>();
            if live.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(
                    "browser did not exit after --kill-browser; no new browser was launched".into(),
                );
            }
            if deadline.saturating_duration_since(Instant::now()) < Duration::from_secs(2) {
                for process in live {
                    authority.effect(&mut || {
                        let _ = process.kill();
                        Ok(())
                    })?;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !roots(&mut system, &path)?.is_empty() {
            return Err("another browser acquired the profile during shutdown; retry".into());
        }
        // A forced exit can leave Chromium's PID symlink behind. Remove only
        // the lock of an owner that this invocation verified and terminated.
        #[cfg(unix)]
        if let Some(target) = owned_lock {
            authority.effect(&mut || {
                if std::fs::read_link(&lock).is_ok_and(|current| current == target) {
                    std::fs::remove_file(&lock)?;
                }
                Ok(())
            })?;
        }
        // Give the owning recorder time to finish. The OS releases its guard
        // even after a crash; file existence alone does not establish ownership.
        for _ in 0..50 {
            if super::lease::check(&path).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    super::lease::check(&path)?;
    // Windows counterpart of SingletonLock: a running Chromium holds
    // `lockfile` open sharing only reads, so a write open fails with a sharing
    // violation. A stale file left by a crash opens; nothing is written.
    #[cfg(windows)]
    if let Err(error) = std::fs::OpenOptions::new()
        .write(true)
        .open(path.join("lockfile"))
    {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
            return Err(ProfileConflict::unverified(
                "profile has a browser lock but its owner cannot be verified",
            )
            .into());
        }
    }
    if let Ok(contents) = std::fs::read_to_string(path.join("DevToolsActivePort")) {
        if contents
            .lines()
            .next()
            .and_then(|s| s.parse().ok())
            .is_some_and(crate::cdp::Client::available)
        {
            return Err(ProfileConflict::unverified(
                "profile has an active CDP endpoint with no verified owner",
            )
            .into());
        }
    }
    // No browser holds the directory, so a leftover lock is recovered the way
    // Chromium itself would, with or without --kill-browser: nothing is killed.
    #[cfg(target_os = "linux")]
    let reason = match judge_singleton(&path) {
        Singleton::Absent => String::new(),
        Singleton::Stale(target) => {
            authority.effect(&mut || remove_singleton(&path, &target))?;
            "the lock reappeared".into()
        }
        Singleton::Held(reason) => reason,
    };
    #[cfg(all(unix, not(target_os = "linux")))]
    let reason = "leftover locks are only recovered on Linux";
    #[cfg(unix)]
    if std::fs::symlink_metadata(path.join("SingletonLock")).is_ok() {
        return Err(ProfileConflict::unverified(format!(
            "profile has a browser lock but its owner cannot be verified ({reason})"
        ))
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[cfg(target_os = "linux")]
    #[test]
    fn singleton_owner_requires_the_matching_listening_socket_and_pid() {
        let pid = Pid::from_u32(std::process::id());
        let host = System::host_name().unwrap();
        let left = Leftover::new(&format!("{host}-{pid}"));
        assert!(!singleton_owner(&left.dir, pid));
        let listener = left.bind();
        assert!(singleton_owner(&left.dir, pid));
        assert!(!singleton_owner(&left.dir, Pid::from_u32(1)));
        drop(listener);
        assert!(!singleton_owner(&left.dir, pid));
    }

    /// A Chromium-style singleton: lock and socket links in `dir`, the socket
    /// file itself in a separate directory, as Chromium keeps it under /tmp.
    #[cfg(target_os = "linux")]
    struct Leftover {
        root: PathBuf,
        dir: PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl Leftover {
        const SOCKET: &'static str = "actual socket/SingletonSocket";

        fn new(lock_target: &str) -> Self {
            use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt};
            use std::os::unix::net::SocketAddr;

            // Both bind (real path) and connect (profile symlink) must fit
            // sun_path. Prefer the caller's temp directory, then try /tmp.
            let root = [std::env::temp_dir(), PathBuf::from("/tmp")]
                .into_iter()
                .find_map(|base| {
                    let base = base.canonicalize().ok()?;
                    let meta = std::fs::symlink_metadata(&base).ok()?;
                    if !meta.is_dir() || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0) {
                        return None;
                    }
                    let (nonce, _) = uuid::Uuid::new_v4().as_u64_pair();
                    let root = base.join(format!("aad-{nonce:016x}"));
                    SocketAddr::from_pathname(root.join(Self::SOCKET)).ok()?;
                    SocketAddr::from_pathname(root.join("profile/SingletonSocket")).ok()?;
                    // Only take ownership for cleanup after an exclusive mkdir.
                    std::fs::DirBuilder::new().mode(0o700).create(&root).ok()?;
                    Some(root)
                })
                .expect("no safe, short directory for a private Unix socket under TMPDIR or /tmp");
            let fixture = Self {
                dir: root.join("profile"),
                root,
            };
            std::fs::create_dir(&fixture.dir).unwrap();
            symlink(lock_target, fixture.dir.join("SingletonLock")).unwrap();
            symlink(fixture.socket(), fixture.dir.join("SingletonSocket")).unwrap();
            symlink("cookie", fixture.dir.join("SingletonCookie")).unwrap();
            fixture
        }
        fn socket(&self) -> PathBuf {
            self.root.join(Self::SOCKET)
        }
        fn bind(&self) -> std::os::unix::net::UnixListener {
            let socket = self.socket();
            std::fs::create_dir(socket.parent().unwrap()).unwrap();
            std::os::unix::net::UnixListener::bind(socket).unwrap()
        }
        /// The whole check from the initial PID namespace; elsewhere (WSL,
        /// containers) the rule and the removal it leads to.
        fn recover(&self) -> std::result::Result<(), String> {
            if initial_pid_namespace() {
                return ensure_available(&self.dir, "chrome", false).map_err(|e| e.to_string());
            }
            assert!(matches!(
                judge_singleton(&self.dir),
                Singleton::Held(_) | Singleton::Absent
            ));
            match judge_visible_singleton(&self.dir) {
                Singleton::Absent => Ok(()),
                Singleton::Stale(target) => {
                    remove_singleton(&self.dir, &target).map_err(|e| e.to_string())
                }
                Singleton::Held(reason) => Err(format!("browser lock ({reason})")),
            }
        }
        fn cleared(&self) -> bool {
            ["SingletonLock", "SingletonSocket", "SingletonCookie"]
                .iter()
                .all(|name| std::fs::symlink_metadata(self.dir.join(name)).is_err())
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Leftover {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(target_os = "linux")]
    fn initial_pid_namespace() -> bool {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self/ns/pid").is_ok_and(|ns| ns.ino() == 0xefff_fffc)
    }

    #[cfg(target_os = "linux")]
    fn exited_pid() -> u32 {
        let mut exited = std::process::Command::new("true").spawn().unwrap();
        exited.wait().unwrap();
        exited.id()
    }

    /// A browser killed outright: its PID is gone and its socket file is still
    /// there with nobody listening. Recovered without --kill-browser.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_killed_browsers_lock_with_an_orphaned_socket_is_recovered() {
        let host = System::host_name().unwrap();
        let left = Leftover::new(&format!("{host}-{}", exited_pid()));
        drop(left.bind());
        assert!(
            left.socket().exists(),
            "the socket file outlives its listener"
        );
        left.recover().unwrap();
        assert!(left.cleared());
    }

    /// A browser that died with its sandbox: the lock names a PID from the
    /// sandbox's own namespace, which here belongs to an unrelated process,
    /// and the socket link points into the sandbox's private /tmp.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_sandboxed_browsers_lock_naming_another_process_is_recovered() {
        let host = System::host_name().unwrap();
        // This test binary stands in for the unrelated process; on a normal
        // host PID 2 is kthreadd, the kernel-thread case seen in practice.
        let mut pids = vec![std::process::id()];
        if std::fs::read_to_string("/proc/2/comm").is_ok_and(|c| c.trim() == "kthreadd") {
            pids.push(2);
        }
        for pid in pids {
            let left = Leftover::new(&format!("{host}-{pid}"));
            left.recover().unwrap();
            assert!(left.cleared(), "PID {pid}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lock_whose_socket_still_answers_is_kept() {
        let host = System::host_name().unwrap();
        let left = Leftover::new(&format!("{host}-{}", exited_pid()));
        let listener = left.bind();
        let error = left.recover().unwrap_err();
        assert!(
            error.contains("listening on its SingletonSocket"),
            "{error}"
        );
        assert!(left.dir.join("SingletonLock").is_symlink());
        drop(listener);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lock_naming_a_running_browser_or_another_host_is_kept() {
        let host = System::host_name().unwrap();
        // A running process whose executable is named like a browser: this
        // test binary, linked as `chrome`, running the sleeping helper below.
        let exe = std::env::current_exe().unwrap();
        let bin = exe
            .parent()
            .unwrap()
            .join(format!("aad-fake-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&bin).unwrap();
        let chrome = bin.join("chrome");
        if std::fs::hard_link(&exe, &chrome).is_err() {
            std::fs::copy(&exe, &chrome).unwrap();
        }
        let mut browser = std::process::Command::new(&chrome)
            .args([
                "--ignored",
                "--exact",
                "launch::occupancy::tests::fake_browser_sleeps",
            ])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Until exec completes the child is still this binary under its own name.
        let proc_exe = PathBuf::from(format!("/proc/{}/exe", browser.id()));
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read_link(&proc_exe)
            .ok()
            .and_then(|path| path.file_name().map(|name| name.to_owned()))
            .is_none_or(|name| name != "chrome")
        {
            assert!(browser.try_wait().unwrap().is_none(), "fake browser exited");
            assert!(Instant::now() < deadline, "fake browser did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        let cases = [
            (format!("{host}-{}", browser.id()), "running chrome browser"),
            (
                format!("{host}-other-machine-{}", exited_pid()),
                "belongs to host",
            ),
        ];
        for (target, why) in cases {
            let left = Leftover::new(&target);
            let error = left.recover().unwrap_err();
            assert!(error.contains(why), "{error}");
            assert!(left.dir.join("SingletonLock").is_symlink());
        }
        browser.kill().unwrap();
        browser.wait().unwrap();
        std::fs::remove_dir_all(bin).unwrap();
    }

    /// Run only as the fake browser above.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "helper process for a_lock_naming_a_running_browser_or_another_host_is_kept"]
    fn fake_browser_sleeps() {
        std::thread::sleep(Duration::from_secs(30));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_replaced_browser_executable_keeps_its_family() {
        assert_eq!(browser_family("msedge (deleted)"), Some("edge"));
        assert_eq!(browser_family("chrome (deleted)"), Some("chrome"));
        assert_eq!(browser_family("not-a-browser (deleted)"), None);
    }

    #[test]
    fn a_removed_explicit_profile_is_distinct_from_the_default() {
        let path = std::env::temp_dir().join(format!("aad-profile-test-{}", uuid::Uuid::new_v4()));
        let args = [format!("--user-data-dir={}", path.display())];
        std::fs::create_dir(&path).unwrap();
        let canonical = path.canonicalize().unwrap();
        let before = profile_argument(None, &args).unwrap();
        std::fs::remove_dir(&path).unwrap();
        assert!(matches!(before, ProfileArgument::Directory(p) if p == canonical));
        assert!(matches!(
            profile_argument(None, &args).unwrap(),
            ProfileArgument::MissingPath
        ));
        assert!(matches!(
            profile_argument(None, &[]).unwrap(),
            ProfileArgument::Default
        ));
    }

    #[test]
    fn a_process_caught_starting_or_exiting_is_rescanned_not_reported() {
        let scans = Cell::new(0);
        let waits = Cell::new(0);
        let owners = settle(
            || {
                scans.set(scans.get() + 1);
                Ok(if scans.get() < 3 {
                    Scan::Unverified(Pid::from_u32(7))
                } else {
                    Scan::Owners(vec![Pid::from_u32(42)])
                })
            },
            |_| waits.set(waits.get() + 1),
        )
        .unwrap();
        assert_eq!(owners, vec![Pid::from_u32(42)]);
        assert_eq!((scans.get(), waits.get()), (3, 2));
    }

    #[test]
    fn a_persistently_unreadable_process_still_blocks_the_profile() {
        let waits = Cell::new(0);
        let error = settle(
            || Ok(Scan::Unverified(Pid::from_u32(7))),
            |step| {
                assert_eq!(step, SETTLE_STEP);
                waits.set(waits.get() + 1);
            },
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("cannot verify browser PID 7"), "{error}");
        assert_eq!(waits.get(), SETTLE_STEPS);
    }

    /// Held exactly as Chromium holds it: write access, read sharing only.
    #[cfg(windows)]
    #[test]
    fn a_held_windows_lockfile_blocks_the_profile_until_released() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let path = std::env::temp_dir().join(format!("aad-lockfile-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        let held = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(FILE_SHARE_READ)
            .open(path.join("lockfile"))
            .unwrap();
        let error = ensure_available(&path, "edge", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("browser lock"), "{error}");
        drop(held);
        // A stale lockfile, as a crashed browser leaves it, does not block.
        ensure_available(&path, "edge", false).unwrap();
        assert!(
            path.join("lockfile").exists(),
            "the check must not remove it"
        );
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn other_scan_errors_are_not_retried() {
        let waits = Cell::new(0);
        let error = settle(
            || Err("cannot verify current process owner".into()),
            |_| waits.set(waits.get() + 1),
        )
        .unwrap_err();
        assert!(error.to_string().contains("current process owner"));
        assert_eq!(waits.get(), 0);
    }
}
