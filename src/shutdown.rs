// Photo Frame Manager — DRM/GBM/EGL digital photo frame.
// Copyright (C) 2026 Daniel Mikusa <dan@mikusa.com>
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! Orderly shutdown support: the optional HDMI-disconnect watcher.
//!
//! `photo-frame-hdmi-shutdown.service` runs this code as root, loads the
//! manager's `config.toml`, and queues an orderly `systemctl poweroff` when the
//! HDMI connector stays disconnected for the configured number of seconds.

use crate::config::Config;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Log path used by the root HDMI-disconnect watcher service.
pub const SHUTDOWN_LOG_PATH: &str = "/tmp/photo-frame-shutdown.log";

/// How often the HDMI connector status is checked.
pub const HDMI_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Fallback connector status path when sysfs discovery finds none.
pub const DEFAULT_HDMI_STATUS_PATH: &str = "/sys/class/drm/card0-HDMI-A-1/status";

/// Runs the configured shutdown action at most once.
pub struct ShutdownController {
    requested: AtomicBool,
    action: Box<dyn Fn() -> io::Result<()> + Send + Sync>,
}

impl ShutdownController {
    /// Queue an orderly poweroff. Used by the root watcher service.
    pub fn system() -> Self {
        Self::new(|| {
            let status = Command::new("systemctl")
                .args(["poweroff", "--no-block"])
                .status()?;
            if !status.success() {
                return Err(io::Error::other(format!(
                    "systemctl poweroff failed ({status})"
                )));
            }
            Ok(())
        })
    }

    /// Build a controller with a custom action (used by tests).
    pub fn new<F>(action: F) -> Self
    where
        F: Fn() -> io::Result<()> + Send + Sync + 'static,
    {
        Self {
            requested: AtomicBool::new(false),
            action: Box::new(action),
        }
    }

    /// Request shutdown. Repeated calls are ignored while a request is already
    /// in progress. A failed action clears the flag so it can be retried.
    pub fn request(&self, reason: &str) -> io::Result<()> {
        if self
            .requested
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            log::info!("Shutdown already requested; ignoring ({reason})");
            return Ok(());
        }

        log::warn!("Requesting orderly photo-frame shutdown: {reason}");
        match (self.action)() {
            Ok(()) => Ok(()),
            Err(e) => {
                self.requested.store(false, Ordering::SeqCst);
                log::error!("Could not request shutdown: {e}");
                Err(e)
            }
        }
    }
}

/// Convert the configured shutdown delay in seconds to a duration.
/// Zero disables the watcher.
pub fn hdmi_disconnect_delay(seconds: u64) -> Option<Duration> {
    if seconds == 0 {
        None
    } else {
        Some(Duration::from_secs(seconds))
    }
}

fn load_hdmi_shutdown_delay(config_path: &Path) -> io::Result<Option<Duration>> {
    let config = Config::from_file(config_path).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to load {}: {}", config_path.display(), e),
        )
    })?;
    Ok(hdmi_disconnect_delay(
        config.shutdown_on_hdmi_disconnect_seconds,
    ))
}

/// Find a DRM HDMI connector status file, preferring the connected one.
pub fn find_hdmi_status_path() -> Option<PathBuf> {
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    let mut fallback = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || !name.contains("-HDMI-A-") {
            continue;
        }
        let status_path = entry.path().join("status");
        if !status_path.is_file() {
            continue;
        }
        let status = std::fs::read_to_string(&status_path)
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        if status == "connected" {
            return Some(status_path);
        }
        if fallback.is_none() {
            fallback = Some(status_path);
        }
    }
    fallback
}

/// Run the standalone root watcher service
/// (`--watch-hdmi-shutdown <config.toml>`).
pub fn run_hdmi_shutdown_service(config_path: &Path) -> io::Result<()> {
    let _ = crate::logger::TmpfsLogger::init(PathBuf::from(SHUTDOWN_LOG_PATH), 262_144, 2);

    let Some(delay) = load_hdmi_shutdown_delay(config_path)? else {
        log::info!("shutdown_on_hdmi_disconnect_seconds is 0; HDMI shutdown watcher disabled");
        return Ok(());
    };
    let status_path =
        find_hdmi_status_path().unwrap_or_else(|| PathBuf::from(DEFAULT_HDMI_STATUS_PATH));
    log::info!(
        "Watching {}: shutdown after {}s disconnected",
        status_path.display(),
        delay.as_secs()
    );

    let controller = ShutdownController::system();
    let shutdown = Arc::new(AtomicBool::new(false));
    watch_hdmi_disconnect(
        &status_path,
        delay,
        HDMI_POLL_INTERVAL,
        &controller,
        &shutdown,
    );
    Ok(())
}

/// Spawn the HDMI-disconnect watcher thread.
pub fn spawn_hdmi_disconnect_watch(
    status_path: PathBuf,
    delay: Duration,
    controller: Arc<ShutdownController>,
    shutdown: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        watch_hdmi_disconnect(
            &status_path,
            delay,
            HDMI_POLL_INTERVAL,
            &controller,
            &shutdown,
        );
    })
}

/// Watch the connector status and request shutdown after it stays disconnected
/// for `delay`. The watcher only arms after seeing `connected` at least once,
/// so booting without a monitor attached cannot trigger a shutdown.
pub fn watch_hdmi_disconnect(
    status_path: &Path,
    delay: Duration,
    poll_interval: Duration,
    controller: &ShutdownController,
    shutdown: &AtomicBool,
) {
    let mut armed = false;
    let mut disconnected_since: Option<Instant> = None;

    loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }

        let status = std::fs::read_to_string(status_path)
            .map(|value| value.trim().to_string())
            .unwrap_or_default();

        match status.as_str() {
            "connected" => {
                armed = true;
                disconnected_since = None;
            }
            "disconnected" if armed => {
                let since = *disconnected_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= delay {
                    log::warn!(
                        "HDMI disconnected for {} second(s); shutting down",
                        delay.as_secs()
                    );
                    match controller.request("HDMI disconnected") {
                        Ok(()) => break,
                        Err(_) => {
                            // Allow the next poll to retry after the full delay.
                            disconnected_since = Some(Instant::now());
                        }
                    }
                }
            }
            _ => {
                // Missing/unknown status or a newly unplugged monitor before it
                // was ever connected: do not arm or trigger.
                disconnected_since = None;
            }
        }

        std::thread::sleep(poll_interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_hdmi_disconnect_delay() {
        assert_eq!(hdmi_disconnect_delay(30), Some(Duration::from_secs(30)));
        assert_eq!(hdmi_disconnect_delay(5), Some(Duration::from_secs(5)));
        assert_eq!(hdmi_disconnect_delay(0), None);
    }

    #[test]
    fn test_load_hdmi_shutdown_delay_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let base = format!(
            "photos_dir = \"{}\"\ndisplay_socket_path = \"/tmp/sock\"\nnative_resolution = \"1920x1080\"\n",
            dir.path().display()
        );
        std::fs::write(&config_path, &base).unwrap();
        assert_eq!(load_hdmi_shutdown_delay(&config_path).unwrap(), None);

        std::fs::write(
            &config_path,
            format!("{base}shutdown_on_hdmi_disconnect_seconds = 30\n"),
        )
        .unwrap();
        assert_eq!(
            load_hdmi_shutdown_delay(&config_path).unwrap(),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn test_shutdown_controller_runs_once_and_retries_after_failure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let fail_next = Arc::new(AtomicBool::new(true));
        let calls_for_action = calls.clone();
        let fail_for_action = fail_next.clone();
        let controller = ShutdownController::new(move || {
            calls_for_action.fetch_add(1, Ordering::SeqCst);
            if fail_for_action.swap(false, Ordering::SeqCst) {
                Err(io::Error::other("simulated failure"))
            } else {
                Ok(())
            }
        });

        assert!(controller.request("first").is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        assert!(controller.request("second").is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Already requested: ignored.
        assert!(controller.request("third").is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_watch_hdmi_disconnect_arms_only_after_connected() {
        let dir = tempfile::tempdir().unwrap();
        let status_path = dir.path().join("status");
        std::fs::write(&status_path, "disconnected\n").unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_action = calls.clone();
        let controller = Arc::new(ShutdownController::new(move || {
            calls_for_action.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let path_for_thread = status_path.clone();
        let controller_for_thread = controller.clone();
        let shutdown_for_thread = shutdown.clone();
        let handle = std::thread::spawn(move || {
            watch_hdmi_disconnect(
                &path_for_thread,
                Duration::from_millis(80),
                Duration::from_millis(10),
                &controller_for_thread,
                &shutdown_for_thread,
            );
        });

        // Booting with no HDMI attached must never trigger shutdown.
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Once connected, a short disconnect below the delay still does not
        // trigger; reconnecting resets the timer.
        std::fs::write(&status_path, "connected\n").unwrap();
        std::thread::sleep(Duration::from_millis(40));
        std::fs::write(&status_path, "disconnected\n").unwrap();
        std::thread::sleep(Duration::from_millis(40));
        std::fs::write(&status_path, "connected\n").unwrap();
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // A long disconnect triggers exactly once and stops the watcher.
        std::fs::write(&status_path, "disconnected\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        shutdown.store(true, Ordering::Relaxed);
        handle.join().unwrap();
    }
}
