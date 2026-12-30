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

use crate::config::{Config, RemoteSourceConfig};
use crate::import::remote::{last_refresh_summary_for, SyncStatus, SyncTrigger};
use askama::Template;
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read};
use std::net::TcpListener;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use tiny_http_fork::{Header, Method, Request, Response, Server, StatusCode};

/// File the remote-sync scheduler writes to report per-source status. It lives
/// next to the photo index in `photos_dir`.
pub const SYNC_STATUS_FILE: &str = "sync-status.json";

/// Basic-auth username for the config-mode admin server. Shown on the setup
/// screen and written to the fallback credentials file.
pub const AUTH_USERNAME: &str = "photo-frame";

/// Maximum accepted request body size. Admin forms and service-account keys
/// are only a few KB; this bounds the memory and time a client can consume
/// without rejecting legitimate setup requests.
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// Lock a mutex, recovering the guard if a previous panic poisoned it. The
/// admin server must keep serving after an unexpected handler panic.
fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        log::error!("Admin server lock was poisoned; recovering");
        poisoned.into_inner()
    })
}

/// Extract a printable message from a panic payload.
fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "non-string panic payload"
    }
}

/// A client error while reading or decoding a request body.
#[derive(Debug)]
enum RequestDataError {
    TooLarge,
    BadRequest(String),
}

impl RequestDataError {
    fn status_code(&self) -> u16 {
        match self {
            Self::TooLarge => 413,
            Self::BadRequest(_) => 400,
        }
    }

    fn client_message(&self) -> String {
        match self {
            Self::TooLarge => {
                format!("Request body exceeds the {MAX_BODY_BYTES} byte limit.")
            }
            Self::BadRequest(detail) => format!("Invalid form data: {detail}"),
        }
    }
}

impl fmt::Display for RequestDataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "request body exceeds {MAX_BODY_BYTES} bytes"),
            Self::BadRequest(detail) => write!(f, "{detail}"),
        }
    }
}

/// Where `POST /api/finish` writes the staged sources, and the config the
/// staged sources are merged into. Without one, `finish` only stops the server.
struct ConfigSaveTarget {
    path: PathBuf,
    base: Config,
}

// ---------------------------------------------------------------------------
// Askama templates — compiled from templates/*.html at build time
// ---------------------------------------------------------------------------

/// One source-level difference between the saved and staged configuration,
/// shown on the Finish page before changes are applied.
struct SourceChange {
    verb: &'static str,
    name: String,
    source_type: String,
}

/// A configured source plus its display-only sync summary for HTML pages.
struct SourceRow<'a> {
    source: &'a RemoteSourceConfig,
    last_refresh: String,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardTemplate<'a> {
    sources: &'a Vec<SourceRow<'a>>,
    has_changes: bool,
    usb_photo_count: usize,
}

#[derive(Template)]
#[template(path = "sources.html")]
struct SourcesTemplate<'a> {
    sources: &'a Vec<SourceRow<'a>>,
    has_changes: bool,
    usb_photo_count: usize,
}

#[derive(Template)]
#[template(path = "add_source.html")]
struct AddSourceTemplate {
    has_changes: bool,
}

#[derive(Template)]
#[template(path = "dropbox_form.html")]
struct DropboxFormTemplate {
    has_changes: bool,
}

#[derive(Template)]
#[template(path = "gdrive_form.html")]
struct GdriveFormTemplate {
    has_changes: bool,
}

#[derive(Template)]
#[template(path = "gdrive_service_account_form.html")]
struct GdriveServiceAccountFormTemplate {
    has_changes: bool,
}

#[derive(Template)]
#[template(path = "google_photos_form.html")]
struct GooglePhotosFormTemplate {
    has_changes: bool,
}

#[derive(Template)]
#[template(path = "finish_setup.html")]
struct FinishSetupTemplate<'a> {
    sources: &'a Vec<RemoteSourceConfig>,
    changes: &'a Vec<SourceChange>,
    has_changes: bool,
    usb_photo_count: usize,
    has_removals: bool,
}

#[derive(Template)]
#[template(path = "finish.html")]
struct FinishTemplate;

pub struct AdminServer {
    port: u16,
    password: String,
    /// Address the HTTP server binds to. Config mode listens on all interfaces;
    /// the local dev harness narrows this to loopback.
    bind_addr: String,
    /// Sources as they were loaded from the saved config when this session
    /// started. The Finish page compares staged changes against this snapshot
    /// and reverting restores it.
    initial_sources: Vec<RemoteSourceConfig>,
    staged_sources: Arc<Mutex<Vec<RemoteSourceConfig>>>,
    /// Where the photo index lives, used to report USB photos and delete a
    /// removed source's photos when changes are applied.
    photos_dir: Option<PathBuf>,
    /// Shared dedup set, updated when a removed source's photos are deleted so
    /// they can be imported again later.
    dedup_set: Option<Arc<Mutex<HashSet<u64>>>>,
    finished: Arc<AtomicBool>,
    last_request: Arc<Mutex<Instant>>,
    status_path: Option<PathBuf>,
    save_target: Option<ConfigSaveTarget>,
    sync_trigger: Arc<SyncTrigger>,
}

impl AdminServer {
    /// Start a server that stages `staged_sources`. Config mode seeds this with
    /// the sources already in `config.toml`, so existing entries can be edited
    /// or removed and are not silently lost.
    pub fn new(password: String, staged_sources: Vec<RemoteSourceConfig>) -> io::Result<Self> {
        let port = find_free_port()?;

        Ok(AdminServer {
            port,
            password,
            bind_addr: "0.0.0.0".to_string(),
            initial_sources: staged_sources.clone(),
            staged_sources: Arc::new(Mutex::new(staged_sources)),
            photos_dir: None,
            dedup_set: None,
            finished: Arc::new(AtomicBool::new(false)),
            last_request: Arc::new(Mutex::new(Instant::now())),
            status_path: None,
            save_target: None,
            sync_trigger: Arc::new(SyncTrigger::new()),
        })
    }

    /// Bind the admin server to a specific address instead of `0.0.0.0`.
    /// Used by the local dev UI so it is only reachable on loopback.
    pub fn with_bind_addr(mut self, addr: impl Into<String>) -> Self {
        self.bind_addr = addr.into();
        self
    }

    /// Point `/api/status` at the scheduler's `sync-status.json`. Without this,
    /// the status endpoint reports an empty `sync` object.
    pub fn with_status_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.status_path = Some(path.into());
        self
    }

    /// Point the admin server at the photo index so it can show USB photo
    /// counts and remove photos belonging to deleted sources.
    pub fn with_photos_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.photos_dir = Some(path.into());
        self
    }

    /// Share the process-wide dedup set so removing a source's photos also
    /// drops their hashes and allows those photos to be imported again later.
    pub fn with_dedup_set(mut self, dedup_set: Arc<Mutex<HashSet<u64>>>) -> Self {
        self.dedup_set = Some(dedup_set);
        self
    }

    /// Share the scheduler's manual-sync trigger so the UI can request an
    /// immediate sync for a source.
    pub fn with_sync_trigger(mut self, sync_trigger: Arc<SyncTrigger>) -> Self {
        self.sync_trigger = sync_trigger;
        self
    }

    /// Persist the staged sources to `path` when the user finishes setup.
    ///
    /// `base` supplies the settings that config mode does not edit; only its
    /// `remote_sources` are replaced by the staged list. The write happens
    /// inside `POST /api/finish`, so a failure is reported to the user and the
    /// server keeps running instead of pretending the save succeeded.
    pub fn with_config_save(mut self, path: impl Into<PathBuf>, base: Config) -> Self {
        self.save_target = Some(ConfigSaveTarget {
            path: path.into(),
            base,
        });
        self
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }

    pub fn timed_out(&self) -> bool {
        let last = *lock_or_recover(&self.last_request);
        last.elapsed().as_secs() >= 600
    }

    /// Test-only helper to age the last request past the idle timeout.
    #[cfg(test)]
    pub(crate) fn force_timed_out_for_test(&self) {
        if let Some(t) = Instant::now().checked_sub(std::time::Duration::from_secs(601)) {
            *lock_or_recover(&self.last_request) = t;
        }
    }

    pub fn take_sources(&self) -> Vec<RemoteSourceConfig> {
        lock_or_recover(&self.staged_sources).clone()
    }

    /// Number of local photos currently attributed to the built-in USB source.
    fn usb_photo_count(&self) -> usize {
        let Some(photos_dir) = self.photos_dir.as_ref() else {
            return 0;
        };
        match crate::index::count_photos_by_source(photos_dir, crate::index::USB_SOURCE) {
            Ok(count) => count,
            Err(e) => {
                log::warn!(
                    "Could not count USB photos in {}: {e}",
                    photos_dir.display()
                );
                0
            }
        }
    }

    fn has_pending_changes(&self) -> bool {
        let staged = lock_or_recover(&self.staged_sources);
        !config_changes(&self.initial_sources, &staged).is_empty()
    }

    /// Load `sync-status.json` as typed data for display. Missing or malformed
    /// files degrade to an empty status so pages still render.
    fn load_sync_status(&self) -> SyncStatus {
        let Some(path) = self.status_path.as_ref() else {
            return SyncStatus::default();
        };
        SyncStatus::load(path)
    }

    /// Pair sources with their last-refresh summary for templates.
    fn source_rows<'a>(&self, sources: &'a [RemoteSourceConfig]) -> Vec<SourceRow<'a>> {
        let status = self.load_sync_status();
        sources
            .iter()
            .map(|source| SourceRow {
                source,
                last_refresh: last_refresh_summary_for(status.sources.get(&source.name)),
            })
            .collect()
    }

    pub fn run(&self, shutdown: Arc<AtomicBool>) -> io::Result<()> {
        let server =
            Server::http(format!("{}:{}", self.bind_addr, self.port)).map_err(io::Error::other)?;

        let timeout = std::time::Duration::from_millis(500);

        loop {
            if shutdown.load(Ordering::Relaxed) || self.finished.load(Ordering::Relaxed) {
                break;
            }

            match server.recv_timeout(timeout) {
                Ok(Ok(Some(mut request))) => {
                    // A panic while handling one client request must not kill
                    // the admin server thread. Convert it into a 500 response
                    // and keep serving; the locks recover from poisoning.
                    let response = guarded_handler(|| self.handle_request(&mut request));

                    // tiny_http ignores client disconnect errors while
                    // writing. Guard against an internal panic in the
                    // response path escaping the server loop as well.
                    match catch_unwind(AssertUnwindSafe(|| request.respond(response))) {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => log::debug!("Admin server response error: {e}"),
                        Err(payload) => {
                            log::error!(
                                "Admin server panicked while responding: {}",
                                panic_message(payload.as_ref())
                            );
                        }
                    }
                }
                Ok(Ok(None)) => {
                    // Timeout — loop back
                }
                Ok(Err(e)) => {
                    // Per-client read failures (truncated requests, browser
                    // disconnects, connection resets) arrive as
                    // Ok(Err(ReadError)). tiny_http has already closed that
                    // client; the server is still healthy, so keep serving.
                    // Debug level keeps normal disconnects out of the tmpfs log.
                    log::debug!("Admin server client read error: {e}");
                }
                Err(e) => {
                    // An Err from recv_timeout is an internal server/accept
                    // failure (e.g. the request channel or accept loop broke),
                    // not a single client's problem, so no more requests can
                    // be served.
                    log::error!("Admin server accept error: {e}");
                    break;
                }
            }
        }

        // tiny_http_fork's Server::drop sets its close flag but does not wake
        // the background accept thread, which still owns the listening socket.
        // Drop the server, then make one throwaway connection so accept()
        // returns and the thread can exit and release the port.
        drop(server);
        let host = if self.bind_addr == "0.0.0.0" {
            "127.0.0.1"
        } else {
            self.bind_addr.as_str()
        };
        let _ = std::net::TcpStream::connect((host, self.port));
        // Wait briefly for that connection to be accepted so the accept thread
        // exits and drops the listener before callers pick a port again.
        let deadline = Instant::now() + std::time::Duration::from_millis(500);
        while Instant::now() < deadline && std::net::TcpStream::connect((host, self.port)).is_ok() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        Ok(())
    }

    fn handle_request(&self, request: &mut Request) -> Response<Box<dyn std::io::Read + Send>> {
        *lock_or_recover(&self.last_request) = Instant::now();

        let path = request.url().to_string();
        let method = request.method();

        // Every route, including form pages, is behind basic auth. Config mode
        // is only reachable from the LAN and the password rotates per session.
        if !self.check_auth(request) {
            return Response::from_string("Unauthorized")
                .with_status_code(StatusCode::from(401))
                .with_header(
                    Header::from_bytes(
                        &b"WWW-Authenticate"[..],
                        &b"Basic realm=\"Photo Frame Setup\""[..],
                    )
                    .unwrap(),
                )
                .boxed();
        }

        match (method, path.as_str()) {
            // ---- API routes ---------------------------------------------------
            (Method::Get, "/api/sources") => self.api_list_sources(),
            (Method::Post, "/api/sources/dropbox") => self.api_save_source(request, "dropbox"),
            (Method::Post, "/api/sources/google-drive") => {
                self.api_save_source(request, "google_drive")
            }
            (Method::Post, "/api/sources/google-photos") => {
                self.api_save_source(request, "google_photos")
            }
            (Method::Post, p) if sync_source_from_path(p).is_some() => {
                let name = sync_source_from_path(p).expect("checked by guard");
                self.api_sync_source(&name, is_form_request(request))
            }
            (Method::Delete, p) if p.starts_with("/api/sources/") => {
                let name = decode_path_segment(&p["/api/sources/".len()..]);
                self.api_delete_source(&name)
            }
            // HTML forms cannot send DELETE, so allow POST for browser deletes.
            (Method::Post, p) if p.starts_with("/api/sources/") => {
                let name = decode_path_segment(&p["/api/sources/".len()..]);
                let response = self.api_delete_source(&name);
                if is_form_request(request) {
                    redirect_response("/sources")
                } else {
                    response
                }
            }
            (Method::Get, "/api/status") => self.api_status(),
            (Method::Post, "/api/finish") => self.api_finish(request),
            (Method::Post, "/api/revert") => self.api_revert(request),

            // ---- HTML pages ---------------------------------------------------
            (Method::Get, "/") => {
                // Clone before rendering so a template panic cannot poison the
                // staged-sources lock or hold it while writing the response.
                let sources = lock_or_recover(&self.staged_sources).clone();
                let has_changes = !config_changes(&self.initial_sources, &sources).is_empty();
                let rows = self.source_rows(&sources);
                serve_template(&DashboardTemplate {
                    sources: &rows,
                    has_changes,
                    usb_photo_count: self.usb_photo_count(),
                })
            }
            (Method::Get, "/sources") => {
                let sources = lock_or_recover(&self.staged_sources).clone();
                let has_changes = !config_changes(&self.initial_sources, &sources).is_empty();
                let rows = self.source_rows(&sources);
                serve_template(&SourcesTemplate {
                    sources: &rows,
                    has_changes,
                    usb_photo_count: self.usb_photo_count(),
                })
            }
            (Method::Get, "/sources/add") => serve_template(&AddSourceTemplate {
                has_changes: self.has_pending_changes(),
            }),
            (Method::Get, "/sources/dropbox") => serve_template(&DropboxFormTemplate {
                has_changes: self.has_pending_changes(),
            }),
            (Method::Get, "/sources/google-drive") => serve_template(&GdriveFormTemplate {
                has_changes: self.has_pending_changes(),
            }),
            (Method::Get, "/sources/google-drive-service-account") => {
                serve_template(&GdriveServiceAccountFormTemplate {
                    has_changes: self.has_pending_changes(),
                })
            }
            (Method::Get, "/sources/google-photos") => serve_template(&GooglePhotosFormTemplate {
                has_changes: self.has_pending_changes(),
            }),
            (Method::Get, "/finish") => {
                let sources = lock_or_recover(&self.staged_sources).clone();
                let changes = config_changes(&self.initial_sources, &sources);
                let has_changes = !changes.is_empty();
                let has_removals = changes.iter().any(|change| change.verb == "Remove");
                serve_template(&FinishSetupTemplate {
                    sources: &sources,
                    changes: &changes,
                    has_changes,
                    usb_photo_count: self.usb_photo_count(),
                    has_removals,
                })
            }

            _ => Response::from_string("Not Found")
                .with_status_code(StatusCode(404))
                .boxed(),
        }
    }

    fn check_auth(&self, request: &Request) -> bool {
        if let Some(value) = request.headers().get("Authorization") {
            let val = value.as_str();
            let expected = format!(
                "Basic {}",
                base64_encode(&format!("{AUTH_USERNAME}:{}", self.password))
            );
            return val.trim() == expected;
        }
        false
    }

    // ---- API handlers --------------------------------------------------------

    fn api_list_sources(&self) -> Response<Box<dyn std::io::Read + Send>> {
        let sources = lock_or_recover(&self.staged_sources).clone();
        let redacted = redact_sources(&sources);
        let json = serde_json::to_string(&redacted).unwrap_or_else(|_| "[]".into());
        json_response(200, &json)
    }

    fn api_save_source(
        &self,
        request: &mut Request,
        source_type: &str,
    ) -> Response<Box<dyn std::io::Read + Send>> {
        let form = is_form_request(request);
        let params = match parse_params(request) {
            Ok(p) => p,
            Err(e) => {
                let code = e.status_code();
                let message = e.client_message();
                log::debug!("Admin server rejected request body: {e}");
                return if form {
                    html_error(code, &message)
                } else {
                    json_error(code, &message)
                };
            }
        };
        let name = params
            .get("name")
            .filter(|n| !n.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| source_type.to_string());
        let check_interval: u64 = params
            .get("check_interval_seconds")
            .and_then(|v| v.parse().ok())
            .unwrap_or(86400);
        let clean_params: HashMap<String, String> = params
            .into_iter()
            .filter(|(k, _)| k != "name" && k != "check_interval_seconds")
            .collect();

        // Catch a truncated or malformed service-account key, or an invalid
        // share link, at save time so the user sees the problem on the form
        // instead of at Finish.
        if source_type == "google_drive" {
            if let Err(message) = validate_gdrive_params(&clean_params) {
                return if form {
                    html_error(400, &message)
                } else {
                    json_error(400, &message)
                };
            }
        } else if source_type == "google_photos" {
            if let Err(message) = validate_gphotos_params(&clean_params) {
                return if form {
                    html_error(400, &message)
                } else {
                    json_error(400, &message)
                };
            }
        }

        let config = RemoteSourceConfig {
            source_type: source_type.to_string(),
            name: name.clone(),
            params: clean_params,
            check_interval_seconds: check_interval,
        };

        let mut sources = lock_or_recover(&self.staged_sources);
        if let Some(pos) = sources.iter().position(|s| s.name == name) {
            sources[pos] = config;
        } else {
            sources.push(config);
        }

        if form {
            redirect_response("/sources")
        } else {
            json_response(201, r#"{"ok":true}"#)
        }
    }

    fn api_delete_source(&self, name: &str) -> Response<Box<dyn std::io::Read + Send>> {
        let mut sources = lock_or_recover(&self.staged_sources);
        sources.retain(|s| s.name != name);
        json_response(200, r#"{"ok":true}"#)
    }

    /// Request an immediate sync for a saved source.
    ///
    /// Pending staged changes mean the scheduler does not yet know the new
    /// source parameters, so require them to be applied first.
    fn api_sync_source(&self, name: &str, html: bool) -> Response<Box<dyn std::io::Read + Send>> {
        let staged = lock_or_recover(&self.staged_sources).clone();
        let saved = self.initial_sources.iter().find(|s| s.name == name);
        let current = staged.iter().find(|s| s.name == name);

        if let (Some(saved), Some(current)) = (saved, current) {
            if saved == current {
                self.sync_trigger.request(name);
                log::info!("Manual sync requested for source \"{name}\"");
                return if html {
                    redirect_response("/sources")
                } else {
                    json_response(
                        200,
                        &serde_json::json!({
                            "ok": true,
                            "source": name,
                            "message": format!("Sync requested for \"{name}\"."),
                        })
                        .to_string(),
                    )
                };
            }
        }

        let (code, message) = if saved.is_none() && current.is_none() {
            (404, format!("Source \"{name}\" not found."))
        } else if saved.is_some() && current.is_none() {
            (
                400,
                format!("Source \"{name}\" is scheduled for removal. Apply or revert changes before syncing."),
            )
        } else if saved.is_none() {
            (
                400,
                "Apply changes on the Finish tab before syncing this source.".to_string(),
            )
        } else {
            (
                400,
                "Apply pending source changes before syncing this source.".to_string(),
            )
        };
        if html {
            html_error(code, &message)
        } else {
            json_error(code, &message)
        }
    }

    fn api_status(&self) -> Response<Box<dyn std::io::Read + Send>> {
        let sources = lock_or_recover(&self.staged_sources).clone();
        let names: Vec<_> = sources.iter().map(|s| &s.name).collect();
        let redacted = redact_sources(&sources);
        let sync = self.read_sync_status();
        let usb_photo_count = self.usb_photo_count();
        let json = serde_json::json!({
            "configured_sources": names,
            "count": sources.len(),
            "sources": redacted,
            "usb": {
                "name": "USB",
                "active": usb_photo_count > 0,
                "photo_count": usb_photo_count,
            },
            "sync": sync,
        });
        json_response(200, &json.to_string())
    }

    /// Read `<photos_dir>/sync-status.json` if the scheduler has written one.
    /// A missing or malformed file is reported as an empty object so the admin
    /// UI keeps working before the first sync.
    fn read_sync_status(&self) -> serde_json::Value {
        let empty = serde_json::json!({});
        let Some(path) = self.status_path.as_ref() else {
            return empty;
        };

        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return empty,
            Err(e) => {
                log::warn!("Could not read sync status {}: {e}", path.display());
                return empty;
            }
        };

        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(value @ serde_json::Value::Object(_)) => value,
            Ok(_) => {
                log::warn!(
                    "Sync status {} is not a JSON object; ignoring it",
                    path.display()
                );
                empty
            }
            Err(e) => {
                log::warn!("Could not parse sync status {}: {e}", path.display());
                empty
            }
        }
    }

    fn api_finish(&self, request: &Request) -> Response<Box<dyn std::io::Read + Send>> {
        let html = wants_html(request);
        let sources = lock_or_recover(&self.staged_sources).clone();
        let usb_photo_count = self.usb_photo_count();

        if let Err(message) = validate_sources_with_usb(&sources, usb_photo_count > 0) {
            return if html {
                html_error(400, &message)
            } else {
                json_error(400, &message)
            };
        }

        // Write the config before reporting success. A failed write must leave
        // the server running so the user can fix the problem and retry.
        if let Some(target) = self.save_target.as_ref() {
            let mut config = target.base.clone();
            config.remote_sources = sources.clone();
            if let Err(e) = crate::config::save_config_atomic(&target.path, &config) {
                let message = format!("Could not save config to {}: {e}", target.path.display());
                log::error!("{message}");
                return if html {
                    html_error(500, &message)
                } else {
                    json_error(500, &message)
                };
            }
            log::info!("Config saved to {}", target.path.display());
        }

        // A source removed from the saved config also loses its locally stored
        // photos. This happens only when the changes are applied, so Revert
        // still leaves everything intact.
        let staged_names: HashSet<&str> = sources.iter().map(|s| s.name.as_str()).collect();
        let removed_sources: Vec<String> = self
            .initial_sources
            .iter()
            .filter(|source| !staged_names.contains(source.name.as_str()))
            .map(|source| source.name.clone())
            .collect();
        if let Err(e) = self.remove_source_photos(&removed_sources) {
            let message =
                format!("Config saved, but photos for a removed source could not be deleted: {e}");
            log::error!("{message}");
            return if html {
                html_error(500, &message)
            } else {
                json_error(500, &message)
            };
        }

        self.finished.store(true, Ordering::Relaxed);
        if html {
            serve_template(&FinishTemplate)
        } else {
            json_response(
                200,
                r#"{"ok":true,"message":"Config saved. Server shutting down."}"#,
            )
        }
    }

    /// Delete the locally stored photos attributed to each removed source.
    fn remove_source_photos(&self, removed_sources: &[String]) -> io::Result<()> {
        let Some(photos_dir) = self.photos_dir.as_ref() else {
            return Ok(());
        };
        for name in removed_sources {
            let removed = match self.dedup_set.as_ref() {
                Some(dedup_set) => {
                    crate::import::remove_source_photos(photos_dir, name, dedup_set)?
                }
                None => crate::index::remove_photos_by_source(photos_dir, name)?.removed,
            };
            log::info!(
                "Removed {} photo(s) belonging to removed source \"{}\"",
                removed,
                name
            );
        }
        Ok(())
    }

    /// Discard staged changes and restore the sources loaded from the saved
    /// config when this session began.
    fn api_revert(&self, request: &Request) -> Response<Box<dyn std::io::Read + Send>> {
        *lock_or_recover(&self.staged_sources) = self.initial_sources.clone();
        log::info!("Staged configuration changes reverted");
        if wants_html(request) {
            redirect_response("/finish")
        } else {
            json_response(200, r#"{"ok":true,"message":"Pending changes reverted."}"#)
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

/// Run a request handler, converting an unexpected panic into a 500 response
/// so one bad request cannot terminate the admin server thread.
fn guarded_handler<F>(handler: F) -> Response<Box<dyn std::io::Read + Send>>
where
    F: FnOnce() -> Response<Box<dyn std::io::Read + Send>>,
{
    match catch_unwind(AssertUnwindSafe(handler)) {
        Ok(response) => response,
        Err(payload) => {
            log::error!(
                "Admin server handler panicked: {}",
                panic_message(payload.as_ref())
            );
            Response::from_string("Internal Server Error")
                .with_status_code(StatusCode(500))
                .boxed()
        }
    }
}

fn json_response(code: u16, body: &str) -> Response<Box<dyn std::io::Read + Send>> {
    Response::from_string(body)
        .with_status_code(StatusCode(code))
        .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap())
        .boxed()
}

/// A 303 redirect. Browsers switch to a GET request for the target page, which
/// avoids resubmitting the form on refresh.
fn redirect_response(location: &str) -> Response<Box<dyn std::io::Read + Send>> {
    Response::from_string("")
        .with_status_code(StatusCode(303))
        .with_header(Header::from_bytes(&b"Location"[..], location.as_bytes()).unwrap())
        .boxed()
}

fn html_error(code: u16, message: &str) -> Response<Box<dyn std::io::Read + Send>> {
    let body = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Error</title></head>\
         <body><h1>Error</h1><p>{}</p><a href=\"/sources\">Back to Sources</a></body></html>",
        escape_html(message)
    );
    Response::from_string(body)
        .with_status_code(StatusCode(code))
        .with_header(
            Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap(),
        )
        .boxed()
}

fn json_error(code: u16, message: &str) -> Response<Box<dyn std::io::Read + Send>> {
    let body = serde_json::json!({ "error": message }).to_string();
    json_response(code, &body)
}

/// A non-empty, trimmed parameter value.
fn param<'a>(params: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

/// Placeholder substituted for sensitive parameter values in JSON API
/// responses and CLI output. Staging, validation, and the config file keep the
/// real values.
pub(crate) const REDACTED_PARAM: &str = "***";

/// Parameter names whose values must never appear in an API response. These
/// carry Dropbox tokens, Google Drive API keys and OAuth secrets, and
/// service-account key material.
const SENSITIVE_PARAMS: &[&str] = &[
    "access_token",
    "api_key",
    "refresh_token",
    "client_id",
    "client_secret",
    "app_key",
    "app_secret",
    "service_account_json",
];

/// Whether a parameter name holds a credential that must not be echoed back.
fn is_sensitive_param(key: &str) -> bool {
    SENSITIVE_PARAMS
        .iter()
        .any(|sensitive| key.eq_ignore_ascii_case(sensitive))
}

/// Copy a source with every sensitive parameter value replaced by
/// [`REDACTED_PARAM`]. Used for JSON API responses and default CLI output; the
/// staged values, validation, and config writes keep the real secrets.
pub(crate) fn redact_source(source: &RemoteSourceConfig) -> RemoteSourceConfig {
    let params = source
        .params
        .iter()
        .map(|(key, value)| {
            if is_sensitive_param(key) {
                (key.clone(), REDACTED_PARAM.to_string())
            } else {
                (key.clone(), value.clone())
            }
        })
        .collect();

    RemoteSourceConfig {
        source_type: source.source_type.clone(),
        name: source.name.clone(),
        params,
        check_interval_seconds: source.check_interval_seconds,
    }
}

fn redact_sources(sources: &[RemoteSourceConfig]) -> Vec<RemoteSourceConfig> {
    sources.iter().map(redact_source).collect()
}

/// Summarize how the staged source list differs from the saved configuration.
/// Order-only differences are ignored because source order has no meaning.
fn config_changes(
    initial: &[RemoteSourceConfig],
    staged: &[RemoteSourceConfig],
) -> Vec<SourceChange> {
    let initial_by_name: HashMap<&str, &RemoteSourceConfig> = initial
        .iter()
        .map(|source| (source.name.as_str(), source))
        .collect();
    let staged_names: HashSet<&str> = staged.iter().map(|source| source.name.as_str()).collect();
    let mut changes = Vec::new();

    for source in staged {
        match initial_by_name.get(source.name.as_str()) {
            None => changes.push(SourceChange {
                verb: "Add",
                name: source.name.clone(),
                source_type: source.source_type.clone(),
            }),
            Some(previous) if *previous != source => changes.push(SourceChange {
                verb: "Update",
                name: source.name.clone(),
                source_type: source.source_type.clone(),
            }),
            Some(_) => {}
        }
    }

    for source in initial {
        if !staged_names.contains(source.name.as_str()) {
            changes.push(SourceChange {
                verb: "Remove",
                name: source.name.clone(),
                source_type: source.source_type.clone(),
            });
        }
    }

    changes
}

/// Validate the staged source list at "Finish" time.
///
/// At least one active source is required (a configured remote source or the
/// built-in USB source with at least one photo) so finishing setup cannot leave
/// the frame with nothing configured. Sources of unknown types are accepted
/// (other integrations may use the same schema), but Dropbox and Google Drive
/// entries must be complete enough to sync.
fn validate_sources_with_usb(
    sources: &[RemoteSourceConfig],
    has_usb_photos: bool,
) -> Result<(), String> {
    if sources.is_empty() && !has_usb_photos {
        return Err("Add at least one photo source before applying changes.".into());
    }
    validate_sources_list(sources)
}

/// Validate source names, intervals, and provider credentials.
///
/// This is the shared per-entry rule set used by the admin UI at Finish time
/// and by the offline `sources` CLI. It does not require the list to be
/// non-empty; that policy belongs to the admin Finish flow (which also accepts
/// the built-in USB source as an alternative).
pub(crate) fn validate_sources_list(sources: &[RemoteSourceConfig]) -> Result<(), String> {
    let mut names = HashSet::new();

    for (index, source) in sources.iter().enumerate() {
        let name = source.name.trim();
        if name.is_empty() {
            return Err(format!("Source {} has an empty name.", index + 1));
        }
        if name.eq_ignore_ascii_case(crate::index::USB_SOURCE) {
            return Err(format!(
                "Source name \"{name}\" is reserved for the built-in USB source."
            ));
        }
        if !names.insert(name) {
            return Err(format!("Source name \"{name}\" is used more than once."));
        }
        if source.check_interval_seconds == 0 {
            return Err(format!(
                "\"{name}\": check interval must be greater than 0 seconds."
            ));
        }

        match source.source_type.as_str() {
            "dropbox" => {
                validate_dropbox_params(&source.params)
                    .map_err(|message| format!("\"{name}\": {message}"))?;
            }
            "google_drive" => {
                validate_gdrive_params(&source.params)
                    .map_err(|message| format!("\"{name}\": {message}"))?;
            }
            "google_photos" => {
                validate_gphotos_params(&source.params)
                    .map_err(|message| format!("\"{name}\": {message}"))?;
            }
            _ => {}
        }
    }

    Ok(())
}

#[cfg(test)]
fn validate_sources(sources: &[RemoteSourceConfig]) -> Result<(), String> {
    validate_sources_with_usb(sources, false)
}

/// Validate the Dropbox portion of a source: it needs exactly one
/// authentication method, either a static access token or a complete
/// refresh-token credential set (`refresh_token` + `app_key` + `app_secret`).
fn validate_dropbox_params(params: &HashMap<String, String>) -> Result<(), String> {
    let has_access_token = param(params, "access_token").is_some();
    let refresh_fields = ["refresh_token", "app_key", "app_secret"];
    let present_refresh: Vec<&str> = refresh_fields
        .iter()
        .copied()
        .filter(|field| param(params, field).is_some())
        .collect();
    let has_refresh = present_refresh.len() == refresh_fields.len();

    if has_access_token && has_refresh {
        return Err(
            "Dropbox accepts exactly one authentication method: a static access token, \
             or a refresh token with an app key and app secret."
                .into(),
        );
    }
    if has_access_token || has_refresh {
        return Ok(());
    }
    if !present_refresh.is_empty() {
        return Err(
            "Dropbox refresh credentials are incomplete: refresh token, app key, and \
             app secret are all required."
                .into(),
        );
    }
    Err(
        "Dropbox access token is required, or provide a refresh token with an app key \
         and app secret."
            .into(),
    )
}

/// Validate the Google Drive portion of a source: it needs a folder and
/// exactly one authentication method. The service-account JSON is checked for
/// shape only; the key signature is verified when the source connects.
fn validate_gdrive_params(params: &HashMap<String, String>) -> Result<(), String> {
    if param(params, "folder_id").is_none() {
        return Err("Google Drive folder ID is required.".into());
    }

    let has_api_key = param(params, "api_key").is_some();
    let oauth_fields = ["refresh_token", "client_id", "client_secret"];
    let present_oauth: Vec<&str> = oauth_fields
        .iter()
        .copied()
        .filter(|field| param(params, field).is_some())
        .collect();
    if !present_oauth.is_empty() && present_oauth.len() != oauth_fields.len() {
        return Err(
            "Google Drive OAuth credentials are incomplete: refresh token, client ID, \
             and client secret are all required."
                .into(),
        );
    }
    let has_oauth = present_oauth.len() == oauth_fields.len();
    let service_account_json = param(params, "service_account_json");

    let methods =
        u8::from(has_api_key) + u8::from(has_oauth) + u8::from(service_account_json.is_some());
    if methods == 0 {
        return Err(
            "Google Drive requires one authentication method: an API key, a service \
             account JSON key, or a complete OAuth refresh token, client ID, and client \
             secret."
                .into(),
        );
    }
    if methods > 1 {
        return Err(
            "Google Drive accepts exactly one authentication method: API key, service \
             account key, or OAuth refresh token."
                .into(),
        );
    }

    if let Some(json) = service_account_json {
        crate::import::gdrive::ServiceAccountKey::parse(json)?;
    }

    Ok(())
}

/// Validate the Google Photos portion of a source: a public album share link
/// is required. The link is parsed for shape only; it is resolved on sync.
fn validate_gphotos_params(params: &HashMap<String, String>) -> Result<(), String> {
    let share_url = param(params, "share_url")
        .ok_or_else(|| "Google Photos share link is required.".to_string())?;
    crate::import::google_photos::validate_share_url(share_url)
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Look up a request header (case-insensitive field name).
fn header_value<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request.headers().get(name).map(|value| value.as_str())
}

fn is_form_request(request: &Request) -> bool {
    header_value(request, "Content-Type")
        .map(|ct| {
            ct.to_ascii_lowercase()
                .starts_with("application/x-www-form-urlencoded")
        })
        .unwrap_or(false)
}

/// Whether the client is a browser looking for an HTML response. Form posts
/// always qualify; plain GET/POST clients can opt in with an Accept header.
fn wants_html(request: &Request) -> bool {
    is_form_request(request)
        || header_value(request, "Accept")
            .map(|accept| accept.contains("text/html"))
            .unwrap_or(false)
}

/// Parse a request body as JSON or `application/x-www-form-urlencoded`.
fn parse_params(request: &mut Request) -> Result<HashMap<String, String>, RequestDataError> {
    let content_type = header_value(request, "Content-Type")
        .unwrap_or("")
        .to_ascii_lowercase();
    let body = read_body(request)?;

    if content_type.contains("json")
        || (content_type.is_empty() && body.trim_start().starts_with('{'))
    {
        serde_json::from_str(&body).map_err(|e| RequestDataError::BadRequest(e.to_string()))
    } else {
        serde_urlencoded::from_str(&body).map_err(|e| RequestDataError::BadRequest(e.to_string()))
    }
}

/// Percent-decode a path segment produced by the `urlencode` template filter.
fn decode_path_segment(segment: &str) -> String {
    form_urlencoded::parse(segment.as_bytes())
        .next()
        .map(|(name, _)| name.into_owned())
        .unwrap_or_else(|| segment.to_string())
}

/// Extract the source name from `/api/sources/<encoded-name>/sync`.
fn sync_source_from_path(path: &str) -> Option<String> {
    let encoded = path.strip_prefix("/api/sources/")?.strip_suffix("/sync")?;
    if encoded.is_empty() {
        return None;
    }
    Some(decode_path_segment(encoded))
}

fn serve_html(body: String) -> Response<Box<dyn std::io::Read + Send>> {
    Response::from_string(body)
        .with_header(
            Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap(),
        )
        .boxed()
}

fn serve_template<T: Template>(t: &T) -> Response<Box<dyn std::io::Read + Send>> {
    match t.render() {
        Ok(html) => serve_html(html),
        Err(e) => Response::from_string(format!("Template error: {e}"))
            .with_status_code(StatusCode(500))
            .boxed(),
    }
}

/// Read a bounded, sized, UTF-8 request body.
///
/// The size check happens before touching tiny_http's body reader so huge
/// declared bodies are rejected immediately. The read itself is bounded too
/// so a client that lies about the length (or uses an unknown framing) cannot
/// make the server allocate without limit. A short body is an error: tiny_http
/// reports early EOF on a streamed `Content-Length` reader as ordinary EOF,
/// which would otherwise let a truncated form stage a partial source.
fn read_body(request: &mut Request) -> Result<String, RequestDataError> {
    // tiny_http's chunked decoder buffers the chunk-size line before handing
    // us decoded bytes, so a malicious chunk header could allocate without
    // bound. No admin form or API client needs chunked uploads.
    if request.headers().get("Transfer-Encoding").is_some() {
        return Err(RequestDataError::BadRequest(
            "Transfer-Encoding is not supported".into(),
        ));
    }
    if header_value(request, "Connection")
        .is_some_and(|value| value.to_ascii_lowercase().contains("upgrade"))
    {
        return Err(RequestDataError::BadRequest(
            "Connection upgrades are not supported".into(),
        ));
    }

    let declared_length = request.body_length();
    if header_value(request, "Content-Length").is_some() && declared_length.is_none() {
        return Err(RequestDataError::BadRequest(
            "invalid Content-Length header".into(),
        ));
    }
    if declared_length.is_some_and(|length| length > MAX_BODY_BYTES) {
        return Err(RequestDataError::TooLarge);
    }

    let mut bytes = Vec::new();
    let mut reader = request.as_reader().take(MAX_BODY_BYTES as u64 + 1);
    reader
        .read_to_end(&mut bytes)
        .map_err(|e| RequestDataError::BadRequest(format!("could not read request body: {e}")))?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(RequestDataError::TooLarge);
    }
    if let Some(expected) = declared_length {
        if bytes.len() != expected {
            return Err(RequestDataError::BadRequest(format!(
                "request body was truncated: expected {expected} bytes, got {}",
                bytes.len()
            )));
        }
    }

    String::from_utf8(bytes)
        .map_err(|_| RequestDataError::BadRequest("request body is not valid UTF-8".into()))
}

fn base64_encode(input: &str) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = input.as_bytes();
    let mut result = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk.first().copied().unwrap_or(0) as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        result.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        result.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            result.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            result.push(CHARS[(triple & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn find_free_port() -> io::Result<u16> {
    for port in 8100..8200 {
        if TcpListener::bind(format!("0.0.0.0:{port}")).is_ok() {
            return Ok(port);
        }
    }
    Err(io::Error::other("No available port in range 8100-8199"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(
        source_type: &str,
        name: &str,
        params: &[(&str, &str)],
        interval: u64,
    ) -> RemoteSourceConfig {
        RemoteSourceConfig {
            source_type: source_type.to_string(),
            name: name.to_string(),
            params: params
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            check_interval_seconds: interval,
        }
    }

    /// Shape-only service-account key for validation tests. The private key is
    /// not a real PEM because `validate_sources` never signs anything.
    fn test_service_account_json() -> &'static str {
        r#"{"type":"service_account","client_email":"frame@example.iam.gserviceaccount.com","private_key":"-----BEGIN PRIVATE KEY-----\nfake\n-----END PRIVATE KEY-----","token_uri":"https://oauth2.googleapis.com/token"}"#
    }

    #[test]
    fn test_base64_encode() {
        assert_eq!(
            base64_encode("photo-frame:test"),
            "cGhvdG8tZnJhbWU6dGVzdA=="
        );
    }

    #[test]
    fn test_guarded_handler_converts_panic_to_500() {
        let response = guarded_handler(|| -> Response<Box<dyn std::io::Read + Send>> {
            panic!("simulated handler panic");
        });
        assert_eq!(response.status_code().0, 500);
    }

    #[test]
    fn test_lock_or_recover_recovers_from_poison() {
        let mutex = Mutex::new(vec![1, 2, 3]);
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("simulated panic while holding lock");
        }));
        assert!(poisoned.is_err());
        assert!(mutex.is_poisoned());
        assert_eq!(*lock_or_recover(&mutex), vec![1, 2, 3]);
    }

    #[test]
    fn test_with_bind_addr_defaults_to_all_interfaces_and_can_be_overridden() {
        let server = AdminServer::new(String::new(), Vec::new()).unwrap();
        assert_eq!(server.bind_addr, "0.0.0.0");

        let server = server.with_bind_addr("127.0.0.1");
        assert_eq!(server.bind_addr, "127.0.0.1");
    }

    #[test]
    fn test_stopping_server_releases_listening_port() {
        use std::time::Duration;

        let server = Arc::new(
            AdminServer::new("pw".to_string(), Vec::new())
                .unwrap()
                .with_bind_addr("127.0.0.1"),
        );
        let port = server.port();
        let shutdown = Arc::new(AtomicBool::new(false));

        let srv = server.clone();
        let sh = shutdown.clone();
        let handle = std::thread::spawn(move || {
            let _ = srv.run(sh);
        });

        // Wait for the server to start listening.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "admin server did not start listening on {port}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        shutdown.store(true, Ordering::Relaxed);
        handle.join().unwrap();

        // The accept thread must exit and release the port.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(_) => break,
                Err(e) => assert!(
                    Instant::now() < deadline,
                    "port {port} was not released after stopping admin server: {e}"
                ),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn test_validate_rejects_empty_list() {
        let err = validate_sources(&[]).unwrap_err();
        assert!(err.contains("at least one"), "got: {err}");
    }

    #[test]
    fn test_config_changes_summarizes_add_update_remove() {
        let kept = source("dropbox", "Kept", &[("access_token", "sl.a")], 3600);
        let removed = source("dropbox", "Removed", &[("access_token", "sl.b")], 3600);
        let updated_before = source("dropbox", "Updated", &[("access_token", "sl.old")], 3600);
        let updated_after = source("dropbox", "Updated", &[("access_token", "sl.new")], 3600);
        let added = source("google_drive", "Added", &[("folder_id", "f1")], 3600);

        let changes = config_changes(
            &[kept.clone(), removed, updated_before],
            &[updated_after, kept, added],
        );
        let summary: Vec<_> = changes
            .iter()
            .map(|change| {
                (
                    change.verb,
                    change.name.as_str(),
                    change.source_type.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("Update", "Updated", "dropbox"),
                ("Add", "Added", "google_drive"),
                ("Remove", "Removed", "dropbox"),
            ]
        );
    }

    #[test]
    fn test_validate_dropbox_requires_access_token() {
        let ok = source("dropbox", "DB", &[("access_token", "sl.x")], 3600);
        assert!(validate_sources(&[ok]).is_ok());

        let missing = source("dropbox", "DB", &[("folder", "/Photos")], 3600);
        let err = validate_sources(&[missing]).unwrap_err();
        assert!(err.contains("access token"), "got: {err}");

        let blank = source("dropbox", "DB", &[("access_token", "   ")], 3600);
        assert!(validate_sources(&[blank]).is_err());
    }

    #[test]
    fn test_validate_dropbox_refresh_token_credentials() {
        let refresh = source(
            "dropbox",
            "DB",
            &[
                ("refresh_token", "rt"),
                ("app_key", "key"),
                ("app_secret", "secret"),
            ],
            3600,
        );
        assert!(validate_sources(&[refresh]).is_ok());

        // A partial refresh set is rejected and names the missing field.
        let partial = source(
            "dropbox",
            "DB",
            &[("refresh_token", "rt"), ("app_key", "key")],
            3600,
        );
        let err = validate_sources(&[partial]).unwrap_err();
        assert!(err.contains("incomplete"), "got: {err}");
        assert!(err.contains("app secret"), "got: {err}");

        // Mixing a static token with refresh credentials is rejected.
        let mixed = source(
            "dropbox",
            "DB",
            &[
                ("access_token", "sl.x"),
                ("refresh_token", "rt"),
                ("app_key", "key"),
                ("app_secret", "secret"),
            ],
            3600,
        );
        let err = validate_sources(&[mixed]).unwrap_err();
        assert!(err.contains("exactly one"), "got: {err}");

        // No method at all is rejected.
        let none = source("dropbox", "DB", &[("folder", "/Photos")], 3600);
        let err = validate_sources(&[none]).unwrap_err();
        assert!(err.contains("access token"), "got: {err}");
    }

    #[test]
    fn test_validate_allows_empty_remote_list_with_usb_photos() {
        assert!(validate_sources_with_usb(&[], true).is_ok());
        assert!(validate_sources_with_usb(&[], false).is_err());
    }

    #[test]
    fn test_validate_rejects_reserved_usb_source_name() {
        for name in ["usb", "USB", "Usb"] {
            let source = source("dropbox", name, &[("access_token", "sl.x")], 3600);
            let err = validate_sources(&[source]).unwrap_err();
            assert!(err.contains("reserved"), "name {name}: got {err}");
        }
    }

    #[test]
    fn test_validate_rejects_empty_and_duplicate_names() {
        let no_name = source("dropbox", "  ", &[("access_token", "sl.x")], 3600);
        let err = validate_sources(&[no_name]).unwrap_err();
        assert!(err.contains("empty name"), "got: {err}");

        let first = source("dropbox", "Photos", &[("access_token", "sl.x")], 3600);
        let second = source("dropbox", " Photos ", &[("access_token", "sl.y")], 3600);
        let err = validate_sources(&[first, second]).unwrap_err();
        assert!(err.contains("more than once"), "got: {err}");
    }

    #[test]
    fn test_validate_rejects_zero_interval() {
        let source = source("dropbox", "DB", &[("access_token", "sl.x")], 0);
        let err = validate_sources(&[source]).unwrap_err();
        assert!(err.contains("check interval"), "got: {err}");
    }

    #[test]
    fn test_validate_google_drive() {
        let missing_folder = source("google_drive", "GD", &[("api_key", "AIza")], 3600);
        let err = validate_sources(&[missing_folder]).unwrap_err();
        assert!(err.contains("folder ID"), "got: {err}");

        let no_auth = source("google_drive", "GD", &[("folder_id", "f1")], 3600);
        let err = validate_sources(&[no_auth]).unwrap_err();
        assert!(err.contains("authentication method"), "got: {err}");

        let api_key = source(
            "google_drive",
            "GD",
            &[("folder_id", "f1"), ("api_key", "AIza")],
            3600,
        );
        assert!(validate_sources(&[api_key]).is_ok());

        let oauth = source(
            "google_drive",
            "GD",
            &[
                ("folder_id", "f1"),
                ("refresh_token", "1//token"),
                ("client_id", "id"),
                ("client_secret", "secret"),
            ],
            3600,
        );
        assert!(validate_sources(&[oauth]).is_ok());

        let incomplete_oauth = source(
            "google_drive",
            "GD",
            &[
                ("folder_id", "f1"),
                ("refresh_token", "1//token"),
                ("client_id", "id"),
            ],
            3600,
        );
        let err = validate_sources(&[incomplete_oauth]).unwrap_err();
        assert!(err.contains("incomplete"), "got: {err}");
    }

    #[test]
    fn test_validate_google_drive_service_account() {
        let valid = source(
            "google_drive",
            "GD",
            &[
                ("folder_id", "f1"),
                ("service_account_json", test_service_account_json()),
            ],
            3600,
        );
        assert!(validate_sources(&[valid]).is_ok());

        let malformed = source(
            "google_drive",
            "GD",
            &[("folder_id", "f1"), ("service_account_json", "{oops")],
            3600,
        );
        let err = validate_sources(&[malformed]).unwrap_err();
        assert!(err.contains("not valid JSON"), "got: {err}");

        let missing_email = source(
            "google_drive",
            "GD",
            &[
                ("folder_id", "f1"),
                (
                    "service_account_json",
                    r#"{"private_key":"-----BEGIN PRIVATE KEY-----\nx\n-----END PRIVATE KEY-----"}"#,
                ),
            ],
            3600,
        );
        let err = validate_sources(&[missing_email]).unwrap_err();
        assert!(err.contains("client_email"), "got: {err}");

        let missing_key = source(
            "google_drive",
            "GD",
            &[
                ("folder_id", "f1"),
                (
                    "service_account_json",
                    r#"{"client_email":"frame@example.iam.gserviceaccount.com"}"#,
                ),
            ],
            3600,
        );
        let err = validate_sources(&[missing_key]).unwrap_err();
        assert!(err.contains("private_key"), "got: {err}");
        assert!(
            !err.contains("BEGIN PRIVATE KEY"),
            "the error must not echo key material: {err}"
        );

        let two_methods = source(
            "google_drive",
            "GD",
            &[
                ("folder_id", "f1"),
                ("api_key", "AIza"),
                ("service_account_json", test_service_account_json()),
            ],
            3600,
        );
        let err = validate_sources(&[two_methods]).unwrap_err();
        assert!(err.contains("exactly one"), "got: {err}");
    }

    #[test]
    fn test_validate_google_photos() {
        let valid = source(
            "google_photos",
            "GP",
            &[("share_url", "https://photos.app.goo.gl/RRmoy7iwoJUxorei7")],
            3600,
        );
        assert!(validate_sources(&[valid]).is_ok());

        let missing = source("google_photos", "GP", &[], 3600);
        let err = validate_sources(&[missing]).unwrap_err();
        assert!(err.contains("share link"), "got: {err}");

        let invalid = source(
            "google_photos",
            "GP",
            &[("share_url", "https://example.com/not-a-share-link")],
            3600,
        );
        let err = validate_sources(&[invalid]).unwrap_err();
        assert!(err.contains("photos.google.com"), "got: {err}");
    }

    #[test]
    fn test_validate_accepts_unknown_source_types() {
        let other = source("immich", "Immich", &[("url", "https://example.test")], 3600);
        assert!(validate_sources(&[other]).is_ok());
    }

    #[test]
    fn test_redact_sources_replaces_sensitive_values() {
        let dropbox = source(
            "dropbox",
            "DB",
            &[
                ("access_token", "sl.secret"),
                ("refresh_token", "rt.secret"),
                ("app_key", "app-key"),
                ("app_secret", "app-secret"),
                ("folder", "/Photos"),
            ],
            3600,
        );
        let gdrive = source(
            "google_drive",
            "GD",
            &[
                ("folder_id", "f1"),
                ("api_key", "AIza-secret"),
                ("client_id", "client-id"),
                ("client_secret", "client-secret"),
                ("service_account_json", r#"{"private_key":"secret"}"#),
            ],
            3600,
        );

        let redacted = redact_sources(&[dropbox, gdrive]);

        for key in [
            "access_token",
            "refresh_token",
            "app_key",
            "app_secret",
            "api_key",
            "client_id",
            "client_secret",
            "service_account_json",
        ] {
            let value = redacted
                .iter()
                .find_map(|s| s.params.get(key))
                .unwrap_or_else(|| panic!("{key} should still be present"));
            assert_eq!(value, REDACTED_PARAM, "{key} must be redacted");
        }

        // Non-sensitive parameters and metadata survive untouched.
        assert_eq!(
            redacted[0].params.get("folder"),
            Some(&"/Photos".to_string())
        );
        assert_eq!(redacted[0].name, "DB");
        assert_eq!(redacted[1].params.get("folder_id"), Some(&"f1".to_string()));
        assert_eq!(redacted[1].source_type, "google_drive");
    }

    #[test]
    fn test_redaction_is_case_insensitive() {
        let upper = source("dropbox", "DB", &[("Access_Token", "sl.secret")], 3600);
        let redacted = redact_sources(&[upper]);
        assert_eq!(
            redacted[0].params.get("Access_Token"),
            Some(&REDACTED_PARAM.to_string())
        );
    }

    #[test]
    fn test_read_sync_status_missing_or_malformed_is_empty() {
        let server = AdminServer {
            port: 0,
            password: String::new(),
            bind_addr: "0.0.0.0".to_string(),
            initial_sources: Vec::new(),
            staged_sources: Arc::new(Mutex::new(Vec::new())),
            photos_dir: None,
            dedup_set: None,
            finished: Arc::new(AtomicBool::new(false)),
            last_request: Arc::new(Mutex::new(Instant::now())),
            status_path: Some(PathBuf::from("/nonexistent/sync-status.json")),
            save_target: None,
            sync_trigger: Arc::new(SyncTrigger::new()),
        };
        assert_eq!(server.read_sync_status(), serde_json::json!({}));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SYNC_STATUS_FILE);
        std::fs::write(&path, "not json").unwrap();
        let server = AdminServer {
            status_path: Some(path.clone()),
            ..server
        };
        assert_eq!(server.read_sync_status(), serde_json::json!({}));

        std::fs::write(&path, "[1,2,3]").unwrap();
        assert_eq!(server.read_sync_status(), serde_json::json!({}));
    }

    #[test]
    fn test_read_sync_status_passes_through_object() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SYNC_STATUS_FILE);
        std::fs::write(
            &path,
            r#"{"sources":{"My Dropbox":{"last_sync":123,"state":"ok"}}}"#,
        )
        .unwrap();

        let server = AdminServer {
            port: 0,
            password: String::new(),
            bind_addr: "0.0.0.0".to_string(),
            initial_sources: Vec::new(),
            staged_sources: Arc::new(Mutex::new(Vec::new())),
            photos_dir: None,
            dedup_set: None,
            finished: Arc::new(AtomicBool::new(false)),
            last_request: Arc::new(Mutex::new(Instant::now())),
            status_path: Some(path),
            save_target: None,
            sync_trigger: Arc::new(SyncTrigger::new()),
        };
        let status = server.read_sync_status();
        assert_eq!(status["sources"]["My Dropbox"]["last_sync"], 123);
        assert_eq!(status["sources"]["My Dropbox"]["state"], "ok");
    }
}
