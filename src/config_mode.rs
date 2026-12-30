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

use crate::admin_server::{AdminServer, AUTH_USERNAME};
use crate::config::{write_private_file, Config};
use crate::control::ControlClient;
use crate::import::remote::{SyncStatus, SyncTrigger};
use crate::import::MountEvent;
use crate::qr;
use std::collections::HashSet;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long to wait before retrying a config-mode entry that could not reach
/// the display app (for example, because it has not created its socket yet).
const CONFIG_MODE_RETRY_DELAY: Duration = Duration::from_secs(2);

/// How long to wait before retrying a setup screen that could not be rendered
/// or shown. Retrying never stops the admin server, so login stays possible.
const SCREEN_RETRY_DELAY: Duration = Duration::from_secs(2);

/// How long to wait before retrying a `RESUME` that the display app did not
/// accept (usually because it closed the control socket).
const RESUME_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Log a failing `RESUME` at roughly every 30 seconds, not every 2 seconds, so
/// a long display outage cannot fill the tmpfs log.
const RESUME_LOG_EVERY: u32 = 15;

/// Fallback credentials file, written for as long as config mode is active.
///
/// The password only exists on the QR screen otherwise, so a display app that
/// cannot show it would lock the user out of setup.
pub const SETUP_CREDENTIALS_PATH: &str = "/tmp/photo-frame-setup.txt";

/// PID lock file owned by the running manager.
pub const MANAGER_PID_LOCK_PATH: &str = "/tmp/photo-frame.lock";

/// How often the first-sync screen checks the index for newly synced photos.
const FIRST_SYNC_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The stable screen a frame should show given what it has available.
///
/// Transient states (`Importing`, `PendingConfigMode`) eventually resolve back
/// to one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayMode {
    /// Photos exist, so run the slideshow.
    Slideshow,
    /// No photos, but remote sources are configured: wait for the first sync.
    FirstSync,
    /// No photos and nothing else to display: show the setup/config screen.
    ConfigMode,
}

/// Stable screen for the current photo count and configured remote sources.
///
/// This is the single rule for startup, recovery after a USB import, and any
/// other transition that does not know why it got here.
fn desired_mode(valid_count: usize, has_remote_sources: bool) -> DisplayMode {
    if valid_count > 0 {
        DisplayMode::Slideshow
    } else if has_remote_sources {
        DisplayMode::FirstSync
    } else {
        DisplayMode::ConfigMode
    }
}

/// Stable screen after config mode ends.
///
/// Leaving config mode without saving (USB removal or idle timeout) must never
/// leave an empty frame in the slideshow: if there is still nothing to display,
/// stay in config mode. Applying a saved configuration with remote sources
/// starts the first sync instead.
fn mode_after_config(valid_count: usize, has_remote_sources: bool, saved: bool) -> DisplayMode {
    if valid_count > 0 {
        DisplayMode::Slideshow
    } else if saved && has_remote_sources {
        DisplayMode::FirstSync
    } else {
        DisplayMode::ConfigMode
    }
}

/// Unix seconds, used to distinguish a sync attempt made for this first-sync
/// wait from a stale `sync-status.json` left by an earlier run.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// True when every configured remote source has completed an attempt that
/// counts for the current first-sync wait.
///
/// An attempt at or after `started_at` is current. An older attempt counts only
/// if it succeeded (`last_sync` is set), meaning that source was already synced
/// to an empty result and will not run again until its interval.
fn first_sync_finished(status: &SyncStatus, source_names: &[&str], started_at: u64) -> bool {
    if source_names.is_empty() {
        return false;
    }
    source_names.iter().all(|name| {
        let Some(entry) = status.sources.get(*name) else {
            return false;
        };
        match entry.last_attempt {
            None => false,
            Some(attempt) => attempt >= started_at || entry.last_sync.is_some(),
        }
    })
}

#[derive(Debug, PartialEq)]
enum ConfigState {
    /// Slideshow running normally.
    Normal,
    /// No photos yet; waiting for the first remote sync to produce some.
    FirstSync,
    /// USB insert detected; waiting for import threads to complete.
    Importing { pending: HashSet<PathBuf> },
    /// Config-mode entry failed (display app not ready); retry shortly.
    PendingConfigMode { retry_at: Instant },
    /// Showing config-QR on screen, admin server running (Phase 7).
    ConfigMode,
}

/// Number of valid photos currently in the index.
fn photo_count(photos_dir: &Path) -> usize {
    crate::index::init_index(photos_dir)
        .map(|(_, meta)| meta.valid_count)
        .unwrap_or(0)
}

/// Whether the index currently reports at least one photo.
fn photos_available(photos_dir: &Path) -> bool {
    photo_count(photos_dir) > 0
}

/// Human-readable contents of the setup-credentials fallback file.
///
/// It lists the same reachable URL and password that the QR screen shows, so
/// the user can still finish setup when the screen cannot be displayed.
pub(crate) fn setup_credentials_text(fallback_ip: &str, port: u16, password: &str) -> String {
    format!(
        "Photo Frame setup\n\
         =================\n\
         \n\
         URL:      http://{fallback_ip}:{port}\n\
         Also try: http://{mdns}:{port}\n\
         Username: {username}\n\
         Password: {password}\n\
         \n\
         This file is removed when config mode exits.\n",
        mdns = qr::MDNS_HOST,
        username = AUTH_USERNAME,
    )
}

/// Write the fallback setup credentials to `path` with mode 0600.
///
/// Any existing file is removed first so a stale file left by a crashed run
/// (possibly owned by a different user) cannot block the write or keep a
/// password that no longer works.
pub(crate) fn write_setup_credentials(
    path: &Path,
    fallback_ip: &str,
    port: u16,
    password: &str,
) -> io::Result<()> {
    remove_setup_credentials(path)?;
    write_private_file(path, &setup_credentials_text(fallback_ip, port, password))
}

/// Remove the fallback credentials file, treating "already gone" as success.
///
/// Called when config mode stops. `main` also calls it directly on shutdown,
/// because worker threads are not joined and may not reach their own cleanup.
pub fn remove_setup_credentials(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// A setup screen that still needs to be shown on the display.
///
/// Render or control-socket failures no longer abort config mode; they leave
/// this pending record behind so the screen is retried while the admin server
/// (and the credentials fallback file) keep working.
struct PendingScreen {
    fallback_ip: String,
    port: u16,
    password: String,
    retry_at: Instant,
}

/// A `RESUME` that the display app has not accepted yet.
///
/// The display app can close its control socket (restart, crash, or a broken
/// pipe on write), leaving the QR or status screen on the panel. Keep retrying
/// until the command lands instead of warning once and giving up.
struct PendingResume {
    retry_at: Instant,
    /// Failed attempts so far, used only for log throttling.
    attempts: u32,
}

/// Owns the config-mode state machine.  Communicates with the USB-watcher via
/// the shared `MountEvent` channel.
pub struct ConfigEnvironment {
    state: ConfigState,
    control: ControlClient,
    config: Config,
    config_path: PathBuf,
    /// Where the fallback setup credentials are written while config mode runs.
    credentials_path: PathBuf,
    /// Where the setup QR screen is rendered before it is sent to the display.
    screen_path: PathBuf,
    server: Option<Arc<AdminServer>>,
    server_handle: Option<JoinHandle<()>>,
    server_shutdown: Arc<AtomicBool>,
    /// Shared dedup set, handed to the admin server so deleting a source's
    /// photos also removes their hashes. Tests may leave this empty.
    dedup_set: Arc<std::sync::Mutex<HashSet<u64>>>,
    pending_screen: Option<PendingScreen>,
    resume_pending: Option<PendingResume>,
    /// Unix seconds when the current FirstSync wait began.
    first_sync_started_at: u64,
    /// The admin-server timeout was reached while there were no photos to
    /// display. Defer it until a request or state change touches the session
    /// instead of repeatedly re-checking the photo index.
    timeout_deferred: bool,
    /// Shared with the remote-sync thread so the admin UI can request an
    /// immediate sync.
    sync_trigger: Arc<SyncTrigger>,
}

impl ConfigEnvironment {
    pub fn new(
        config: Config,
        control_socket_path: &std::path::Path,
        config_path: PathBuf,
    ) -> Self {
        ConfigEnvironment {
            state: ConfigState::Normal,
            control: ControlClient::new(control_socket_path),
            config,
            config_path,
            credentials_path: PathBuf::from(SETUP_CREDENTIALS_PATH),
            screen_path: PathBuf::from(qr::DEFAULT_CONFIG_SCREEN_PATH),
            server: None,
            server_handle: None,
            server_shutdown: Arc::new(AtomicBool::new(false)),
            dedup_set: Arc::new(std::sync::Mutex::new(HashSet::new())),
            pending_screen: None,
            resume_pending: None,
            first_sync_started_at: 0,
            timeout_deferred: false,
            sync_trigger: Arc::new(SyncTrigger::new()),
        }
    }

    /// Share the process-wide dedup set with config mode so the admin server
    /// can update it when a removed source's photos are deleted.
    pub fn with_dedup_set(mut self, dedup_set: Arc<std::sync::Mutex<HashSet<u64>>>) -> Self {
        self.dedup_set = dedup_set;
        self
    }

    /// Share the scheduler's manual-sync trigger with the admin server.
    pub fn with_sync_trigger(mut self, sync_trigger: Arc<SyncTrigger>) -> Self {
        self.sync_trigger = sync_trigger;
        self
    }

    /// Enter config mode: start the admin server, write the credentials
    /// fallback, then try to display the QR code.
    ///
    /// Only a failure to create the server is fatal here. A screen that cannot
    /// be rendered or shown is logged and retried, but the state still becomes
    /// [`ConfigState::ConfigMode`] so the user can log in using the URL and
    /// password in the fallback file.
    fn enter_config_mode(&mut self, fallback_ip: &str) -> io::Result<()> {
        let password = qr::generate_password();
        let staged_sources = self.config.remote_sources.clone();
        let status_path = self
            .config
            .photos_dir
            .join(crate::admin_server::SYNC_STATUS_FILE);

        let server = Arc::new(
            AdminServer::new(password.clone(), staged_sources)?
                .with_status_path(status_path)
                .with_photos_dir(self.config.photos_dir.clone())
                .with_dedup_set(self.dedup_set.clone())
                .with_sync_trigger(self.sync_trigger.clone())
                .with_config_save(self.config_path.clone(), self.config.clone()),
        );
        let port = server.port();

        // Start accepting requests before showing the QR so the URL is live as
        // soon as someone scans it.
        self.server_shutdown.store(false, Ordering::Relaxed);
        let srv = server.clone();
        let srv_shutdown = self.server_shutdown.clone();
        self.server_handle = Some(std::thread::spawn(move || {
            if let Err(e) = srv.run(srv_shutdown) {
                log::error!("Admin server error: {e}");
            }
        }));
        self.server = Some(server);

        // A new session is about to pause the display again, so a queued
        // RESUME from an earlier session is obsolete.
        self.resume_pending = None;

        // Write the fallback before touching the display app. The password only
        // exists on screen otherwise, so this file is the safety net when the
        // QR screen cannot be shown.
        match write_setup_credentials(&self.credentials_path, fallback_ip, port, &password) {
            Ok(()) => log::info!(
                "Setup credentials for http://{fallback_ip}:{port} written to {} (mode 0600)",
                self.credentials_path.display()
            ),
            Err(e) => log::warn!(
                "Could not write setup credentials to {}: {e}",
                self.credentials_path.display()
            ),
        }

        let pending = PendingScreen {
            fallback_ip: fallback_ip.to_string(),
            port,
            password,
            retry_at: Instant::now(),
        };
        if !self.show_setup_screen(&pending) {
            self.pending_screen = Some(PendingScreen {
                retry_at: Instant::now() + SCREEN_RETRY_DELAY,
                ..pending
            });
        }

        log::info!(
            "Config mode active: http://{fallback_ip}:{port} (or http://{}:{port})",
            qr::MDNS_HOST
        );
        self.state = ConfigState::ConfigMode;
        self.timeout_deferred = false;

        Ok(())
    }

    /// Render and show the setup QR screen. Returns whether it was displayed.
    ///
    /// Failures are logged, never propagated: the admin server must stay
    /// reachable even when the display app is not.
    fn show_setup_screen(&mut self, screen: &PendingScreen) -> bool {
        let qr_path = match qr::render_config_screen_to(
            &self.config,
            &screen.fallback_ip,
            qr::MDNS_HOST,
            screen.port,
            &screen.password,
            &self.screen_path,
        ) {
            Ok(path) => path,
            Err(e) => {
                log::warn!("Could not render setup screen: {e}");
                return false;
            }
        };

        if let Err(e) = self.show_image(&qr_path) {
            log::warn!(
                "Could not display setup screen: {e}; setup is still available at \
                 http://{}:{} (credentials: {})",
                screen.fallback_ip,
                screen.port,
                self.credentials_path.display()
            );
            return false;
        }

        true
    }

    /// Send CLR + SHOW for `path`, retrying the whole sequence once on a fresh
    /// control connection if the existing one was closed (for example because
    /// the display app restarted while the manager was idle).
    fn show_image(&mut self, path: &Path) -> io::Result<()> {
        match self.control.clear().and_then(|()| self.control.show(path)) {
            Ok(()) => Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::NotConnected
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                log::warn!("Control connection lost while showing screen ({e}); reconnecting");
                self.control.clear().and_then(|()| self.control.show(path))
            }
            Err(e) => Err(e),
        }
    }

    /// Retry a setup screen that could not be shown earlier, if it is due.
    ///
    /// The admin server and fallback file are left untouched, so this can run
    /// while the user is logged in.
    fn retry_setup_screen(&mut self) {
        if !matches!(self.state, ConfigState::ConfigMode) {
            return;
        }
        let Some(pending) = self.pending_screen.take() else {
            return;
        };
        if Instant::now() < pending.retry_at {
            self.pending_screen = Some(pending);
            return;
        }

        // Re-create the fallback if it is missing (a transient write failure at
        // entry, or something cleaned up /tmp). Without it the user is locked
        // out whenever the screen also cannot be shown.
        if !self.credentials_path.exists() {
            match write_setup_credentials(
                &self.credentials_path,
                &pending.fallback_ip,
                pending.port,
                &pending.password,
            ) {
                Ok(()) => log::info!(
                    "Restored setup credentials at {}",
                    self.credentials_path.display()
                ),
                Err(e) => log::warn!(
                    "Could not restore setup credentials {}: {e}",
                    self.credentials_path.display()
                ),
            }
        }

        if !self.show_setup_screen(&pending) {
            self.pending_screen = Some(PendingScreen {
                retry_at: Instant::now() + SCREEN_RETRY_DELAY,
                ..pending
            });
        }
    }

    /// Try to enter config mode, falling back to a retry when the admin server
    /// cannot be created. Never leaves the state machine without a server retry.
    fn begin_config_mode(&mut self, fallback_ip: &str) {
        match self.enter_config_mode(fallback_ip) {
            Ok(()) => {}
            Err(e) => {
                log::warn!(
                    "Config mode not ready ({e}); retrying in {:?}",
                    CONFIG_MODE_RETRY_DELAY
                );
                self.stop_server();
                self.state = ConfigState::PendingConfigMode {
                    retry_at: Instant::now() + CONFIG_MODE_RETRY_DELAY,
                };
            }
        }
    }

    /// Stop the admin server and remove the fallback credentials, if any.
    fn stop_server(&mut self) {
        self.server_shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.server_handle.take() {
            let _ = handle.join();
        }
        self.server = None;
        self.pending_screen = None;

        if let Err(e) = remove_setup_credentials(&self.credentials_path) {
            log::warn!(
                "Could not remove setup credentials {}: {e}",
                self.credentials_path.display()
            );
        }
    }

    /// Stable destination if the current config session ends. Used both for
    /// transitions and to decide whether an idle timeout can leave config mode
    /// (an empty frame has nowhere else to go).
    fn config_exit_mode(&self, saved: bool) -> DisplayMode {
        mode_after_config(
            photo_count(&self.config.photos_dir),
            !self.config.remote_sources.is_empty(),
            saved,
        )
    }

    /// Leave config mode: stop the admin server and recover to the right
    /// screen.
    ///
    /// When `save` is true the admin server already wrote `config.toml` while
    /// handling `POST /api/finish` — a failed write keeps the server running
    /// and never sets `finished`, so it cannot reach here — so this only
    /// mirrors the staged sources into the live config for the next session.
    ///
    /// Leaving without photos and without a saved remote source keeps the
    /// current config session up: there is nothing else to show.
    fn leave_config_mode(&mut self, save: bool, fallback_ip: &str) {
        let staged = self.server.as_ref().map(|server| server.take_sources());
        if save {
            if let Some(sources) = staged {
                self.apply_staged_sources(sources);
            }
        }

        let target = self.config_exit_mode(save);
        if target == DisplayMode::ConfigMode {
            log::info!("Staying in config mode — no photos to display yet");
            return;
        }

        log::info!("Leaving config mode (save={save})");
        self.stop_server();
        self.apply_display_mode(target, fallback_ip);
    }

    /// Apply a stable display mode, updating the state and display.
    fn apply_display_mode(&mut self, mode: DisplayMode, fallback_ip: &str) {
        match mode {
            DisplayMode::Slideshow => {
                self.state = ConfigState::Normal;
                self.resume_slideshow();
            }
            DisplayMode::FirstSync => self.enter_first_sync(),
            DisplayMode::ConfigMode => self.begin_config_mode(fallback_ip),
        }
    }

    /// Enter the first-sync wait, recording when it began so a completed but
    /// empty sync can fall back to config mode.
    fn enter_first_sync(&mut self) {
        self.first_sync_started_at = unix_now();
        self.state = ConfigState::FirstSync;
        self.show_first_sync_screen();
    }

    /// Check whether the first remote sync produced photos or finished empty.
    fn poll_first_sync(&mut self, fallback_ip: &str) {
        if !matches!(self.state, ConfigState::FirstSync) {
            return;
        }
        if photos_available(&self.config.photos_dir) {
            log::info!("First-sync photos available — resuming slideshow");
            self.state = ConfigState::Normal;
            self.resume_slideshow();
            return;
        }

        let names: Vec<&str> = self
            .config
            .remote_sources
            .iter()
            .map(|source| source.name.as_str())
            .collect();
        let status_path = self
            .config
            .photos_dir
            .join(crate::admin_server::SYNC_STATUS_FILE);
        let status = SyncStatus::load(&status_path);
        if first_sync_finished(&status, &names, self.first_sync_started_at) {
            log::info!("First remote sync finished with no photos — returning to config mode");
            self.begin_config_mode(fallback_ip);
        }
    }

    /// Handle the admin session idle timeout.
    ///
    /// Returns true when the timeout resulted in a state change. A frame with
    /// no photos has nothing to resume, so its timeout is deferred rather than
    /// leaving config mode or restarting the QR session.
    fn handle_config_timeout(&mut self, fallback_ip: &str) -> bool {
        if !matches!(self.state, ConfigState::ConfigMode) {
            return false;
        }
        let Some(server) = self.server.as_ref() else {
            return false;
        };
        if !server.timed_out() {
            // A request refreshed the session; allow a future idle timeout.
            self.timeout_deferred = false;
            return false;
        }
        if self.timeout_deferred {
            return false;
        }
        if self.config_exit_mode(false) == DisplayMode::ConfigMode {
            self.timeout_deferred = true;
            log::info!("Config mode idle timeout deferred: no photos to display yet");
            return false;
        }
        log::info!("Config mode timed out");
        self.leave_config_mode(false, fallback_ip);
        true
    }

    /// Remember `sources` so a later config session stages them.
    ///
    /// The file itself is written by the admin server at Finish; config mode
    /// must not write it a second time.
    fn apply_staged_sources(&mut self, sources: Vec<crate::config::RemoteSourceConfig>) {
        self.config.remote_sources = sources;
    }

    /// Send `RESUME` and report whether the display app accepted it.
    ///
    /// A failure queues a retry instead of only warning, because a dead control
    /// socket would otherwise leave the QR or status screen up forever.
    fn resume_slideshow(&mut self) -> bool {
        match self.control.resume() {
            Ok(()) => {
                if let Some(pending) = self.resume_pending.take() {
                    log::info!(
                        "Slideshow resumed after {} failed attempt(s)",
                        pending.attempts
                    );
                }
                true
            }
            Err(e) => {
                let attempts = self
                    .resume_pending
                    .as_ref()
                    .map_or(1, |pending| pending.attempts + 1);
                if attempts == 1 || attempts.is_multiple_of(RESUME_LOG_EVERY) {
                    log::warn!(
                        "Could not resume slideshow ({e}); retrying every {RESUME_RETRY_DELAY:?}"
                    );
                }
                self.resume_pending = Some(PendingResume {
                    retry_at: Instant::now() + RESUME_RETRY_DELAY,
                    attempts,
                });
                false
            }
        }
    }

    /// Retry a queued `RESUME` when it is due.
    ///
    /// Only runs in `Normal`: in every other state the display is intentionally
    /// showing a setup or status screen, so resuming would fight it.
    fn retry_resume(&mut self) {
        if !matches!(self.state, ConfigState::Normal) {
            return;
        }
        let Some(pending) = self.resume_pending.as_ref() else {
            return;
        };
        if Instant::now() < pending.retry_at {
            return;
        }
        self.resume_slideshow();
    }

    /// Consume a pending CLI/SIGUSR1 toggle request, if any.
    ///
    /// Returns true when a toggle was handled. Only the config-mode thread
    /// mutates state; the signal path merely sets `flag`.
    fn check_toggle_request(&mut self, flag: &AtomicBool, fallback_ip: &str) -> bool {
        if !flag.swap(false, Ordering::Relaxed) {
            return false;
        }
        self.toggle_config_mode(fallback_ip);
        true
    }

    /// Toggle config mode without saving staged changes.
    ///
    /// From slideshow, first-sync, or importing states this enters config mode
    /// (or queues a retry if entry fails). From config mode or a pending entry
    /// it leaves without saving; the existing empty-frame guard still keeps the
    /// setup screen up when there is nothing else to display.
    fn toggle_config_mode(&mut self, fallback_ip: &str) {
        if matches!(
            &self.state,
            ConfigState::ConfigMode | ConfigState::PendingConfigMode { .. }
        ) {
            log::info!("Config-mode toggle requested: leaving without saving");
            self.leave_config_mode(false, fallback_ip);
            if matches!(
                &self.state,
                ConfigState::ConfigMode | ConfigState::PendingConfigMode { .. }
            ) {
                log::info!("Config-mode toggle: staying in config mode (no photos to display)");
            } else {
                log::info!("Config-mode toggle: left config mode");
            }
        } else {
            log::info!("Config-mode toggle requested: entering config mode");
            self.begin_config_mode(fallback_ip);
            match &self.state {
                ConfigState::ConfigMode => log::info!("Config-mode toggle: entered config mode"),
                ConfigState::PendingConfigMode { .. } => {
                    log::warn!("Config-mode toggle: entry failed; will retry");
                }
                _ => {}
            }
        }
    }

    /// Draw a simple status screen (importing, waiting for first sync, ...).
    fn show_status_screen(&mut self, title: &str, lines: &[&str]) {
        // This screen pauses the slideshow, so any queued RESUME is obsolete.
        self.resume_pending = None;

        match qr::render_status_screen(&self.config, title, lines) {
            Ok(path) => {
                if let Err(e) = self.show_image(&path) {
                    log::warn!("Could not display status screen: {e}");
                }
            }
            Err(e) => log::warn!("Could not render status screen: {e}"),
        }
    }

    fn show_first_sync_screen(&mut self) {
        self.show_status_screen(
            "First remote sync in progress",
            &[
                "Your photos will appear here when the sync finishes.",
                "This may take some time.",
            ],
        );
    }

    /// Process a mount event, updating the state machine.
    fn handle_event(&mut self, event: MountEvent, fallback_ip: &str) {
        match event {
            MountEvent::Inserted(path) => {
                log::info!("USB inserted: {}", path.display());

                // A new USB drive invalidates any running config session. Stop
                // the old listener before starting another so we do not leak a
                // port, listener, and password.
                self.stop_server();

                let mut pending = match &self.state {
                    ConfigState::Importing { pending } => pending.clone(),
                    _ => HashSet::new(),
                };
                pending.insert(path);
                self.state = ConfigState::Importing { pending };

                self.show_status_screen(
                    "Importing photos...",
                    &[
                        "Please wait, this can take a few minutes.",
                        "Do not remove the USB drive.",
                    ],
                );
            }

            // ---- Import finished (one mount) ----------------------------------
            MountEvent::ImportComplete(path) => {
                let done = match &mut self.state {
                    ConfigState::Importing { pending } => {
                        log::info!("Import complete: {}", path.display());
                        pending.remove(&path);
                        pending.is_empty()
                    }
                    _ => false,
                };

                if done {
                    log::info!("All imports done — entering config mode");
                    self.begin_config_mode(fallback_ip);
                }
            }

            // ---- USB removed --------------------------------------------------
            MountEvent::Removed(path) => {
                if matches!(self.state, ConfigState::Importing { .. }) {
                    log::info!("USB removed during import: {}", path.display());
                    let empty = match &mut self.state {
                        ConfigState::Importing { pending } => {
                            pending.remove(&path);
                            pending.is_empty()
                        }
                        _ => false,
                    };
                    if empty {
                        let mode = desired_mode(
                            photo_count(&self.config.photos_dir),
                            !self.config.remote_sources.is_empty(),
                        );
                        self.apply_display_mode(mode, fallback_ip);
                    }
                } else if matches!(
                    self.state,
                    ConfigState::ConfigMode | ConfigState::PendingConfigMode { .. }
                ) {
                    log::info!("USB removed ({})", path.display());
                    self.leave_config_mode(false, fallback_ip);
                } else {
                    log::info!("USB removed: {}", path.display());
                }
            }
        }
    }
}

/// Detect a reasonable IPv4 fallback address.  Returns the first non-loopback
/// IPv4 address found, or `127.0.0.1` if none is available.
pub fn detect_fallback_ip() -> String {
    // Try `hostname -I` first (DietPi / Debian-style quick list).
    if let Ok(out) = std::process::Command::new("hostname").arg("-I").output() {
        let s = String::from_utf8_lossy(&out.stdout);
        for word in s.split_whitespace() {
            if let Ok(ip) = word.parse::<IpAddr>() {
                if ip.is_ipv4() && !ip.is_loopback() {
                    return ip.to_string();
                }
            }
        }
    }

    // Fallback: iterate local interfaces via getifaddrs (via libc or
    // platform-dependent).  For simplicity on Linux, return the loopback and
    // let the user SSH in.
    "127.0.0.1".to_string()
}

/// Shared handles passed from the manager into the config-mode thread.
pub struct ConfigModeRuntime {
    pub dedup_set: Arc<std::sync::Mutex<HashSet<u64>>>,
    pub sync_trigger: Arc<SyncTrigger>,
    /// Set by the manager signal loop on SIGUSR1 and consumed here.
    pub toggle_requested: Arc<AtomicBool>,
}

/// Runs the config-mode state machine in a dedicated thread.
pub fn run_config_mode_loop(
    config: Config,
    config_path: PathBuf,
    control_socket_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    event_rx: mpsc::Receiver<MountEvent>,
    runtime: ConfigModeRuntime,
) -> io::Result<()> {
    let fallback_ip = detect_fallback_ip();

    // Decide what to show on startup from the photo index and the config.
    let valid_count = crate::index::init_index(&config.photos_dir)?.1.valid_count;
    let startup = desired_mode(valid_count, !config.remote_sources.is_empty());

    let mut env = ConfigEnvironment::new(config, &control_socket_path, config_path)
        .with_dedup_set(runtime.dedup_set)
        .with_sync_trigger(runtime.sync_trigger);
    let toggle_requested = runtime.toggle_requested;

    match startup {
        DisplayMode::Slideshow => {
            log::info!("Photos available — starting in slideshow mode");
        }
        DisplayMode::FirstSync => {
            log::info!("No photos yet and remote sources configured — waiting for first sync");
            env.enter_first_sync();
        }
        DisplayMode::ConfigMode => {
            log::info!("First boot detected — entering config mode");
            env.begin_config_mode(&fallback_ip);
        }
    }

    let mut next_first_sync_poll = Instant::now();

    loop {
        if shutdown.load(Ordering::Relaxed) {
            log::info!("Config mode shutting down");
            if matches!(env.state, ConfigState::ConfigMode) {
                // Stop the server and try to release any held screen, but never
                // start a new config session while shutting down.
                env.stop_server();
                env.resume_slideshow();
            } else {
                env.stop_server();
            }

            // Leaving config mode may have queued a RESUME. Try once more before
            // exiting so the panel is not left holding the QR/status image.
            if env.resume_pending.is_some() {
                log::info!("Making a final RESUME attempt before shutdown");
                if !env.resume_slideshow() {
                    log::warn!(
                        "Slideshow may still be paused; it will recover when the display app restarts"
                    );
                }
            }
            break;
        }

        // Handle a config-mode toggle requested via SIGUSR1 / the CLI.
        if env.check_toggle_request(&toggle_requested, &fallback_ip) {
            continue;
        }

        // Check if the user finished setup or the session timed out.
        if matches!(env.state, ConfigState::ConfigMode) {
            let finished = env
                .server
                .as_ref()
                .map(|server| server.finished())
                .unwrap_or(false);
            if finished {
                log::info!("User finished setup — saving config");
                env.leave_config_mode(true, &fallback_ip);
                continue;
            }
            if env.handle_config_timeout(&fallback_ip) {
                continue;
            }
        }

        // Retry a setup screen that could not be shown earlier. This never
        // stops the admin server, so the fallback file keeps working.
        env.retry_setup_screen();

        // Retry a RESUME the display app never accepted.
        env.retry_resume();

        // Retry config-mode entry after a transient display-app failure.
        if let ConfigState::PendingConfigMode { retry_at } = env.state {
            if Instant::now() >= retry_at {
                log::info!("Retrying config mode entry");
                env.begin_config_mode(&fallback_ip);
                continue;
            }
        }

        // While waiting for the first remote sync, watch the index for photos
        // and the sync status file for a completed empty/error attempt.
        if matches!(env.state, ConfigState::FirstSync)
            && next_first_sync_poll.elapsed() >= FIRST_SYNC_POLL_INTERVAL
        {
            next_first_sync_poll = Instant::now();
            env.poll_first_sync(&fallback_ip);
        }

        match event_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(event) => env.handle_event(event, &fallback_ip),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // No event — loop back to check timeout + shutdown.
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                log::warn!("Mount event channel disconnected");
                break;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AspectRatioMode, RemoteSourceConfig};
    use std::collections::HashMap;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn sample_config(photos_dir: PathBuf) -> Config {
        let mut params = HashMap::new();
        params.insert("url".to_string(), "https://example.test".to_string());

        Config {
            photos_dir,
            display_socket_path: PathBuf::from("/run/photo-frame/photo-frame.sock"),
            control_socket_path: PathBuf::from("/run/photo-frame/control.sock"),
            native_resolution: "1024x768".to_string(),
            aspect_ratio_mode: AspectRatioMode::Fill,
            batch_delete_size: 10,
            log_max_size: 2048,
            log_max_files: 3,
            shutdown_on_hdmi_disconnect_seconds: 0,
            remote_sources: vec![RemoteSourceConfig {
                source_type: "immich".to_string(),
                name: "test-source".to_string(),
                params,
                check_interval_seconds: 3600,
            }],
        }
    }

    #[test]
    fn desired_mode_prefers_existing_photos() {
        assert_eq!(desired_mode(3, false), DisplayMode::Slideshow);
        assert_eq!(desired_mode(3, true), DisplayMode::Slideshow);
    }

    #[test]
    fn desired_mode_waits_for_first_remote_sync() {
        // No photos yet, but remote sources will produce some: do not show the
        // QR screen, show the first-sync status instead.
        assert_eq!(desired_mode(0, true), DisplayMode::FirstSync);
    }

    #[test]
    fn desired_mode_enters_config_mode_on_fresh_frame() {
        assert_eq!(desired_mode(0, false), DisplayMode::ConfigMode);
        // This also covers recovery after a cancelled USB import.
        assert_eq!(desired_mode(0, false), DisplayMode::ConfigMode);
    }

    #[test]
    fn mode_after_config_keeps_empty_frames_in_config_mode() {
        // Nothing was saved or there are no photos, so there is nothing to
        // display: stay on the QR/config screen (including after USB removal or
        // an idle timeout).
        assert_eq!(mode_after_config(0, false, false), DisplayMode::ConfigMode);
        assert_eq!(mode_after_config(0, true, false), DisplayMode::ConfigMode);

        // Applying a remote-source config for the first time starts the sync.
        assert_eq!(mode_after_config(0, true, true), DisplayMode::FirstSync);
        // A successful config with USB/remote photos goes to the slideshow.
        assert_eq!(mode_after_config(5, false, false), DisplayMode::Slideshow);
        assert_eq!(mode_after_config(5, true, false), DisplayMode::Slideshow);
        assert_eq!(mode_after_config(5, true, true), DisplayMode::Slideshow);
    }

    #[test]
    fn first_sync_finished_requires_all_configured_sources() {
        use crate::import::remote::{SourceStatus, SyncState};

        let mut status = SyncStatus::default();
        status.sources.insert(
            "One".to_string(),
            SourceStatus {
                last_sync: None,
                last_attempt: Some(100),
                state: SyncState::Ok,
                error: None,
            },
        );
        assert!(!first_sync_finished(&status, &["One", "Two"], 100));

        status.sources.insert(
            "Two".to_string(),
            SourceStatus {
                last_sync: None,
                last_attempt: Some(101),
                state: SyncState::Ok,
                error: None,
            },
        );
        assert!(first_sync_finished(&status, &["One", "Two"], 100));
        assert!(!first_sync_finished(&SyncStatus::default(), &[], 100));
    }

    #[test]
    fn first_sync_finished_handles_stale_and_failed_attempts() {
        use crate::import::remote::{SourceStatus, SyncState};

        let mut status = SyncStatus::default();
        status.sources.insert(
            "Source".to_string(),
            SourceStatus {
                last_sync: None,
                last_attempt: Some(50),
                state: SyncState::Error,
                error: Some("network".to_string()),
            },
        );
        // An old failed attempt needs a new attempt for this wait.
        assert!(!first_sync_finished(&status, &["Source"], 100));

        // An old success means the source was already synced empty and will
        // not run again until its interval.
        status.sources.get_mut("Source").unwrap().last_sync = Some(50);
        assert!(first_sync_finished(&status, &["Source"], 100));

        // A new attempt counts even if it failed, so config mode can reopen.
        let entry = status.sources.get_mut("Source").unwrap();
        entry.last_sync = None;
        entry.last_attempt = Some(100);
        assert!(first_sync_finished(&status, &["Source"], 100));
    }

    #[test]
    fn poll_first_sync_returns_to_config_mode_when_sync_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let mut config = sample_config(photos_dir.clone());
        config.remote_sources[0].name = "Test".to_string();
        let mut env = test_env(dir.path(), config);
        env.enter_first_sync();
        env.first_sync_started_at = unix_now() - 10;
        use crate::import::remote::{SourceStatus, SyncState};
        let mut status = SyncStatus::default();
        status.sources.insert(
            "Test".to_string(),
            SourceStatus {
                last_sync: None,
                last_attempt: Some(unix_now()),
                state: SyncState::Ok,
                error: None,
            },
        );
        status.save(&photos_dir.join(crate::admin_server::SYNC_STATUS_FILE));

        env.poll_first_sync("127.0.0.1");

        assert_eq!(env.state, ConfigState::ConfigMode);
        assert!(env.server.is_some());
        env.stop_server();
    }

    #[test]
    fn poll_first_sync_transitions_to_slideshow_when_photos_appear() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let mut env = test_env(dir.path(), sample_config(photos_dir.clone()));
        env.enter_first_sync();
        fs::write(photos_dir.join("index-0-1.csv"), "").unwrap();

        env.poll_first_sync("127.0.0.1");

        assert_eq!(env.state, ConfigState::Normal);
    }

    #[test]
    fn leave_config_mode_stays_in_config_without_photos() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let mut config = sample_config(photos_dir);
        config.remote_sources.clear();
        let mut env = test_env(dir.path(), config);
        env.enter_config_mode("127.0.0.1").unwrap();
        assert_eq!(env.state, ConfigState::ConfigMode);

        env.leave_config_mode(false, "127.0.0.1");

        assert_eq!(env.state, ConfigState::ConfigMode);
        assert!(env.server.is_some(), "empty frame keeps its config session");
        env.stop_server();
    }

    #[test]
    fn config_timeout_is_deferred_without_photos() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let mut config = sample_config(photos_dir);
        config.remote_sources.clear();
        let mut env = test_env(dir.path(), config);
        env.enter_config_mode("127.0.0.1").unwrap();
        env.server.as_ref().unwrap().force_timed_out_for_test();

        assert!(!env.handle_config_timeout("127.0.0.1"));
        assert_eq!(env.state, ConfigState::ConfigMode);
        assert!(
            env.server.is_some(),
            "empty frame keeps waiting in config mode"
        );
        env.stop_server();
    }

    #[test]
    fn config_timeout_leaves_config_once_photos_exist() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        fs::write(photos_dir.join("index-0-1.csv"), "").unwrap();
        let mut config = sample_config(photos_dir);
        config.remote_sources.clear();
        let mut env = test_env(dir.path(), config);
        env.enter_config_mode("127.0.0.1").unwrap();
        env.server.as_ref().unwrap().force_timed_out_for_test();

        assert!(env.handle_config_timeout("127.0.0.1"));
        assert_eq!(env.state, ConfigState::Normal);
        assert!(env.server.is_none());
    }

    #[test]
    fn photos_available_reads_the_index() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!photos_available(dir.path()));

        fs::write(dir.path().join("index-0-0.csv"), "").unwrap();
        assert!(!photos_available(dir.path()));

        fs::write(dir.path().join("index-0-2.csv"), "").unwrap();
        fs::remove_file(dir.path().join("index-0-0.csv")).unwrap();
        assert!(photos_available(dir.path()));
    }

    #[test]
    fn applying_staged_sources_updates_the_in_memory_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let config = sample_config(photos_dir);
        let mut env =
            ConfigEnvironment::new(config, &dir.path().join("control.sock"), path.clone());

        let staged = vec![RemoteSourceConfig {
            source_type: "dropbox".to_string(),
            name: "Saved Dropbox".to_string(),
            params: HashMap::from([("access_token".to_string(), "sl.x".to_string())]),
            check_interval_seconds: 600,
        }];

        env.apply_staged_sources(staged);

        // The live config now sees the new source, so a second config-mode
        // session starts with it staged. Config mode does not write the file:
        // the admin server already did that at Finish.
        assert_eq!(env.config.remote_sources.len(), 1);
        assert_eq!(env.config.remote_sources[0].name, "Saved Dropbox");
        assert!(
            !path.exists(),
            "config mode must not write config.toml a second time"
        );
    }

    #[test]
    fn applying_an_empty_source_list_removes_all_sources() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let config = sample_config(photos_dir);
        let mut env = ConfigEnvironment::new(
            config,
            &dir.path().join("control.sock"),
            dir.path().join("config.toml"),
        );

        env.apply_staged_sources(Vec::new());

        assert!(env.config.remote_sources.is_empty());
    }

    /// Build a config environment whose fallback file, screen file, and
    /// control socket all live in `dir`, with a control client that fails fast.
    fn test_env(dir: &Path, config: Config) -> ConfigEnvironment {
        let mut env =
            ConfigEnvironment::new(config, &dir.join("control.sock"), dir.join("config.toml"));
        env.credentials_path = dir.join("setup.txt");
        env.screen_path = dir.join("setup.jpg");
        env.control = ControlClient::with_timeout(
            &dir.join("missing-control.sock"),
            Duration::from_millis(50),
        );
        env
    }

    #[test]
    fn setup_credentials_file_lists_urls_and_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("setup.txt");

        write_setup_credentials(&path, "192.168.1.208", 8100, "abc12345").unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains("http://192.168.1.208:8100"),
            "primary URL missing: {contents}"
        );
        assert!(
            contents.contains("http://photo-frame.local:8100"),
            "mDNS URL missing: {contents}"
        );
        assert!(
            contents.contains("Username: photo-frame"),
            "username missing: {contents}"
        );
        assert!(
            contents.contains("Password: abc12345"),
            "password missing: {contents}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_credentials_file_is_private_and_removable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("setup.txt");

        // A stale, loosely-permissioned file must be replaced and tightened.
        fs::write(&path, "stale").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        write_setup_credentials(&path, "10.0.0.5", 8100, "pw123456").unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(!contents.contains("stale"));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        remove_setup_credentials(&path).unwrap();
        assert!(!path.exists());

        // Removing an already-absent file is not an error.
        remove_setup_credentials(&path).unwrap();
    }

    #[test]
    fn config_mode_entry_survives_a_control_failure() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        // One valid photo so leaving config mode resumes the slideshow.
        fs::write(photos_dir.join("index-0-1.csv"), "").unwrap();

        let mut env = test_env(dir.path(), sample_config(photos_dir));
        let credentials = env.credentials_path.clone();

        // The control socket is absent, so CLR/SHOW fail.
        env.enter_config_mode("127.0.0.1").unwrap();

        // Login still works: the server is up, the state is ConfigMode, and the
        // fallback file has the URL and password the screen could not show.
        assert_eq!(env.state, ConfigState::ConfigMode);
        assert!(env.server.is_some(), "admin server must stay running");
        assert!(
            env.pending_screen.is_some(),
            "a failed screen should be queued for retry"
        );

        let port = env.server.as_ref().unwrap().port();
        let contents = fs::read_to_string(&credentials).unwrap();
        assert!(contents.contains(&format!("http://127.0.0.1:{port}")));
        assert!(contents.contains(&format!("http://{}:{port}", qr::MDNS_HOST)));
        assert!(contents.contains(&format!("Username: {AUTH_USERNAME}")));
        let password = contents
            .lines()
            .find_map(|line| line.strip_prefix("Password: "))
            .expect("password line");
        assert_eq!(password.len(), 8);
        assert!(password.chars().all(|c| c.is_ascii_alphanumeric()));

        env.leave_config_mode(false, "127.0.0.1");

        assert!(
            !credentials.exists(),
            "leaving config mode removes the fallback file"
        );
        assert!(env.server.is_none());
        assert!(env.pending_screen.is_none());
        assert_eq!(env.state, ConfigState::Normal);
        assert!(
            env.resume_pending.is_some(),
            "the failed RESUME should be queued for retry"
        );
    }

    #[test]
    fn failed_setup_screen_is_retried_without_stopping_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), sample_config(dir.path().to_path_buf()));

        env.enter_config_mode("127.0.0.1").unwrap();
        let port = env.server.as_ref().unwrap().port();
        assert_eq!(env.state, ConfigState::ConfigMode);

        // Make the queued retry due now.
        env.pending_screen.as_mut().unwrap().retry_at = Instant::now();
        env.retry_setup_screen();

        assert_eq!(env.state, ConfigState::ConfigMode);
        assert_eq!(
            env.server.as_ref().map(|server| server.port()),
            Some(port),
            "the retry must not replace or stop the admin server"
        );
        let pending = env.pending_screen.as_ref().expect("retry stays queued");
        assert!(
            pending.retry_at > Instant::now(),
            "the next retry should be delayed"
        );
        assert!(env.credentials_path.exists());

        env.stop_server();
    }

    #[test]
    fn retrying_the_setup_screen_restores_a_missing_fallback_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), sample_config(dir.path().to_path_buf()));

        env.enter_config_mode("127.0.0.1").unwrap();
        remove_setup_credentials(&env.credentials_path).unwrap();
        assert!(!env.credentials_path.exists());

        env.pending_screen.as_mut().unwrap().retry_at = Instant::now();
        env.retry_setup_screen();

        assert_eq!(env.state, ConfigState::ConfigMode);
        assert!(
            env.credentials_path.exists(),
            "the retry should restore the fallback file"
        );

        env.stop_server();
    }

    #[test]
    fn failed_resume_queues_a_retry() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), sample_config(dir.path().to_path_buf()));
        assert_eq!(env.state, ConfigState::Normal);

        assert!(!env.resume_slideshow(), "RESUME must fail without a socket");

        let pending = env
            .resume_pending
            .as_ref()
            .expect("a failed RESUME should be queued");
        assert_eq!(pending.attempts, 1);
        assert!(
            pending.retry_at > Instant::now(),
            "the retry should be delayed, not immediate"
        );

        // Not due yet: calling the loop helper must not send another RESUME.
        env.retry_resume();
        assert_eq!(env.resume_pending.as_ref().unwrap().attempts, 1);
    }

    #[test]
    fn resume_retry_clears_when_the_display_app_returns() {
        use std::io::Read;
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), sample_config(dir.path().to_path_buf()));
        let socket_path = dir.path().join("missing-control.sock");

        // Start with no display app: RESUME fails and is queued.
        assert!(!env.resume_slideshow());
        assert!(env.resume_pending.is_some());

        // The display app comes back and binds its control socket.
        let listener = UnixListener::bind(&socket_path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 32];
            let n = stream.read(&mut buf).unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        });

        env.resume_pending.as_mut().unwrap().retry_at = Instant::now();
        env.retry_resume();

        assert!(
            env.resume_pending.is_none(),
            "a successful RESUME clears the retry"
        );
        assert_eq!(handle.join().unwrap(), "RESUME\n");
    }

    #[test]
    fn entering_config_mode_clears_a_pending_resume() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), sample_config(dir.path().to_path_buf()));

        assert!(!env.resume_slideshow());
        assert!(env.resume_pending.is_some());

        env.enter_config_mode("127.0.0.1").unwrap();

        assert!(
            env.resume_pending.is_none(),
            "config mode pauses the display again"
        );
        env.stop_server();
    }

    #[test]
    fn status_screen_cancels_a_pending_resume() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), sample_config(dir.path().to_path_buf()));

        assert!(!env.resume_slideshow());
        assert!(env.resume_pending.is_some());

        env.show_status_screen("Importing photos...", &["Please wait."]);

        assert!(
            env.resume_pending.is_none(),
            "showing a status screen pauses the slideshow"
        );
    }

    #[test]
    fn toggle_from_normal_enters_config_and_back_without_saving() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        fs::write(photos_dir.join("index-0-1.csv"), "").unwrap();
        let mut env = test_env(dir.path(), sample_config(photos_dir));
        let flag = AtomicBool::new(true);

        // A true flag is consumed and enters config mode from slideshow.
        assert!(env.check_toggle_request(&flag, "127.0.0.1"));
        assert!(!flag.load(Ordering::Relaxed), "toggle flag is consumed");
        assert_eq!(env.state, ConfigState::ConfigMode);
        assert!(env.server.is_some());
        assert!(env.credentials_path.exists());

        // A second toggle leaves without saving and resumes the slideshow.
        flag.store(true, Ordering::Relaxed);
        assert!(env.check_toggle_request(&flag, "127.0.0.1"));
        assert_eq!(env.state, ConfigState::Normal);
        assert!(env.server.is_none());
        assert!(!env.credentials_path.exists());
        assert!(!dir.path().join("config.toml").exists());
        assert!(
            env.resume_pending.is_some(),
            "the failed resume is queued for retry"
        );
    }

    #[test]
    fn toggle_from_first_sync_enters_config_mode() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let mut env = test_env(dir.path(), sample_config(photos_dir));
        env.enter_first_sync();
        assert_eq!(env.state, ConfigState::FirstSync);

        let flag = AtomicBool::new(true);
        assert!(env.check_toggle_request(&flag, "127.0.0.1"));

        assert_eq!(env.state, ConfigState::ConfigMode);
        assert!(env.server.is_some());
        env.stop_server();
    }

    #[test]
    fn toggle_from_pending_config_mode_exits_when_photos_exist() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        fs::write(photos_dir.join("index-0-1.csv"), "").unwrap();
        let mut env = test_env(dir.path(), sample_config(photos_dir));
        env.state = ConfigState::PendingConfigMode {
            retry_at: Instant::now() + Duration::from_secs(10),
        };

        let flag = AtomicBool::new(true);
        assert!(env.check_toggle_request(&flag, "127.0.0.1"));

        assert_eq!(env.state, ConfigState::Normal);
        assert!(env.server.is_none());
    }

    #[test]
    fn toggle_on_empty_frame_keeps_config_mode() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let mut config = sample_config(photos_dir);
        config.remote_sources.clear();
        let mut env = test_env(dir.path(), config);
        env.enter_config_mode("127.0.0.1").unwrap();
        assert_eq!(env.state, ConfigState::ConfigMode);

        let flag = AtomicBool::new(true);
        assert!(env.check_toggle_request(&flag, "127.0.0.1"));

        assert_eq!(env.state, ConfigState::ConfigMode);
        assert!(
            env.server.is_some(),
            "an empty frame has nothing else to display"
        );
        env.stop_server();
    }

    #[test]
    fn toggle_on_empty_pending_frame_stays_pending() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let mut config = sample_config(photos_dir);
        config.remote_sources.clear();
        let mut env = test_env(dir.path(), config);
        env.state = ConfigState::PendingConfigMode {
            retry_at: Instant::now() + Duration::from_secs(10),
        };

        let flag = AtomicBool::new(true);
        assert!(env.check_toggle_request(&flag, "127.0.0.1"));

        assert!(matches!(env.state, ConfigState::PendingConfigMode { .. }));
        assert!(env.server.is_none());
    }

    #[test]
    fn show_image_reconnects_after_control_connection_is_lost() {
        use std::io::{BufRead, BufReader, Read};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let mut env = test_env(dir.path(), sample_config(dir.path().to_path_buf()));
        let socket_path = dir.path().join("control.sock");
        env.control = ControlClient::with_timeout(&socket_path, Duration::from_millis(500));

        let listener = UnixListener::bind(&socket_path).unwrap();
        let (first_ready_tx, first_ready_rx) = std::sync::mpsc::channel();
        let (close_first_tx, close_first_rx) = std::sync::mpsc::channel();
        let (first_closed_tx, first_closed_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            // First connection: read the initial command, then simulate the
            // display app restarting by closing it.
            let (mut first, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let _ = first.read(&mut buf).unwrap();
            first_ready_tx.send(()).unwrap();
            close_first_rx.recv().unwrap();
            drop(first);
            first_closed_tx.send(()).unwrap();

            // Second connection: the retry must send CLR + SHOW on this fresh
            // connection.
            let (second, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(second);
            let mut lines = Vec::new();
            while lines.len() < 2 {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                lines.push(line);
            }
            lines
        });

        env.control.clear().unwrap();
        first_ready_rx.recv().unwrap();
        close_first_tx.send(()).unwrap();
        first_closed_rx.recv().unwrap();

        let screen = dir.path().join("screen.jpg");
        env.show_image(&screen).unwrap();

        let lines = handle.join().unwrap();
        assert_eq!(
            lines,
            vec!["CLR\n".to_string(), format!("SHOW {}\n", screen.display())]
        );
    }
}
