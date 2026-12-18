//! Transparent anti-tamper respawn.
//!
//! The agent launches a lightweight sibling process — the watchdog — that brings
//! the agent back within a couple of seconds if it is killed ("End task", `kill`,
//! or a hang). The agent likewise respawns the watchdog if *it* is killed. So
//! stopping the agent means killing both at once, and even then the OS service
//! manager (systemd `Restart=always` / a Scheduled Task / launchd `KeepAlive`)
//! is the boot-time and last-resort backstop.
//!
//! This is deliberately NOT stealth: the agent stays a visible, named process
//! with its tray icon, and the admin can always stop it cleanly — the dashboard
//! "Uninstall" command and the uninstaller write a stand-down marker that makes
//! the watchdog step aside instead of fighting a legitimate removal or update.
//!
//! Coordination is done through small files in the data dir (no OS-specific
//! process APIs, so it behaves the same on Windows, Linux and macOS):
//! - `sync.beat` — touched only when the Tokio sync loop is making progress
//!   (server contact / upload). Used to detect a hung UI/runtime after sleep.
//! - `watchdog.beat` — the watchdog touches it; its absence lets the agent tell
//!   the watchdog died.
//! - `standdown` — a recent mtime means "a controlled stop is in progress, do
//!   not respawn" (written on update + uninstall).
//! - `service.log` — append-only diagnostic log (watchdog, scheduled guard).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

/// How often the agent and watchdog refresh their heartbeats.
pub const BEAT_EVERY: Duration = Duration::from_secs(2);
/// Sync progress is considered stale once older than this. The sync loop normally
/// beats at least once per minute (and during long uploads); 90s leaves headroom.
pub const SYNC_STALE: Duration = Duration::from_secs(90);
/// A stand-down marker newer than this suppresses respawns (update/uninstall
/// window). After it, the watchdog resumes — so a failed update still recovers.
const STANDDOWN_TTL: Duration = Duration::from_secs(10 * 60);

fn sync_beat_file(data_dir: &Path) -> PathBuf {
    data_dir.join("sync.beat")
}
fn service_log(data_dir: &Path) -> PathBuf {
    data_dir.join("service.log")
}
fn watchdog_beat(data_dir: &Path) -> PathBuf {
    data_dir.join("watchdog.beat")
}
fn standdown_file(data_dir: &Path) -> PathBuf {
    data_dir.join("standdown")
}

fn touch(p: &Path) -> std::io::Result<()> {
    std::fs::write(p, now_ms().to_string())
}

fn age(p: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(p).ok()?.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn standdown_active(data_dir: &Path) -> bool {
    matches!(age(&standdown_file(data_dir)), Some(a) if a < STANDDOWN_TTL)
}

/// Mark a controlled stop (called right before an update- or uninstall-driven
/// exit) so the watchdog steps aside instead of relaunching the agent.
pub fn mark_standdown(data_dir: &Path) {
    let _ = touch(&standdown_file(data_dir));
}

/// Clear any stand-down marker. Called once at agent startup, so a normal start
/// (including the fresh build after an update) re-arms the watchdog.
pub fn clear_standdown(data_dir: &Path) {
    let _ = std::fs::remove_file(standdown_file(data_dir));
}

/// Stamp sync-loop progress (called from the sync loop only).
pub fn sync_beat(data_dir: &Path) {
    let _ = touch(&sync_beat_file(data_dir));
}

/// Append a line to `service.log` for field diagnosis (no Tauri logger required).
pub fn service_log_line(data_dir: &Path, msg: &str) {
    use std::io::Write;
    let line = format!("{} {msg}\n", chrono_timestamp());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(service_log(data_dir))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

fn chrono_timestamp() -> String {
    use chrono::Local;
    Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

/// End other copies of this binary so a hung agent does not block respawn via
/// single-instance (Windows Tauri after sleep/hibernate is a common case).
fn kill_other_agent_processes() {
    #[cfg(windows)]
    {
        let pid = std::process::id();
        let filter = format!("PID ne {pid}");
        let _ = Command::new("taskkill")
            .args(["/F", "/IM", "openv360-agent.exe", "/FI", &filter])
            .status();
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Relaunch the agent proper, in service mode.
fn spawn_agent() -> std::io::Result<()> {
    kill_other_agent_processes();
    let exe = std::env::current_exe()?;
    Command::new(exe).args(["--autostart", "--service"]).spawn().map(|_| ())
}

/// Spawn a watchdog sibling for this agent. `data_dir` is passed through so the
/// child reads the same markers without needing Tauri's path resolver.
pub fn spawn_watchdog(data_dir: &Path) -> std::io::Result<std::process::Child> {
    let exe = std::env::current_exe()?;
    Command::new(exe).arg("--watchdog").arg(data_dir).spawn()
}

/// Entry point when the binary is started with `--watchdog <data_dir>`. A plain
/// loop with no UI/Tauri — it watches the agent's heartbeat and brings it back.
pub fn run_watchdog(data_dir: PathBuf) {
    service_log_line(&data_dir, "watchdog: started");
    loop {
        std::thread::sleep(BEAT_EVERY);
        // If we can't write into the data dir any more, the agent was
        // uninstalled (dir removed) — nothing left to guard.
        if touch(&watchdog_beat(&data_dir)).is_err() {
            service_log_line(&data_dir, "watchdog: data dir gone; exiting");
            return;
        }
        // A controlled stop (update/uninstall) is under way: stand aside. On an
        // update the installer relaunches the new build (which starts its own
        // watchdog); on an uninstall the files are being removed.
        if standdown_active(&data_dir) {
            service_log_line(&data_dir, "watchdog: stand-down; exiting");
            return;
        }
        // Sync loop stopped making progress (killed, hung runtime, …).
        match age(&sync_beat_file(&data_dir)) {
            Some(a) if a > SYNC_STALE => {
                service_log_line(&data_dir, &format!("watchdog: sync.beat stale ({a:?}); respawning"));
                if let Err(e) = spawn_agent() {
                    service_log_line(&data_dir, &format!("watchdog: respawn failed: {e}"));
                    continue;
                }
                return;
            }
            None if !standdown_active(&data_dir) => {
                // No beat yet after install — give the agent time to enroll.
            }
            _ => {}
        }
    }
}

/// Run inside the agent: keep exactly one watchdog sibling alive, respawning it
/// if it is killed. Never returns. Spawned only for real service installs.
pub fn supervise(data_dir: PathBuf) {
    // Re-arm on every (re)start, including the fresh build after an update.
    clear_standdown(&data_dir);
    let mut child = match spawn_watchdog(&data_dir) {
        Ok(c) => Some(c),
        Err(e) => {
            log::error!("could not start watchdog: {e}");
            None
        }
    };
    loop {
        std::thread::sleep(BEAT_EVERY);
        // If our watchdog exited (killed, or it respawned us and stepped down),
        // start a new one — unless we're in a controlled stop.
        let gone = match child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(Some(_)) | Err(_)),
            None => true,
        };
        if gone && !standdown_active(&data_dir) {
            child = spawn_watchdog(&data_dir).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "ov360-wd-{}-{}-{}",
            std::process::id(),
            now_ms(),
            N.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn standdown_marker_round_trips() {
        let d = tmp();
        assert!(!standdown_active(&d));
        mark_standdown(&d);
        assert!(standdown_active(&d), "a fresh marker suppresses respawn");
        clear_standdown(&d);
        assert!(!standdown_active(&d), "cleared marker re-arms the watchdog");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sync_beat_is_recent() {
        let d = tmp();
        assert!(age(&sync_beat_file(&d)).is_none(), "no beat yet");
        sync_beat(&d);
        assert!(
            age(&sync_beat_file(&d)).unwrap() < SYNC_STALE,
            "a fresh sync beat is not stale"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
